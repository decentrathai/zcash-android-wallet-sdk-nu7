package cash.z.ecc.android.sdk.internal.model

import cash.z.ecc.android.sdk.internal.Backend
import cash.z.wallet.sdk.internal.rpc.CompactFormats
import cash.z.wallet.sdk.internal.rpc.Service
import co.electriccoin.lightwallet.client.PartialTorWalletClient
import co.electriccoin.lightwallet.client.model.BlockHeightUnsafe
import co.electriccoin.lightwallet.client.model.BlockIDUnsafe
import co.electriccoin.lightwallet.client.model.CompactBlockUnsafe
import co.electriccoin.lightwallet.client.model.GetAddressUtxosReplyUnsafe
import co.electriccoin.lightwallet.client.model.LightWalletEndpointInfoUnsafe
import co.electriccoin.lightwallet.client.model.RawTransactionUnsafe
import co.electriccoin.lightwallet.client.model.Response
import co.electriccoin.lightwallet.client.model.SendResponseUnsafe
import co.electriccoin.lightwallet.client.model.ShieldedProtocolEnum
import co.electriccoin.lightwallet.client.model.SubtreeRootUnsafe
import co.electriccoin.lightwallet.client.model.TreeStateUnsafe
import com.google.protobuf.kotlin.toByteString
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.delay
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.flow.Flow
import kotlinx.coroutines.flow.flow
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext
import kotlin.time.Duration
import kotlin.time.Duration.Companion.seconds

@Suppress("TooManyFunctions")
class TorWalletClient private constructor(
    private var nativeHandle: Long?,
    private val backend: Backend,
    private val native: TorStreamNative = Jni
) : PartialTorWalletClient {
    private val semaphore = Mutex()

    override suspend fun dispose() =
        withContext(Dispatchers.IO) {
            semaphore.withLock {
                nativeHandle?.let { native.freeConnection(it) }
                nativeHandle = null
            }
        }

    override suspend fun getServerInfo(): Response<LightWalletEndpointInfoUnsafe> =
        execute {
            val serverInfo = getServerInfo(it)
            LightWalletEndpointInfoUnsafe.new(Service.LightdInfo.parseFrom(serverInfo))
        }

    override suspend fun getLatestBlockHeight(): Response<BlockHeightUnsafe> =
        execute {
            val latestBlock = getLatestBlock(it)
            val blockId = BlockIDUnsafe.new(Service.BlockID.parseFrom(latestBlock))
            BlockHeightUnsafe(blockId.height)
        }

    override suspend fun fetchTransaction(txId: ByteArray): Response<RawTransactionUnsafe> =
        execute {
            val transaction = fetchTransaction(it, txId)
            RawTransactionUnsafe.new(
                Service.RawTransaction
                    .newBuilder()
                    .setData(transaction.data.toByteString())
                    .setHeight(transaction.height)
                    .build()
            )
        }

    override suspend fun submitTransaction(tx: ByteArray): Response<SendResponseUnsafe> =
        execute {
            submitTransaction(it, tx)
            SendResponseUnsafe(0, "")
        }

    override suspend fun getTreeState(height: BlockHeightUnsafe): Response<TreeStateUnsafe> =
        execute {
            val treeState = getTreeState(it, height.value)
            TreeStateUnsafe.new(Service.TreeState.parseFrom(treeState))
        }

    override suspend fun checkSingleUseTransparentAddress(accountUuid: ByteArray): Response<String?> =
        backend.withWallet { dataDbFile, networkId ->
            execute {
                checkSingleUseTaddr(
                    it,
                    dataDbFile.absolutePath,
                    networkId,
                    accountUuid,
                )
            }
        }

    override suspend fun fetchUtxosByAddress(accountUuid: ByteArray, address: String): Response<String?> =
        backend.withWallet { dataDbFile, networkId ->
            execute {
                when (
                    val result =
                        fetchUtxosByAddress(
                            nativeHandle = it,
                            dbDataPath = dataDbFile.absolutePath,
                            networkId = networkId,
                            accountUuid = accountUuid,
                            address = address
                        )
                ) {
                    is JniAddressCheckResult.Found -> result.address
                    JniAddressCheckResult.NotFound -> null
                }
            }
        }

    suspend fun updateTransparentAddressTransactions(
        backend: Backend,
        address: String,
        startHeight: BlockHeightUnsafe,
        endHeight: BlockHeightUnsafe?,
    ): Response<JniAddressCheckResult> =
        backend.withWallet { dataDbFile, networkId ->
            execute {
                updateTransparentAddressTransactions(
                    it,
                    dataDbFile.absolutePath,
                    address,
                    startHeight.value,
                    endHeight?.value ?: -1,
                    networkId = networkId
                )
            }
        }

    /**
     * The server-streaming calls the direct client makes, over this Tor connection (ZC-3069). Each request is the
     * message `LightWalletClientImpl` sends for the same call; a failure is emitted as the last element.
     */
    internal fun getBlockRange(heightRange: ClosedRange<BlockHeightUnsafe>): Flow<Response<CompactBlockUnsafe>> {
        require(!heightRange.isEmpty()) { "Empty block range: $heightRange" }
        val request =
            Service.BlockRange
                .newBuilder()
                .setStart(Service.BlockID.newBuilder().setHeight(heightRange.start.value))
                .setEnd(Service.BlockID.newBuilder().setHeight(heightRange.endInclusive.value))
                .build()
        // ZC-3203: a range of n heights gives at most n blocks.
        val maxBlocks = heightRange.endInclusive.value - heightRange.start.value + 1
        return stream(STREAM_BLOCK_RANGE, request.toByteArray(), maxBlocks) {
            CompactBlockUnsafe.new(CompactFormats.CompactBlock.parseFrom(it))
        }
    }

    internal fun fetchUtxos(
        tAddresses: List<String>,
        startHeight: BlockHeightUnsafe
    ): Flow<Response<GetAddressUtxosReplyUnsafe>> {
        require(tAddresses.isNotEmpty() && tAddresses.all { it.isNotBlank() }) { "Invalid address list" }
        val request =
            Service.GetAddressUtxosArg
                .newBuilder()
                .addAllAddresses(tAddresses)
                .setStartHeight(startHeight.value)
                .build()
        return stream(STREAM_ADDRESS_UTXOS, request.toByteArray(), MAX_UTXOS) {
            GetAddressUtxosReplyUnsafe.new(Service.GetAddressUtxosReply.parseFrom(it))
        }
    }

    internal fun getTAddressTransactions(
        tAddress: String,
        blockHeightRange: ClosedRange<BlockHeightUnsafe>
    ): Flow<Response<RawTransactionUnsafe>> {
        require(!blockHeightRange.isEmpty() && tAddress.isNotBlank()) { "Empty range or address" }
        val request =
            Service.TransparentAddressBlockFilter
                .newBuilder()
                .setAddress(tAddress)
                .setRange(
                    Service.BlockRange
                        .newBuilder()
                        .setStart(Service.BlockID.newBuilder().setHeight(blockHeightRange.start.value))
                        .setEnd(Service.BlockID.newBuilder().setHeight(blockHeightRange.endInclusive.value))
                ).build()
        return stream(STREAM_TADDRESS_TRANSACTIONS, request.toByteArray(), MAX_TADDRESS_TRANSACTIONS) {
            RawTransactionUnsafe.new(Service.RawTransaction.parseFrom(it))
        }
    }

    internal fun getSubtreeRoots(
        startIndex: UInt,
        shieldedProtocol: ShieldedProtocolEnum,
        maxEntries: UInt
    ): Flow<Response<SubtreeRootUnsafe>> {
        val request =
            Service.GetSubtreeRootsArg
                .newBuilder()
                .setStartIndex(startIndex.toInt())
                .setShieldedProtocol(shieldedProtocol.toProtocol())
                .setMaxEntries(maxEntries.toInt())
                .build()
        // ZC-3203: no more roots than the request asks for, and never more than the cap.
        val maxRoots =
            if (maxEntries == 0u || maxEntries.toLong() > MAX_SUBTREE_ROOTS) MAX_SUBTREE_ROOTS else maxEntries.toLong()
        return stream(STREAM_SUBTREE_ROOTS, request.toByteArray(), maxRoots) {
            SubtreeRootUnsafe.new(Service.SubtreeRoot.parseFrom(it))
        }
    }

    /**
     * Mempool transactions over Tor, like the direct client's observeMempool: the server ends the stream at each
     * new block, and it is opened again after a second; after failures, as [mempoolRetryDelay] says. Failures are
     * not emitted. Runs until cancelled or until this client is disposed (ZC-3205: the caller then opens another).
     */
    internal fun observeMempool(): Flow<Response<RawTransactionUnsafe>> =
        flow {
            val request =
                Service.Empty
                    .newBuilder()
                    .build()
                    .toByteArray()
            var failures = 0
            while (nativeHandle != null) {
                var failed = false
                val transactions =
                    stream(STREAM_MEMPOOL, request, MAX_MEMPOOL_TRANSACTIONS) {
                        RawTransactionUnsafe.new(Service.RawTransaction.parseFrom(it))
                    }
                transactions.collect { response ->
                    when (response) {
                        is Response.Success -> emit(response)
                        is Response.Failure -> failed = true
                    }
                }
                failures = if (failed) failures + 1 else 0
                delay(mempoolRetryDelay(failures))
            }
        }

    /**
     * Opens one server stream under [semaphore] and reads it outside of it, so that other calls on this connection
     * are not held up while the stream waits for messages. The stream is freed when the flow ends, fails or is
     * cancelled, also when the collector is cancelled while the stream opens (ZC-3204: the open runs to its end and
     * the handle is freed). A stream that sends more than [maxMessages] messages fails (ZC-3203). No exception leaves
     * the flow: a failure becomes its last element.
     */
    @Suppress("TooGenericExceptionCaught", "LoopWithTooManyJumpStatements", "CyclomaticComplexMethod")
    private fun <T> stream(
        method: Int,
        request: ByteArray,
        maxMessages: Long,
        decode: (ByteArray) -> T
    ): Flow<Response<T>> =
        flow {
            // ZC-3204: the handle is kept here as soon as the open returns. When the collector is cancelled meanwhile,
            // withContext drops its result on the way back (prompt cancellation), so it is freed from here.
            var opened: Long? = null
            val handle =
                try {
                    semaphore.withLock {
                        withContext(NonCancellable + Dispatchers.IO) {
                            val nativeHandle = checkNotNull(nativeHandle) { "TorWalletClient is disposed" }
                            native.openStream(nativeHandle, method, request).also { opened = it }
                        }
                    }
                } catch (e: CancellationException) {
                    opened?.let { withContext(NonCancellable + Dispatchers.IO) { native.freeStream(it) } }
                    throw e
                } catch (e: Exception) {
                    emit(streamFailure(e))
                    return@flow
                }
            try {
                currentCoroutineContext().ensureActive()
                var count = 0L
                while (true) {
                    val message =
                        try {
                            withContext(Dispatchers.IO) { native.nextStreamMessage(handle) } ?: break
                        } catch (e: CancellationException) {
                            throw e
                        } catch (e: Exception) {
                            emit(streamFailure(e))
                            break
                        }
                    if (count == maxMessages) {
                        emit(Response.Failure.OverTor(cause = StreamLimitException(method, maxMessages)))
                        break
                    }
                    count++
                    val decoded =
                        try {
                            decode(message)
                        } catch (e: Exception) {
                            emit(Response.Failure.OverTor(cause = e))
                            break
                        }
                    emit(Response.Success(decoded))
                }
            } finally {
                withContext(NonCancellable + Dispatchers.IO) { native.freeStream(handle) }
            }
        }

    @Suppress("TooGenericExceptionCaught")
    private suspend fun <T> execute(
        block: (handle: Long) -> T
    ) = semaphore.withLock {
        withContext(Dispatchers.IO) {
            val nativeHandle = nativeHandle
            checkNotNull(nativeHandle) { "TorWalletClient is disposed" }
            try {
                Response.Success(block(nativeHandle))
            } catch (e: Exception) {
                Response.Failure.OverTor(cause = e)
            }
        }
    }

    @Suppress("TooManyFunctions")
    companion object {
        internal suspend fun new(nativeHandle: Long, backend: Backend): TorWalletClient =
            withContext(Dispatchers.IO) {
                TorWalletClient(nativeHandle, backend)
            }

        /** A client on [native] instead of the JNI functions (JVM tests of the stream handling, ZC-3207). */
        internal fun withNative(
            nativeHandle: Long,
            backend: Backend,
            native: TorStreamNative
        ): TorWalletClient = TorWalletClient(nativeHandle, backend, native)

        /** The JNI functions of the native library. */
        internal object Jni : TorStreamNative {
            override fun openStream(
                connection: Long,
                method: Int,
                request: ByteArray
            ): Long = TorWalletClient.openStream(connection, method, request)

            override fun nextStreamMessage(stream: Long): ByteArray? = TorWalletClient.nextStreamMessage(stream)

            override fun freeStream(stream: Long) = TorWalletClient.freeStream(stream)

            override fun freeConnection(connection: Long) = freeLightwalletdConnection(connection)
        }

        @JvmStatic
        private external fun freeLightwalletdConnection(nativeHandle: Long)

        // The stream methods of `openStream`; the same numbers as `StreamMethod` in tor.rs.
        internal const val STREAM_BLOCK_RANGE = 0
        internal const val STREAM_ADDRESS_UTXOS = 1
        internal const val STREAM_TADDRESS_TRANSACTIONS = 2
        internal const val STREAM_SUBTREE_ROOTS = 3
        internal const val STREAM_MEMPOOL = 4

        // ZC-3203: the most messages a stream may bring when its request sets no smaller limit. Mainnet has a few
        // hundred subtree roots per pool; a wallet's UTXOs and t-address transactions stay far below these.
        internal const val MAX_SUBTREE_ROOTS = 65_536L
        internal const val MAX_UTXOS = 100_000L
        internal const val MAX_TADDRESS_TRANSACTIONS = 100_000L
        internal const val MAX_MEMPOOL_TRANSACTIONS = 100_000L

        /**
         * The wait before the mempool stream is opened again: one second after a stream that ended normally and after
         * the first two failures in a row, 30 seconds after that, as the direct client's observeMempool waits.
         */
        internal fun mempoolRetryDelay(failures: Int): Duration =
            if (failures >= MEMPOOL_FAST_RETRIES + 1) 30.seconds else 1.seconds

        private const val MEMPOOL_FAST_RETRIES = 2

        private val STATUS_ERROR = Regex("^lightwalletd status (\\d+): (.*)$", RegexOption.DOT_MATCHES_ALL)

        /**
         * The failure of a Tor stream. When the server answered with a gRPC status, the failure carries that status
         * code and message, as the direct client's failures do (the processor reads them, for example to accept a
         * server that does not serve a pool's subtree roots); any other error is a failure of the Tor connection.
         */
        internal fun <T> streamFailure(e: Exception): Response.Failure<T> {
            val match = e.message?.let { STATUS_ERROR.matchEntire(it) } ?: return Response.Failure.OverTor(cause = e)
            val code = match.groupValues[1].toInt()
            val description = match.groupValues[2]
            return when (code) {
                GRPC_DEADLINE_EXCEEDED -> Response.Failure.Server.DeadlineExceeded(e, code, description)
                GRPC_UNAVAILABLE -> Response.Failure.Server.Unavailable(e, code, description)
                else -> Response.Failure.Server.Other(e, code, description)
            }
        }

        private const val GRPC_DEADLINE_EXCEEDED = 4
        private const val GRPC_UNAVAILABLE = 14

        /**
         * @return a handle for [nextStreamMessage] and [freeStream]
         * @throws RuntimeException as a common indicator of the operation failure
         */
        @JvmStatic
        @Throws(RuntimeException::class)
        private external fun openStream(nativeHandle: Long, method: Int, request: ByteArray): Long

        /**
         * @return the next message, protobuf-encoded, or null when the server ended the stream
         * @throws RuntimeException as a common indicator of the operation failure
         */
        @JvmStatic
        @Throws(RuntimeException::class)
        private external fun nextStreamMessage(stream: Long): ByteArray?

        @JvmStatic
        private external fun freeStream(stream: Long)

        /**
         * @throws RuntimeException as a common indicator of the operation failure
         */
        @JvmStatic
        @Throws(RuntimeException::class)
        private external fun getServerInfo(nativeHandle: Long): ByteArray

        /**
         * @throws RuntimeException as a common indicator of the operation failure
         */
        @JvmStatic
        @Throws(RuntimeException::class)
        private external fun getLatestBlock(nativeHandle: Long): ByteArray

        /**
         * @throws RuntimeException as a common indicator of the operation failure
         */
        @JvmStatic
        @Throws(RuntimeException::class)
        private external fun fetchTransaction(nativeHandle: Long, txId: ByteArray): JniTransaction

        /**
         * @throws RuntimeException as a common indicator of the operation failure
         */
        @JvmStatic
        @Throws(RuntimeException::class)
        private external fun submitTransaction(nativeHandle: Long, tx: ByteArray)

        /**
         * @throws RuntimeException as a common indicator of the operation failure
         */
        @JvmStatic
        @Throws(RuntimeException::class)
        private external fun getTreeState(nativeHandle: Long, fromHeight: Long): ByteArray

        /**
         * @throws RuntimeException as a common indicator of the operation failure
         */
        @JvmStatic
        @Throws(RuntimeException::class)
        @Suppress("LongParameterList")
        private external fun checkSingleUseTaddr(
            nativeHandle: Long,
            dbDataPath: String,
            networkId: Int,
            accountUuid: ByteArray,
        ): String?

        /**
         * @throws RuntimeException as a common indicator of the operation failure
         */
        @JvmStatic
        @Throws(RuntimeException::class)
        @Suppress("LongParameterList")
        private external fun updateTransparentAddressTransactions(
            nativeHandle: Long,
            dbDataPath: String,
            address: String,
            startHeight: Long,
            endHeight: Long,
            networkId: Int,
        ): JniAddressCheckResult

        /**
         * @throws RuntimeException as a common indicator of the operation failure
         */
        @JvmStatic
        @Throws(RuntimeException::class)
        @Suppress("LongParameterList")
        private external fun fetchUtxosByAddress(
            nativeHandle: Long,
            dbDataPath: String,
            networkId: Int,
            accountUuid: ByteArray,
            address: String,
        ): JniAddressCheckResult
    }
}

/**
 * The native calls of a [TorWalletClient]'s streams and of its disposal: the JNI functions in production
 * ([TorWalletClient.Companion.Jni]), a fake in JVM tests.
 */
internal interface TorStreamNative {
    fun openStream(
        connection: Long,
        method: Int,
        request: ByteArray
    ): Long

    fun nextStreamMessage(stream: Long): ByteArray?

    fun freeStream(stream: Long)

    fun freeConnection(connection: Long)
}

/** A Tor stream that brought more messages than its request can ask for (ZC-3203). */
internal class StreamLimitException(
    method: Int,
    maxMessages: Long
) : IllegalStateException("lightwalletd stream $method sent more than $maxMessages messages")
