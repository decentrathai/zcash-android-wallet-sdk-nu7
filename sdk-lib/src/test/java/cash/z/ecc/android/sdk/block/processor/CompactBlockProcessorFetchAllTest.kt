package cash.z.ecc.android.sdk.block.processor

import cash.z.ecc.android.sdk.block.processor.fetch.FetchedTxStore
import cash.z.ecc.android.sdk.block.processor.fetch.TxFetchScheduler
import cash.z.ecc.android.sdk.block.processor.fetch.TxFetchSources
import cash.z.ecc.android.sdk.block.processor.model.SyncingResult
import cash.z.ecc.android.sdk.internal.SaplingParamFetcher
import cash.z.ecc.android.sdk.internal.TypesafeBackend
import cash.z.ecc.android.sdk.internal.block.CompactBlockDownloader
import cash.z.ecc.android.sdk.internal.model.OutputStatusFilter
import cash.z.ecc.android.sdk.internal.model.TransactionDataRequest
import cash.z.ecc.android.sdk.internal.model.TransactionStatusFilter
import cash.z.ecc.android.sdk.internal.repository.CompactBlockRepository
import cash.z.ecc.android.sdk.internal.repository.DerivedDataRepository
import cash.z.ecc.android.sdk.internal.transaction.OutboundTransactionManager
import cash.z.ecc.android.sdk.internal.transaction.PendingSubmitPlanStore
import cash.z.ecc.android.sdk.internal.transaction.SubmitPlanExecutor
import cash.z.ecc.android.sdk.internal.transaction.TransactionSubmitter
import cash.z.ecc.android.sdk.model.BlockHeight
import cash.z.ecc.android.sdk.model.FirstClassByteArray
import cash.z.ecc.android.sdk.model.SdkFlags
import cash.z.ecc.android.sdk.model.ZcashNetwork
import co.electriccoin.lightwallet.client.CombinedWalletClient
import co.electriccoin.lightwallet.client.ServiceMode
import co.electriccoin.lightwallet.client.model.BlockHeightUnsafe
import co.electriccoin.lightwallet.client.model.LightWalletEndpoint
import co.electriccoin.lightwallet.client.model.RawTransactionUnsafe
import co.electriccoin.lightwallet.client.model.Response
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.flow.toList
import kotlinx.coroutines.test.runTest
import org.mockito.Mockito.mock
import org.mockito.stubbing.Answer
import java.util.Collections
import kotlin.random.Random
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertTrue

/**
 * ZC-3645 (W-358): every transaction of the wallet's own gets fetched and read in full, and a fetch that keeps
 * failing never fails a sync range (Fable critique of DESIGN_v1, change 2; ZC-3655).
 *
 * Virtual time: the scheduler reads [Fixture.now], which the tests move; [MaxRandom] makes every full-jitter delay
 * its window's upper end, so "before the deadline" and "after the deadline" are exact.
 *
 * K1 not found on the primary goes to a bundled fallback over Tor; K2 not found everywhere backs off and never
 * gives up; K3 a reply with another txid moves to another server, a store error stays on the same server, a store
 * clears the entry; K5 the sweep runs before the requests every cycle; K6 the fallback never goes direct
 * (TxFetchSourcesTest holds the endpoint rules); K7 a txid that fails forever never fails a cycle, at most two
 * retries per cycle.
 */
@OptIn(ExperimentalCoroutinesApi::class)
class CompactBlockProcessorFetchAllTest {
    /** A random source whose bounded draws are always the largest value allowed. */
    private object MaxRandom : Random() {
        override fun nextBits(bitCount: Int): Int = -1 ushr (Int.SIZE_BITS - bitCount)

        override fun nextLong(
            from: Long,
            until: Long
        ): Long = until - 1

        override fun nextInt(
            from: Int,
            until: Int
        ): Int = until - 1
    }

    /** A lightwalletd client that records every fetch with its service mode and answers from [reply]. */
    private class FetchClient(
        val name: String,
        val log: MutableList<String>
    ) : CombinedWalletClient by mock(CombinedWalletClient::class.java) {
        var reply: (ByteArray) -> Response<RawTransactionUnsafe> = { notFound() }

        override suspend fun fetchTransaction(
            txId: ByteArray,
            serviceMode: ServiceMode
        ): Response<RawTransactionUnsafe> {
            log += "fetch $name ${txId.tag()} ${serviceMode.logName()}"
            return reply(txId)
        }

        override suspend fun dispose() = Unit
    }

    private class Fixture(
        isTorEnabled: Boolean = true,
        primaryBundled: Boolean = true,
        fallbackCannotBeCreated: Boolean = false
    ) {
        val log: MutableList<String> = Collections.synchronizedList(mutableListOf())
        var now = 0L
        val primary = FetchClient("primary", log)
        val fallback = FetchClient("fallback", log)

        /** The requests the wallet database holds; the sweep adds [toSweep] to them. */
        val requests: MutableList<ByteArray> = mutableListOf()
        val toSweep: MutableList<ByteArray> = mutableListOf()
        var store: (ByteArray) -> FetchedTxStore = { FetchedTxStore.Stored }

        /** K7b: the sweep or the request read fails (a locked database); requests about addresses. */
        var sweepFails = false
        var requestsFail = false
        val addressRequests: MutableList<TransactionDataRequest> = mutableListOf()

        /** ZC-3696: status requests; ZC-3700: the transaction count cannot be read. */
        val statusRequests: MutableList<ByteArray> = mutableListOf()
        var countFails = false

        private val backend: TypesafeBackend =
            mock(
                TypesafeBackend::class.java,
                Answer<Any?> { invocation ->
                    when (invocation.method.name) {
                        "getNetwork" -> ZcashNetwork.Mainnet
                        "queueUnreadTransactions" -> {
                            log += "sweep"
                            if (sweepFails) throw IllegalStateException("database is locked")
                            val swept = toSweep.filter { s -> requests.none { it.contentEquals(s) } }
                            requests += swept
                            toSweep.clear()
                            swept.map { FirstClassByteArray(it) }
                        }
                        "transactionDataRequests" -> {
                            log += "requests"
                            if (requestsFail) throw IllegalStateException("database is locked")
                            requests.map { TransactionDataRequest.Enhancement(it) } +
                                statusRequests.map { TransactionDataRequest.GetStatus(it) } +
                                addressRequests
                        }
                        "decryptAndStoreRequestedTransaction" -> {
                            val expected = invocation.arguments[1] as ByteArray
                            val outcome = store(expected)
                            log += "store ${expected.tag()} $outcome"
                            if (outcome == FetchedTxStore.Stored) requests.removeAll { it.contentEquals(expected) }
                            outcome
                        }
                        "decryptAndStoreTransaction" -> {
                            log += "store-unchecked"
                            FirstClassByteArray(ByteArray(TXID_SIZE))
                        }
                        "setTransactionStatus" -> {
                            log += "status"
                            statusRequests.removeAll { it.contentEquals(invocation.arguments[0] as ByteArray) }
                            Unit
                        }
                        else -> null
                    }
                }
            )

        private val repository: DerivedDataRepository =
            mock(
                DerivedDataRepository::class.java,
                Answer<Any?> { invocation ->
                    when (invocation.method.name) {
                        "getTransactionCount" -> {
                            if (countFails) throw IllegalStateException("database is locked")
                            0L
                        }
                        else -> null
                    }
                }
            )

        val downloader = CompactBlockDownloader(primary, mock(CompactBlockRepository::class.java))
        val sdkFlags = SdkFlags(isTorEnabled = isTorEnabled, isExchangeRateEnabled = false)

        val scheduler = TxFetchScheduler(nowMillis = { now }, random = MaxRandom)

        val sources =
            TxFetchSources.new(
                primaryEndpoint = if (primaryBundled) PRIMARY else CUSTOM,
                bundledEndpoints = listOf(PRIMARY, FALLBACK),
                isTorEnabled = isTorEnabled,
                clientFactory = { endpoint ->
                    check(endpoint == FALLBACK) { "only the bundled fallback may be created" }
                    check(!fallbackCannotBeCreated) { "no Tor client" }
                    fallback
                }
            )

        val processor =
            CompactBlockProcessor(
                backend = backend,
                downloader = downloader,
                minimumHeight = ZcashNetwork.Mainnet.saplingActivationHeight,
                repository = repository,
                txManager = mock(OutboundTransactionManager::class.java),
                sdkFlags = sdkFlags,
                saplingParamFetcher = mock(SaplingParamFetcher::class.java),
                pendingSubmitPlanStore = PendingSubmitPlanStore(),
                submitPlanExecutor = SubmitPlanExecutor(mock(TransactionSubmitter::class.java)),
                txFetchSources = sources,
                txFetchScheduler = scheduler
            )

        /** Runs one enhancement cycle and returns its results. */
        suspend fun cycle(): List<SyncingResult> =
            processor
                .enhanceTransactionDetails(
                    range = BlockHeight(RANGE_START)..BlockHeight(RANGE_END),
                    repository = repository,
                    backend = backend,
                    downloader = downloader,
                    sdkFlags = sdkFlags
                ).toList()

        fun fetches(): List<String> = log.filter { it.startsWith("fetch ") }

        fun fetchesSince(mark: Int): List<String> = log.drop(mark).filter { it.startsWith("fetch ") }
    }

    @Test
    fun k1_not_found_on_the_primary_goes_to_a_bundled_fallback_over_tor() =
        runTest {
            val f = Fixture()
            f.requests += txid(1)
            f.cycle()
            assertEquals(listOf("fetch primary 01 UniqueTor"), f.fetches(), "first attempt on the wallet's own server")

            f.now += TxFetchScheduler.BASE_DELAY_MILLIS + 1
            val mark = f.log.size
            f.cycle()
            assertEquals(
                listOf("fetch fallback 01 UniqueTor"),
                f.fetchesSince(mark),
                "after not found, the next attempt goes to the bundled fallback, over Tor"
            )
            assertTrue(f.fetches().none { it.endsWith("Direct") }, "nothing goes direct with Tor on: ${f.fetches()}")
            assertTrue(f.requests.any { it.contentEquals(txid(1)) }, "the request stays")
        }

    @Test
    fun k2_not_found_everywhere_backs_off_and_never_gives_up() =
        runTest {
            val f = Fixture()
            f.requests += txid(2)
            f.cycle()
            assertEquals(1, f.fetches().size)

            // Before the deadline: no new attempt, however many cycles run.
            repeat(3) {
                f.now += 1
                f.cycle()
            }
            assertEquals(1, f.fetches().size, "no attempt before the backoff deadline: ${f.fetches()}")

            // After each deadline exactly one attempt; still trying after 50 attempts.
            repeat(ATTEMPTS - 1) {
                f.now += TxFetchScheduler.MAX_DELAY_MILLIS + 1
                f.cycle()
            }
            assertEquals(ATTEMPTS, f.fetches().size, "one attempt per deadline")
            assertEquals(1, f.scheduler.pendingCount(), "the request is still waiting for another attempt")
            f.now += TxFetchScheduler.MAX_DELAY_MILLIS + 1
            f.cycle()
            assertEquals(ATTEMPTS + 1, f.fetches().size, "it never gives up")
            assertTrue(f.fetches().any { it.startsWith("fetch fallback") }, "the fallback is asked too")
        }

    @Test
    fun k3_mismatch_moves_server_store_error_stays_success_clears() =
        runTest {
            val f = Fixture()
            f.requests += txid(3)
            f.primary.reply = { found() }
            f.fallback.reply = { found() }
            val outcomes =
                ArrayDeque(listOf(FetchedTxStore.TxidMismatch, null, FetchedTxStore.Stored))
            f.store = { outcomes.removeFirst() ?: throw IllegalStateException("database is locked") }

            f.cycle()
            f.now += TxFetchScheduler.MAX_DELAY_MILLIS + 1
            f.cycle()
            f.now += TxFetchScheduler.MAX_DELAY_MILLIS + 1
            f.cycle()
            assertEquals(
                listOf("fetch primary 03 UniqueTor", "fetch fallback 03 UniqueTor", "fetch fallback 03 UniqueTor"),
                f.fetches(),
                "a reply with another txid moves to the next server; a store error stays on the same server"
            )
            assertEquals(0, f.scheduler.pendingCount(), "a store clears the entry")
            f.now += TxFetchScheduler.MAX_DELAY_MILLIS + 1
            f.cycle()
            assertEquals(3, f.fetches().size, "nothing is fetched once stored")
        }

    @Test
    fun k5_the_sweep_runs_before_the_requests_every_cycle() =
        runTest {
            val f = Fixture()
            f.toSweep += txid(5)
            f.primary.reply = { found() }
            repeat(3) {
                f.cycle()
                f.now += TxFetchScheduler.MAX_DELAY_MILLIS + 1
            }
            assertEquals(
                List(3) { listOf("sweep", "requests") }.flatten(),
                f.log.filter { it == "sweep" || it == "requests" },
                "sweep, then requests, in every cycle"
            )
            assertTrue(
                f.log.contains("store 05 Stored"),
                "a row the sweep queued is fetched and stored (after its restart delay): ${f.log}"
            )
        }

    @Test
    fun k6_a_tor_failure_on_the_fallback_never_goes_direct() =
        runTest {
            val f = Fixture()
            f.requests += txid(6)
            f.fallback.reply = { torUnavailable() }
            val results = mutableListOf<SyncingResult>()
            repeat(CYCLES) {
                results += f.cycle()
                f.now += TxFetchScheduler.MAX_DELAY_MILLIS + 1
            }
            assertTrue(f.fetches().any { it.startsWith("fetch fallback") }, "the fallback was tried: ${f.fetches()}")
            assertTrue(f.fetches().none { it.endsWith("Direct") }, "never direct: ${f.fetches()}")
            assertTrue(results.none { it is SyncingResult.EnhanceFailed }, "no failed cycle: $results")
        }

    @Test
    fun k6_with_tor_off_or_a_custom_server_no_fallback_is_asked() =
        runTest {
            for (fixture in listOf(Fixture(isTorEnabled = false), Fixture(primaryBundled = false))) {
                fixture.requests += txid(7)
                repeat(CYCLES) {
                    fixture.cycle()
                    fixture.now += TxFetchScheduler.MAX_DELAY_MILLIS + 1
                }
                assertFalse(
                    fixture.fetches().any { it.startsWith("fetch fallback") },
                    "a host the user did not pick is never asked: ${fixture.fetches()}"
                )
            }
        }

    @Test
    fun k7_a_txid_that_fails_forever_never_fails_a_cycle() =
        runTest {
            val f = Fixture()
            val bad = listOf(txid(0x71), txid(0x72), txid(0x73))
            f.requests += bad
            f.requests += txid(0x7a)
            f.primary.reply = { id -> if (bad.any { it.contentEquals(id) }) serverDown() else found() }
            f.fallback.reply = { serverDown() }

            val first = f.cycle()
            assertTrue(first.none { it is SyncingResult.EnhanceFailed }, "first cycle: $first")
            assertTrue(f.log.contains("store 7a Stored"), "the good request is still served: ${f.log}")

            var failedCycles = 0
            repeat(CYCLES) {
                f.now += TxFetchScheduler.MAX_DELAY_MILLIS + 1
                val mark = f.log.size
                val results = f.cycle()
                if (results.any { it is SyncingResult.EnhanceFailed }) failedCycles++
                assertTrue(results.last() == SyncingResult.EnhanceSuccess, "every cycle ends in success: $results")
                assertTrue(
                    f.fetchesSince(mark).size <= TxFetchScheduler.MAX_RETRIES_PER_CYCLE,
                    "at most ${TxFetchScheduler.MAX_RETRIES_PER_CYCLE} retries per cycle: ${f.fetchesSince(mark)}"
                )
            }
            assertEquals(0, failedCycles, "a fetch that keeps failing never fails a cycle")
            assertEquals(bad.size, f.scheduler.pendingCount(), "all three keep waiting; none is dropped")
        }

    /**
     * K7b (outside review, item 3): nothing in an enhancement cycle stops the sync. A sweep that fails, a request
     * list that cannot be read, a request about an address whose fetch fails and a fallback client that cannot be
     * created are logged; no cycle emits EnhanceFailed, so none counts toward the processor's stop after
     * [CompactBlockProcessor.RETRIES] failures in a row.
     */
    @Test
    fun k7b_no_failure_in_a_cycle_counts_toward_the_processor_stop() =
        runTest {
            val f = Fixture(fallbackCannotBeCreated = true)
            f.requests += txid(0x81)
            f.primary.reply = { serverDown() }
            f.addressRequests +=
                TransactionDataRequest.TransactionsInvolvingAddress(
                    address = "taddr-for-test",
                    startHeight = BlockHeight(RANGE_START),
                    endHeight = BlockHeight(RANGE_END),
                    requestAt = null,
                    txStatusFilter = TransactionStatusFilter.All,
                    outputStatusFilter = OutputStatusFilter.All
                )

            var failedCycles = 0
            repeat(4 * CompactBlockProcessor.RETRIES) { index ->
                f.sweepFails = index % 2 == 0
                f.requestsFail = index % 3 == 1
                f.now += TxFetchScheduler.MAX_DELAY_MILLIS + 1
                val results = runCatching { f.cycle() }
                assertTrue(results.isSuccess, "cycle $index ends normally: ${results.exceptionOrNull()}")
                val list = results.getOrThrow()
                if (list.any { it is SyncingResult.EnhanceFailed }) failedCycles++
                assertEquals(SyncingResult.EnhanceSuccess, list.last(), "cycle $index ends in success: $list")
            }
            assertEquals(0, failedCycles, "no cycle reports a failure")
            assertTrue(f.fetches().isNotEmpty(), "the txid is still asked: ${f.log}")
            assertEquals(1, f.scheduler.pendingCount(), "and still waits for another attempt")
        }

    /**
     * ZC-3696: a status reply whose mined height cannot be converted is a failed download of that request: the cycle
     * goes on, nothing is written, and the request waits for another attempt.
     */
    @Test
    fun k8_a_status_reply_with_an_unusable_height_is_a_failed_attempt() =
        runTest {
            val f = Fixture()
            f.statusRequests += txid(0x91)
            f.requests += txid(0x92)
            val badHeight =
                mock(
                    BlockHeightUnsafe::class.java,
                    Answer<Any?> { if (it.method.name == "getValue") -1L else null }
                )
            f.primary.reply = { id ->
                if (id.contentEquals(txid(0x91))) {
                    Response.Success(RawTransactionUnsafe.MainChain(ByteArray(8), badHeight))
                } else {
                    found()
                }
            }
            val results = runCatching { f.cycle() }
            assertTrue(results.isSuccess, "the cycle ends normally: ${results.exceptionOrNull()}")
            assertEquals(SyncingResult.EnhanceSuccess, results.getOrThrow().last())
            assertFalse(f.log.contains("status"), "no status is written from an unusable reply: ${f.log}")
            assertTrue(f.log.contains("store 92 Stored"), "the other request is still served: ${f.log}")
            assertEquals(1, f.scheduler.pendingCount(), "the status request waits for another attempt")
        }

    /**
     * ZC-3700: a transaction count that cannot be read (a locked database) is logged; the cycle still serves its
     * requests and emits no failure.
     */
    @Test
    fun k9_an_unreadable_transaction_count_does_not_fail_the_cycle() =
        runTest {
            val f = Fixture()
            f.countFails = true
            f.requests += txid(0xa1)
            f.primary.reply = { found() }
            val results = runCatching { f.cycle() }
            assertTrue(results.isSuccess, "the cycle ends normally: ${results.exceptionOrNull()}")
            val list = results.getOrThrow()
            assertTrue(list.none { it is SyncingResult.EnhanceFailed }, "no failure: $list")
            assertEquals(SyncingResult.EnhanceSuccess, list.last())
            assertTrue(f.log.contains("store a1 Stored"), "the request is served: ${f.log}")
        }

    /** ZC-3699: every fetch the fallback client sees uses a new Tor connection, never another mode. */
    @Test
    fun k10_the_fallback_sees_only_unique_tor() =
        runTest {
            val f = Fixture()
            f.requests += txid(0xb1)
            f.primary.reply = { notFound() }
            f.fallback.reply = { notFound() }
            repeat(6) {
                f.now += TxFetchScheduler.MAX_DELAY_MILLIS + 1
                f.cycle()
            }
            val fallbackFetches = f.fetches().filter { it.startsWith("fetch fallback") }
            assertTrue(fallbackFetches.isNotEmpty(), "the fallback was asked: ${f.fetches()}")
            assertTrue(f.fetches().all { it.endsWith(" UniqueTor") }, "only UniqueTor: ${f.fetches()}")
        }

    private companion object {
        const val TXID_SIZE = 32
        const val RANGE_START = 2_000_000L
        const val RANGE_END = 2_000_100L
        const val ATTEMPTS = 50
        const val CYCLES = 50
        val PRIMARY = LightWalletEndpoint("zec.example.org", 443, isSecure = true)
        val FALLBACK = LightWalletEndpoint("na.zec.example.org", 443, isSecure = true)
        val CUSTOM = LightWalletEndpoint("my-own-node.example.net", 9067, isSecure = true)

        fun txid(seed: Int) = ByteArray(TXID_SIZE) { seed.toByte() }

        /** The exact service mode, so that a shared or direct connection shows in the log. */
        fun ServiceMode.logName() =
            when (this) {
                ServiceMode.Direct -> "Direct"
                ServiceMode.DefaultTor -> "DefaultTor"
                ServiceMode.UniqueTor -> "UniqueTor"
                is ServiceMode.Group -> "Group"
            }

        /** The first byte of a test txid in hex: test txids repeat one byte. */
        fun ByteArray.tag() = "%02x".format(this[0])

        fun notFound(): Response<RawTransactionUnsafe> =
            Response.Failure.Server.NotFound(RuntimeException("not found"), 5, "not found")

        fun serverDown(): Response<RawTransactionUnsafe> =
            Response.Failure.Server.Unavailable(RuntimeException("unavailable"), 14, "unavailable")

        fun torUnavailable(): Response<RawTransactionUnsafe> =
            Response.Failure.Server.Unavailable(RuntimeException("no Tor client"), 14, "Tor unavailable")

        fun found(): Response<RawTransactionUnsafe> =
            Response.Success(RawTransactionUnsafe.MainChain(ByteArray(8), BlockHeightUnsafe(RANGE_START + 1)))
    }
}
