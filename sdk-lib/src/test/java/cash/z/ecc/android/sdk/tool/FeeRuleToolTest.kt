package cash.z.ecc.android.sdk.tool

import cash.z.ecc.android.sdk.model.BlockHeight
import cash.z.ecc.android.sdk.model.ZcashNetwork
import cash.z.ecc.android.sdk.model.Zatoshi
import kotlinx.coroutines.test.runTest
import org.junit.Test
import kotlin.test.assertEquals
import kotlin.test.assertFailsWith
import kotlin.test.assertFalse
import kotlin.test.assertTrue

/**
 * ZC-2629 (plan v3 D3 and FEE-13): the app sets the legacy-fee override once from
 * `Application.onCreate` and reads the Rust fee back at Synchronizer start. Both calls go to the
 * native library, so the library is loaded first; otherwise the first call from `onCreate` fails
 * with `UnsatisfiedLinkError`.
 */
class FeeRuleToolTest {
    private val calls = mutableListOf<String>()

    private fun tool(
        overrideResult: Boolean = true,
        fee: Long = 2_000
    ) = FeeRuleToolImpl(
        loadLibrary = { calls += "load" },
        nativeSetLegacyFeeOverride = { legacy ->
            calls += "set($legacy)"
            overrideResult
        },
        nativeConventionalFee = { networkId, actions, height ->
            calls += "fee($networkId,$actions,$height)"
            fee
        }
    )

    @Test
    fun `sets the override after loading the library`() =
        runTest {
            assertTrue(tool().setLegacyFeeOverride(false))
            assertEquals(listOf("load", "set(false)"), calls)
        }

    @Test
    fun `reports a refused override`() =
        runTest {
            assertFalse(tool(overrideResult = false).setLegacyFeeOverride(true))
        }

    @Test
    fun `reads the conventional fee for a network and target height`() =
        runTest {
            val fee =
                tool(fee = 2_000).conventionalFee(
                    ZcashNetwork.Mainnet,
                    logicalActions = 2,
                    targetHeight = BlockHeight.new(3_600_001)
                )
            assertEquals(Zatoshi(2_000), fee)
            assertEquals(listOf("load", "fee(1,2,3600001)"), calls)
        }

    @Test
    fun `refuses a negative action count`() =
        runTest {
            assertFailsWith<IllegalArgumentException> {
                tool().conventionalFee(ZcashNetwork.Testnet, logicalActions = -1, targetHeight = BlockHeight.new(1))
            }
            assertEquals(emptyList(), calls)
        }
}
