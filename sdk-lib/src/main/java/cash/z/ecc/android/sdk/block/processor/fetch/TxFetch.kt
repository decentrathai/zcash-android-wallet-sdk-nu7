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
 * Decides when a transaction-data request may be attempted again and which server it goes to (ZC-3645).
 *
 * - A request with no entry (seen for the first time, not swept) is attempted at once: upstream behaviour.
 * - A failed request waits a full-jitter delay, drawn independently per request: uniform in
 *   `[0, min(maxDelay, baseDelay * 2^(attempts - 1))]`. It is never given up.
 * - A request the sweep queued and this scheduler has not seen (a row unread since before this process started)
 *   waits a random first delay in `[0, restartSpread]`, so a restart does not fetch them all at once.
 * - At most [maxRetriesPerCycle] waiting requests are attempted per cycle, the longest-due first, so retries keep no
 *   rhythm that links them and none starves.
 * - Entries whose request is no longer in the wallet's request list are dropped at the start of each cycle.
 *
 * Nothing here holds a txid in a log: the processor logs counts only.
 */
@Suppress("LongParameterList")
internal class TxFetchScheduler(
    private val nowMillis: () -> Long = { System.nanoTime() / NANOS_PER_MILLI },
    private val random: Random = Random.Default,
    val baseDelayMillis: Long = BASE_DELAY_MILLIS,
    val maxDelayMillis: Long = MAX_DELAY_MILLIS,
    val restartSpreadMillis: Long = RESTART_SPREAD_MILLIS,
    val maxRetriesPerCycle: Int = MAX_RETRIES_PER_CYCLE
) {
    private class Entry(
        var attempts: Int,
        var nextAttemptAt: Long,
        var serverIndex: Int
    )

    private val entries = HashMap<TxFetchKey, Entry>()
    private var allowedThisCycle: Set<TxFetchKey> = emptySet()

    /** Starts an enhancement cycle: [requested] are the requests of this cycle, [swept] the ones the sweep queued. */
    @Synchronized
    fun beginCycle(
        requested: Set<TxFetchKey>,
        swept: Set<TxFetchKey>
    ) {
        val now = nowMillis()
        entries.keys.retainAll(requested)
        swept
            .filter { it in requested && it !in entries }
            .forEach { entries[it] = Entry(0, now + random.nextLong(0, restartSpreadMillis + 1), 0) }
        allowedThisCycle =
            entries.entries
                .filter { now >= it.value.nextAttemptAt }
                .sortedBy { it.value.nextAttemptAt }
                .take(maxRetriesPerCycle)
                .map { it.key }
                .toSet()
    }

    /** Whether [key] may be attempted now; a waiting request only when due and within this cycle's cap. */
    @Synchronized
    fun tryStart(key: TxFetchKey): Boolean = key !in entries || key in allowedThisCycle

    /** The index into [TxFetchSources] of the server the next attempt for [key] goes to. */
    @Synchronized
    fun serverIndex(key: TxFetchKey): Int = entries[key]?.serverIndex ?: 0

    @Synchronized
    fun recordFailure(
        key: TxFetchKey,
        kind: FetchFailureKind,
        serverCount: Int
    ) {
        val now = nowMillis()
        val entry = entries.getOrPut(key) { Entry(0, now, 0) }
        entry.attempts++
        entry.serverIndex =
            when {
                serverCount <= 1 -> 0
                kind.nextServer -> (entry.serverIndex + 1) % serverCount
                else -> entry.serverIndex % serverCount
            }
        val doublings = minOf(entry.attempts - 1, MAX_DOUBLINGS)
        val window = minOf(maxDelayMillis, baseDelayMillis shl doublings)
        entry.nextAttemptAt = now + random.nextLong(0, window + 1)
    }

    @Synchronized
    fun recordSuccess(key: TxFetchKey) {
        entries.remove(key)
    }

    /** The number of requests that wait for another attempt. */
    @Synchronized
    fun pendingCount(): Int = entries.size

    companion object {
        private const val NANOS_PER_MILLI = 1_000_000L
        private const val MAX_DOUBLINGS = 20
        const val BASE_DELAY_MILLIS = 30_000L
        const val MAX_DELAY_MILLIS = 30L * 60_000L
        const val RESTART_SPREAD_MILLIS = 2L * 60_000L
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
        private val IPV4_LITERAL = Regex("^[0-9]{1,3}(\\.[0-9]{1,3}){3}$")

        fun none(): TxFetchSources = TxFetchSources(emptyList(), isFallbackEnabled = false)

        /**
         * Throws [IllegalArgumentException] for an endpoint that may not be used as a fallback: one without TLS, or
         * one named by an IP address (IPv4, or IPv6 with or without brackets) instead of a host name.
         */
        fun requireUsableFallback(endpoint: LightWalletEndpoint) {
            val host = endpoint.host
            require(host.isNotBlank() && host == host.trim()) { "A fallback server needs a host name" }
            require(endpoint.isSecure) { "A fallback server must use TLS" }
            require(!host.startsWith("[") && !host.contains(':') && !IPV4_LITERAL.matches(host)) {
                "A fallback server must be named by a host name, not an IP address"
            }
        }

        private fun LightWalletEndpoint.isSameServer(other: LightWalletEndpoint) =
            host.equals(other.host, ignoreCase = true) && port == other.port

        /**
         * The fallbacks are the bundled servers other than the primary one. They are used only with Tor on and only
         * when [primaryEndpoint] is itself one of [bundledEndpoints]: with Tor off, or with a server the user chose
         * that the app does not bundle, a txid is never sent to a host the user did not pick (Fable critique of
         * DESIGN_v1, change 6). Each fallback client is created on first use through [clientFactory].
         *
         * @param primaryEndpoint the synchronizer's own server
         * @param bundledEndpoints the app's bundled server list
         * @throws IllegalArgumentException for a bundled endpoint [requireUsableFallback] refuses
         */
        fun new(
            primaryEndpoint: LightWalletEndpoint,
            bundledEndpoints: List<LightWalletEndpoint>,
            isTorEnabled: Boolean,
            clientFactory: suspend (LightWalletEndpoint) -> CombinedWalletClient
        ): TxFetchSources {
            bundledEndpoints.forEach { requireUsableFallback(it) }
            val isPrimaryBundled = bundledEndpoints.any { it.isSameServer(primaryEndpoint) }
            val others =
                bundledEndpoints
                    .filterNot { it.isSameServer(primaryEndpoint) }
                    .distinctBy { it.host.lowercase() to it.port }
            return TxFetchSources(
                fallbacks = others.map { FallbackTxSource(it, clientFactory) },
                isFallbackEnabled = isTorEnabled && isPrimaryBundled && others.isNotEmpty()
            )
        }
    }
}
