package cash.z.ecc.android.sdk.internal.model

import co.electriccoin.lightwallet.client.LightWalletClient
import co.electriccoin.lightwallet.client.ServiceMode
import co.electriccoin.lightwallet.client.model.BlockHeightUnsafe
import co.electriccoin.lightwallet.client.model.LightWalletEndpoint
import co.electriccoin.lightwallet.client.model.Response
import co.electriccoin.lightwallet.client.model.ShieldedProtocolEnum
import kotlinx.coroutines.flow.Flow
import kotlinx.coroutines.flow.toList
import kotlinx.coroutines.test.runTest
import java.lang.reflect.Proxy
import java.util.Collections
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertTrue

/**
 * ZC-3069: `CombinedWalletClientImpl` served the five streaming calls (block range, UTXOs, t-address transactions,
 * subtree roots, mempool) only directly and refused every Tor service mode, so the SDK made them directly even with
 * Tor on. With a Tor service mode, each of them must go through Tor; when Tor cannot be used (here: it fails to
 * start), the call fails as a Tor failure and never falls back to the direct gRPC client.
 */
class CombinedWalletClientImplTorTest {
    private val endpoint = LightWalletEndpoint("lwd.example", 443, true)

    /** The direct gRPC client: any call to it is a direct connection to the server. */
    private val directCalls: MutableList<String> = Collections.synchronizedList(mutableListOf())

    private val directClient =
        Proxy.newProxyInstance(
            LightWalletClient::class.java.classLoader,
            arrayOf(LightWalletClient::class.java)
        ) { _, method, _ ->
            directCalls += method.name
            throw AssertionError("direct call: ${method.name}")
        } as LightWalletClient

    private suspend fun client() =
        CombinedWalletClientImpl.new(
            endpoint = endpoint,
            lightWalletClient = directClient,
            isolatedTorClient = LazyTorClient { throw IllegalStateException("Tor does not start in this test") }
        )

    private suspend fun everyStreamingCall(serviceMode: ServiceMode): Map<String, Flow<Response<*>>> {
        val client = client()
        val range = BlockHeightUnsafe(START)..BlockHeightUnsafe(END)
        return mapOf(
            "getBlockRange" to client.getBlockRange(range, serviceMode),
            "fetchUtxos" to client.fetchUtxos(listOf(T_ADDRESS), BlockHeightUnsafe(START), serviceMode),
            "getTAddressTransactions" to client.getTAddressTransactions(T_ADDRESS, range, serviceMode),
            "getSubtreeRoots" to client.getSubtreeRoots(0u, ShieldedProtocolEnum.ORCHARD, 0u, serviceMode)
            // observeMempool is not here since ZC-3205: over Tor it keeps trying instead of ending with one failure
            // (CombinedWalletClientImplTorStreamsTest checks that, and that it makes no direct call).
        )
    }

    private fun assertTorOnly(serviceMode: ServiceMode) =
        runTest {
            val results = everyStreamingCall(serviceMode).mapValues { (_, flow) -> flow.toList() }
            results.forEach { (name, responses) ->
                assertEquals(1, responses.size, "$name with $serviceMode: $responses")
                assertTrue(responses.single() is Response.Failure.OverTor<*>, "$name with $serviceMode: $responses")
            }
            assertEquals(emptyList(), directCalls, "direct calls with $serviceMode")
        }

    @Test
    fun `streaming calls with the default Tor connection never go direct`() = assertTorOnly(ServiceMode.DefaultTor)

    @Test
    fun `streaming calls with a unique Tor connection never go direct`() = assertTorOnly(ServiceMode.UniqueTor)

    @Test
    fun `streaming calls with a Tor group never go direct`() = assertTorOnly(ServiceMode.Group("zc-3069"))

    @Test
    fun `unary calls with a Tor mode never go direct`() =
        runTest {
            val client = client()
            listOf(ServiceMode.DefaultTor, ServiceMode.UniqueTor, ServiceMode.Group("zc-3069")).forEach { mode ->
                assertTrue(client.getTreeState(BlockHeightUnsafe(START), mode) is Response.Failure.OverTor<*>)
                assertTrue(client.getLatestBlockHeight(mode) is Response.Failure.OverTor<*>)
            }
            assertEquals(emptyList(), directCalls)
        }

    private companion object {
        const val START = 3_600_000L
        const val END = 3_600_009L
        const val T_ADDRESS = "t1-test-receiver"
    }
}
