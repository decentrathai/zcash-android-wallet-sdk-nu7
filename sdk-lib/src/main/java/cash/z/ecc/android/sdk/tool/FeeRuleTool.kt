package cash.z.ecc.android.sdk.tool

import cash.z.ecc.android.sdk.internal.jni.RustBackend
import cash.z.ecc.android.sdk.internal.jni.RustFeeRule
import cash.z.ecc.android.sdk.model.BlockHeight
import cash.z.ecc.android.sdk.model.Zatoshi
import cash.z.ecc.android.sdk.model.ZcashNetwork

/**
 * ZChat (ZIP 2009 lower fee): the fee rule of the native library.
 *
 * From the fee-reduction height on (mainnet 3,590,000, testnet 4,465,026) the rule charges 1,000 zatoshis per
 * logical action (2,000 at least); below it, or with the legacy-fee override set, 5,000 (10,000 at least).
 */
interface FeeRuleTool {
    /**
     * Sets the process-wide legacy-fee override. Call it once, from `Application.onCreate`, before anything computes
     * a fee (the first Synchronizer, a proposal, or [conventionalFee]); calling it again with the same value is
     * allowed.
     *
     * Any fee computation of the native rule, including [conventionalFee], freezes the override at `false` when it
     * was not set before. A later call with `true` then changes nothing and returns `false`.
     *
     * @return `true` when the override now equals [legacy]; `false` when another value is in effect. An app must
     * treat `false` as a failed fee check and pause paid sends: its own fee figures would not match the native rule.
     */
    suspend fun setLegacyFeeOverride(legacy: Boolean): Boolean

    /**
     * The fee the native rule charges for [logicalActions] logical actions at [targetHeight] on [network], for
     * comparing the app's own fee figures with the library's (the fee read-back).
     *
     * [targetHeight] is the height the next transaction is built for: pass the network's chain tip + 1, not the
     * wallet's last synced height, which can lie below the fee-reduction height (mainnet 3,590,000) while the
     * wallet catches up and would then read back the old price.
     *
     * Calling it before [setLegacyFeeOverride] freezes the override at `false` (see there).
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
