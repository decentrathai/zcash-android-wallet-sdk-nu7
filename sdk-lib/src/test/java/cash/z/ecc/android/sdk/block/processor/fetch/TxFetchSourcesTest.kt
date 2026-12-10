package cash.z.ecc.android.sdk.block.processor.fetch

import cash.z.ecc.android.sdk.internal.block.CompactBlockDownloader
import cash.z.ecc.android.sdk.internal.repository.CompactBlockRepository
import co.electriccoin.lightwallet.client.CombinedWalletClient
import co.electriccoin.lightwallet.client.ServiceMode
import co.electriccoin.lightwallet.client.model.LightWalletEndpoint
import kotlinx.coroutines.test.runTest
import org.mockito.Mockito.mock
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFailsWith

/**
 * ZC-3645 K6 (Fable critique of DESIGN_v1, change 6): a transaction fetch may fall back only among the app's bundled
 * servers, only when the wallet's own server is one of them, and only with Tor on; a fallback must use TLS and a host
 * name (an IP literal is refused).
 */
class TxFetchSourcesTest {
    private val factory: suspend (LightWalletEndpoint) -> CombinedWalletClient = {
        mock(CombinedWalletClient::class.java)
    }

    @Test
    fun ip_literals_and_plain_connections_are_refused() {
        val refused =
            listOf(
                LightWalletEndpoint("203.0.113.7", 443, isSecure = true),
                LightWalletEndpoint("[2001:db8::1]", 443, isSecure = true),
                LightWalletEndpoint("2001:db8::1", 443, isSecure = true),
                LightWalletEndpoint("::ffff:203.0.113.7", 443, isSecure = true),
                LightWalletEndpoint("zec.example.org", 9067, isSecure = false),
                LightWalletEndpoint(" ", 443, isSecure = true)
            )
        for (endpoint in refused) {
            assertFailsWith<IllegalArgumentException>("refused: $endpoint") {
                TxFetchSources.requireUsableFallback(endpoint)
            }
            assertFailsWith<IllegalArgumentException>("refused in a list: $endpoint") {
                TxFetchSources.new(PRIMARY, listOf(PRIMARY, endpoint), isTorEnabled = true, clientFactory = factory)
            }
        }
        TxFetchSources.requireUsableFallback(FALLBACK)
    }

    @Test
    fun the_bundled_fallbacks_are_used_only_with_tor_on_and_a_bundled_primary() {
        val bundled = listOf(PRIMARY, FALLBACK)
        assertEquals(
            2,
            TxFetchSources.new(PRIMARY, bundled, isTorEnabled = true, clientFactory = factory).serverCount,
            "Tor on, bundled primary: the primary and the other bundled server"
        )
        assertEquals(
            2,
            TxFetchSources
                .new(
                    LightWalletEndpoint("ZEC.example.org", 443, isSecure = true),
                    bundled,
                    isTorEnabled = true,
                    clientFactory = factory
                ).serverCount,
            "the host name is compared without case"
        )
        assertEquals(
            1,
            TxFetchSources.new(PRIMARY, bundled, isTorEnabled = false, clientFactory = factory).serverCount,
            "Tor off: only the server the user picked"
        )
        assertEquals(
            1,
            TxFetchSources.new(CUSTOM, bundled, isTorEnabled = true, clientFactory = factory).serverCount,
            "a custom server: only the server the user picked"
        )
        assertEquals(
            1,
            TxFetchSources.new(PRIMARY, emptyList(), isTorEnabled = true, clientFactory = factory).serverCount,
            "no bundled list: only the primary"
        )
    }

    /**
     * ZC-3699: a fallback server is reached only over a new Tor connection. Any other mode (direct, the shared Tor
     * connection, a named group) is refused before the fallback's client is created, so its direct channel never
     * connects.
     */
    @Test
    fun a_fallback_refuses_every_mode_but_unique_tor_before_creating_its_client() =
        runTest {
            val created = mutableListOf<LightWalletEndpoint>()
            val sources =
                TxFetchSources.new(PRIMARY, listOf(PRIMARY, FALLBACK), isTorEnabled = true) { endpoint ->
                    created += endpoint
                    mock(CombinedWalletClient::class.java)
                }
            val primary =
                CompactBlockDownloader(
                    mock(CombinedWalletClient::class.java),
                    mock(CompactBlockRepository::class.java)
                )
            for (mode in listOf(ServiceMode.Direct, ServiceMode.DefaultTor, ServiceMode.Group("fetch"))) {
                assertFailsWith<IllegalArgumentException>("refused: $mode") {
                    sources.fetchTransaction(1, ByteArray(TXID_SIZE), mode, primary)
                }
            }
            assertEquals(emptyList<LightWalletEndpoint>(), created, "no fallback client was created for a refused mode")
        }

    private companion object {
        const val TXID_SIZE = 32
        val PRIMARY = LightWalletEndpoint("zec.example.org", 443, isSecure = true)
        val FALLBACK = LightWalletEndpoint("na.zec.example.org", 443, isSecure = true)
        val CUSTOM = LightWalletEndpoint("my-own-node.example.net", 9067, isSecure = true)
    }
}
