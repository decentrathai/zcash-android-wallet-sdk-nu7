package cash.z.ecc.android.sdk.internal.jni

/**
 * ZChat (ZIP 2009 lower fee): the native ZIP 317 fee rule of this build charges 1,000 zatoshis per logical action
 * from the fee-reduction height on (mainnet 3,590,000, testnet 4,465,026) and 5,000 below it.
 *
 * The native library must be loaded, see [RustBackend.loadLibrary].
 */
object RustFeeRule {
    /**
     * Sets the process-wide legacy-fee override: `true` makes the rule charge 5,000 per logical action at every
     * height. The value is stored once, by the first call or by the first fee computation (which stores `false`).
     *
     * @return `true` when the stored value now equals [legacy]; `false` when another value was already stored, in
     * which case nothing changed.
     */
    @JvmStatic
    external fun setLegacyFeeOverride(legacy: Boolean): Boolean

    /**
     * Returns the fee in zatoshis that the rule charges for [logicalActions] logical actions at [targetHeight] on
     * the network [networkId] (0 testnet, 1 mainnet). Throws for a negative count, an invalid height or network.
     * [targetHeight] is the height of the next transaction (network tip + 1). Like any fee computation, the first
     * call freezes the legacy override at `false` if [setLegacyFeeOverride] was not called before.
     */
    @JvmStatic
    external fun conventionalFee(
        networkId: Int,
        logicalActions: Int,
        targetHeight: Long
    ): Long
}
