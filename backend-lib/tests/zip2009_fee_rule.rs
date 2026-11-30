//! ZC-2629 (ZIP 2009 lower fee, plan v3 D1/D2): the ZIP 317 fee rule of the vendored
//! zcash_primitives 0.31.0 charges 1,000 zatoshis per logical action from the fee-reduction
//! height on (mainnet 3,590,000, testnet 4,465,026, regtest never) and 5,000 below it, while the
//! marginal fee that the wallet uses as its dust and uneconomic-input threshold stays 5,000.
//!
//! This test binary never touches the legacy-fee override, so it sees the default (off). Each
//! override state has its own binary (`zip2009_override_*.rs`), because the override is a
//! process-wide `OnceLock` that the first fee computation freezes.
//!
//! "Quote equals built fee": for every send shape ZChat uses, the fee the wallet's change
//! strategy quotes (`compute_balance`, as in a proposal) must be exactly the fee the transaction
//! builder charges for the same shape at the same target height (`Builder::build_for_pczt`
//! balances only when inputs = outputs + fee).

use std::convert::Infallible;

use rand::{rand_core::UnwrapErr, rngs::SysRng};
use transparent::{
    address::TransparentAddress,
    bundle::{OutPoint, TxOut},
    keys::{AccountPrivKey, NonHardenedChildIndex, TransparentKeyScope},
};
use zcash_client_backend::{
    data_api::{
        ChangeReceivers,
        anchor_retention::{AnchorRetentionInterval, PoolMigrationParams},
        testing::MockWalletDb,
        wallet::TargetHeight,
    },
    fees::{
        ChangeError, ChangeStrategy, DustAction, DustOutputPolicy, StandardFeeRule,
        TransactionBalance, canonical_crossing_fee, orchard as orchard_fees,
        sapling as sapling_fees, zip317::SingleOutputChangeStrategy, zip317::Zip317FeeRule as _,
    },
    keys::UnifiedSpendingKey,
};
use zcash_primitives::transaction::{
    builder::{BuildConfig, Builder, BundlePadding},
    fees::{FeeRule as _, transparent as transparent_fees, transparent::InputSize, zip317},
};
use zcash_protocol::{
    ShieldedPool,
    consensus::{BlockHeight, MAIN_NETWORK, NetworkType, NetworkUpgrade, Parameters, TEST_NETWORK},
    memo::MemoBytes,
    value::Zatoshis,
};

const MAINNET_REDUCTION: u32 = 3_590_000;
const TESTNET_REDUCTION: u32 = 4_465_026;
/// A mainnet target height of today (NU7 is active from 3,543,405).
const MAINNET_NOW: u32 = 3_600_000;

fn zat(v: u64) -> Zatoshis {
    Zatoshis::const_from_u64(v)
}

/// The fee of `actions` Orchard actions and nothing else, under the shipped rule.
fn fee_for_actions<P: Parameters>(params: &P, height: u32, actions: usize) -> u64 {
    u64::from(
        StandardFeeRule::Zip317
            .fee_required(
                params,
                BlockHeight::from_u32(height),
                std::iter::empty::<InputSize>(),
                std::iter::empty::<usize>(),
                0,
                0,
                actions,
                0,
            )
            .expect("a valid fee"),
    )
}

/// A regtest network with every upgrade through NU7 active from height 1.
#[derive(Clone, Copy)]
struct Regtest;

impl Parameters for Regtest {
    fn network_type(&self) -> NetworkType {
        NetworkType::Regtest
    }
    fn activation_height(&self, _nu: NetworkUpgrade) -> Option<BlockHeight> {
        Some(BlockHeight::from_u32(1))
    }
}

#[test]
fn mainnet_price_switches_at_3_590_000() {
    for actions in 1..=6usize {
        let paid = actions.max(2) as u64;
        assert_eq!(
            fee_for_actions(&MAIN_NETWORK, MAINNET_REDUCTION - 1, actions),
            5_000 * paid,
            "{actions} actions at 3,589,999"
        );
        assert_eq!(
            fee_for_actions(&MAIN_NETWORK, MAINNET_REDUCTION, actions),
            1_000 * paid,
            "{actions} actions at 3,590,000"
        );
        assert_eq!(
            fee_for_actions(&MAIN_NETWORK, 10_000_000, actions),
            1_000 * paid
        );
    }
    // The minimum (two grace actions) is 2,000 from the switch on.
    assert_eq!(fee_for_actions(&MAIN_NETWORK, MAINNET_REDUCTION, 0), 2_000);
    assert_eq!(fee_for_actions(&MAIN_NETWORK, MAINNET_REDUCTION, 1), 2_000);
    assert_eq!(
        fee_for_actions(&MAIN_NETWORK, MAINNET_REDUCTION - 1, 1),
        10_000
    );
}

#[test]
fn testnet_price_switches_at_4_465_026() {
    assert_eq!(
        fee_for_actions(&TEST_NETWORK, TESTNET_REDUCTION - 1, 3),
        15_000
    );
    assert_eq!(fee_for_actions(&TEST_NETWORK, TESTNET_REDUCTION, 3), 3_000);
    assert_eq!(fee_for_actions(&TEST_NETWORK, TESTNET_REDUCTION, 1), 2_000);
}

#[test]
fn regtest_never_switches() {
    assert_eq!(fee_for_actions(&Regtest, 1, 3), 15_000);
    assert_eq!(fee_for_actions(&Regtest, 10_000_000, 3), 15_000);
}

#[test]
fn the_primitives_rule_itself_switches_too() {
    // `StandardFeeRule::Zip317` delegates to `zip317::FeeRule::standard()`; both ship.
    let fee = zip317::FeeRule::standard()
        .fee_required(
            &MAIN_NETWORK,
            BlockHeight::from_u32(MAINNET_NOW),
            std::iter::empty::<InputSize>(),
            std::iter::empty::<usize>(),
            0,
            0,
            3,
            0,
        )
        .unwrap();
    assert_eq!(fee, zat(3_000));
}

#[test]
fn marginal_fee_and_constants_stay_at_5_000() {
    // The marginal fee is the wallet's dust and uneconomic-input threshold (D2): it does not move.
    assert_eq!(StandardFeeRule::Zip317.marginal_fee(), zat(5_000));
    assert_eq!(zip317::FeeRule::standard().marginal_fee(), zat(5_000));
    assert_eq!(StandardFeeRule::Zip317.grace_actions(), 2);
    assert_eq!(zip317::MARGINAL_FEE, zat(5_000));
    assert_eq!(zip317::MINIMUM_FEE, zat(10_000));
}

#[test]
fn canonical_crossing_fee_is_3_000_after_the_switch() {
    assert_eq!(
        canonical_crossing_fee(&MAIN_NETWORK, BlockHeight::from_u32(MAINNET_NOW)).unwrap(),
        zat(3_000)
    );
    assert_eq!(
        canonical_crossing_fee(&MAIN_NETWORK, BlockHeight::from_u32(MAINNET_REDUCTION - 1))
            .unwrap(),
        zat(15_000)
    );
}

#[test]
fn migration_send_max_costs_1_000_per_action() {
    // `migration_send_max` spends n Orchard notes (padded to at least 2 actions) into one Ironwood
    // output (padded to 2 actions): 1,000 x (max(n, 2) + 2).
    for n in 1..=6usize {
        let fee = StandardFeeRule::Zip317
            .fee_required(
                &MAIN_NETWORK,
                BlockHeight::from_u32(MAINNET_NOW),
                std::iter::empty::<InputSize>(),
                std::iter::empty::<usize>(),
                0,
                0,
                n.max(2),
                2,
            )
            .unwrap();
        assert_eq!(u64::from(fee), 1_000 * (n.max(2) as u64 + 2), "{n} notes");
    }
}

// ---- The change strategy (what a proposal quotes) -------------------------------------------

struct In {
    id: u32,
    value: Zatoshis,
}
impl orchard_fees::InputView<u32> for In {
    fn note_id(&self) -> &u32 {
        &self.id
    }
    fn value(&self) -> Zatoshis {
        self.value
    }
}

struct Out(Zatoshis);
impl orchard_fees::OutputView for Out {
    fn value(&self) -> Zatoshis {
        self.0
    }
}

#[derive(Debug)]
struct TIn {
    outpoint: OutPoint,
    coin: TxOut,
}
impl transparent_fees::InputView for TIn {
    fn outpoint(&self) -> &OutPoint {
        &self.outpoint
    }
    fn coin(&self) -> &TxOut {
        &self.coin
    }
}

fn change_receivers() -> ChangeReceivers {
    ChangeReceivers::from_uivk(
        &UnifiedSpendingKey::from_seed(&MAIN_NETWORK, &[0; 32], zip32::AccountId::ZERO)
            .unwrap()
            .to_unified_full_viewing_key()
            .to_unified_incoming_viewing_key(),
    )
}

/// Quotes a transaction at mainnet height `MAINNET_NOW` that spends Ironwood notes of the given
/// values and pays the given Ironwood outputs and transparent outputs, with Ironwood change.
fn quote(
    t_inputs: &[TIn],
    ironwood_inputs: &[u64],
    ironwood_outputs: &[u64],
    t_outputs: &[u64],
) -> Result<TransactionBalance, ChangeError<zip317::FeeError, u32>> {
    let strategy = SingleOutputChangeStrategy::<_, MockWalletDb>::new(
        StandardFeeRule::Zip317,
        None,
        ShieldedPool::Ironwood,
        // The policy the wallet ships (lib.rs `zchat_dust_output_policy`, pinned there by
        // `change_dust_threshold_is_explicitly_5_001`): change below 5,001 is refused (addendum K).
        DustOutputPolicy::new(DustAction::Reject, Some(zat(5_001))),
    );
    let inputs: Vec<In> = ironwood_inputs
        .iter()
        .enumerate()
        .map(|(i, v)| In {
            id: i as u32,
            value: zat(*v),
        })
        .collect();
    let outputs: Vec<Out> = ironwood_outputs.iter().map(|v| Out(zat(*v))).collect();
    let t_outs: Vec<TxOut> = t_outputs
        .iter()
        .map(|v| {
            TxOut::new(
                zat(*v),
                TransparentAddress::PublicKeyHash([7; 20]).script().into(),
            )
        })
        .collect();
    strategy.compute_balance::<_, u32>(
        &MAIN_NETWORK,
        TargetHeight::from(BlockHeight::from_u32(MAINNET_NOW)),
        BlockHeight::from_u32(MAINNET_NOW - 10),
        &PoolMigrationParams::new(
            zcash_protocol::zip318::BlockSpacing::UNIFORM,
            AnchorRetentionInterval::ZIP_318,
        ),
        t_inputs,
        &t_outs,
        &sapling_fees::EmptyBundleView,
        &orchard_fees::EmptyBundleView,
        &(
            ::orchard::bundle::BundleVersion::ironwood_v3(),
            &inputs[..],
            &outputs[..],
        ),
        None,
        &change_receivers(),
    )
}

#[test]
fn a_5_000_input_is_still_dust() {
    // An input worth no more than the marginal fee (5,000) that adds an action is uneconomic to
    // spend, as before: three spends make 3 actions where two would make 2.
    let result = quote(&[], &[50_000, 20_000, 5_000], &[1_000], &[]);
    assert!(
        matches!(&result, Err(ChangeError::DustInputs { ironwood, .. }) if ironwood == &vec![2]),
        "{result:?}"
    );
}

#[test]
fn change_below_5_000_is_refused() {
    // One input pays a 1,000 output and a 2-action fee (2,000 after the switch); change of 1,
    // 4,999 or exactly 5,000 is refused: input selection treats a note of 5,000 or less as
    // uneconomic, so such change could never be spent (plan addendum K).
    for change in [1u64, 4_999, 5_000] {
        let result = quote(&[], &[1_000 + 2_000 + change], &[1_000], &[]);
        assert!(
            matches!(result, Err(ChangeError::InsufficientFunds { .. })),
            "change {change}: {result:?}"
        );
    }
    // 5,001 of change is allowed.
    let ok = quote(&[], &[1_000 + 2_000 + 5_001], &[1_000], &[]).unwrap();
    assert_eq!(ok.fee_required(), zat(2_000));
}

// ---- The builder (what the transaction pays) -------------------------------------------------

fn ironwood_key() -> (::orchard::keys::FullViewingKey, ::orchard::Address) {
    let sk = ::orchard::keys::SpendingKey::from_bytes([7; 32]).unwrap();
    let fvk = ::orchard::keys::FullViewingKey::from(&sk);
    let addr = fvk.address_at(0u32, ::orchard::keys::Scope::External);
    (fvk, addr)
}

/// An Ironwood (V3) note of `value` and a Merkle path for it; every note made here shares the
/// same path, so `anchor()` is the anchor of each of them only if they are the same note. The
/// builder does not check nullifier uniqueness, so a shape with n inputs spends this note n times.
fn ironwood_note(
    value: u64,
) -> (
    ::orchard::Note,
    ::orchard::tree::MerklePath,
    ::orchard::Anchor,
) {
    let (_, recipient) = ironwood_key();
    let rho = ::orchard::note::Rho::from_bytes(&[1; 32]).unwrap();
    let rseed = (0u8..=255)
        .find_map(|b| ::orchard::note::RandomSeed::from_bytes([b; 32], &rho).into_option())
        .unwrap();
    let note = ::orchard::Note::from_parts(
        recipient,
        ::orchard::value::NoteValue::from_raw(value),
        rho,
        rseed,
        ::orchard::note::NoteVersion::V3,
    )
    .unwrap();
    let zero = ::orchard::tree::MerkleHashOrchard::from_bytes(&[0; 32]).unwrap();
    let path = ::orchard::tree::MerklePath::from_parts(0, [zero; 32]);
    let anchor = path.root(::orchard::note::ExtractedNoteCommitment::from(
        note.commitment(),
    ));
    (note, path, anchor)
}

/// The P2PKH public key the transparent inputs below pay to (a secp256k1 key; the crate is not a
/// direct dependency, so the type is only ever inferred).
macro_rules! t_pubkey {
    () => {
        AccountPrivKey::from_seed(&MAIN_NETWORK, &[9; 32], zip32::AccountId::ZERO)
            .unwrap()
            .to_account_pubkey()
            .derive_address_pubkey(TransparentKeyScope::EXTERNAL, NonHardenedChildIndex::ZERO)
            .unwrap()
    };
}

/// Builds (as a PCZT, no proofs) a mainnet transaction at `MAINNET_NOW` with `n_spends` Ironwood
/// spends of `spend_value` each, the given Ironwood outputs, transparent outputs and transparent
/// P2PKH inputs. Returns the fee the builder charges, after checking that the inputs exactly
/// cover the outputs plus that fee (the builder refuses any other balance).
fn built_fee(
    n_spends: usize,
    spend_value: u64,
    t_inputs: &[u64],
    ironwood_outputs: &[u64],
    t_outputs: &[u64],
) -> Result<u64, String> {
    let (fvk, recipient) = ironwood_key();
    let (note, path, anchor) = ironwood_note(spend_value);
    let mut builder = Builder::new(
        MAIN_NETWORK,
        BlockHeight::from_u32(MAINNET_NOW),
        BuildConfig::Standard {
            sapling_anchor: None,
            orchard_anchor: None,
            ironwood_anchor: if n_spends > 0 || !ironwood_outputs.is_empty() {
                Some(anchor)
            } else {
                None
            },
            orchard_padding: BundlePadding::DEFAULT,
            ironwood_padding: BundlePadding::DEFAULT,
        },
    );
    for _ in 0..n_spends {
        builder
            .add_ironwood_spend::<Infallible>(fvk.clone(), note, path.clone())
            .map_err(|e| format!("spend: {e:?}"))?;
    }
    let pk = t_pubkey!();
    for (i, v) in t_inputs.iter().enumerate() {
        let coin = TxOut::new(
            zat(*v),
            TransparentAddress::from_pubkey(&pk).script().into(),
        );
        builder
            .add_transparent_p2pkh_input(pk, OutPoint::new([i as u8; 32], 0), coin)
            .map_err(|e| format!("t input: {e:?}"))?;
    }
    for v in ironwood_outputs {
        builder
            .add_ironwood_output::<Infallible>(None, recipient, zat(*v), MemoBytes::empty())
            .map_err(|e| format!("output: {e:?}"))?;
    }
    for v in t_outputs {
        builder
            .add_transparent_output(&TransparentAddress::PublicKeyHash([7; 20]), zat(*v))
            .map_err(|e| format!("t output: {e:?}"))?;
    }
    let fee = u64::from(
        builder
            .get_fee(&StandardFeeRule::Zip317)
            .map_err(|e| format!("fee: {e:?}"))?,
    );
    builder
        .build_for_pczt(UnwrapErr(SysRng), &StandardFeeRule::Zip317)
        .map_err(|e| format!("build: {e:?}"))?;
    Ok(fee)
}

/// Quotes the shape, then builds it with exactly the quoted fee, and checks both fees are
/// `expected`. Change is folded into the outputs: the quote's change output is added to the
/// built transaction as one more Ironwood output.
fn assert_quote_equals_built(
    what: &str,
    spend_value: u64,
    n_spends: usize,
    ironwood_outputs: &[u64],
    t_outputs: &[u64],
    expected: u64,
) {
    let balance = quote(
        &[],
        &vec![spend_value; n_spends],
        ironwood_outputs,
        t_outputs,
    )
    .unwrap_or_else(|e| panic!("{what}: quote failed: {e:?}"));
    let quoted = u64::from(balance.fee_required());
    let mut built_outputs = ironwood_outputs.to_vec();
    for change in balance.proposed_change() {
        built_outputs.push(u64::from(change.value()));
    }
    let built = built_fee(n_spends, spend_value, &[], &built_outputs, t_outputs)
        .unwrap_or_else(|e| panic!("{what}: build failed: {e}"));
    assert_eq!(quoted, built, "{what}: quote {quoted} vs built {built}");
    assert_eq!(quoted, expected, "{what}");
}

#[test]
fn quote_equals_built_fee_for_chat_messages() {
    // Plan v3 §2: a message carries 1,000 per chunk plus the 1,000 platform fee, with change.
    // 1 chunk: 2 outputs + change = 3 actions; 2 chunks: 4; 3 chunks: 5.
    assert_quote_equals_built("1 chunk", 100_000, 1, &[1_000, 1_000], &[], 3_000);
    assert_quote_equals_built("2 chunks", 100_000, 1, &[1_000, 1_000, 1_000], &[], 4_000);
    assert_quote_equals_built(
        "3 chunks",
        100_000,
        1,
        &[1_000, 1_000, 1_000, 1_000],
        &[],
        5_000,
    );
}

#[test]
fn quote_equals_built_fee_for_send_max_of_four_notes() {
    // Four 10,000 notes, everything to one recipient, no change.
    // Shielded recipient: 4 actions = 4,000.
    let built = built_fee(4, 10_000, &[], &[36_000], &[]).unwrap();
    assert_eq!(built, 4_000);
    let quoted = quote(&[], &[10_000; 4], &[36_000], &[]).unwrap();
    assert_eq!(u64::from(quoted.fee_required()), 4_000);
    // The single-output strategy may add a zero-valued change output: nothing is left over.
    assert!(
        quoted
            .proposed_change()
            .iter()
            .all(|c| c.value() == Zatoshis::ZERO)
    );
    // Transparent recipient: 4 Ironwood actions + 1 transparent output = 5,000.
    let built = built_fee(4, 10_000, &[], &[], &[35_000]).unwrap();
    assert_eq!(built, 5_000);
    let quoted = quote(&[], &[10_000; 4], &[], &[35_000]).unwrap();
    assert_eq!(u64::from(quoted.fee_required()), 5_000);
    // The single-output strategy may add a zero-valued change output: nothing is left over.
    assert!(
        quoted
            .proposed_change()
            .iter()
            .all(|c| c.value() == Zatoshis::ZERO)
    );
}

#[test]
fn quote_equals_built_fee_for_tex_legs() {
    // Leg 1: an Ironwood note pays the ephemeral transparent output, with Ironwood change:
    // 1 transparent output + 2 Ironwood actions = 3,000.
    assert_quote_equals_built("TEX leg 1", 100_000, 1, &[], &[8_000], 3_000);
    // Leg 2: the ephemeral P2PKH coin pays the TEX recipient: 1 transparent action, 2 with the
    // grace minimum = 2,000.
    let pk = t_pubkey!();
    let t_in = [TIn {
        outpoint: OutPoint::new([1; 32], 0),
        coin: TxOut::new(
            zat(8_000),
            TransparentAddress::from_pubkey(&pk).script().into(),
        ),
    }];
    let quoted = quote(&t_in, &[], &[], &[6_000]).unwrap();
    assert_eq!(u64::from(quoted.fee_required()), 2_000);
    assert!(quoted.proposed_change().is_empty());
    assert_eq!(built_fee(0, 0, &[8_000], &[], &[6_000]).unwrap(), 2_000);
}

#[test]
fn keystone_pczt_of_one_note_pays_2_000() {
    // The Keystone flow builds a PCZT; one note to one recipient with change is 2 actions.
    assert_quote_equals_built("Keystone PCZT", 50_000, 1, &[10_000], &[], 2_000);
}

#[test]
fn the_builder_refuses_the_old_price_after_the_switch() {
    // A transaction balanced for 5,000 per action does not build: the builder charges 3,000 and
    // asks for 12,000 of change back, so an old quote can never be paid silently.
    let err = built_fee(1, 18_000, &[], &[1_000, 1_000, 1_000], &[]).unwrap_err();
    assert!(err.contains("ChangeRequired"), "{err}");
}
