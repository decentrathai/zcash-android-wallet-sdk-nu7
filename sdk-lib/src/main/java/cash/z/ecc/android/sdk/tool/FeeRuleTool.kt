package cash.z.ecc.android.sdk.tool

import cash.z.ecc.android.sdk.internal.jni.RustBackend
import cash.z.ecc.android.sdk.internal.jni.RustFeeRule
import cash.z.ecc.android.sdk.model.BlockHeight
import cash.z.ecc.android.sdk.model.ZcashNetwork
import cash.z.ecc.android.sdk.model.Zatoshi

/**
 * ZChat (ZIP 2009 lower fee): the fee rule of the native library.
 *
 * From the fee-reduction height on (mainnet 3,590,000, testnet 4,465,026) the rule charges 1,000 zatoshis per
 * logical action (2,000 at least); below it, or with the legacy-fee override set, 5,000 (10,000 at least).
 */
interface FeeRuleTool {
    /**
     * Sets the process-wide legacy-fee override. Call it once, before the first Synchronizer; calling it again with
     * the same value is allowed. The first fee computation freezes the override at `false`.
     *
     * @return `true` when the override now equals [legacy]; `false` when another value was already in effect.
     */
    suspend fun setLegacyFeeOverride(legacy: Boolean): Boolean

    /**
     * The fee the native rule charges for [logicalActions] logical actions at [targetHeight] on [network], for
     * comparing the app's own fee figures with the library's.
     */
    suspend fun conventionalFee(
        network: ZcashNetwork,
        logicalActions: Int,
        targetHeight: BlockHeight
    ): Zatoshi

    companion object {
        private val defaultTool: FeeRuleTool by lazy { FeeRuleToolImpl() }

        fun getInstance(): FeeRuleTool = defaultTool
    }
}

internal class FeeRuleToolImpl(
    private val loadLibrary: suspend () -> Unit = { RustBackend.loadLibrary() },
    private val nativeSetLegacyFeeOverride: (Boolean) -> Boolean = RustFeeRule::setLegacyFeeOverride,
    private val nativeConventionalFee: (Int, Int, Long) -> Long = RustFeeRule::conventionalFee
) : FeeRuleTool {
    override suspend fun setLegacyFeeOverride(legacy: Boolean): Boolean {
        loadLibrary()
        return nativeSetLegacyFeeOverride(legacy)
    }

    override suspend fun conventionalFee(
        network: ZcashNetwork,
        logicalActions: Int,
        targetHeight: BlockHeight
    ): Zatoshi {
        require(logicalActions >= 0) { "logicalActions must not be negative: $logicalActions" }
        loadLibrary()
        return Zatoshi(nativeConventionalFee(network.id, logicalActions, targetHeight.value))
    }
}
