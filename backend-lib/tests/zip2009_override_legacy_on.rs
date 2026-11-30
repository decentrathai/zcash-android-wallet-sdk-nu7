//! ZC-2629 (plan v3 D3, addendum E): with the legacy-fee override set, the fee rule charges the
//! old 5,000 per action after the fee-reduction height too. Its own test binary: the override is a
//! process-wide `OnceLock`, and this binary stores `true` in it before any fee is computed.

use zcash_client_backend::fees::{StandardFeeRule, canonical_crossing_fee};
use zcash_primitives::transaction::fees::{
    FeeRule as _,
    transparent::InputSize,
    zip317::{legacy_fee_override, set_legacy_fee_override},
};
use zcash_protocol::consensus::{BlockHeight, MAIN_NETWORK};

fn fee(actions: usize) -> u64 {
    u64::from(
        StandardFeeRule::Zip317
            .fee_required(
                &MAIN_NETWORK,
                BlockHeight::from_u32(3_600_000),
                std::iter::empty::<InputSize>(),
                std::iter::empty::<usize>(),
                0,
                0,
                actions,
                0,
            )
            .unwrap(),
    )
}

#[test]
fn override_set_gives_5_000_per_action() {
    assert_eq!(set_legacy_fee_override(true), Ok(()));
    // A wallet reset creates a second Synchronizer, which sets the same value again.
    assert_eq!(set_legacy_fee_override(true), Ok(()));
    // A different value is refused once one is stored.
    assert!(set_legacy_fee_override(false).is_err());
    assert!(legacy_fee_override());

    assert_eq!(fee(1), 10_000);
    assert_eq!(fee(3), 15_000);
    assert_eq!(fee(5), 25_000);
    assert_eq!(
        u64::from(canonical_crossing_fee(&MAIN_NETWORK, BlockHeight::from_u32(3_600_000)).unwrap()),
        15_000
    );
    // Still refused after fees were computed.
    assert!(set_legacy_fee_override(false).is_err());
}
