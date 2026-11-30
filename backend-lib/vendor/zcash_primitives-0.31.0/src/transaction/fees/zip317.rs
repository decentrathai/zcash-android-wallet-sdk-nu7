//! Types related to implementing a [`FeeRule`] provides [ZIP 317] fee calculation.
//!
//! [`FeeRule`]: crate::transaction::fees::FeeRule
//! [ZIP 317]: https//zips.z.cash/zip-0317
use alloc::vec::Vec;
use core::cmp::max;

use ::transparent::bundle::OutPoint;
use zcash_protocol::{
    consensus::{self, BlockHeight, NetworkType},
    value::{BalanceError, Zatoshis},
};

use crate::transaction::fees::transparent;

/// The standard [ZIP 317] marginal fee.
///
/// [ZIP 317]: https//zips.z.cash/zip-0317
pub const MARGINAL_FEE: Zatoshis = Zatoshis::const_from_u64(5_000);

/// ZChat (ZIP 2009 lower fee): the price of one logical action charged by [`FeeRule::standard`]
/// from the fee-reduction height on (see [`fee_reduction_height`]). [`MARGINAL_FEE`], the
/// marginal fee that [`FeeRule::marginal_fee`] reports and wallets use as their dust and
/// uneconomic-input threshold, is unchanged.
pub const REDUCED_MARGINAL_FEE: Zatoshis = Zatoshis::const_from_u64(1_000);

/// ZChat: the mainnet height from which [`FeeRule::standard`] charges [`REDUCED_MARGINAL_FEE`].
pub const MAINNET_FEE_REDUCTION_HEIGHT: u32 = 3_590_000;

/// ZChat: the testnet height from which [`FeeRule::standard`] charges [`REDUCED_MARGINAL_FEE`].
pub const TESTNET_FEE_REDUCTION_HEIGHT: u32 = 4_465_026;

/// ZChat: the height from which [`FeeRule::standard`] charges [`REDUCED_MARGINAL_FEE`] per
/// logical action on the network of `params`; `None` (never) on regtest.
pub fn fee_reduction_height<P: consensus::Parameters>(params: &P) -> Option<BlockHeight> {
    match params.network_type() {
        NetworkType::Main => Some(BlockHeight::from_u32(MAINNET_FEE_REDUCTION_HEIGHT)),
        NetworkType::Test => Some(BlockHeight::from_u32(TESTNET_FEE_REDUCTION_HEIGHT)),
        NetworkType::Regtest => None,
    }
}

/// ZChat: the process-wide legacy-fee override. `true` makes [`FeeRule::standard`] charge
/// [`MARGINAL_FEE`] per logical action at every height, as before ZIP 2009. It is stored once:
/// the first [`set_legacy_fee_override`] or the first fee computation of [`FeeRule::standard`]
/// (which reads it as `false` when nothing is set) freezes it.
#[cfg(feature = "std")]
static LEGACY_FEE_OVERRIDE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

/// ZChat: [`set_legacy_fee_override`] was asked for a value other than the one already stored.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LegacyFeeOverrideError {
    /// The value that is stored and stays in effect.
    pub stored: bool,
    /// The value that was refused.
    pub requested: bool,
}

impl core::fmt::Display for LegacyFeeOverrideError {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        write!(
            f,
            "The legacy fee override is already {}; it cannot be set to {}.",
            self.stored, self.requested
        )
    }
}

/// ZChat: sets the process-wide legacy-fee override (see [`legacy_fee_override`]).
///
/// Returns `Ok(())` when, after the call, the stored value equals `legacy`: on the first call
/// (which stores it), and on any later call with the same value (an app that creates a second
/// synchronizer sets it again). Returns an error, and changes nothing, when a different value is
/// stored, including the `false` that the first fee computation stores when nothing was set.
#[cfg(feature = "std")]
pub fn set_legacy_fee_override(legacy: bool) -> Result<(), LegacyFeeOverrideError> {
    let stored = *LEGACY_FEE_OVERRIDE.get_or_init(|| legacy);
    if stored == legacy {
        Ok(())
    } else {
        Err(LegacyFeeOverrideError {
            stored,
            requested: legacy,
        })
    }
}

/// ZChat: whether the legacy-fee override is in effect. The first read stores `false` when
/// nothing was set, which freezes the override for the life of the process.
pub fn legacy_fee_override() -> bool {
    #[cfg(feature = "std")]
    {
        *LEGACY_FEE_OVERRIDE.get_or_init(|| false)
    }
    #[cfg(not(feature = "std"))]
    {
        false
    }
}

/// The minimum number of logical actions that must be paid according to [ZIP 317].
///
/// [ZIP 317]: https//zips.z.cash/zip-0317
pub const GRACE_ACTIONS: usize = 2;

/// The standard size of a P2PKH input, in bytes, according to [ZIP 317].
///
/// [ZIP 317]: https//zips.z.cash/zip-0317
pub const P2PKH_STANDARD_INPUT_SIZE: usize = 150;

/// The standard size of a P2PKH output, in bytes, according to [ZIP 317].
///
/// [ZIP 317]: https//zips.z.cash/zip-0317
pub const P2PKH_STANDARD_OUTPUT_SIZE: usize = 34;

/// The consensus maximum size of a serialized transparent input: outpoint (36) +
/// CompactSize prefix for the scriptSig (at most 9) + scriptSig (at most
/// `MAX_SCRIPT_SIZE = 10_000`) + sequence (4). This is the safe upper bound for a
/// transparent input whose script size is unknown.
pub const MAX_TRANSPARENT_INPUT_SIZE: usize = 36 + 9 + 10_000 + 4;

/// The per-bundle overhead of a transparent bundle: two CompactSize vector-length
/// prefixes (one for `vin`, one for `vout`), at most 9 bytes each.
pub const TRANSPARENT_BUNDLE_OVERHEAD: usize = 18;

/// The fixed size of a Zcash transaction header: version (4) +
/// `consensus_branch_id` (4) + `lock_time` (4) + `expiry_height` (4). The constant
/// leaves room for future header fields.
pub const TX_HEADER_SIZE: usize = 32;

/// The minimum conventional fee computed from the standard [ZIP 317] constants. Equivalent to
/// `MARGINAL_FEE * GRACE_ACTIONS`.
///
/// [ZIP 317]: https//zips.z.cash/zip-0317
pub const MINIMUM_FEE: Zatoshis = Zatoshis::const_from_u64(10_000);

/// A [`FeeRule`] implementation that implements the [ZIP 317] fee rule.
///
/// This fee rule supports Ironwood, Orchard, Sapling, and (P2PKH only) transparent
/// inputs. Returns an error if a coin containing a non-P2PKH script is provided as an input.
///
/// This fee rule may slightly overestimate fees in case where the user is attempting
/// to spend a large number of transparent inputs. This is intentional and is relied
/// on for the correctness of transaction construction algorithms in the
/// `zcash_client_backend` crate.
///
/// [`FeeRule`]: crate::transaction::fees::FeeRule
/// [ZIP 317]: https//zips.z.cash/zip-0317
#[derive(Clone, Debug)]
pub struct FeeRule {
    marginal_fee: Zatoshis,
    // ZChat: true only for `standard()`, whose price per logical action drops to
    // `REDUCED_MARGINAL_FEE` from the fee-reduction height on (ZIP 2009). `marginal_fee` keeps
    // its value either way.
    zip2009: bool,
    grace_actions: usize,
    p2pkh_standard_input_size: usize,
    p2pkh_standard_output_size: usize,
}

impl FeeRule {
    /// Construct a new FeeRule using the standard [ZIP 317] constants.
    ///
    /// ZChat: from [`fee_reduction_height`] on, unless [`legacy_fee_override`] is set, this rule
    /// charges [`REDUCED_MARGINAL_FEE`] per logical action (ZIP 2009); [`Self::marginal_fee`]
    /// still returns [`MARGINAL_FEE`].
    ///
    /// [ZIP 317]: https//zips.z.cash/zip-0317
    pub fn standard() -> Self {
        Self {
            marginal_fee: MARGINAL_FEE,
            zip2009: true,
            grace_actions: GRACE_ACTIONS,
            p2pkh_standard_input_size: P2PKH_STANDARD_INPUT_SIZE,
            p2pkh_standard_output_size: P2PKH_STANDARD_OUTPUT_SIZE,
        }
    }

    /// Construct a new FeeRule instance with the specified parameter values.
    ///
    /// Using this fee rule with
    /// ```compile_fail
    /// marginal_fee < 5000 || grace_actions < 2
    ///     || p2pkh_standard_input_size > P2PKH_STANDARD_INPUT_SIZE
    ///     || p2pkh_standard_output_size > P2PKH_STANDARD_OUTPUT_SIZE
    /// ```
    /// violates ZIP 317, and might cause transactions built with it to fail.
    ///
    /// Returns `None` if either `p2pkh_standard_input_size` or `p2pkh_standard_output_size` are
    /// zero.
    #[cfg(feature = "non-standard-fees")]
    pub fn non_standard(
        marginal_fee: Zatoshis,
        grace_actions: usize,
        p2pkh_standard_input_size: usize,
        p2pkh_standard_output_size: usize,
    ) -> Option<Self> {
        if p2pkh_standard_input_size == 0 || p2pkh_standard_output_size == 0 {
            None
        } else {
            Some(Self {
                marginal_fee,
                zip2009: false,
                grace_actions,
                p2pkh_standard_input_size,
                p2pkh_standard_output_size,
            })
        }
    }

    /// Returns the ZIP 317 marginal fee.
    pub fn marginal_fee(&self) -> Zatoshis {
        self.marginal_fee
    }
    /// Returns the ZIP 317 number of grace actions
    pub fn grace_actions(&self) -> usize {
        self.grace_actions
    }
    /// Returns the ZIP 317 standard P2PKH input size
    pub fn p2pkh_standard_input_size(&self) -> usize {
        self.p2pkh_standard_input_size
    }
    /// Returns the ZIP 317 standard P2PKH output size
    pub fn p2pkh_standard_output_size(&self) -> usize {
        self.p2pkh_standard_output_size
    }
}

/// Errors that can occur in ZIP 317 fee computation
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FeeError {
    /// An overflow or underflow of amount computation occurred.
    Balance(BalanceError),
    /// Transparent inputs provided to the fee calculation included coins that pay to
    /// unknown P2SH redeem scripts.
    UnknownP2shInputs(Vec<OutPoint>),
}

impl From<BalanceError> for FeeError {
    fn from(err: BalanceError) -> Self {
        FeeError::Balance(err)
    }
}

impl core::fmt::Display for FeeError {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        match &self {
            FeeError::Balance(e) => write!(
                f,
                "A balance calculation violated amount validity bounds: {e}."
            ),
            FeeError::UnknownP2shInputs(_) => {
                write!(f, "Only P2PKH or known-P2SH inputs are supported.")
            }
        }
    }
}

impl super::FeeRule for FeeRule {
    type Error = FeeError;

    fn fee_required<P: consensus::Parameters>(
        &self,
        params: &P,
        target_height: BlockHeight,
        transparent_input_sizes: impl IntoIterator<Item = transparent::InputSize>,
        transparent_output_sizes: impl IntoIterator<Item = usize>,
        sapling_input_count: usize,
        sapling_output_count: usize,
        orchard_action_count: usize,
        ironwood_action_count: usize,
    ) -> Result<Zatoshis, Self::Error> {
        let mut t_in_total_size: usize = 0;
        let mut unknown_p2sh_outpoints = vec![];
        for sz in transparent_input_sizes.into_iter() {
            match sz {
                transparent::InputSize::Known(s) => {
                    t_in_total_size += s;
                }
                transparent::InputSize::Unknown(outpoint) => {
                    unknown_p2sh_outpoints.push(outpoint.clone());
                }
            }
        }

        if !unknown_p2sh_outpoints.is_empty() {
            return Err(FeeError::UnknownP2shInputs(unknown_p2sh_outpoints));
        }

        let t_out_total_size = transparent_output_sizes.into_iter().sum();

        let ceildiv = |num: usize, den: usize| num.div_ceil(den);

        let logical_actions = max(
            ceildiv(t_in_total_size, self.p2pkh_standard_input_size),
            ceildiv(t_out_total_size, self.p2pkh_standard_output_size),
        ) + max(sapling_input_count, sapling_output_count)
            + orchard_action_count
            + ironwood_action_count;

        // ZChat (ZIP 2009): only the price per action changes; `self.marginal_fee`, which
        // `marginal_fee()` reports as the dust threshold, does not.
        let per_action = if self.zip2009
            && !legacy_fee_override()
            && fee_reduction_height(params).is_some_and(|h| target_height >= h)
        {
            REDUCED_MARGINAL_FEE
        } else {
            self.marginal_fee
        };

        (per_action * max(self.grace_actions, logical_actions))
            .ok_or_else(|| BalanceError::Overflow.into())
    }
}

#[cfg(test)]
mod tests {
    use core::iter;

    use zcash_protocol::{consensus::BlockHeight, value::Zatoshis};

    use super::{FeeRule, MARGINAL_FEE};
    use crate::transaction::fees::{FeeRule as _, transparent::InputSize};

    fn fee_for(orchard_action_count: usize, ironwood_action_count: usize) -> Zatoshis {
        FeeRule::standard()
            .fee_required(
                &zcash_protocol::consensus::MAIN_NETWORK,
                BlockHeight::from_u32(1_000_000),
                iter::empty::<InputSize>(),
                iter::empty::<usize>(),
                0,
                0,
                orchard_action_count,
                ironwood_action_count,
            )
            .unwrap()
    }

    #[test]
    fn ironwood_actions_charged_marginal_fee() {
        // Five Ironwood actions exceed the grace allowance, so each is charged the
        // marginal fee.
        assert_eq!(fee_for(0, 5), (MARGINAL_FEE * 5usize).unwrap());
    }

    #[test]
    fn ironwood_actions_combine_with_orchard() {
        // Orchard and Ironwood actions are summed into the logical action count.
        assert_eq!(fee_for(2, 3), (MARGINAL_FEE * 5usize).unwrap());
    }
}
