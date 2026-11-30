package cash.z.ecc.android.sdk.internal

import cash.z.ecc.android.sdk.model.FastestServersResult
import cash.z.ecc.android.sdk.model.SdkFlags
import cash.z.ecc.android.sdk.model.ZcashNetwork
import cash.z.ecc.android.sdk.util.WalletClientFactory
import co.electriccoin.lightwallet.client.CombinedWalletClient
import co.electriccoin.lightwallet.client.ServiceMode
import co.electriccoin.lightwallet.client.model.BlockHeightUnsafe
import co.electriccoin.lightwallet.client.model.CompactBlockUnsafe
import co.electriccoin.lightwallet.client.model.LightWalletEndpoint
import co.electriccoin.lightwallet.client.model.LightWalletEndpointInfoUnsafe
import co.electriccoin.lightwallet.client.model.Response
import kotlinx.coroutines.flow.Flow
import kotlinx.coroutines.flow.emptyFlow
import kotlinx.coroutines.flow.toList
import kotlinx.coroutines.runBlocking
import org.junit.Test
import org.mockito.Mockito.mock
import org.mockito.stubbing.Answer
import java.util.Collections
import kotlin.test.assertEquals
import kotlin.test.assertTrue

/**
 * ZC-3024 (Zodl MOB-1832): with Tor on, opening Choose Server must not contact any lightwalletd server directly.
 * `FastestServerFetcher` measured `getBlockRange` with `ServiceMode.Direct` regardless of the Tor flag, so every
 * bundled server saw the user's IP address.
 */
class FastestServerFetcherTorTest {
    private val endpoint = LightWalletEndpoint("lwd.example", 443, true)

    /** A client that answers like a synced mainnet server and records the service mode of every call. */
    private class RecordingClient : CombinedWalletClient by mock(CombinedWalletClient::class.java) {
        val modes: MutableList<String> = Collections.synchronizedList(mutableListOf())

        override suspend fun getServerInfo(serviceMode: ServiceMode): Response<LightWalletEndpointInfoUnsafe> {
            modes += "getServerInfo ${serviceMode.name()}"
            return Response.Success(SERVER_INFO)
        }

        override suspend fun getLatestBlockHeight(serviceMode: ServiceMode): Response<BlockHeightUnsafe> {
            modes += "getLatestBlockHeight ${serviceMode.name()}"
            return Response.Success(BlockHeightUnsafe(TIP))
        }

        override suspend fun getBlockRange(
            heightRange: ClosedRange<BlockHeightUnsafe>,
            serviceMode: ServiceMode
        ): Flow<Response<CompactBlockUnsafe>> {
            modes += "getBlockRange ${serviceMode.name()}"
            // As CombinedWalletClientImpl: block ranges are only fetched directly.
            require(serviceMode == ServiceMode.Direct)
            return emptyFlow()
        }

        override suspend fun dispose() = Unit
    }

    private fun run(isTorEnabled: Boolean): Pair<RecordingClient, List<FastestServersResult>> {
        val client = RecordingClient()
        val factory = mock(WalletClientFactory::class.java, Answer<Any> { client })
        val backend = mock(TypesafeBackend::class.java, Answer<Any> { 0x77190ad9L })
        val fetcher =
            FastestServerFetcher(
                backend = backend,
                network = ZcashNetwork.Mainnet,
                walletClientFactory = factory,
                sdkFlags = SdkFlags(isTorEnabled = isTorEnabled, isExchangeRateEnabled = false)
            )
        val results = runBlocking { fetcher(listOf(endpoint)).toList() }
        return client to results
    }

    @Test
    fun `with Tor on no call goes to a server directly`() {
        val (client, results) = run(isTorEnabled = true)
        assertTrue(client.modes.isNotEmpty(), "the fetcher contacted the server")
        val direct = client.modes.filter { it.endsWith(" Direct") }
        assertEquals(emptyList(), direct, "direct calls with Tor on: ${client.modes}")
        // The server that answered through Tor is still offered, ranked by its Tor latency.
        assertEquals(FastestServersResult.Done(listOf(endpoint)), results.last())
    }

    @Test
    fun `with Tor off the block range is still measured directly`() {
        val (client, results) = run(isTorEnabled = false)
        assertTrue("getBlockRange Direct" in client.modes, "${client.modes}")
        assertEquals(FastestServersResult.Done(listOf(endpoint)), results.last())
    }

    private companion object {
        const val TIP = 3_600_000L

        /**
         * A synced mainnet server's info, mocked by member name: the real class wraps a protobuf message that is not
         * on this module's test compile classpath.
         */
        val SERVER_INFO: LightWalletEndpointInfoUnsafe =
            mock(
                LightWalletEndpointInfoUnsafe::class.java,
                Answer<Any?> { invocation ->
                    when (invocation.method.name) {
                        "getChainName" -> "main"
                        "getConsensusBranchId" -> "77190ad9"
                        "getBlockHeightUnsafe" -> BlockHeightUnsafe(TIP)
                        "getSaplingActivationHeightUnsafe" -> BlockHeightUnsafe(419_200)
                        "getEstimatedHeight" -> TIP
                        "matchingNetwork" -> invocation.getArgument<String>(0) == "mainnet"
                        else -> null
                    }
                }
            )

        fun ServiceMode.name(): String = if (this == ServiceMode.Direct) "Direct" else javaClass.simpleName
    }
}
