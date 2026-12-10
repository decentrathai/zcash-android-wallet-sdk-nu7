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
 * The numbers (outside review of DESIGN_v1, item 4):
 * - A request with no failure record (seen for the first time, not swept) is attempted at once, as upstream does; a
 *   first attempt takes no slot of either cap below.
 * - After its n-th failure a request waits a full-jitter delay drawn independently per request, uniform in
 *   `[0, min(maxDelay, baseDelay * 2^(n-1))]`: 30 s, 60 s, ... up to 30 min. It is never given up.
 * - At most [maxRetriesPerCycle] (2) failed requests are attempted per cycle, the longest-due first, so retries keep
 *   no rhythm that links them and none starves.
 * - A row the sweep queued that the scheduler has no record of (an unread row from before this process started, or a
 *   spend found from the nullifier map) waits a random first delay in `[0, restartSpread]` (2 min), and at most
 *   [maxSweptFirstPerCycle] (10) of them start per cycle: no burst after a restart, and a restore's unread rows are
 *   read within minutes, not hours.
 * - A request that leaves the request list (a "not found" deletes it, a failed sweep or read misses it) keeps its
 *   failure record for up to [forgetAfterMillis] (2 h) and among the last [forgetAfterCount] (1024) dropped ones, so
 *   coming back (by the sweep or otherwise) does not reset its backoff (item 1).
 *
 * Nothing here holds a txid in a log: the processor logs counts only.
 */
@Suppress("LongParameterList", "TooManyFunctions")
internal class TxFetchScheduler(
    private val nowMillis: () -> Long = { System.nanoTime() / NANOS_PER_MILLI },
    private val random: Random = Random.Default,
    val baseDelayMillis: Long = BASE_DELAY_MILLIS,
    val maxDelayMillis: Long = MAX_DELAY_MILLIS,
    val restartSpreadMillis: Long = RESTART_SPREAD_MILLIS,
    val maxRetriesPerCycle: Int = MAX_RETRIES_PER_CYCLE,
    val maxSweptFirstPerCycle: Int = MAX_SWEPT_FIRST_PER_CYCLE,
    val forgetAfterMillis: Long = FORGET_AFTER_MILLIS,
    val forgetAfterCount: Int = FORGET_AFTER_COUNT
) {
    private class Entry(
        var attempts: Int,
        var nextAttemptAt: Long,
        var serverIndex: Int,
        var lastFailureAt: Long
    ) {
        var droppedAt: Long = 0
    }

    private val entries = HashMap<TxFetchKey, Entry>()

    /** Failure records of requests no longer in the list, oldest drop first. */
    private val dropped = LinkedHashMap<TxFetchKey, Entry>()
    private var allowedThisCycle: Set<TxFetchKey> = emptySet()

    /** Starts an enhancement cycle: [requested] are the requests of this cycle, [swept] the ones the sweep queued. */
    @Synchronized
    fun beginCycle(
        requested: Set<TxFetchKey>,
        swept: Set<TxFetchKey>
    ) {
        val now = nowMillis()
        forgetOld(now)
        // Requests that left the list keep their record for a while.
        entries.entries
            .filter { it.key !in requested }
            .sortedBy { it.value.lastFailureAt }
            .forEach { (key, entry) ->
                entries.remove(key)
                entry.droppedAt = now
                dropped.remove(key)
                dropped[key] = entry
            }
        while (dropped.size > forgetAfterCount) {
            dropped.remove(dropped.keys.first())
        }
        // Requests that came back resume their record.
        requested
            .filter { it in dropped }
            .forEach { entries[it] = dropped.remove(it)!! }
        // Swept rows never seen: a random first delay.
        swept
            .filter { it in requested && it !in entries }
            .forEach { entries[it] = Entry(0, now + random.nextLong(0, restartSpreadMillis + 1), 0, now) }

        val due = entries.entries.filter { now >= it.value.nextAttemptAt }.sortedBy { it.value.nextAttemptAt }
        allowedThisCycle =
            (
                due.filter { it.value.attempts > 0 }.take(maxRetriesPerCycle) +
                    due.filter { it.value.attempts == 0 }.take(maxSweptFirstPerCycle)
            ).map { it.key }.toSet()
    }

    private fun forgetOld(now: Long) {
        dropped.entries.removeAll { now - it.value.droppedAt > forgetAfterMillis }
    }

    /** Whether [key] may be attempted now; a waiting request only when due and within this cycle's caps. */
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
        val entry = entries.getOrPut(key) { dropped.remove(key) ?: Entry(0, now, 0, now) }
        entry.attempts++
        entry.lastFailureAt = now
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
        dropped.remove(key)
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
        const val MAX_SWEPT_FIRST_PER_CYCLE = 10
        const val FORGET_AFTER_MILLIS = 2L * 60L * 60_000L
        const val FORGET_AFTER_COUNT = 1024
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
        // ZC-3699: a fallback server is reached only over a new Tor connection; refused before the client exists.
        require(serviceMode == ServiceMode.UniqueTor) { "A fallback server is reached only with UniqueTor" }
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
