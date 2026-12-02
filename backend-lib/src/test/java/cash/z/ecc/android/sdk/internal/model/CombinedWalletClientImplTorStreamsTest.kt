package cash.z.ecc.android.sdk.internal.model

import cash.z.ecc.android.sdk.internal.Backend
import cash.z.wallet.sdk.internal.rpc.Service
import co.electriccoin.lightwallet.client.LightWalletClient
import co.electriccoin.lightwallet.client.ServiceMode
import co.electriccoin.lightwallet.client.model.BlockHeightUnsafe
import co.electriccoin.lightwallet.client.model.LightWalletEndpoint
import co.electriccoin.lightwallet.client.model.Response
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.flow.collect
import kotlinx.coroutines.flow.toList
import kotlinx.coroutines.launch
import kotlinx.coroutines.test.advanceTimeBy
import kotlinx.coroutines.test.runCurrent
import kotlinx.coroutines.test.runTest
import kotlinx.coroutines.withTimeout
import java.lang.reflect.Proxy
import java.util.Collections
import java.util.concurrent.atomic.AtomicInteger
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFailsWith
import kotlin.test.assertFalse
import kotlin.test.assertTrue

/**
 * Fable review of f540e6a9 (lane sdk5):
 * - ZC-3209: an invalid request (no address, empty range) is refused before any Tor connection is made, as the
 *   direct client refuses it, instead of building a connection and throwing out of the flow;
 * - ZC-3205: with Tor on, the mempool observer keeps trying when no Tor connection can be made (yet), instead of
 *   ending for the session after the first failure;
 * - ZC-3206: making a new Tor connection for a UniqueTor stream does not hold the client-wide lock, so other calls
 *   (here a direct one) are not held up;
 * - ZC-3207: a UniqueTor stream's connection is disposed when the stream ends.
 */
@OptIn(ExperimentalCoroutinesApi::class)
class CombinedWalletClientImplTorStreamsTest {
    private val endpoint = LightWalletEndpoint("lwd.example", 443, true)

    private val directCalls: MutableList<String> = Collections.synchronizedList(mutableListOf())

    /** Direct client: answers getLatestBlockHeight, records every call. */
    private val directClient =
        Proxy.newProxyInstance(LightWalletClient::class.java.classLoader, arrayOf(LightWalletClient::class.java)) {
            _,
            method,
            _
            ->
            directCalls += method.name
            when (method.name) {
                "getLatestBlockHeight" -> Response.Success(BlockHeightUnsafe(TIP))
                else -> throw AssertionError("direct call: ${method.name}")
            }
        } as LightWalletClient

    private val backend =
        Proxy.newProxyInstance(Backend::class.java.classLoader, arrayOf(Backend::class.java)) { _, _, _ ->
            throw AssertionError("not used")
        } as Backend

    private class OneMessageNative : TorStreamNative {
        val freedConnections: MutableList<Long> = Collections.synchronizedList(mutableListOf())
        private var sent = false

        override fun openStream(
            connection: Long,
            method: Int,
            request: ByteArray
        ) = 1L

        override fun nextStreamMessage(stream: Long): ByteArray? =
            if (sent) {
                null
            } else {
                sent = true
                Service.RawTransaction
                    .newBuilder()
                    .setHeight(TIP)
                    .build()
                    .toByteArray()
            }

        override fun freeStream(stream: Long) = Unit

        override fun freeConnection(connection: Long) {
            freedConnections += connection
        }
    }

    @Test
    fun `invalid requests are refused before a Tor connection is made`() =
        runTest {
            val made = AtomicInteger()
            val client =
                CombinedWalletClientImpl.newForTest(endpoint, directClient) {
                    made.incrementAndGet()
                    error("no Tor in this test")
                }
            val empty = BlockHeightUnsafe(TIP)..BlockHeightUnsafe(TIP - 1)
            assertFailsWith<IllegalArgumentException> {
                client.fetchUtxos(emptyList(), BlockHeightUnsafe(TIP), ServiceMode.DefaultTor)
            }
            assertFailsWith<IllegalArgumentException> {
                client.getBlockRange(empty, ServiceMode.DefaultTor)
            }
            assertFailsWith<IllegalArgumentException> {
                client.getTAddressTransactions(" ", RANGE, ServiceMode.UniqueTor)
            }
            assertEquals(0, made.get())
            assertEquals(emptyList(), directCalls)
        }

    @Test
    fun `the Tor mempool observer keeps trying while no Tor connection can be made`() =
        runTest {
            val made = AtomicInteger()
            val client =
                CombinedWalletClientImpl.newForTest(endpoint, directClient) {
                    made.incrementAndGet()
                    error("Tor is not up yet")
                }
            var completed = false
            val job =
                launch {
                    // UniqueTor: a cached (Group) connection is looked up on Dispatchers.Default, outside this test's
                    // virtual time; the retry loop is the same for every Tor mode.
                    client.observeMempool(ServiceMode.UniqueTor).collect()
                    completed = true
                }
            advanceTimeBy(MEMPOOL_WATCH_MS)
            runCurrent()
            assertFalse(completed, "the observer ended after ${made.get()} Tor attempt(s)")
            assertTrue(made.get() >= 3, "Tor attempts: ${made.get()}")
            job.cancel()
            assertEquals(emptyList(), directCalls)
        }

    @Test
    fun `a slow new Tor connection does not hold up other calls`() =
        runTest {
            val release = CompletableDeferred<Unit>()
            val client =
                CombinedWalletClientImpl.newForTest(endpoint, directClient) {
                    release.await()
                    error("never connects")
                }
            val stream = launch { client.getTAddressTransactions(T_ADDRESS, RANGE, ServiceMode.UniqueTor).collect() }
            runCurrent()
            val height = withTimeout(OTHER_CALL_TIMEOUT_MS) { client.getLatestBlockHeight(ServiceMode.Direct) }
            assertTrue(height is Response.Success, "$height")
            release.complete(Unit)
            stream.join()
        }

    @Test
    fun `a unique Tor connection is disposed when its stream ends`() =
        runTest {
            val native = OneMessageNative()
            val client =
                CombinedWalletClientImpl.newForTest(endpoint, directClient) {
                    TorWalletClient.withNative(CONNECTION, backend, native)
                }
            val responses = client.getTAddressTransactions(T_ADDRESS, RANGE, ServiceMode.UniqueTor).toList()
            assertTrue(responses.single() is Response.Success, "$responses")
            assertEquals(listOf(CONNECTION), native.freedConnections)
            assertEquals(emptyList(), directCalls)
        }

    private companion object {
        const val TIP = 3_600_000L
        const val CONNECTION = 9L
        const val T_ADDRESS = "t1-test-receiver"
        const val MEMPOOL_WATCH_MS = 120_000L
        const val OTHER_CALL_TIMEOUT_MS = 5_000L
        val RANGE = BlockHeightUnsafe(TIP)..BlockHeightUnsafe(TIP + 9)
    }
}
