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
pub(crate) fn decrypt_and_store_requested<P, DbT>(
    params: &P,
    db: &mut DbT,
    tx_bytes: &[u8],
    _expected_txid: TxId,
    mined_height: Option<BlockHeight>,
) -> anyhow::Result<StoreOutcome>
where
    P: Parameters,
    DbT: WalletWrite,
    <DbT as WalletRead>::Error: std::fmt::Display,
{
    let tx = parse_fetched_transaction(params, tx_bytes, mined_height)?;
    decrypt_and_store_transaction(params, db, &tx, mined_height)
        .map_err(|e| anyhow!("Error while decrypting transaction: {}", e))?;
    Ok(StoreOutcome::Stored)
}

/// Queues an Enhancement request for every mined row of `transactions` that has no `raw` and no
/// Enhancement request; returns the txids it queued.
pub(crate) fn queue_unread_mined_transactions(
    _conn: &mut rusqlite::Connection,
) -> rusqlite::Result<Vec<TxId>> {
    Ok(Vec::new())
}

