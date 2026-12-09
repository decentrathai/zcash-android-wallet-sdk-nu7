package cash.z.ecc.android.sdk.block.processor.fetch

import kotlin.random.Random
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertTrue

/**
 * ZC-3645 retry cadence of [TxFetchScheduler] (outside review of DESIGN_v1, items 1 and 4), in virtual time:
 *
 * - a failed request waits a full-jitter delay, uniform in `[0, min(30 min, 30 s * 2^(n-1))]` after its n-th failure;
 * - a request with no failure record is attempted at once and does not count toward any cap;
 * - at most 2 failed requests are retried per cycle;
 * - after a restart, a row the sweep queued and the scheduler has not seen waits a random first delay in
 *   `[0, 2 min]`, and at most 10 of them start per cycle: no burst, and a fresh restore's 25 unread rows are all
 *   asked within 3 cycles of their delay;
 * - a failure record survives its request leaving the request list and coming back (by the sweep or otherwise), for
 *   up to 2 hours and for up to 1024 dropped requests.
 */
class TxFetchSchedulerTest {
    private object MaxRandom : Random() {
        override fun nextBits(bitCount: Int): Int = -1 ushr (Int.SIZE_BITS - bitCount)

        override fun nextLong(
            from: Long,
            until: Long
        ): Long = until - 1
    }

    private object ZeroRandom : Random() {
        override fun nextBits(bitCount: Int): Int = 0

        override fun nextLong(
            from: Long,
            until: Long
        ): Long = from
    }

    private var now = 0L

    private fun scheduler(random: Random) = TxFetchScheduler(nowMillis = { now }, random = random)

    private fun key(seed: Int) = TxFetchKey("%064x".format(seed), isStatus = false)

    private fun TxFetchScheduler.cycle(
        requested: Set<TxFetchKey>,
        swept: Set<TxFetchKey> = emptySet()
    ): Set<TxFetchKey> {
        beginCycle(requested, swept)
        return requested.filter { tryStart(it) }.toSet()
    }

    @Test
    fun full_jitter_window_doubles_from_30_seconds_to_30_minutes() {
        val s = scheduler(MaxRandom)
        val k = key(1)
        val windows = listOf(30_000L, 60_000L, 120_000L, 240_000L, 480_000L, 960_000L, 1_800_000L, 1_800_000L)
        for (window in windows) {
            s.recordFailure(k, FetchFailureKind.NotFound, serverCount = 1)
            val failedAt = now
            now = failedAt + window - 1
            assertTrue(s.cycle(setOf(k)).isEmpty(), "not before the window's end ($window ms)")
            now = failedAt + window
            assertEquals(setOf(k), s.cycle(setOf(k)), "at the window's end ($window ms)")
        }
    }

    @Test
    fun full_jitter_lower_bound_is_zero() {
        val s = scheduler(ZeroRandom)
        val k = key(1)
        repeat(10) {
            s.recordFailure(k, FetchFailureKind.Download, serverCount = 1)
            assertEquals(setOf(k), s.cycle(setOf(k)), "a zero draw retries in the next cycle")
        }
    }

    @Test
    fun first_attempts_are_not_capped_and_retries_are_two_per_cycle() {
        val s = scheduler(ZeroRandom)
        val failed = (1..3).map { key(it) }
        failed.forEach { s.recordFailure(it, FetchFailureKind.NotFound, serverCount = 1) }
        val fresh = (10..14).map { key(it) }
        val started = s.cycle((failed + fresh).toSet())
        assertTrue(started.containsAll(fresh), "every first attempt starts: $started")
        assertEquals(2, started.count { it in failed }, "two retries per cycle")
    }

    @Test
    fun restart_spreads_swept_rows_without_a_burst_and_without_hours_of_waiting() {
        val s = scheduler(MaxRandom)
        val retries = (1..3).map { key(it) }
        retries.forEach { s.recordFailure(it, FetchFailureKind.NotFound, serverCount = 1) }
        val unread = (100 until 125).map { key(it) }.toSet()
        val requested = (retries + unread).toMutableSet()

        now = 1
        val firstCycle = s.cycle(requested, swept = unread)
        assertTrue(firstCycle.none { it in unread }, "no swept row starts before its random first delay")

        now = 2 * 60_000L + 1
        var cycles = 0
        val asked = mutableSetOf<TxFetchKey>()
        while (asked.size < unread.size && cycles < 10) {
            cycles++
            val started = s.cycle(requested, swept = emptySet())
            val sweptStarted = started.filter { it in unread }
            assertTrue(sweptStarted.size <= 10, "at most 10 swept rows start per cycle: ${sweptStarted.size}")
            if (cycles == 1) {
                assertEquals(2, started.count { it in retries }, "swept rows do not take the retry slots")
            }
            sweptStarted.forEach {
                s.recordSuccess(it)
                requested -= it
            }
            asked += sweptStarted
        }
        assertEquals(unread, asked)
        assertTrue(cycles <= 3, "25 unread rows are all asked within 3 cycles: $cycles")
    }

    @Test
    fun backoff_survives_the_request_leaving_the_list() {
        val s = scheduler(MaxRandom)
        val k = key(1)
        s.recordFailure(k, FetchFailureKind.NotFound, serverCount = 1)

        now = 1_000
        s.cycle(emptySet())
        now = 2_000
        assertTrue(s.cycle(setOf(k)).isEmpty(), "back in the list without the sweep: still waiting")
        now = 3_000
        s.cycle(emptySet())
        now = 4_000
        assertTrue(s.cycle(setOf(k), swept = setOf(k)).isEmpty(), "back by the sweep: still waiting")

        now = 30_000
        assertEquals(setOf(k), s.cycle(setOf(k), swept = setOf(k)), "due at its own deadline, not a new one")
        s.recordFailure(k, FetchFailureKind.NotFound, serverCount = 1)
        now = 30_000 + 60_000 - 1
        assertTrue(s.cycle(setOf(k)).isEmpty(), "the second failure doubles the window")
        now = 30_000 + 60_000
        assertEquals(setOf(k), s.cycle(setOf(k)))
    }

    @Test
    fun the_failure_memory_is_bounded_by_age() {
        val s = scheduler(MaxRandom)
        val k = key(1)
        repeat(8) { s.recordFailure(k, FetchFailureKind.NotFound, serverCount = 1) }
        s.cycle(emptySet())
        now = 60 * 60_000L
        assertEquals(setOf(k), s.cycle(setOf(k)), "due after an hour")
        s.recordFailure(k, FetchFailureKind.NotFound, serverCount = 1)
        val failedAt = now
        now = failedAt + 30_000
        assertTrue(s.cycle(setOf(k)).isEmpty(), "within 2 hours the record is kept: the window stays 30 min")

        s.cycle(emptySet())
        now = failedAt + 30_000 + 2 * 60 * 60_000L + 1
        assertEquals(setOf(k), s.cycle(setOf(k)), "back after more than 2 hours out of the list")
        s.recordFailure(k, FetchFailureKind.NotFound, serverCount = 1)
        now += 30_000
        assertEquals(setOf(k), s.cycle(setOf(k)), "it started afresh: the first window is 30 s again")
    }

    @Test
    fun the_failure_memory_is_bounded_by_size() {
        val s = scheduler(MaxRandom)
        val dropped = (1..1025).map { key(it) }
        dropped.forEach {
            now++
            s.recordFailure(it, FetchFailureKind.NotFound, serverCount = 1)
        }
        now = 2_000
        s.cycle(emptySet())
        now = 2_001
        assertEquals(setOf(dropped.first()), s.cycle(setOf(dropped.first())), "the oldest of 1025 is forgotten")
        now = 2_002
        assertFalse(dropped.last() in s.cycle(setOf(dropped.last())), "the newest is remembered")
    }
}
