//! ZC-4068: NU8 (ZIP 280). Branch ID 0x42E13092, mainnet activation 3,685,000, testnet 4,726,000.
//!
//! These tests use only `u32` branch values and APIs that exist without NU8, so they compile on a
//! tree that does not know NU8 and fail there: before NU8 every height maps to NU7, a transaction
//! built at the activation height carries the NU7 branch, and a transaction whose header names
//! 0x42E13092 cannot be read (which is what makes memos of NU8-branch transactions invisible).

use pczt::roles::{
    creator::Creator, io_finalizer::IoFinalizer, signer::Signer, spend_finalizer::SpendFinalizer,
    tx_extractor::TransactionExtractor,
};
use crate::rng::OsRng;
use transparent::{
    address::TransparentAddress,
    builder::TransparentSigningSet,
    bundle::{OutPoint, TxOut},
    keys::{AccountPrivKey, IncomingViewingKey, NonHardenedChildIndex},
};
use zcash_primitives::transaction::{
    Transaction, TxVersion,
    builder::{BuildConfig, Builder, BundlePadding},
    fees::zip317::FeeRule,
};
use zcash_protocol::{
    consensus::{BlockHeight, BranchId, MainNetwork, NetworkUpgrade, Parameters, TestNetwork},
    value::Zatoshis,
};
use zip32::AccountId;

/// The NU8 consensus branch ID ([ZIP 280]).
///
/// [ZIP 280]: https://zips.z.cash/zip-0280
const NU8: u32 = 0x42e1_3092;
/// The NU7 consensus branch ID ([ZIP 259]).
const NU7: u32 = 0x7719_0ad9;
const TESTNET_NU8: u32 = 4_726_000;
const MAINNET_NU8: u32 = 3_685_000;
/// The default expiry delta from NU7 on (ZIP 218): 120 blocks. NU8 keeps it.
const NU7_EXPIRY_DELTA: u32 = 120;

fn branch<P: Parameters>(params: &P, height: u32) -> u32 {
    u32::from(BranchId::for_height(params, BlockHeight::from_u32(height)))
}

/// What `branchIdForHeight` (and so every send and the server check) uses at H-1, H and H+1.
#[test]
fn branch_ids_around_nu8_on_both_networks() {
    for (name, h, got) in [
        ("test", TESTNET_NU8, [
            branch(&TestNetwork, TESTNET_NU8 - 1),
            branch(&TestNetwork, TESTNET_NU8),
            branch(&TestNetwork, TESTNET_NU8 + 1),
        ]),
        ("main", MAINNET_NU8, [
            branch(&MainNetwork, MAINNET_NU8 - 1),
            branch(&MainNetwork, MAINNET_NU8),
            branch(&MainNetwork, MAINNET_NU8 + 1),
        ]),
    ] {
        assert_eq!(got, [NU7, NU8, NU8], "{name}net around {h}");
    }
    // The JNI entry point maps network ids 0 (test) and 1 (main) the same way.
    for (id, h) in [(0u32, TESTNET_NU8), (1, MAINNET_NU8)] {
        let network = crate::parse_network(id).unwrap();
        assert_eq!(branch(&network, h - 1), NU7);
        assert_eq!(branch(&network, h), NU8);
    }
}

/// The NU8 branch ID parses and round-trips, so `Transaction::read` accepts NU8 headers.
#[test]
fn nu8_branch_id_parses() {
    let parsed = BranchId::try_from(NU8).expect("0x42E13092 is a known branch ID");
    assert_eq!(u32::from(parsed), NU8);
    assert!(parsed.network_upgrade().is_some());
}

/// Builds, signs and extracts a transparent-only transaction at `height` on testnet through the
/// PCZT roles, returning the extracted transaction.
fn signed_tx_at(height: u32) -> Transaction {
    let builder_height = BlockHeight::from_u32(height);
    let mut builder = Builder::new(
        TestNetwork,
        builder_height,
        BuildConfig::Standard {
            sapling_anchor: None,
            orchard_anchor: None,
            ironwood_anchor: None,
            orchard_padding: BundlePadding::DEFAULT,
            ironwood_padding: BundlePadding::DEFAULT,
        },
    );
    let mut signing_set = TransparentSigningSet::new();
    let tsk = AccountPrivKey::from_seed(&TestNetwork, &[7u8; 32], AccountId::ZERO).unwrap();
    let sk = tsk
        .derive_external_secret_key(NonHardenedChildIndex::ZERO)
        .unwrap();
    let pubkey = signing_set.add_key(sk);
    let coin = TxOut::new(
        Zatoshis::const_from_u64(50_000),
        tsk.to_account_pubkey()
            .derive_external_ivk()
            .unwrap()
            .derive_address(NonHardenedChildIndex::ZERO)
            .unwrap()
            .script()
            .into(),
    );
    builder
        .add_transparent_p2pkh_input(pubkey, OutPoint::new([1u8; 32], 0), coin)
        .unwrap();
    let fee = fee_of(&builder);
    builder
        .add_transparent_output(
            &TransparentAddress::PublicKeyHash([0; 20]),
            Zatoshis::from_u64(50_000 - fee).unwrap(),
        )
        .unwrap();
    let res = builder
        .build_for_pczt(OsRng, &FeeRule::standard())
        .expect("a transparent-only transaction builds");
    let pczt = Creator::build_from_parts(res.pczt_parts).expect("the creator accepts the branch");
    let pczt = IoFinalizer::new(pczt).finalize_io(OsRng).unwrap();
    let mut signer = Signer::new(pczt).unwrap();
    signer.sign_transparent(0, &sk).unwrap();
    let pczt = SpendFinalizer::new(signer.finish())
        .finalize_spends()
        .unwrap();
    TransactionExtractor::new(pczt).extract(OsRng).unwrap()
}

/// A transaction built for the NU8 activation height is a v6 transaction that commits to
/// (and is signed under) 0x42E13092, expires 120 blocks later, and reads back unchanged.
#[test]
fn tx_built_at_nu8_signs_with_the_nu8_branch() {
    for height in [TESTNET_NU8, TESTNET_NU8 + 1] {
        let tx = signed_tx_at(height);
        assert_eq!(tx.version(), TxVersion::V6);
        assert_eq!(u32::from(tx.consensus_branch_id()), NU8, "height {height}");
        assert_eq!(
            u32::from(tx.expiry_height()),
            height + NU7_EXPIRY_DELTA,
            "height {height}"
        );
        let mut bytes = vec![];
        tx.write(&mut bytes).unwrap();
        let read = Transaction::read(
            &bytes[..],
            BranchId::for_height(&TestNetwork, BlockHeight::from_u32(height)),
        )
        .expect("an NU8 transaction reads back");
        assert_eq!(read.txid(), tx.txid());
        assert_eq!(u32::from(read.consensus_branch_id()), NU8);
    }
    // One block before activation the same build is still NU7.
    let before = signed_tx_at(TESTNET_NU8 - 1);
    assert_eq!(u32::from(before.consensus_branch_id()), NU7);
}

/// A v5 or v6 transaction whose header names the NU8 branch (what an updated wallet sends after
/// activation) is readable, so the memos it carries can be decrypted.
#[test]
fn tx_with_nu8_branch_in_its_header_is_readable() {
    let tx = signed_tx_at(TESTNET_NU8 - 1);
    let mut bytes = vec![];
    tx.write(&mut bytes).unwrap();
    // v5/v6 header: header (4), nVersionGroupId (4), nConsensusBranchId (4, little-endian).
    assert_eq!(&bytes[8..12], &NU7.to_le_bytes());
    bytes[8..12].copy_from_slice(&NU8.to_le_bytes());
    let read = Transaction::read(
        &bytes[..],
        BranchId::for_height(&TestNetwork, BlockHeight::from_u32(TESTNET_NU8)),
    )
    .expect("a transaction with the NU8 branch in its header reads");
    assert_eq!(u32::from(read.consensus_branch_id()), NU8);
}

/// Both networks report an NU8 activation height through `Parameters`.
#[test]
fn nu8_activation_heights() {
    let nu8 = BranchId::try_from(NU8)
        .ok()
        .and_then(|b| b.network_upgrade())
        .expect("NU8 is a known upgrade");
    assert_ne!(nu8, NetworkUpgrade::Nu7);
    assert_eq!(
        TestNetwork.activation_height(nu8),
        Some(BlockHeight::from_u32(TESTNET_NU8))
    );
    assert_eq!(
        MainNetwork.activation_height(nu8),
        Some(BlockHeight::from_u32(MAINNET_NU8))
    );
}

/// Builds (for a PCZT) a transaction at `height` on testnet that pays 10,000 zatoshis into a
/// Sapling address from a transparent coin, and returns the builder's error, if any, as text.
fn sapling_deposit_error_at(height: u32) -> Option<String> {
    let mut builder = Builder::new(
        TestNetwork,
        BlockHeight::from_u32(height),
        BuildConfig::Standard {
            sapling_anchor: Some(sapling::Anchor::empty_tree()),
            orchard_anchor: None,
            ironwood_anchor: None,
            orchard_padding: BundlePadding::DEFAULT,
            ironwood_padding: BundlePadding::DEFAULT,
        },
    );
    let mut signing_set = TransparentSigningSet::new();
    let tsk = AccountPrivKey::from_seed(&TestNetwork, &[7u8; 32], AccountId::ZERO).unwrap();
    let sk = tsk
        .derive_external_secret_key(NonHardenedChildIndex::ZERO)
        .unwrap();
    let pubkey = signing_set.add_key(sk);
    let coin = TxOut::new(
        Zatoshis::const_from_u64(50_000),
        tsk.to_account_pubkey()
            .derive_external_ivk()
            .unwrap()
            .derive_address(NonHardenedChildIndex::ZERO)
            .unwrap()
            .script()
            .into(),
    );
    builder
        .add_transparent_p2pkh_input(pubkey, OutPoint::new([2u8; 32], 0), coin)
        .unwrap();
    let (_, to) = sapling::zip32::ExtendedSpendingKey::master(&[9u8; 32])
        .expect("a Sapling master key")
        .default_address();
    builder
        .add_sapling_output::<core::convert::Infallible>(
            None,
            to,
            Zatoshis::const_from_u64(10_000),
            zcash_protocol::memo::MemoBytes::empty(),
        )
        .unwrap();
    let fee = fee_of(&builder);
    builder
        .add_transparent_output(
            &TransparentAddress::PublicKeyHash([0; 20]),
            Zatoshis::from_u64(40_000 - fee).unwrap(),
        )
        .unwrap();
    builder
        .build_for_pczt(OsRng, &FeeRule::standard())
        .err()
        .map(|e| format!("{e:?}"))
}

/// ZIP 219 (activated by NU8): the Sapling value balance must not be negative, so a payment into
/// Sapling funded from another pool is invalid from NU8 on. The builder refuses to build it
/// rather than sign a transaction every node rejects; one block earlier it still builds.
#[test]
fn sapling_deposit_is_refused_from_nu8() {
    assert_eq!(sapling_deposit_error_at(TESTNET_NU8 - 1), None);
    for height in [TESTNET_NU8, TESTNET_NU8 + 1] {
        let err = sapling_deposit_error_at(height).expect("refused from NU8");
        assert!(err.contains("SaplingPoolDeposit"), "height {height}: {err}");
    }
}

// ---------------------------------------------------------------------------------------------
// Test additions after the Fable and GPT reviews of the .7 fork (in .30 they are part of the RED
// commit; amounts follow the builder's fee, so they hold under the ZIP 317 fee of .3 as under ZIP 2009): what NU8 must NOT refuse, on both build paths and both networks; the
// Ironwood and PCZT anchor arms at the activation height; the versions NU8 accepts; and a fixture
// writer for the independent digest check against upstream zcash_primitives 0.32.0.

use incrementalmerkletree::{frontier::CommitmentTree, witness::IncrementalWitness};
use sapling::prover::mock::{MockOutputProver, MockSpendProver};
use zcash_protocol::{memo::MemoBytes, value::ZatBalance};

type Infallible = core::convert::Infallible;

/// Both networks at their NU8 activation height.
fn nu8_heights() -> [(&'static str, Net, u32); 2] {
    [
        ("test", Net::Test, TESTNET_NU8),
        ("main", Net::Main, MAINNET_NU8),
    ]
}

#[derive(Clone, Copy, Debug)]
enum Net {
    Test,
    Main,
}

/// Runs `f` with the network's `Parameters` value.
macro_rules! with_net {
    ($net:expr, |$p:ident| $body:expr) => {
        match $net {
            Net::Test => {
                let $p = TestNetwork;
                $body
            }
            Net::Main => {
                let $p = MainNetwork;
                $body
            }
        }
    };
}

fn standard_config(
    sapling_anchor: Option<sapling::Anchor>,
    orchard_anchor: orchard::Anchor,
) -> BuildConfig {
    BuildConfig::Standard {
        sapling_anchor,
        orchard_anchor: Some(orchard_anchor),
        ironwood_anchor: Some(orchard::Anchor::empty_tree()),
        orchard_padding: BundlePadding::DEFAULT,
        ironwood_padding: BundlePadding::DEFAULT,
    }
}

/// Adds a 50,000-zatoshi transparent coin (outpoint `[tag; 32]`:0) as an input, and returns the
/// signing set that holds its key.
fn add_transparent_coin<P: Parameters>(builder: &mut Builder<P, ()>, params: &P, tag: u8) -> TransparentSigningSet {
    let mut signing_set = TransparentSigningSet::new();
    let tsk = AccountPrivKey::from_seed(params, &[7u8; 32], AccountId::ZERO).unwrap();
    let sk = tsk
        .derive_external_secret_key(NonHardenedChildIndex::ZERO)
        .unwrap();
    let pubkey = signing_set.add_key(sk);
    let coin = TxOut::new(
        Zatoshis::const_from_u64(50_000),
        tsk.to_account_pubkey()
            .derive_external_ivk()
            .unwrap()
            .derive_address(NonHardenedChildIndex::ZERO)
            .unwrap()
            .script()
            .into(),
    );
    builder
        .add_transparent_p2pkh_input(pubkey, OutPoint::new([tag; 32], 0), coin)
        .unwrap();
    signing_set
}

/// The Sapling value balance a build leaves: negative (a deposit, refused from NU8), zero, or
/// positive (spend to Sapling with Sapling change; the balance is the fee).
#[derive(Clone, Copy, Debug)]
enum SaplingShape {
    /// 50,000 transparent in; 10,000 to Sapling, the rest less the fee back to transparent:
    /// balance -10,000.
    Deposit,
    /// Sapling spend of 50,000 to a Sapling output of 50,000 (balance exactly 0); the fee comes
    /// from a transparent coin (50,000 in, 50,000 less the fee out).
    BalanceExactlyZero,
    /// Sapling spend of 50,000 to another Sapling address (20,000) with Sapling change (30,000
    /// less the fee): balance = the fee.
    SpendToSaplingWithChange,
}

/// A builder at `height` holding `shape`, its transparent signing set, the Sapling key that
/// spends, and the Sapling value balance the shape leaves.
fn sapling_builder<P: Parameters + Copy>(
    params: P,
    height: u32,
    shape: SaplingShape,
) -> (
    Builder<P, ()>,
    TransparentSigningSet,
    sapling::zip32::ExtendedSpendingKey,
    i64,
) {
    let extsk = sapling::zip32::ExtendedSpendingKey::master(&[9u8; 32]).expect("a Sapling key");
    let dfvk = extsk.to_diversifiable_full_viewing_key();
    let (_, own) = extsk.default_address();
    let note = own.create_note(
        sapling::value::NoteValue::from_raw(50_000),
        sapling::Rseed::AfterZip212([11u8; 32]),
    );
    let mut tree = CommitmentTree::<sapling::Node, 32>::empty();
    tree.append(sapling::Node::from_cmu(&note.cmu())).unwrap();
    let witness = IncrementalWitness::from_tree(tree).expect("a non-empty tree");
    let anchor: sapling::Anchor = witness.root().into();
    let path = witness.path().expect("a path");
    let (_, other) = sapling::zip32::ExtendedSpendingKey::master(&[10u8; 32])
        .expect("a Sapling key")
        .default_address();

    let mut builder = Builder::new(
        params,
        BlockHeight::from_u32(height),
        standard_config(Some(anchor), orchard::Anchor::empty_tree()),
    );
    let mut signing_set = TransparentSigningSet::new();
    let sapling_out = |builder: &mut Builder<P, ()>, ovk, to, v: u64| {
        builder
            .add_sapling_output::<Infallible>(ovk, to, Zatoshis::const_from_u64(v), MemoBytes::empty())
            .unwrap()
    };
    let t_out = |builder: &mut Builder<P, ()>, v: u64| {
        builder
            .add_transparent_output(
                &TransparentAddress::PublicKeyHash([0; 20]),
                Zatoshis::const_from_u64(v),
            )
            .unwrap()
    };
    let expected = match shape {
        SaplingShape::Deposit => {
            signing_set = add_transparent_coin(&mut builder, &params, 2);
            sapling_out(&mut builder, None, other, 10_000);
            let fee = fee_of(&builder);
            t_out(&mut builder, 40_000 - fee);
            -10_000
        }
        SaplingShape::BalanceExactlyZero => {
            builder
                .add_sapling_spend::<Infallible>(dfvk.fvk().clone(), note, path)
                .unwrap();
            sapling_out(&mut builder, None, other, 50_000);
            signing_set = add_transparent_coin(&mut builder, &params, 3);
            let fee = fee_of(&builder);
            t_out(&mut builder, 50_000 - fee);
            0
        }
        SaplingShape::SpendToSaplingWithChange => {
            builder
                .add_sapling_spend::<Infallible>(dfvk.fvk().clone(), note.clone(), path.clone())
                .unwrap();
            sapling_out(&mut builder, None, other, 20_000);
            // The fee of this shape, from a probe with the change output in place.
            let mut probe = Builder::new(
                params,
                BlockHeight::from_u32(height),
                standard_config(Some(anchor), orchard::Anchor::empty_tree()),
            );
            probe
                .add_sapling_spend::<Infallible>(dfvk.fvk().clone(), note, path)
                .unwrap();
            sapling_out(&mut probe, None, other, 20_000);
            sapling_out(&mut probe, None, own, 1);
            let fee = fee_of(&probe);
            sapling_out(&mut builder, Some(dfvk.fvk().ovk), own, 30_000 - fee);
            fee as i64
        }
    };
    (builder, signing_set, extsk, expected)
}

/// The fee the builder holds so far (a transparent change output for a single transparent input,
/// added after this, does not change it).
fn fee_of<P: Parameters, U>(builder: &Builder<P, U>) -> u64 {
    u64::from(builder.get_fee(&FeeRule::standard()).expect("a fee"))
}

fn build_with_mocks<P: Parameters>(
    builder: Builder<P, ()>,
    signing_set: &TransparentSigningSet,
    sapling_extsks: &[sapling::zip32::ExtendedSpendingKey],
    orchard_saks: &[orchard::keys::SpendAuthorizingKey],
) -> Result<Transaction, String> {
    builder
        .build(
            signing_set,
            sapling_extsks,
            orchard_saks,
            OsRng,
            &MockSpendProver,
            &MockOutputProver,
            &FeeRule::standard(),
        )
        .map(|res| res.transaction().clone())
        .map_err(|e| format!("{e:?}"))
}

/// ZIP 219 through BOTH build paths, on both networks, one block before NU8, at NU8 and after:
/// a negative Sapling value balance is refused from NU8 (and builds before it); a balance of
/// exactly 0 and a positive one (Sapling to Sapling with Sapling change) always build.
#[test]
fn zip219_on_both_build_paths_and_both_networks() {
    for (name, net, h) in nu8_heights() {
        for height in [h - 1, h, h + 1] {
            for shape in [
                SaplingShape::Deposit,
                SaplingShape::BalanceExactlyZero,
                SaplingShape::SpendToSaplingWithChange,
            ] {
                let refused = matches!(shape, SaplingShape::Deposit) && height >= h;
                let what = format!("{name}net {height} {shape:?}");
                with_net!(net, |params| {
                    let (builder, signing_set, extsk, expected) =
                        sapling_builder(params, height, shape);
                    match build_with_mocks(builder, &signing_set, &[extsk], &[]) {
                        Ok(tx) => {
                            assert!(!refused, "{what}: build must refuse");
                            let want = if height >= h { NU8 } else { NU7 };
                            assert_eq!(u32::from(tx.consensus_branch_id()), want, "{what}");
                            assert_eq!(
                                tx.sapling_value_balance(),
                                ZatBalance::const_from_i64(expected),
                                "{what}"
                            );
                        }
                        Err(e) => {
                            assert!(refused, "{what}: build: {e}");
                            assert!(e.contains("SaplingPoolDeposit"), "{what}: {e}");
                        }
                    }
                    let (builder, _, _, _) = sapling_builder(params, height, shape);
                    match builder.build_for_pczt(OsRng, &FeeRule::standard()) {
                        Ok(res) => {
                            assert!(!refused, "{what}: build_for_pczt must refuse");
                            Creator::build_from_parts(res.pczt_parts).expect("the creator accepts");
                        }
                        Err(e) => {
                            assert!(refused, "{what}: build_for_pczt: {e:?}");
                            assert!(format!("{e:?}").contains("SaplingPoolDeposit"), "{what}");
                        }
                    }
                });
            }
        }
    }
}

fn orchard_key(seed: u8) -> (orchard::keys::SpendingKey, orchard::keys::FullViewingKey) {
    let sk = orchard::keys::SpendingKey::from_bytes([seed; 32]).unwrap();
    let fvk = orchard::keys::FullViewingKey::from(&sk);
    (sk, fvk)
}

fn orchard_recipient(seed: u8) -> orchard::Address {
    orchard_key(seed)
        .1
        .address_at(0u32, orchard::keys::Scope::External)
}

/// A builder at `height` paying 10,000 from a transparent coin into Orchard (`ironwood` false;
/// from NU7 the Orchard pool takes no output to another address, `CrossAddressDisabled`, so this
/// one is refused at NU8 as at NU7) or Ironwood (`ironwood` true), with transparent change.
fn shielding_builder<P: Parameters + Copy>(
    params: P,
    height: u32,
    ironwood: bool,
) -> (Builder<P, ()>, TransparentSigningSet) {
    let mut builder = Builder::new(
        params,
        BlockHeight::from_u32(height),
        standard_config(None, orchard::Anchor::empty_tree()),
    );
    let signing_set = add_transparent_coin(&mut builder, &params, 4);
    let to = orchard_recipient(5);
    let value = Zatoshis::const_from_u64(10_000);
    if ironwood {
        builder
            .add_ironwood_output::<Infallible>(None, to, value, MemoBytes::empty())
            .unwrap();
    } else {
        builder
            .add_orchard_output::<Infallible>(None, to, value, MemoBytes::empty())
            .unwrap();
    }
    let fee = fee_of(&builder);
    builder
        .add_transparent_output(
            &TransparentAddress::PublicKeyHash([0; 20]),
            Zatoshis::from_u64(40_000 - fee).unwrap(),
        )
        .unwrap();
    (builder, signing_set)
}

/// Ironwood is active at NU8 (the `ironwood_branch` arm): an Ironwood build at the activation
/// height is not `TargetIncompatible`, on both build paths.
#[test]
fn ironwood_builds_at_nu8() {
    let (builder, _) = shielding_builder(TestNetwork, TESTNET_NU8, true);
    let res = builder
        .build_for_pczt(OsRng, &FeeRule::standard())
        .unwrap_or_else(|e| panic!("Ironwood build_for_pczt at NU8: {e:?}"));
    Creator::build_from_parts(res.pczt_parts).expect("the creator accepts NU8");

    let (builder, signing_set) = shielding_builder(TestNetwork, TESTNET_NU8, true);
    let tx = build_with_mocks(builder, &signing_set, &[], &[]).expect("Ironwood build at NU8");
    assert_eq!(u32::from(tx.consensus_branch_id()), NU8);
    assert!(tx.ironwood_bundle().is_some());
}

/// An Orchard note of 50,000 for `fvk`'s address, its Merkle path and the tree's anchor.
fn orchard_note(fvk: &orchard::keys::FullViewingKey) -> (orchard::Note, orchard::tree::MerklePath, orchard::Anchor) {
    let recipient = fvk.address_at(0u32, orchard::keys::Scope::External);
    let rho = orchard::note::Rho::from_bytes(&[0u8; 32]).unwrap();
    let note = (0u8..=255)
        .find_map(|b| -> Option<orchard::Note> {
            let rseed = Option::from(orchard::note::RandomSeed::from_bytes([b; 32], &rho))?;
            Option::from(orchard::Note::from_parts(
                recipient,
                orchard::value::NoteValue::from_raw(50_000),
                rho,
                rseed,
                orchard::note::NoteVersion::V2,
            ))
        })
        .expect("an Orchard note");
    let cmx = orchard::note::ExtractedNoteCommitment::from(note.commitment());
    let mut tree = CommitmentTree::<orchard::tree::MerkleHashOrchard, 32>::empty();
    tree.append(orchard::tree::MerkleHashOrchard::from_cmx(&cmx))
        .unwrap();
    let witness = IncrementalWitness::from_tree(tree).expect("a non-empty tree");
    let anchor = orchard::Anchor::from(witness.root());
    (note, witness.path().expect("a path").into(), anchor)
}

/// Shielded-only (an Orchard spend into Ironwood: from NU7 the Orchard pool takes no output to
/// another address) and transparent-only builds at NU8 on both networks, through both build
/// paths, proofs included on `build`.
#[test]
fn orchard_only_and_transparent_only_build_at_nu8_on_both_networks() {
    for (name, net, h) in nu8_heights() {
        with_net!(net, |params| {
            let (sk, fvk) = orchard_key(6);
            for pczt in [false, true] {
                let (note, path, anchor) = orchard_note(&fvk);
                let make = |value: u64| {
                    let mut builder = Builder::new(
                        params,
                        BlockHeight::from_u32(h),
                        standard_config(None, anchor),
                    );
                    builder
                        .add_orchard_spend::<Infallible>(fvk.clone(), note.clone(), path.clone())
                        .unwrap();
                    builder
                        .add_ironwood_output::<Infallible>(
                            None,
                            orchard_recipient(5),
                            Zatoshis::from_u64(value).unwrap(),
                            MemoBytes::empty(),
                        )
                        .unwrap();
                    builder
                };
                let fee = fee_of(&make(1));
                let builder = make(50_000 - fee);
                if pczt {
                    let res = builder
                        .build_for_pczt(OsRng, &FeeRule::standard())
                        .unwrap_or_else(|e| panic!("{name}net Orchard-only pczt: {e:?}"));
                    Creator::build_from_parts(res.pczt_parts).expect("the creator accepts");
                } else {
                    let saks = [orchard::keys::SpendAuthorizingKey::from(&sk)];
                    let tx = build_with_mocks(builder, &TransparentSigningSet::new(), &[], &saks)
                        .unwrap_or_else(|e| panic!("{name}net Orchard-only build: {e}"));
                    assert_eq!(u32::from(tx.consensus_branch_id()), NU8, "{name}net");
                    assert!(tx.orchard_bundle().is_some());
                    assert!(tx.ironwood_bundle().is_some());
                    assert!(tx.transparent_bundle().is_none());
                }
            }
            for pczt in [false, true] {
                let mut builder = Builder::new(
                    params,
                    BlockHeight::from_u32(h),
                    standard_config(None, orchard::Anchor::empty_tree()),
                );
                let signing_set = add_transparent_coin(&mut builder, &params, 8);
                let fee = fee_of(&builder);
                // .30 review (Fable/GPT): .3's ZIP 317 fee, 5,000 zat per logical action with
                // the two-action grace minimum (here one transparent input and no output yet, so
                // the grace minimum applies), at the activation height and the block before it;
                // a ZIP 2009 build (1,000 per action, .4 to .7) fails here.
                assert_eq!(fee, 10_000, "{name}net ZIP 317 fee at {h}");
                let mut before = Builder::new(
                    params,
                    BlockHeight::from_u32(h - 1),
                    standard_config(None, orchard::Anchor::empty_tree()),
                );
                add_transparent_coin(&mut before, &params, 8);
                assert_eq!(fee_of(&before), 10_000, "{name}net ZIP 317 fee at {}", h - 1);
                builder
                    .add_transparent_output(
                        &TransparentAddress::PublicKeyHash([0; 20]),
                        Zatoshis::from_u64(50_000 - fee).unwrap(),
                    )
                    .unwrap();
                if pczt {
                    let res = builder.build_for_pczt(OsRng, &FeeRule::standard()).unwrap();
                    Creator::build_from_parts(res.pczt_parts).expect("the creator accepts");
                } else {
                    let tx = build_with_mocks(builder, &signing_set, &[], &[])
                        .unwrap_or_else(|e| panic!("{name}net transparent-only build: {e}"));
                    assert_eq!(u32::from(tx.consensus_branch_id()), NU8, "{name}net");
                }
            }
        });
    }
}

/// A shielded build at the activation height, proof included, reads back: into Ironwood. An
/// Orchard output to another address is refused at NU8 exactly as at NU7 (Orchard revision V3,
/// `CrossAddressDisabled`).
#[test]
fn shielded_build_at_nu8_reads_back_and_orchard_rules_match_nu7() {
    let (builder, signing_set) = shielding_builder(TestNetwork, TESTNET_NU8, true);
    let tx = build_with_mocks(builder, &signing_set, &[], &[]).expect("Ironwood build at NU8");
    assert_eq!(u32::from(tx.consensus_branch_id()), NU8);
    let mut bytes = vec![];
    tx.write(&mut bytes).unwrap();
    let read = Transaction::read(
        &bytes[..],
        BranchId::for_height(&TestNetwork, BlockHeight::from_u32(TESTNET_NU8)),
    )
    .expect("the shielded NU8 transaction reads back");
    assert_eq!(read.txid(), tx.txid());
    for height in [TESTNET_NU8 - 1, TESTNET_NU8] {
        let mut builder = Builder::new(
            TestNetwork,
            BlockHeight::from_u32(height),
            standard_config(None, orchard::Anchor::empty_tree()),
        );
        let err = builder
            .add_orchard_output::<Infallible>(
                None,
                orchard_recipient(5),
                Zatoshis::const_from_u64(10_000),
                MemoBytes::empty(),
            )
            .expect_err("no Orchard output to another address from NU7");
        assert!(format!("{err:?}").contains("CrossAddressDisabled"), "{height}: {err:?}");
    }
}

/// The PCZT Updater sets an Orchard and an Ironwood anchor on a PCZT whose branch is NU8 (the
/// `ensure_anchor_update_supported` arm); a conflicting anchor is still refused.
#[test]
fn pczt_updater_sets_anchors_at_nu8() {
    let (builder, _) = shielding_builder(TestNetwork, TESTNET_NU8, true);
    let res = builder.build_for_pczt(OsRng, &FeeRule::standard()).unwrap();
    let pczt = Creator::build_from_parts(res.pczt_parts).unwrap();
    // .30 review (Fable/GPT): the PCZT the Updater gets commits to the NU8 branch.
    assert_eq!(*pczt.global().consensus_branch_id(), NU8, "the PCZT branch at NU8");
    let updater = pczt::roles::updater::Updater::new(pczt)
        .set_orchard_anchor(orchard::Anchor::empty_tree())
        .expect("an Orchard anchor update at NU8")
        .set_ironwood_anchor(orchard::Anchor::empty_tree())
        .expect("an Ironwood anchor update at NU8");
    let (_, _, other) = orchard_note(&orchard_key(6).1);
    assert!(updater.set_orchard_anchor(other).is_err(), "a conflicting anchor");
}

/// A transparent-only transaction at the testnet NU8 height in `version`, built with `build`.
fn transparent_tx_in(version: TxVersion) -> Result<Transaction, String> {
    let mut builder = Builder::new(
        TestNetwork,
        BlockHeight::from_u32(TESTNET_NU8),
        standard_config(None, orchard::Anchor::empty_tree()),
    );
    builder
        .propose_version::<Infallible>(version)
        .map_err(|e| format!("{e:?}"))?;
    let signing_set = add_transparent_coin(&mut builder, &TestNetwork, 9);
    let fee = fee_of(&builder);
    builder
        .add_transparent_output(
            &TransparentAddress::PublicKeyHash([0; 20]),
            Zatoshis::from_u64(50_000 - fee).unwrap(),
        )
        .unwrap();
    build_with_mocks(builder, &signing_set, &[], &[])
}

/// NU8 takes v5 and v6 (a v5 transaction built at NU8 reads back with the NU8 branch); v4 is
/// not valid at NU8 and the builder refuses it; v7 (ZIP 248) is not supported by this fork, so
/// a v7 header does not parse.
#[test]
fn nu8_takes_v5_and_v6_and_refuses_v4_and_v7() {
    let nu8 = BranchId::try_from(NU8).unwrap();
    assert!(TxVersion::V5.valid_in_branch(nu8));
    assert!(TxVersion::V6.valid_in_branch(nu8));
    assert!(!TxVersion::V4.valid_in_branch(nu8));
    assert!(transparent_tx_in(TxVersion::V4).is_err(), "v4 at NU8");

    let tx = transparent_tx_in(TxVersion::V5).expect("v5 at NU8");
    assert_eq!(tx.version(), TxVersion::V5);
    let mut bytes = vec![];
    tx.write(&mut bytes).unwrap();
    assert_eq!(&bytes[8..12], &NU8.to_le_bytes());
    let read = Transaction::read(&bytes[..], nu8).expect("a v5 NU8 transaction reads");
    assert_eq!(read.version(), TxVersion::V5);
    assert_eq!(read.txid(), tx.txid());

    // v7: header 7 with the overwintered bit, version group 0x77777777 is not NU5/v5's; the fork
    // has no v7 format, so the header alone is refused.
    let mut v7 = bytes.clone();
    v7[0..4].copy_from_slice(&(7u32 | 1 << 31).to_le_bytes());
    assert!(Transaction::read(&v7[..], nu8).is_err(), "a v7 header must not parse");
}

/// The ZIP 244 authorizing-data commitment (the second digest tree, beside the txid).
fn auth_digest(tx: &Transaction) -> Vec<u8> {
    tx.auth_commitment().as_bytes().to_vec()
}

/// Fixture for the independent digest check (`nu8-fork-20261215/digestcheck`, upstream
/// zcash_primitives 0.32.0): writes `<version> <branch hex> <tx hex> <txid hex> <auth digest hex>`
/// per line for an NU8 v5 and v6 transaction (transparent-only and Ironwood), and the same bytes
/// with the header branch switched to NU7, to the file named by `NU8_DIGEST_FIXTURE`. Without
/// that variable it checks only that switching the branch changes the txid (the auth digest
/// does not commit to the branch).
#[test]
fn nu8_digest_fixture() {
    use core::fmt::Write as _;
    let hex = |b: &[u8]| b.iter().fold(String::new(), |mut s, x| {
        let _ = write!(s, "{x:02x}");
        s
    });
    let mut lines = String::new();
    let (b, s) = shielding_builder(TestNetwork, TESTNET_NU8, true);
    let ironwood_v6 = build_with_mocks(b, &s, &[], &[]).unwrap();
    for tx in [
        transparent_tx_in(TxVersion::V5).unwrap(),
        transparent_tx_in(TxVersion::V6).unwrap(),
        ironwood_v6,
    ] {
        let mut bytes = vec![];
        tx.write(&mut bytes).unwrap();
        for branch in [NU8, NU7] {
            let mut b = bytes.clone();
            b[8..12].copy_from_slice(&branch.to_le_bytes());
            let t = Transaction::read(&b[..], BranchId::try_from(branch).unwrap()).unwrap();
            let txid = t.txid();
            let sig = auth_digest(&t);
            if branch == NU7 {
                assert_ne!(txid, tx.txid(), "the branch is committed to by the txid");
            } else {
                assert_eq!(txid, tx.txid());
            }
            let _ = writeln!(
                lines,
                "{:?} {branch:08x} {} {} {}",
                t.version(),
                hex(&b),
                hex(txid.as_ref()),
                hex(&sig)
            );
        }
    }
    if let Ok(path) = std::env::var("NU8_DIGEST_FIXTURE") {
        std::fs::write(path, lines).unwrap();
    }
}

/// .30 (hotfix lane, ZC-4068/ZC-4069; Fable on b54c1e19): ZChat's fee, donation and Team UAs carry
/// Sapling and Orchard receivers. Through the wallet layer (`zcash_client_backend` 0.25.0
/// `propose_transfer` and `create_proposed_transactions`, sqlite wallet) with the production input
/// selector and change strategy (`zip317_helper`: multi-output, Orchard fallback), such a UA is paid
/// through the Ironwood bundle (the Orchard receiver), no change goes to Sapling, and the transaction
/// leaves a Sapling value balance of zero or more, so the NU8 check (ZIP 219, `SaplingPoolDeposit`)
/// accepts it. Cases: a wallet with a Sapling and an Orchard note paying 200,000 (one pool can pay)
/// and 500,000 (both pools needed), and a wallet with only a Sapling note paying 200,000.
///
/// The wallet test chain is a `LocalNetwork`, whose NU8 height is `None` in this build, so this runs
/// with NU7 active: `zcash_client_backend` 0.25.0 has no NU8 code, so its routing at NU8 is its routing
/// at NU7. The testnet phone run closes the NU8-active case.
#[test]
fn wallet_pays_a_sapling_orchard_ua_without_a_sapling_deposit() {
    use zcash_client_backend::address::{Address, UnifiedAddress};
    use zcash_client_backend::data_api::testing::{
        orchard::OrchardPoolTester, pool::ShieldedPoolTester, sapling::SaplingPoolTester,
        AddressType, TestBuilder,
    };
    use zcash_client_backend::data_api::wallet::ConfirmationsPolicy;
    use zcash_client_backend::data_api::{Account as _, WalletRead as _};
    use zcash_client_backend::wallet::OvkPolicy;
    use zcash_client_backend::zip321::{Payment, TransactionRequest};
    use zcash_client_sqlite::testing::db::TestDbFactory;
    use zcash_client_sqlite::testing::BlockCache;
    use zcash_primitives::block::BlockHash;
    use zcash_protocol::local_consensus::LocalNetwork;
    use zcash_protocol::{PoolType, ShieldedPool};

    let activation = BlockHeight::from_u32(100_000);
    let network = LocalNetwork {
        nu6: Some(activation),
        nu6_1: Some(activation),
        nu6_2: Some(activation),
        nu6_3: Some(activation),
        nu7: Some(activation),
        ..TestBuilder::<(), ()>::DEFAULT_NETWORK
    };
    // The recipient: one UA with a Sapling and an Orchard receiver, from keys the wallet does
    // not hold (as ZChat's fee, donation and Team addresses).
    let o_sk = OrchardPoolTester::sk(&[0xcd; 32]);
    let o_addr = orchard::keys::FullViewingKey::from(&o_sk)
        .address_at(0u32, orchard::keys::Scope::External);
    let (_, s_addr) = sapling::zip32::ExtendedSpendingKey::master(&[0xce; 32])
        .expect("a Sapling master key")
        .default_address();
    let ua = UnifiedAddress::from_receivers(Some(o_addr), Some(s_addr), None, None, None)
        .expect("a [Sapling, Orchard] UA");

    // (wallet holds an Orchard note too, amount)
    for (with_orchard, amount) in [(true, 200_000u64), (true, 500_000), (false, 200_000)] {
        let case = format!(
            "{} wallet, {amount} zat",
            if with_orchard { "Sapling + Orchard" } else { "Sapling-only" }
        );
        let mut st = TestBuilder::new()
            .with_network(network)
            .with_data_store_factory(TestDbFactory::default())
            .with_block_cache(BlockCache::new())
            .with_account_from_sapling_activation(BlockHash([0; 32]))
            .build();
        let account = st.test_account().cloned().expect("a test account");
        let s_fvk = SaplingPoolTester::test_account_fvk(&st);
        let note = Zatoshis::const_from_u64(350_000);
        st.generate_next_block(&s_fvk, AddressType::DefaultExternal, note);
        if with_orchard {
            let o_fvk = OrchardPoolTester::test_account_fvk(&st);
            st.generate_next_block(&o_fvk, AddressType::DefaultExternal, note);
        }
        st.scan_cached_blocks(account.birthday().height(), if with_orchard { 2 } else { 1 });

        let request = TransactionRequest::new(vec![Payment::without_memo(
            Address::from(ua.clone()).to_zcash_address(st.network()),
            Zatoshis::from_u64(amount).unwrap(),
        )])
        .unwrap();
        // The production input selector and change strategy (lib.rs).
        let (change, selector) = super::zip317_helper(None);
        let proposal = st
            .propose_transfer(
                account.id(),
                &selector,
                &change,
                request,
                ConfirmationsPolicy::MIN,
            )
            .unwrap_or_else(|e| panic!("{case}: proposal: {e:?}"));
        let step = &proposal.steps().head;
        assert_eq!(
            step.payment_pools().get(&0),
            Some(&PoolType::Shielded(ShieldedPool::Ironwood)),
            "{case}: the payment goes to the Orchard receiver through Ironwood"
        );
        for c in step.balance().proposed_change() {
            assert_ne!(
                c.output_pool(),
                PoolType::Shielded(ShieldedPool::Sapling),
                "{case}: no Sapling change"
            );
        }
        let spent: Vec<ShieldedPool> = step
            .shielded_inputs()
            .map(|i| i.notes().iter().map(|n| n.note().pool()).collect())
            .unwrap_or_default();
        let spent_sapling = spent.iter().filter(|p| **p == ShieldedPool::Sapling).count();
        if !with_orchard || amount > 350_000 {
            // The Sapling note must be spent (alone, or with the Orchard note).
            assert_eq!(spent_sapling, 1, "{case}: spent notes {spent:?}");
        }
        if !with_orchard {
            assert_eq!(spent, vec![ShieldedPool::Sapling], "{case}: spent notes");
        }

        let txids = st
            .create_proposed_transactions::<Infallible, _, Infallible, _>(
                account.usk(),
                OvkPolicy::Sender,
                &proposal,
            )
            .unwrap_or_else(|e| panic!("{case}: build: {e:?}"));
        assert_eq!(txids.len(), 1, "{case}");
        let tx = st
            .wallet()
            .get_transaction(txids[0])
            .unwrap()
            .expect("the built transaction is stored");
        let sapling_balance = tx
            .sapling_bundle()
            .map_or(0, |b| i64::from(*b.value_balance()));
        assert!(
            sapling_balance >= 0,
            "{case}: Sapling value balance {sapling_balance} (ZIP 219 refuses < 0 from NU8)"
        );
        // A spent Sapling note leaves the pool whole: nothing returns to Sapling.
        assert_eq!(sapling_balance, 350_000 * spent_sapling as i64, "{case}: Sapling balance");
        assert!(tx.ironwood_bundle().is_some(), "{case}: an Ironwood bundle");
    }
}
