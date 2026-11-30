//! ZC-2629 (plan v3 D3, addendum E): the first fee computation freezes the legacy-fee override
//! at its default (off). Setting `true` afterwards is an error and changes nothing; setting the
//! frozen value (`false`) is Ok. Its own test binary, because the override is process-wide.

use zcash_client_backend::fees::StandardFeeRule;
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
fn read_then_set_true_fails() {
    // The first read freezes the default.
    assert_eq!(fee(3), 3_000);
    assert!(set_legacy_fee_override(true).is_err());
    assert!(!legacy_fee_override());
    assert_eq!(fee(3), 3_000);
    // The value that is stored may be set again.
    assert_eq!(set_legacy_fee_override(false), Ok(()));
    assert_eq!(fee(3), 3_000);
}
