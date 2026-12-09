//! ZC-3645 (W-358): every transaction of the wallet's own gets fetched and read in full.
//!
//! Two seams, called through JNI by `CompactBlockProcessor`:
//!
//! - [`queue_unread_mined_transactions`], the sweep run before every `transactionDataRequests()`:
//!   it keeps the invariant "every mined row of `transactions` has `raw` or a queued Enhancement
//!   request" without patching `zcash_client_sqlite` (Fable critique of DESIGN_v1, change 1).
//! - [`decrypt_and_store_requested`], the store of a transaction fetched for a request: it checks
//!   the returned transaction against the txid that was asked for and reports a typed outcome, so
//!   the caller can tell a bad server reply from a store error (DESIGN_v1 R2, critique changes 4 and 7).
//!
//! Neither function logs a txid (counts only).

use anyhow::anyhow;
use zcash_client_backend::data_api::{WalletRead, WalletWrite, wallet::decrypt_and_store_transaction};
use zcash_primitives::transaction::{Transaction, TxId};
use zcash_protocol::consensus::{BlockHeight, BranchId, Parameters};

/// The outcome of storing a transaction fetched for a request. The JNI layer returns
/// [`StoreOutcome::code`]; a database or store error is raised as an exception instead (`Store`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StoreOutcome {
    /// The transaction was decrypted and stored, and its `raw` column is set.
    Stored,
    /// The bytes parse, but as a transaction with another txid than the one requested. Nothing
    /// was stored.
    TxidMismatch,
    /// The bytes do not parse as a transaction this build knows. Nothing was stored.
    TxParse,
    /// The store call returned without error, but the requested row still has no `raw`.
    NotStored,
}

impl StoreOutcome {
    pub(crate) fn code(self) -> i32 {
        match self {
            StoreOutcome::Stored => 0,
            StoreOutcome::TxidMismatch => 1,
            StoreOutcome::TxParse => 2,
            StoreOutcome::NotStored => 3,
        }
    }
}

/// Parses transaction bytes fetched from a lightwalletd server, as the 3.0.0 JNI did.
pub(crate) fn parse_fetched_transaction<P: Parameters>(
    _params: &P,
    tx_bytes: &[u8],
    _mined_height: Option<BlockHeight>,
) -> std::io::Result<Transaction> {
    Transaction::read(tx_bytes, BranchId::Sapling)
}

/// Stores a transaction fetched for the request of `expected_txid`.
///
/// Bytes that do not parse ([`StoreOutcome::TxParse`]) and a transaction with another txid
/// ([`StoreOutcome::TxidMismatch`], a wrong or lying server) store nothing. After the store, the
/// row of `expected_txid` must have `raw`; if it has not (the early return of `store_decrypted_tx`
/// for a transaction with no wallet involvement), the outcome is [`StoreOutcome::NotStored`], so
/// the caller backs off instead of fetching it again every cycle (Fable critique, change 4).
pub(crate) fn decrypt_and_store_requested<P, DbT>(
    params: &P,
    db: &mut DbT,
    tx_bytes: &[u8],
    expected_txid: TxId,
    mined_height: Option<BlockHeight>,
) -> anyhow::Result<StoreOutcome>
where
    P: Parameters,
    DbT: WalletWrite,
    <DbT as WalletRead>::Error: std::fmt::Display,
{
    let tx = match parse_fetched_transaction(params, tx_bytes, mined_height) {
        Ok(tx) => tx,
        Err(_) => return Ok(StoreOutcome::TxParse),
    };
    if tx.txid() != expected_txid {
        return Ok(StoreOutcome::TxidMismatch);
    }
    decrypt_and_store_transaction(params, db, &tx, mined_height)
        .map_err(|e| anyhow!("Error while decrypting transaction: {}", e))?;
    match db.get_transaction(expected_txid) {
        Ok(Some(_)) => Ok(StoreOutcome::Stored),
        Ok(None) => Ok(StoreOutcome::NotStored),
        Err(e) => Err(anyhow!("Error while reading the stored transaction: {}", e)),
    }
}

/// `TxQueryType::Enhancement.code()` of `zcash_client_sqlite` 0.23.0 (`wallet.rs`; the doc comment
/// of `TABLE_TX_RETRIEVAL_QUEUE` says 0, the code says 1). Test C5 pins it: the crate's own
/// `transaction_data_requests()` must read a swept row back as an Enhancement request.
const ENHANCEMENT_QUERY_TYPE: i64 = 1;

/// Queues an Enhancement request for every mined row of `transactions` that has no `raw` and no
/// Enhancement request; returns the txids it queued.
///
/// Only wallet-relevant transactions get a row in `transactions` (scan hits, spends of the
/// wallet's notes, its UTXOs), so this keeps the invariant "every own mined row has `raw` or a
/// queued Enhancement" whatever created the row: a spend found from the nullifier map or by
/// outpoint (no request queued upstream), a request deleted by a "not found" or a `Mined` status
/// update, or a database written by `.5` before this fix. Unmined rows keep upstream's expiry
/// handling. One IMMEDIATE transaction, so the rows reported are exactly the rows inserted.
pub(crate) fn queue_unread_mined_transactions(
    conn: &mut rusqlite::Connection,
) -> rusqlite::Result<Vec<TxId>> {
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let candidates: Vec<Vec<u8>> = {
        let mut stmt = tx.prepare(
            "SELECT t.txid FROM transactions t
             WHERE t.raw IS NULL AND t.mined_height IS NOT NULL
             AND NOT EXISTS (
                SELECT 1 FROM tx_retrieval_queue q
                WHERE q.txid = t.txid AND q.query_type = :enhancement
             )
             ORDER BY t.id_tx",
        )?;
        stmt.query_map(
            rusqlite::named_params! { ":enhancement": ENHANCEMENT_QUERY_TYPE },
            |row| row.get::<_, Vec<u8>>(0),
        )?
        .collect::<Result<_, _>>()?
    };
    if !candidates.is_empty() {
        tx.execute(
            "INSERT INTO tx_retrieval_queue (txid, query_type, dependent_transaction_id)
             SELECT t.txid, :enhancement, NULL FROM transactions t
             WHERE t.raw IS NULL AND t.mined_height IS NOT NULL
             ON CONFLICT (txid, query_type) DO NOTHING",
            rusqlite::named_params! { ":enhancement": ENHANCEMENT_QUERY_TYPE },
        )?;
    }
    tx.commit()?;
    Ok(candidates
        .into_iter()
        .filter_map(|bytes| <[u8; 32]>::try_from(bytes.as_slice()).ok())
        .map(TxId::from_bytes)
        .collect())
}

#[cfg(test)]
mod tests {
    //! ZC-3645 regression tests (DESIGN_v1 §5 as changed by the Fable critique: the sweep replaces
    //! the crate patch, so C3/C4 become "deleted by a status update, then restored by the sweep").

    use std::str::FromStr;

    use secrecy::SecretVec;
    use zcash_client_backend::data_api::{
        AccountBirthday, TransactionDataRequest, TransactionStatus, WalletRead, WalletWrite,
        testing::{
            TestBuilder, TestCache, pool::ShieldedPoolTester, single_output_change_strategy,
            orchard::OrchardPoolTester, sapling::SaplingPoolTester,
        },
        wallet::{ConfirmationsPolicy, input_selection::GreedyInputSelector},
    };
    use zcash_client_backend::fees::StandardFeeRule;
    use zcash_client_backend::proto::compact_formats::CompactBlock;
    use zcash_client_backend::wallet::OvkPolicy;
    use zcash_client_backend::zip321::{Payment, TransactionRequest};
    use zcash_client_sqlite::{
        WalletDb,
        testing::{BlockCache, db::TestDbFactory},
        util::SystemClock,
        wallet::init::init_wallet_db,
    };
    use zcash_primitives::{
        block::BlockHash,
        transaction::{Authorized, TransactionData, TxVersion},
    };
    use zcash_protocol::{
        consensus::{BlockHeight, BranchId, Network, NetworkUpgrade, Parameters},
        memo::{Memo, MemoBytes},
        value::Zatoshis,
    };

    use super::*;
    use crate::rng::OsRng;

    const ENHANCEMENT_CODE: i64 = 1;
    const C6_MEMO: &str = "ZC-3645 C6: a handshake memo recovered by OVK after a restore";

    fn row_state(conn: &rusqlite::Connection, txid: &TxId) -> Option<(bool, Option<u32>)> {
        conn.query_row(
            "SELECT raw IS NOT NULL, mined_height FROM transactions WHERE txid = ?",
            [txid.as_ref()],
            |r| Ok((r.get::<_, bool>(0)?, r.get::<_, Option<u32>>(1)?)),
        )
        .ok()
    }

    fn has_enhancement_request<DbT: WalletRead>(db: &DbT, txid: &TxId) -> bool
    where
        DbT::Error: std::fmt::Debug,
    {
        db.transaction_data_requests()
            .unwrap()
            .iter()
            .any(|r| matches!(r, TransactionDataRequest::Enhancement(t) if t == txid))
    }

    fn enhancement_rows(conn: &rusqlite::Connection, txid: &TxId) -> i64 {
        conn.query_row(
            "SELECT COUNT(*) FROM tx_retrieval_queue WHERE txid = ? AND query_type = ?",
            rusqlite::params![txid.as_ref(), ENHANCEMENT_CODE],
            |r| r.get(0),
        )
        .unwrap()
    }

    /// A block cache that hides the outputs of chosen transactions from the compact scan: their
    /// note commitments stay (the commitment trees are unchanged), their compact ciphertexts are
    /// flipped, so no trial decryption succeeds. The full transaction is untouched.
    ///
    /// `zcash_client_backend` 0.25 gives every spend it builds a shielded change output, zero-valued
    /// for a Send All (`fees/common.rs`, case 2), and that output makes the spend relevant to the
    /// compact scan, which queues its retrieval. ZC-3645's spend has no output the wallet can see in
    /// a compact block: one made by another wallet holding the same seed, or by a build that did not
    /// add zero-valued change. Hiding B's outputs gives that shape with this crate's own builder.
    struct HiddenOutputsCache {
        inner: BlockCache,
        hidden: std::sync::Arc<std::sync::Mutex<Vec<TxId>>>,
    }

    impl TestCache for HiddenOutputsCache {
        type BsError = <BlockCache as TestCache>::BsError;
        type BlockSource = <BlockCache as TestCache>::BlockSource;
        type InsertResult = <BlockCache as TestCache>::InsertResult;

        fn block_source(&self) -> &Self::BlockSource {
            self.inner.block_source()
        }

        fn insert(&mut self, cb: &CompactBlock) -> Self::InsertResult {
            let hidden = self.hidden.lock().unwrap().clone();
            let mut cb = cb.clone();
            for ctx in cb.vtx.iter_mut() {
                if hidden.iter().any(|t| t.as_ref().as_slice() == ctx.txid.as_slice()) {
                    for out in ctx.outputs.iter_mut() {
                        out.ciphertext.iter_mut().for_each(|b| *b ^= 0xff);
                    }
                    for act in ctx.actions.iter_mut().chain(ctx.ironwood_actions.iter_mut()) {
                        act.ciphertext.iter_mut().for_each(|b| *b ^= 0xff);
                    }
                }
            }
            self.inner.insert(&cb)
        }

        fn truncate_to_height(&mut self, height: BlockHeight) {
            self.inner.truncate_to_height(height)
        }
    }

    /// The restore state of ZC-3645 for one pool: block A pays the wallet one note, block B spends
    /// all of it to an outside address (a Send All) and its compact block shows no output the wallet
    /// can decrypt (see [`HiddenOutputsCache`]). The wallet is then restored from its seed and scans
    /// B before A, as tip-first scanning does. B's row is created from the nullifier map when A is
    /// scanned; it is mined, has no `raw` and no Enhancement request.
    struct RestoredSendAll {
        st: zcash_client_backend::data_api::testing::TestState<
            HiddenOutputsCache,
            zcash_client_sqlite::testing::db::TestDb,
            zcash_protocol::local_consensus::LocalNetwork,
        >,
        txid_b: TxId,
        height_b: BlockHeight,
        raw_b: Vec<u8>,
    }

    fn restored_send_all<T: ShieldedPoolTester>() -> RestoredSendAll {
        let hidden = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut st = TestBuilder::new()
            .with_data_store_factory(TestDbFactory::default())
            .with_block_cache(HiddenOutputsCache {
                inner: BlockCache::new(),
                hidden: hidden.clone(),
            })
            .build();

        let seed = SecretVec::new(vec![0x45u8; 32]);
        let birthday = AccountBirthday::from_sapling_activation(st.network(), BlockHash([0; 32]));
        let (account, usk) = st
            .wallet_mut()
            .create_account("zc3645", &seed, &birthday, None)
            .unwrap();
        let dfvk = T::sk_to_fvk(T::usk_to_sk(&usk));

        let value = Zatoshis::const_from_u64(100_000);
        let (height_a, _, _) = st.generate_next_block(
            &dfvk,
            zcash_client_backend::data_api::testing::AddressType::DefaultExternal,
            value,
        );
        st.scan_cached_blocks(height_a, 1);
        assert_eq!(st.get_total_balance(account), value);

        // Send All: 90,000 to an outside address and 10,000 fee (two logical actions at 5,000 on
        // this test network); the only change output is zero-valued.
        let outside = T::fvk_default_address(&T::sk_to_fvk(&T::sk(&[0xf5; 32])));
        let memo = MemoBytes::from(Memo::from_str(C6_MEMO).unwrap());
        let request = TransactionRequest::new(vec![
            Payment::new(
                outside.to_zcash_address(st.network()),
                Some(Zatoshis::const_from_u64(90_000)),
                Some(memo),
                None,
                None,
                vec![],
            )
            .unwrap(),
        ])
        .unwrap();
        let change_strategy =
            single_output_change_strategy(StandardFeeRule::Zip317, None, T::SHIELDED_PROTOCOL);
        let txid_b = st
            .spend(
                &GreedyInputSelector::new(),
                &change_strategy,
                &usk,
                request,
                OvkPolicy::Sender,
                ConfirmationsPolicy::MIN,
            )
            .unwrap()[0];
        assert_eq!(
            st.get_total_balance(account),
            Zatoshis::ZERO,
            "the spend must leave no change"
        );
        hidden.lock().unwrap().push(txid_b);

        let mut raw_b = vec![];
        st.wallet()
            .get_transaction(txid_b)
            .unwrap()
            .expect("the wallet stored the transaction it created")
            .write(&mut raw_b)
            .unwrap();
        let (height_b, _) = st.generate_next_block_including(txid_b);

        // Restore from the seed; scan B first, then A.
        st.reset();
        st.wallet_mut()
            .create_account("zc3645-restored", &seed, &birthday, None)
            .unwrap();
        st.scan_cached_blocks(height_b, 1);
        st.scan_cached_blocks(height_a, 1);

        assert_eq!(
            row_state(st.wallet().conn(), &txid_b),
            Some((false, Some(u32::from(height_b)))),
            "precondition: B's row exists, is mined at B's height and has no raw"
        );
        assert_eq!(
            enhancement_rows(st.wallet().conn(), &txid_b),
            0,
            "precondition: B (found from the nullifier map) has no Enhancement request"
        );

        RestoredSendAll {
            st,
            txid_b,
            height_b,
            raw_b,
        }
    }

    /// C1: after the restore, B is requested for enhancement once the sweep has run (the sweep
    /// runs before every `transactionDataRequests()`).
    fn c1_spend_found_from_nullifier_map_is_requested<T: ShieldedPoolTester>() {
        let mut s = restored_send_all::<T>();
        let queued = queue_unread_mined_transactions(s.st.wallet_mut().conn_mut()).unwrap();
        assert!(
            has_enhancement_request(s.st.wallet().db(), &s.txid_b),
            "C1: B (a spend found from the nullifier map) has no Enhancement request after the sweep"
        );
        assert_eq!(queued, vec![s.txid_b], "C1: the sweep reports the one row it queued");
    }

    /// C6: fetching B and storing it sets `raw`, clears the request, and recovers the sent memo by OVK.
    fn c6_fetched_spend_is_read_in_full<T: ShieldedPoolTester>() {
        let mut s = restored_send_all::<T>();
        queue_unread_mined_transactions(s.st.wallet_mut().conn_mut()).unwrap();
        assert!(
            has_enhancement_request(s.st.wallet().db(), &s.txid_b),
            "C6: B is requested before the fetch"
        );
        let sent_memos = |conn: &rusqlite::Connection, txid: &TxId| -> Vec<Vec<u8>> {
            let mut stmt = conn
                .prepare(
                    "SELECT sn.memo FROM sent_notes sn JOIN transactions t ON t.id_tx = sn.transaction_id
                     WHERE t.txid = ? AND sn.memo IS NOT NULL AND sn.to_account_id IS NULL",
                )
                .unwrap();
            stmt.query_map([txid.as_ref()], |r| r.get::<_, Vec<u8>>(0))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap()
        };
        assert!(sent_memos(s.st.wallet().conn(), &s.txid_b).is_empty());

        let network = *s.st.network();
        let outcome = decrypt_and_store_requested(
            &network,
            s.st.wallet_mut().db_mut(),
            &s.raw_b,
            s.txid_b,
            Some(s.height_b),
        );
        assert!(matches!(outcome, Ok(StoreOutcome::Stored)), "C6: {outcome:?}");
        assert_eq!(
            row_state(s.st.wallet().conn(), &s.txid_b),
            Some((true, Some(u32::from(s.height_b)))),
            "C6: B has raw after the store"
        );
        assert!(
            !has_enhancement_request(s.st.wallet().db(), &s.txid_b),
            "C6: B's request is cleared"
        );
        let expected = MemoBytes::from(Memo::from_str(C6_MEMO).unwrap());
        assert_eq!(
            sent_memos(s.st.wallet().conn(), &s.txid_b),
            vec![expected.as_slice().to_vec()],
            "C6: the sent memo is recovered through the OVK"
        );
        // The next sweep adds nothing.
        assert!(
            queue_unread_mined_transactions(s.st.wallet_mut().conn_mut())
                .unwrap()
                .is_empty()
        );
    }

    /// C7: a reply with another txid, bytes that do not parse, and a store that leaves no `raw`
    /// are each reported by kind and store nothing.
    fn c7_typed_outcomes<T: ShieldedPoolTester>() {
        let mut s = restored_send_all::<T>();
        queue_unread_mined_transactions(s.st.wallet_mut().conn_mut()).unwrap();
        let network = *s.st.network();

        let other = TxId::from_bytes([7u8; 32]);
        let mismatch = decrypt_and_store_requested(
            &network,
            s.st.wallet_mut().db_mut(),
            &s.raw_b,
            other,
            Some(s.height_b),
        );
        assert!(
            matches!(mismatch, Ok(StoreOutcome::TxidMismatch)),
            "C7: B's bytes asked for as another txid: {mismatch:?}"
        );
        assert_eq!(
            row_state(s.st.wallet().conn(), &s.txid_b),
            Some((false, Some(u32::from(s.height_b)))),
            "C7: a mismatched reply stores nothing"
        );
        assert!(has_enhancement_request(s.st.wallet().db(), &s.txid_b));

        // The txid check compares the parsed transaction's txid with the requested one in the same
        // (internal) byte order as the request; the display order (reversed bytes) is another txid.
        let mut reversed_bytes = *s.txid_b.as_ref();
        reversed_bytes.reverse();
        let reversed = decrypt_and_store_requested(
            &network,
            s.st.wallet_mut().db_mut(),
            &s.raw_b,
            TxId::from_bytes(reversed_bytes),
            Some(s.height_b),
        );
        assert!(
            matches!(reversed, Ok(StoreOutcome::TxidMismatch)),
            "C7: B's bytes asked for under B's txid in reversed byte order: {reversed:?}"
        );
        assert_eq!(
            row_state(s.st.wallet().conn(), &s.txid_b),
            Some((false, Some(u32::from(s.height_b)))),
            "C7: a reversed-order request stores nothing"
        );

        let garbage = decrypt_and_store_requested(
            &network,
            s.st.wallet_mut().db_mut(),
            &[0xffu8; 40],
            s.txid_b,
            Some(s.height_b),
        );
        assert!(
            matches!(garbage, Ok(StoreOutcome::TxParse)),
            "C7: bytes that do not parse: {garbage:?}"
        );

        // A transaction that has nothing to do with the wallet is not stored (the early return of
        // store_decrypted_tx): reported as NotStored, not as Stored.
        let unrelated = empty_tx(TxVersion::V5, BranchId::Nu5, s.height_b);
        let unrelated_txid = unrelated.txid();
        let mut unrelated_bytes = vec![];
        unrelated.write(&mut unrelated_bytes).unwrap();
        let not_stored = decrypt_and_store_requested(
            &network,
            s.st.wallet_mut().db_mut(),
            &unrelated_bytes,
            unrelated_txid,
            Some(s.height_b),
        );
        assert!(
            matches!(not_stored, Ok(StoreOutcome::NotStored)),
            "C7: a store that leaves no raw: {not_stored:?}"
        );
    }

    #[test]
    fn c1_sapling() {
        c1_spend_found_from_nullifier_map_is_requested::<SaplingPoolTester>();
    }

    #[test]
    fn c1_orchard() {
        c1_spend_found_from_nullifier_map_is_requested::<OrchardPoolTester>();
    }

    #[test]
    fn c6_sapling() {
        c6_fetched_spend_is_read_in_full::<SaplingPoolTester>();
    }

    #[test]
    fn c6_orchard() {
        c6_fetched_spend_is_read_in_full::<OrchardPoolTester>();
    }

    #[test]
    fn c7_sapling() {
        c7_typed_outcomes::<SaplingPoolTester>();
    }

    #[test]
    fn c7_orchard() {
        c7_typed_outcomes::<OrchardPoolTester>();
    }

    /// A unique wallet database file for one test, removed on drop.
    struct TempDbPath(std::path::PathBuf);
    impl Drop for TempDbPath {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    fn temp_db_path(name: &str) -> TempDbPath {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        TempDbPath(std::env::temp_dir().join(format!(
            "zc3645-{name}-{}-{nanos}.sqlite",
            std::process::id()
        )))
    }

    fn insert_tx(conn: &rusqlite::Connection, txid: &TxId, mined: Option<u32>, raw: Option<&[u8]>) {
        conn.execute(
            "INSERT INTO transactions (txid, mined_height, raw, min_observed_height)
             VALUES (?, ?, ?, ?)",
            rusqlite::params![txid.as_ref(), mined, raw, mined.unwrap_or(150)],
        )
        .unwrap();
    }

    /// C5 (and C3/C4 as changed by the Fable critique), on a database made by `init_wallet_db`:
    /// the sweep queues exactly the mined rows without `raw` and without an Enhancement request,
    /// with the table, columns and query-type code the crate itself reads back; a second run adds
    /// nothing; a request deleted by a TxidNotRecognized or Mined status update comes back.
    /// C2 (ZC-3656, the transparent creator): a received UTXO stored through
    /// `put_received_transparent_utxo` creates a mined `transactions` row for its transaction with no
    /// `raw` and no Enhancement request; the sweep queues it.
    #[test]
    fn c2_transparent_utxo_row_is_swept() {
        use transparent::{
            bundle::{OutPoint, TxOut},
            keys::TransparentKeyScope,
        };
        use zcash_client_backend::data_api::Account as _;
        use zcash_client_backend::wallet::WalletTransparentOutput;
        use zcash_client_backend::keys::UnifiedAddressRequest;

        let mut st = TestBuilder::new()
            .with_data_store_factory(TestDbFactory::default())
            .with_block_cache(BlockCache::new())
            .with_account_from_sapling_activation(BlockHash([0; 32]))
            .build();
        let account_id = st.test_account().unwrap().id();
        let birthday = st.test_account().unwrap().birthday().height();
        let uaddr = st
            .wallet()
            .get_last_generated_address_matching(account_id, UnifiedAddressRequest::AllAvailableKeys)
            .unwrap()
            .unwrap();
        let taddr = *uaddr.transparent().unwrap();
        let mined = birthday + 100;
        st.wallet_mut().update_chain_tip(mined + 10).unwrap();

        let utxo_txid = TxId::from_bytes([0x2c; 32]);
        let utxo = WalletTransparentOutput::from_parts(
            OutPoint::new(*utxo_txid.as_ref(), 0),
            TxOut::new(Zatoshis::const_from_u64(50_000), taddr.script().into()),
            Some(mined),
            Some(account_id),
            Some(TransparentKeyScope::EXTERNAL),
            None,
        )
        .unwrap();
        st.wallet_mut().put_received_transparent_utxo(&utxo).unwrap();
        assert_eq!(
            row_state(st.wallet().conn(), &utxo_txid),
            Some((false, Some(u32::from(mined)))),
            "precondition: the UTXO's transaction has a mined row without raw"
        );
        assert_eq!(
            enhancement_rows(st.wallet().conn(), &utxo_txid),
            0,
            "precondition: put_transparent_output queued no fetch"
        );

        let queued = queue_unread_mined_transactions(st.wallet_mut().conn_mut()).unwrap();
        assert_eq!(queued, vec![utxo_txid], "C2: the sweep queues the UTXO's transaction");
        assert!(
            has_enhancement_request(st.wallet().db(), &utxo_txid),
            "C2: the crate reads it back as an Enhancement request"
        );
    }

    #[test]
    fn c5_sweep_on_a_real_wallet_database() {
        let path = temp_db_path("c5");
        let mut db =
            WalletDb::for_path(&path.0, Network::MainNetwork, SystemClock, OsRng).unwrap();
        init_wallet_db(&mut db, None).unwrap();
        db.update_chain_tip(BlockHeight::from(200)).unwrap();
        // With no account, update_chain_tip records no scan range; the crate's
        // transaction_data_requests() returns nothing without a known chain tip.
        rusqlite::Connection::open(&path.0)
            .unwrap()
            .execute(
                "INSERT INTO scan_queue (block_range_start, block_range_end, priority)
                 VALUES (1, 201, 10)",
                [],
            )
            .unwrap();

        let unread = TxId::from_bytes([1u8; 32]);
        let read = TxId::from_bytes([2u8; 32]);
        let unmined = TxId::from_bytes([3u8; 32]);
        let already_queued = TxId::from_bytes([4u8; 32]);
        let status_only = TxId::from_bytes([5u8; 32]);
        {
            let conn = rusqlite::Connection::open(&path.0).unwrap();
            insert_tx(&conn, &unread, Some(100), None);
            insert_tx(&conn, &read, Some(100), Some(&[0u8]));
            insert_tx(&conn, &unmined, None, None);
            insert_tx(&conn, &already_queued, Some(100), None);
            insert_tx(&conn, &status_only, Some(100), None);
            conn.execute(
                "INSERT INTO tx_retrieval_queue (txid, query_type) VALUES (?, ?)",
                rusqlite::params![already_queued.as_ref(), ENHANCEMENT_CODE],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO tx_retrieval_queue (txid, query_type) VALUES (?, 0)",
                [status_only.as_ref()],
            )
            .unwrap();
        }

        let mut conn = rusqlite::Connection::open(&path.0).unwrap();
        let mut queued = queue_unread_mined_transactions(&mut conn).unwrap();
        queued.sort_by_key(|t| *t.as_ref());
        assert_eq!(queued, vec![unread, status_only], "C5: what the sweep queued");
        for txid in [&unread, &already_queued, &status_only] {
            assert!(
                has_enhancement_request(&db, txid),
                "C5: a mined row without raw is requested for enhancement"
            );
            assert_eq!(enhancement_rows(&conn, txid), 1, "C5: one request per row");
        }
        assert!(!has_enhancement_request(&db, &read), "C5: a row with raw is not requested");
        assert!(!has_enhancement_request(&db, &unmined), "C5: an unmined row is not requested");
        assert!(
            queue_unread_mined_transactions(&mut conn).unwrap().is_empty(),
            "C5: a second sweep adds nothing"
        );

        // C3: "not found" deletes the request of a mined row (upstream); the sweep restores it.
        db.set_transaction_status(unread, TransactionStatus::TxidNotRecognized)
            .unwrap();
        assert!(!has_enhancement_request(&db, &unread));
        assert_eq!(queue_unread_mined_transactions(&mut conn).unwrap(), vec![unread]);
        assert!(has_enhancement_request(&db, &unread), "C3: restored after not-found");

        // C4: a Mined status deletes the request whether or not raw is set; the sweep restores it.
        db.set_transaction_status(unread, TransactionStatus::Mined(BlockHeight::from(100)))
            .unwrap();
        assert!(!has_enhancement_request(&db, &unread));
        assert_eq!(queue_unread_mined_transactions(&mut conn).unwrap(), vec![unread]);
        assert!(has_enhancement_request(&db, &unread), "C4: restored after Mined");
    }

    fn empty_tx(version: TxVersion, branch: BranchId, expiry: BlockHeight) -> Transaction {
        let data: TransactionData<Authorized> = match version {
            TxVersion::V6 => {
                TransactionData::from_parts_v6(branch, 0, expiry, None, None, None, None)
            }
            _ => TransactionData::from_parts(version, branch, 0, expiry, None, None, None, None),
        };
        data.freeze().unwrap()
    }

    /// Parse fixtures for every transaction version valid on mainnet through NU7 (critique §2.8):
    /// v1 and v2 (Sprout era), v3 (Overwinter), v4 (Sapling to Canopy), v5 (NU5 to NU6.2) and v6
    /// (NU6.3 Ironwood and NU7). Each is written by the crate's own encoder and must parse as
    /// fetched bytes do, with the mined height of its era.
    #[test]
    fn every_mainnet_transaction_version_parses() {
        let network = Network::MainNetwork;
        let at = |nu: Option<NetworkUpgrade>| -> BlockHeight {
            nu.map(|nu| network.activation_height(nu).expect("activated on mainnet") + 10)
                .unwrap_or(BlockHeight::from(1000))
        };
        let cases = [
            (TxVersion::Sprout(1), BranchId::Sprout, at(None)),
            (TxVersion::Sprout(2), BranchId::Sprout, at(None)),
            (TxVersion::V3, BranchId::Overwinter, at(Some(NetworkUpgrade::Overwinter))),
            (TxVersion::V4, BranchId::Sapling, at(Some(NetworkUpgrade::Sapling))),
            (TxVersion::V4, BranchId::Canopy, at(Some(NetworkUpgrade::Canopy))),
            (TxVersion::V5, BranchId::Nu5, at(Some(NetworkUpgrade::Nu5))),
            (TxVersion::V5, BranchId::Nu6, at(Some(NetworkUpgrade::Nu6))),
            (TxVersion::V6, BranchId::Nu6_3, at(Some(NetworkUpgrade::Nu6_3))),
            (TxVersion::V6, BranchId::Nu7, at(Some(NetworkUpgrade::Nu7))),
        ];
        for (version, branch, height) in cases {
            let tx = empty_tx(version, branch, height);
            let mut bytes = vec![];
            tx.write(&mut bytes).unwrap();
            let parsed = parse_fetched_transaction(&network, &bytes, Some(height))
                .unwrap_or_else(|e| panic!("{version:?} at {branch:?} does not parse: {e}"));
            assert_eq!(parsed.txid(), tx.txid(), "{version:?} at {branch:?}");
            assert_eq!(parsed.version(), version);
        }
    }
}
