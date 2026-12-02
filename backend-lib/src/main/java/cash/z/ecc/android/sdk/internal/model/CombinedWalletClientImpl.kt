package cash.z.ecc.android.sdk.internal.model

import co.electriccoin.lightwallet.client.CombinedWalletClient
import co.electriccoin.lightwallet.client.LightWalletClient
import co.electriccoin.lightwallet.client.PartialTorWalletClient
import co.electriccoin.lightwallet.client.PartialWalletClient
import co.electriccoin.lightwallet.client.ServiceMode
import co.electriccoin.lightwallet.client.model.BlockHeightUnsafe
import co.electriccoin.lightwallet.client.model.CompactBlockUnsafe
import co.electriccoin.lightwallet.client.model.GetAddressUtxosReplyUnsafe
import co.electriccoin.lightwallet.client.model.LightWalletEndpoint
import co.electriccoin.lightwallet.client.model.RawTransactionUnsafe
import co.electriccoin.lightwallet.client.model.Response
import co.electriccoin.lightwallet.client.model.ShieldedProtocolEnum
import co.electriccoin.lightwallet.client.model.SubtreeRootUnsafe
import co.electriccoin.lightwallet.client.model.UninitializedTorClientException
import co.electriccoin.lightwallet.client.util.use
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.Flow
import kotlinx.coroutines.flow.emitAll
import kotlinx.coroutines.flow.flow
import kotlinx.coroutines.flow.flowOf
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext

@Suppress("TooManyFunctions")
class CombinedWalletClientImpl private constructor(
    private val lightWalletClient: LightWalletClient,
    private val isolatedTorClient: LazyTorClient?,
    private val endpoint: LightWalletEndpoint,
    private val torWalletClientFactory: (suspend () -> TorWalletClient)? = null,
) : CombinedWalletClient {
    private val cache = mutableMapOf<ServiceMode, TorWalletClient>()

    private val semaphore = Mutex()

    override suspend fun dispose() {
        semaphore.withLock {
            lightWalletClient.dispose()
            isolatedTorClient?.dispose()
            cache.forEach { (_, client) -> client.dispose() }
            cache.clear()
        }
    }

    override suspend fun fetchTransaction(
        txId: ByteArray,
        serviceMode: ServiceMode
    ) = executeAsResponse(serviceMode) { fetchTransaction(txId) }

    override suspend fun getServerInfo(
        serviceMode: ServiceMode
    ) = executeAsResponse(serviceMode) { getServerInfo() }

    override suspend fun getLatestBlockHeight(
        serviceMode: ServiceMode
    ) = executeAsResponse(serviceMode) { getLatestBlockHeight() }

    override suspend fun submitTransaction(
        tx: ByteArray,
        serviceMode: ServiceMode
    ) = executeAsResponse(serviceMode) { submitTransaction(tx) }

    override suspend fun getTreeState(
        height: BlockHeightUnsafe,
        serviceMode: ServiceMode
    ) = executeAsResponse(serviceMode) { getTreeState(height) }

    override suspend fun checkSingleUseTransparentAddress(
        accountUuid: ByteArray,
        serviceMode: ServiceMode
    ): Response<String?> {
        require(serviceMode == ServiceMode.UniqueTor)
        return executeAsResponse(serviceMode) {
            require(this is PartialTorWalletClient)
            checkSingleUseTransparentAddress(accountUuid)
        }
    }

    override suspend fun fetchUtxosByAddress(
        accountUuid: ByteArray,
        address: String,
        serviceMode: ServiceMode
    ): Response<String?> {
        require(serviceMode == ServiceMode.UniqueTor)
        return executeAsResponse(serviceMode) {
            require(this is PartialTorWalletClient)
            fetchUtxosByAddress(accountUuid, address)
        }
    }

    // ZC-3069: the five streaming calls go directly only with ServiceMode.Direct. With a Tor service mode they go
    // through Tor (TorWalletClient streams); if Tor cannot be used, the call fails as a Tor failure and is never
    // made directly instead.

    override suspend fun fetchUtxos(
        tAddresses: List<String>,
        startHeight: BlockHeightUnsafe,
        serviceMode: ServiceMode
    ): Flow<Response<GetAddressUtxosReplyUnsafe>> =
        if (serviceMode == ServiceMode.Direct) {
            executeAsFlow(serviceMode) {
                require(this is LightWalletClient)
                fetchUtxos(tAddresses, startHeight)
            }
        } else {
            // ZC-3209: refused here, as the direct client refuses it, before any Tor connection is made.
            require(tAddresses.isNotEmpty() && tAddresses.all { it.isNotBlank() }) { "Invalid address list" }
            executeAsTorFlow(serviceMode) { fetchUtxos(tAddresses, startHeight) }
        }

    override suspend fun getBlockRange(
        heightRange: ClosedRange<BlockHeightUnsafe>,
        serviceMode: ServiceMode
    ): Flow<Response<CompactBlockUnsafe>> =
        if (serviceMode == ServiceMode.Direct) {
            executeAsFlow(serviceMode) {
                require(this is LightWalletClient)
                getBlockRange(heightRange)
            }
        } else {
            require(!heightRange.isEmpty()) { "Empty block range: $heightRange" }
            executeAsTorFlow(serviceMode) { getBlockRange(heightRange) }
        }

    override suspend fun getTAddressTransactions(
        tAddress: String,
        blockHeightRange: ClosedRange<BlockHeightUnsafe>,
        serviceMode: ServiceMode
    ): Flow<Response<RawTransactionUnsafe>> =
        if (serviceMode == ServiceMode.Direct) {
            executeAsFlow(serviceMode) {
                require(this is LightWalletClient)
                getTAddressTransactions(tAddress, blockHeightRange)
            }
        } else {
            require(!blockHeightRange.isEmpty() && tAddress.isNotBlank()) { "Empty range or address" }
            executeAsTorFlow(serviceMode) { getTAddressTransactions(tAddress, blockHeightRange) }
        }

    override suspend fun getSubtreeRoots(
        startIndex: UInt,
        shieldedProtocol: ShieldedProtocolEnum,
        maxEntries: UInt,
        serviceMode: ServiceMode
    ): Flow<Response<SubtreeRootUnsafe>> =
        if (serviceMode == ServiceMode.Direct) {
            executeAsFlow(serviceMode) {
                require(this is LightWalletClient)
                getSubtreeRoots(startIndex, shieldedProtocol, maxEntries)
            }
        } else {
            executeAsTorFlow(serviceMode) { getSubtreeRoots(startIndex, shieldedProtocol, maxEntries) }
        }

    override suspend fun observeMempool(
        serviceMode: ServiceMode
    ): Flow<Response<RawTransactionUnsafe>> =
        if (serviceMode == ServiceMode.Direct) {
            executeAsFlow(serviceMode) {
                require(this is LightWalletClient)
                observeMempool()
            }
        } else {
            observeMempoolOverTor(serviceMode)
        }

    override fun reconnect() = lightWalletClient.reconnect()

    private suspend inline fun <T> executeAsFlow(
        serviceMode: ServiceMode,
        block: PartialWalletClient.() -> Flow<Response<T>>
    ): Flow<Response<T>> =
        try {
            execute(serviceMode, block)
        } catch (e: UninitializedTorClientException) {
            flowOf(Response.Failure.OverTor(cause = e))
        }

    /**
     * A streaming call over Tor. The Tor client is resolved when the flow is collected: [ServiceMode.UniqueTor]
     * gets a new Tor connection that is freed when the flow ends; [ServiceMode.DefaultTor] and
     * [ServiceMode.Group] use the cached connection of that mode. If no Tor connection can be made, the flow emits
     * one [Response.Failure.OverTor]; the direct client is never used.
     */
    private fun <T> executeAsTorFlow(
        serviceMode: ServiceMode,
        block: TorWalletClient.() -> Flow<Response<T>>
    ): Flow<Response<T>> {
        require(serviceMode != ServiceMode.Direct)
        return flow {
            val client =
                try {
                    torClientFor(serviceMode)
                } catch (e: UninitializedTorClientException) {
                    emit(Response.Failure.OverTor(cause = e))
                    return@flow
                }
            if (serviceMode == ServiceMode.UniqueTor) {
                try {
                    emitAll(client.block())
                } finally {
                    withContext(NonCancellable) { client.dispose() }
                }
            } else {
                emitAll(client.block())
            }
        }
    }

    /**
     * The Tor connection of a streaming call. ZC-3206: a new [ServiceMode.UniqueTor] connection is made without
     * holding [semaphore] (building a Tor connection takes seconds and would hold up every other call); the cached
     * connections of the other modes are looked up under it.
     */
    private suspend fun torClientFor(serviceMode: ServiceMode): TorWalletClient =
        if (serviceMode == ServiceMode.UniqueTor) {
            createTorWalletClient()
        } else {
            semaphore.withLock { getOrCreate(serviceMode) }
        }

    /**
     * ZC-3205: the mempool over Tor does not end when no Tor connection can be made (Tor still starting, a failed
     * circuit): it tries again after [TorWalletClient.mempoolRetryDelay], and opens another connection when the one
     * it used is disposed. Runs until cancelled; failures are not emitted, as with the direct observer.
     */
    @Suppress("SwallowedException")
    private fun observeMempoolOverTor(serviceMode: ServiceMode): Flow<Response<RawTransactionUnsafe>> =
        flow {
            var failures = 0
            while (true) {
                val client =
                    try {
                        torClientFor(serviceMode)
                    } catch (e: UninitializedTorClientException) {
                        null
                    }
                if (client == null) {
                    failures++
                } else {
                    failures = 0
                    try {
                        emitAll(client.observeMempool())
                    } finally {
                        if (serviceMode == ServiceMode.UniqueTor) withContext(NonCancellable) { client.dispose() }
                    }
                }
                delay(TorWalletClient.mempoolRetryDelay(failures))
            }
        }

    private suspend inline fun <T> executeAsResponse(
        serviceMode: ServiceMode,
        block: PartialWalletClient.() -> Response<T>
    ): Response<T> =
        try {
            execute(serviceMode, block)
        } catch (e: UninitializedTorClientException) {
            Response.Failure.OverTor(cause = e)
        }

    /**
     * Executes [block] against the client appropriate for [serviceMode] under [semaphore]. For
     * [ServiceMode.Direct], the shared [lightWalletClient] is used directly. For Tor-mode requests, the
     * Tor client is resolved lazily inside the Tor branches, backed by [LazyTorClient]'s cache.
     */
    @Suppress("TooGenericExceptionCaught")
    private suspend inline fun <T> execute(
        serviceMode: ServiceMode,
        block: PartialWalletClient.() -> T
    ): T =
        semaphore.withLock {
            when (serviceMode) {
                ServiceMode.Direct -> {
                    block(lightWalletClient)
                }

                ServiceMode.UniqueTor -> {
                    createTorWalletClient().use { block(it) }
                }

                ServiceMode.DefaultTor,
                is ServiceMode.Group -> {
                    try {
                        block(getOrCreate(serviceMode))
                    } catch (e: Exception) {
                        remove(serviceMode)
                        throw e
                    }
                }
            }
        }

    private suspend fun remove(serviceMode: ServiceMode) =
        withContext(Dispatchers.Default) { cache.remove(serviceMode) }

    private suspend fun getOrCreate(serviceMode: ServiceMode) =
        withContext(Dispatchers.Default) { cache.getOrPut(serviceMode) { createTorWalletClient() } }

    @Suppress("TooGenericExceptionCaught", "ThrowsCount")
    private suspend fun createTorWalletClient(): TorWalletClient {
        torWalletClientFactory?.let { factory ->
            return try {
                factory()
            } catch (e: CancellationException) {
                throw e
            } catch (e: Exception) {
                throw UninitializedTorClientException(e)
            }
        }
        val tor =
            try {
                isolatedTorClient?.getOrCreate()
            } catch (e: CancellationException) {
                throw e
            } catch (e: Exception) {
                throw UninitializedTorClientException(e)
            } ?: throw UninitializedTorClientException(NullPointerException("torClient is null"))

        return try {
            tor.createTorWalletClient("https://${endpoint.host}:${endpoint.port}")
        } catch (e: CancellationException) {
            throw e
        } catch (e: Exception) {
            throw UninitializedTorClientException(e)
        }
    }

    companion object Factory {
        suspend fun new(
            endpoint: LightWalletEndpoint,
            lightWalletClient: LightWalletClient,
            isolatedTorClient: LazyTorClient?
        ) = CombinedWalletClientImpl(
            endpoint = endpoint,
            lightWalletClient = lightWalletClient,
            isolatedTorClient = isolatedTorClient
        )

        /**
         * JVM tests (ZC-3207): Tor connections come from [torWalletClientFactory] instead of a Tor runtime; a
         * failure of the factory is a Tor connection failure.
         */
        internal fun newForTest(
            endpoint: LightWalletEndpoint,
            lightWalletClient: LightWalletClient,
            torWalletClientFactory: suspend () -> TorWalletClient
        ) = CombinedWalletClientImpl(
            endpoint = endpoint,
            lightWalletClient = lightWalletClient,
            isolatedTorClient = null,
            torWalletClientFactory = torWalletClientFactory
        )
    }
}
