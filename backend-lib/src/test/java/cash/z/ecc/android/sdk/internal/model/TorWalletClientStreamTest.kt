package cash.z.ecc.android.sdk.internal.model

import cash.z.ecc.android.sdk.internal.Backend
import cash.z.wallet.sdk.internal.rpc.CompactFormats
import cash.z.wallet.sdk.internal.rpc.Service
import co.electriccoin.lightwallet.client.model.BlockHeightUnsafe
import co.electriccoin.lightwallet.client.model.Response
import co.electriccoin.lightwallet.client.model.ShieldedProtocolEnum
import com.google.protobuf.ByteString
import kotlinx.coroutines.Job
import kotlinx.coroutines.flow.collect
import kotlinx.coroutines.flow.toList
import kotlinx.coroutines.launch
import kotlinx.coroutines.runBlocking
import java.lang.reflect.Proxy
import java.util.Collections
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertTrue

/**
 * ZC-3207 (Fable review of f540e6a9): the Tor streams of [TorWalletClient] had no JVM test of a working stream, of
 * freeing the native stream, of cancellation or of the failure mapping. A fake [TorStreamNative] plays the server.
 * ZC-3203: a stream may not deliver more messages than its request can ask for (a block range of n heights gives at
 * most n blocks; subtree roots, UTXOs and t-address transactions have caps), or a server could grow memory and disk
 * without limit. ZC-3204: a stream opened while its collector is cancelled is still freed.
 */
class TorWalletClientStreamTest {
    private class FakeNative(
        private val messages: List<ByteArray>,
        private val failOpen: Exception? = null,
        private val failAfter: Exception? = null,
        private val onOpen: () -> Unit = {}
    ) : TorStreamNative {
        val opened: MutableList<Long> = Collections.synchronizedList(mutableListOf())
        val freed: MutableList<Long> = Collections.synchronizedList(mutableListOf())
        val freedConnections: MutableList<Long> = Collections.synchronizedList(mutableListOf())
        var read = 0
        private var next = 100L

        override fun openStream(
            connection: Long,
            method: Int,
            request: ByteArray
        ): Long {
            failOpen?.let { throw it }
            val handle = next++
            opened += handle
            onOpen()
            return handle
        }

        override fun nextStreamMessage(stream: Long): ByteArray? {
            if (read < messages.size) return messages[read++]
            failAfter?.let { throw it }
            return null
        }

        override fun freeStream(stream: Long) {
            freed += stream
        }

        override fun freeConnection(connection: Long) {
            freedConnections += connection
        }
    }

    private val backend =
        Proxy.newProxyInstance(Backend::class.java.classLoader, arrayOf(Backend::class.java)) { _, _, _ ->
            throw AssertionError("the streams do not use the backend")
        } as Backend

    private fun client(native: FakeNative) = TorWalletClient.withNative(CONNECTION, backend, native)

    private fun block(height: Long): ByteArray =
        CompactFormats.CompactBlock
            .newBuilder()
            .setHeight(height)
            .build()
            .toByteArray()

    private fun root(height: Long): ByteArray =
        Service.SubtreeRoot
            .newBuilder()
            .setRootHash(ByteString.copyFrom(ByteArray(32)))
            .setCompletingBlockHeight(height)
            .build()
            .toByteArray()

    private val range = BlockHeightUnsafe(START)..BlockHeightUnsafe(START + 9)

    @Test
    fun `a block range is decoded in order and its stream is freed once`() =
        runBlocking {
            val native = FakeNative((START until START + 10).map { block(it) })
            val responses = client(native).getBlockRange(range).toList()
            assertEquals((START until START + 10).toList(), responses.map { (it as Response.Success).result.height })
            assertEquals(native.opened, native.freed)
        }

    @Test
    fun `a block range that brings more blocks than it asked for fails and is freed`() =
        runBlocking {
            val native = FakeNative((START until START + 11).map { block(it) })
            val responses = client(native).getBlockRange(range).toList()
            assertEquals(10, responses.count { it is Response.Success }, "$responses")
            assertTrue(responses.last() is Response.Failure, "$responses")
            assertTrue(native.read <= 11, "read ${native.read} messages")
            assertEquals(native.opened, native.freed)
        }

    @Test
    fun `subtree roots without a limit in the request stop at the cap`() =
        runBlocking {
            val native = FakeNative(List(SUBTREE_ROOTS_ABOVE_ANY_CAP) { root(it.toLong()) })
            val responses = client(native).getSubtreeRoots(0u, ShieldedProtocolEnum.SAPLING, 0u).toList()
            assertTrue(responses.last() is Response.Failure, "the stream was not cut: ${responses.size} responses")
            assertEquals(native.opened, native.freed)
        }

    @Test
    fun `subtree roots with a limit in the request stop at that limit`() =
        runBlocking {
            val native = FakeNative(List(5) { root(it.toLong()) })
            val responses = client(native).getSubtreeRoots(0u, ShieldedProtocolEnum.ORCHARD, 3u).toList()
            assertEquals(3, responses.count { it is Response.Success }, "$responses")
            assertTrue(responses.last() is Response.Failure, "$responses")
        }

    @Test
    fun `a stream opened while its collector is cancelled is still freed`() =
        runBlocking {
            lateinit var job: Job
            val native = FakeNative(listOf(block(START)), onOpen = { job.cancel() })
            job = launch { client(native).getBlockRange(range).collect() }
            job.join()
            assertEquals(1, native.opened.size)
            assertEquals(native.opened, native.freed, "the native stream leaked")
        }

    @Test
    fun `a stream cancelled while reading is freed`() =
        runBlocking {
            val native = FakeNative((START until START + 10).map { block(it) })
            val first = client(native).getBlockRange(range)
            var seen = 0
            val job =
                launch {
                    first.collect {
                        seen++
                        if (seen == 2) throw kotlinx.coroutines.CancellationException("stop")
                    }
                }
            job.join()
            assertEquals(native.opened, native.freed)
        }

    @Test
    fun `server statuses keep their gRPC code and other errors are Tor failures`() {
        fun failure(message: String?) = TorWalletClient.streamFailure<Unit>(RuntimeException(message))
        val unknown = failure("lightwalletd status 2: unrecognized shielded protocol")
        assertTrue(unknown is Response.Failure.Server.Other)
        assertEquals(2, unknown.code)
        assertEquals("unrecognized shielded protocol", unknown.description)
        val invalid = failure("lightwalletd status 3: bad shielded protocol specifier error: x")
        assertTrue(invalid is Response.Failure.Server.Other)
        assertEquals(3, invalid.code)
        val deadline = failure("lightwalletd status 4: the next stream message timed out after 90 s over Tor")
        assertTrue(deadline is Response.Failure.Server.DeadlineExceeded)
        assertEquals(4, deadline.code)
        val unimplemented = failure("lightwalletd status 12: ironwood not served")
        assertTrue(unimplemented is Response.Failure.Server.Other)
        assertEquals(12, unimplemented.code)
        val unavailable = failure("lightwalletd status 14: connection reset")
        assertTrue(unavailable is Response.Failure.Server.Unavailable)
        assertEquals(14, unavailable.code)
        assertTrue(failure("circuit closed") is Response.Failure.OverTor)
        assertTrue(failure(null) is Response.Failure.OverTor)
    }

    @Test
    fun `a failure while reading is the last element and the stream is freed`() =
        runBlocking {
            val native =
                FakeNative(listOf(block(START)), failAfter = RuntimeException("lightwalletd status 14: reset"))
            val responses = client(native).getBlockRange(range).toList()
            assertTrue(responses.first() is Response.Success)
            assertTrue(responses.last() is Response.Failure.Server.Unavailable, "$responses")
            assertEquals(native.opened, native.freed)
        }

    @Test
    fun `a disposed client opens no stream`() =
        runBlocking {
            val native = FakeNative(listOf(block(START)))
            val client = client(native)
            client.dispose()
            assertEquals(listOf(CONNECTION), native.freedConnections)
            val responses = client.getBlockRange(range).toList()
            assertTrue(responses.single() is Response.Failure.OverTor, "$responses")
            assertEquals(emptyList(), native.opened)
        }

    private companion object {
        const val CONNECTION = 7L
        const val START = 3_600_000L

        // Above any reasonable cap for subtree roots without a limit (mainnet has a few hundred per pool).
        const val SUBTREE_ROOTS_ABOVE_ANY_CAP = 70_000
    }
}
