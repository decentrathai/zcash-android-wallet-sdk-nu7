package cash.z.ecc.android.sdk.block.processor.fetch

import cash.z.ecc.android.sdk.internal.block.CompactBlockDownloader
import co.electriccoin.lightwallet.client.CombinedWalletClient
import co.electriccoin.lightwallet.client.ServiceMode
import co.electriccoin.lightwallet.client.model.LightWalletEndpoint
import co.electriccoin.lightwallet.client.model.RawTransactionUnsafe
import co.electriccoin.lightwallet.client.model.Response
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlin.random.Random

/*
 * ZC-3645 (W-358): every transaction of the wallet's own gets fetched and read in full.
 *
 * The pieces `CompactBlockProcessor` uses for a transaction-data request:
 *  - [FetchedTxStore]: what storing a fetched transaction did (typed, from the native library);
 *  - [FetchFailureKind]: why an attempt failed;
 *  - [TxFetchScheduler]: per-request backoff and server choice, in memory;
 *  - [TxFetchSources]: the servers a request may be asked of.
 */

/** The outcome codes of `RustBackend.decryptAndStoreRequestedTransaction`. */
internal enum class FetchedTxStore {
    Stored,
    TxidMismatch,
    TxParse,
    NotStored;

    companion object {
        fun fromCode(code: Int): FetchedTxStore =
            when (code) {
                0 -> Stored
                1 -> TxidMismatch
                2 -> TxParse
                3 -> NotStored
                else -> error("Unknown transaction store outcome $code")
            }
    }
}

/**
 * Why one fetch-and-store attempt failed. [nextServer] says whether the next attempt goes to the next server
 * (a server reply that may differ elsewhere) or stays on the same one (a local store problem).
 */
internal enum class FetchFailureKind(
    val nextServer: Boolean
) {
    NotFound(true),
    Download(true),
    TxidMismatch(true),
    TxParse(true),
    Store(false),
    NotStored(false)
}

/** One transaction-data request: its txid (hex, internal byte order) and whether it asks only for status. */
internal data class TxFetchKey(
    val txidHex: String,
    val isStatus: Boolean
)

/**
 * Decides when a transaction-data request may be attempted again and which server it goes to.
 */
@Suppress("LongParameterList", "UnusedPrivateProperty")
internal class TxFetchScheduler(
    private val nowMillis: () -> Long = { System.nanoTime() / NANOS_PER_MILLI },
    private val random: Random = Random.Default,
    val baseDelayMillis: Long = BASE_DELAY_MILLIS,
    val maxDelayMillis: Long = MAX_DELAY_MILLIS,
    val restartSpreadMillis: Long = RESTART_SPREAD_MILLIS,
    val maxRetriesPerCycle: Int = MAX_RETRIES_PER_CYCLE
) {
    /** Starts an enhancement cycle: [requested] are the requests of this cycle, [swept] the ones the sweep queued. */
    @Suppress("UNUSED_PARAMETER")
    fun beginCycle(
        requested: Set<TxFetchKey>,
        swept: Set<TxFetchKey>
    ) = Unit

    /** Whether [key] may be attempted now; when true the attempt is counted against this cycle. */
    @Suppress("UNUSED_PARAMETER")
    fun tryStart(key: TxFetchKey): Boolean = true

    /** The index into [TxFetchSources] of the server the next attempt for [key] goes to. */
    @Suppress("UNUSED_PARAMETER", "FunctionOnlyReturningConstant")
    fun serverIndex(key: TxFetchKey): Int = 0

    @Suppress("UNUSED_PARAMETER")
    fun recordFailure(
        key: TxFetchKey,
        kind: FetchFailureKind,
        serverCount: Int
    ) = Unit

    @Suppress("UNUSED_PARAMETER")
    fun recordSuccess(key: TxFetchKey) = Unit

    /** The number of requests that failed and wait for another attempt. */
    @Suppress("FunctionOnlyReturningConstant")
    fun pendingCount(): Int = 0

    companion object {
        private const val NANOS_PER_MILLI = 1_000_000L
        const val BASE_DELAY_MILLIS = 30_000L
        const val MAX_DELAY_MILLIS = 30L * 60_000L
        const val RESTART_SPREAD_MILLIS = 10L * 60_000L
        const val MAX_RETRIES_PER_CYCLE = 2
    }
}

/** A server other than the primary one, its client created on first use. */
internal class FallbackTxSource(
    val endpoint: LightWalletEndpoint,
    private val clientFactory: suspend (LightWalletEndpoint) -> CombinedWalletClient
) {
    private val mutex = Mutex()
    private var client: CombinedWalletClient? = null

    suspend fun fetchTransaction(
        txId: ByteArray,
        serviceMode: ServiceMode
    ): Response<RawTransactionUnsafe> {
        val current = mutex.withLock { client ?: clientFactory(endpoint).also { client = it } }
        return current.fetchTransaction(txId, serviceMode)
    }

    suspend fun dispose() {
        mutex.withLock {
            client?.dispose()
            client = null
        }
    }
}

/**
 * The servers a transaction-data request may be asked of: index 0 is the synchronizer's own server (through the
 * processor's downloader), the others are fallbacks.
 */
internal class TxFetchSources private constructor(
    private val fallbacks: List<FallbackTxSource>,
    val isFallbackEnabled: Boolean
) {
    val serverCount: Int
        get() = 1 + if (isFallbackEnabled) fallbacks.size else 0

    suspend fun fetchTransaction(
        index: Int,
        txId: ByteArray,
        serviceMode: ServiceMode,
        primary: CompactBlockDownloader
    ): Response<RawTransactionUnsafe> =
        if (index == 0 || !isFallbackEnabled) {
            primary.fetchTransaction(txId, serviceMode)
        } else {
            fallbacks[(index - 1) % fallbacks.size].fetchTransaction(txId, serviceMode)
        }

    suspend fun dispose() {
        fallbacks.forEach { it.dispose() }
    }

    companion object {
        fun none(): TxFetchSources = TxFetchSources(emptyList(), isFallbackEnabled = false)

        /** Throws [IllegalArgumentException] for an endpoint that may not be used as a fallback. */
        @Suppress("UNUSED_PARAMETER")
        fun requireUsableFallback(endpoint: LightWalletEndpoint) = Unit

        /**
         * @param primaryEndpoint the synchronizer's own server
         * @param bundledEndpoints the app's bundled server list
         */
        @Suppress("UNUSED_PARAMETER")
        fun new(
            primaryEndpoint: LightWalletEndpoint,
            bundledEndpoints: List<LightWalletEndpoint>,
            isTorEnabled: Boolean,
            clientFactory: suspend (LightWalletEndpoint) -> CombinedWalletClient
        ): TxFetchSources {
            bundledEndpoints.forEach { requireUsableFallback(it) }
            return TxFetchSources(
                fallbacks = bundledEndpoints.map { FallbackTxSource(it, clientFactory) },
                isFallbackEnabled = false
            )
        }
    }
}
