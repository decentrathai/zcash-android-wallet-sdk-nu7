//! ZC-2629 (plan v3 D3, addendum E): `set_legacy_fee_override(false)` is idempotent (a wallet
//! reset creates a second Synchronizer that calls it again), and a later `true` is refused. Its
//! own test binary, because the override is process-wide.

use zcash_client_backend::fees::StandardFeeRule;
use zcash_primitives::transaction::fees::{
    FeeRule as _,
    transparent::InputSize,
    zip317::{legacy_fee_override, set_legacy_fee_override},
};
use zcash_protocol::consensus::{BlockHeight, MAIN_NETWORK};

#[test]
fn set_false_twice_is_ok() {
    assert_eq!(set_legacy_fee_override(false), Ok(()));
    assert_eq!(set_legacy_fee_override(false), Ok(()));
    assert!(set_legacy_fee_override(true).is_err());
    assert!(!legacy_fee_override());
    let fee = StandardFeeRule::Zip317
        .fee_required(
            &MAIN_NETWORK,
            BlockHeight::from_u32(3_600_000),
            std::iter::empty::<InputSize>(),
            std::iter::empty::<usize>(),
            0,
            0,
            2,
            0,
        )
        .unwrap();
    assert_eq!(u64::from(fee), 2_000);
}
