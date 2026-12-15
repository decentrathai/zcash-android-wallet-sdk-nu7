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
    builder
        .add_transparent_output(
            &TransparentAddress::PublicKeyHash([0; 20]),
            Zatoshis::const_from_u64(48_000),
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
    builder
        .add_transparent_output(
            &TransparentAddress::PublicKeyHash([0; 20]),
            Zatoshis::const_from_u64(37_000),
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
