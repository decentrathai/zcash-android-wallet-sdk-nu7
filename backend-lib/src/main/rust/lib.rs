use std::convert::{Infallible, TryFrom, TryInto};
use std::error::Error;
use std::io;
use std::num::{NonZeroU32, NonZeroUsize};
use std::panic;
use std::path::PathBuf;
use std::ptr;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, anyhow};
use bitflags::bitflags;
use bytes::Bytes;
use http_body_util::BodyExt;
use jni::{
    JNIEnv,
    objects::{JByteArray, JClass, JObject, JObjectArray, JString, JValue},
    sys::{JNI_FALSE, JNI_TRUE, jboolean, jbyteArray, jint, jlong, jobject, jobjectArray, jstring},
};
use nonempty::NonEmpty;
use prost::Message;
use secrecy::{ExposeSecret, SecretVec};
use tor_rtcompat::ToplevelBlockOn;
use tracing::{debug, error};
use tracing_subscriber::prelude::*;
use tracing_subscriber::reload;
use uuid::Uuid;

use pczt::{
    Pczt,
    roles::{combiner::Combiner, prover::Prover},
};
use transparent::{
    address::{Script, TransparentAddress},
    bundle::{OutPoint, TxOut},
    keys::TransparentKeyScope,
};
use zcash_address::{
    ToAddress, ZcashAddress,
    unified::{self, Container, Encoding, Item as _},
};
use zcash_client_backend::{
    address::{Address, UnifiedAddress},
    data_api::{
        Account, AccountBalance, AccountBirthday, AccountPurpose, BirthdayError, CoinbaseFilter,
        InputSource, OutputStatusFilter, SeedRelevance, TransactionDataRequest, TransactionStatus,
        TransactionStatusFilter, TransparentKeyOrigin, WalletCommitmentTrees, WalletRead,
        WalletSummary, WalletWrite, Zip32Derivation,
        anchor_retention::AnchorRetentionInterval,
        chain::{CommitmentTreeRoot, ScanSummary, scan_cached_blocks},
        scanning::{ScanPriority, ScanRange},
        wallet::{
            self, SignerView, create_pczt_from_proposal, create_proposed_transactions,
            decrypt_and_store_transaction, extract_and_store_transaction_from_pczt,
            input_selection::{GreedyInputSelector, LockFilter, SpendPolicy},
            propose_shielding, propose_transfer, redact_pczt_for_signer,
        },
    },
    encoding::AddressCodec,
    fees::{
        DustAction, DustOutputPolicy, SplitPolicy, StandardFeeRule,
        zip317::MultiOutputChangeStrategy,
    },
    keys::{
        DecodingError, Era, ReceiverRequirement, ReceiverRequirementError, UnifiedAddressRequest,
        UnifiedFullViewingKey, UnifiedSpendingKey,
    },
    proto::{proposal::Proposal, service::TreeState},
    tor::{
        DormantMode,
        http::{HttpError, cryptex},
    },
    wallet::{Exposure, GapMetadata, NoteId, OvkPolicy, WalletTransparentOutput},
    zip321::{Payment, TransactionRequest},
};
use zcash_client_sqlite::{
    AccountUuid, FsBlockDb, WalletDb,
    chain::{BlockMeta, init::init_blockmeta_db},
    error::SqliteClientError,
    util::SystemClock,
    wallet::init::{WalletMigrationError, init_wallet_db},
};
use zcash_primitives::{
    block::BlockHash,
    merkle_tree::HashSer,
    transaction::{
        Transaction, TxId,
        builder::{BundlePadding, cached_orchard_proving_key},
        components::orchard::bundle_version_for_branch,
        fees::FeeRule as _,
    },
};
use zcash_proofs::prover::LocalTxProver;
use zcash_protocol::{
    ShieldedPool,
    consensus::{
        BlockHeight, BranchId, Network,
        Network::{MainNetwork, TestNetwork},
        NetworkConstants, NetworkType, Parameters,
    },
    memo::{Memo, MemoBytes},
    value::{ZatBalance, Zatoshis},
};
use zcash_script::script;
use zip32::{
    ChainCode, ChildIndex, DiversifierIndex, fingerprint::SeedFingerprint, registered::PathElement,
};

use crate::rng::OsRng;
use crate::utils::{
    catch_unwind, exception::unwrap_exc_or, java_nullable_string_to_rust, java_string_to_rust,
};

mod eip681;
mod fetch_all;
mod migration;
mod migration_engine;
mod migration_keystone;
mod migration_plan_cache;
mod migration_send_max;
mod r0;
mod rng;
#[cfg(test)]
mod nu8_tests;
#[cfg(test)]
mod test_vectors;
mod tor;
mod utils;
// Voting is disabled on this branch: the `zcash_voting` dependency these sources need is
// commented out in Cargo.toml, so they are gated off entirely rather than behind a cargo
// feature (a feature would have to name `dep:zcash_voting`). Build with `--cfg zcash_voting`
// to compile them locally. Voting is re-enabled separately, against `main`, by
// https://github.com/zcash/zcash-android-wallet-sdk/pull/2075.
#[cfg(zcash_voting)]
mod voting;

#[cfg(debug_assertions)]
fn print_debug_state() {
    debug!("WARNING! Debugging enabled! This will likely slow things down 10X!");
}

#[cfg(not(debug_assertions))]
fn print_debug_state() {
    debug!("Release enabled (congrats, this is NOT a debug build).");
}

/// The spacing, in blocks, of the durable anchor checkpoints a wallet on a test network retains.
///
/// Short enough that a pool migration can be driven end to end in a test session: a migration
/// transfer may only anchor to a boundary of this grid, so ZIP 318's 144-block spacing would make
/// each transfer wait hours for a usable anchor. The anonymity-set argument that fixes the grid on
/// mainnet — a wallet anchoring off-grid is distinguishable from its peers — does not apply to a
/// test network.
const TESTNET_ANCHOR_RETENTION_INTERVAL: NonZeroU32 =
    NonZeroU32::new(12).expect("12 is nonzero, so it is a valid interval modulus");

/// The grid of block heights on which a wallet on `network` retains note commitment tree
/// checkpoints as durable anchors.
///
/// Every `WalletDb` this crate opens over the same wallet must be configured with this interval:
/// a pool migration draws its transfers' anchors from the grid the wallet reports (see
/// `migration_engine::Backend`'s `scheduling_params`), and a transfer anchored to a boundary whose
/// checkpoint was never retained can no longer be proved once ordinary pruning has passed it.
fn anchor_retention_interval(network: NetworkType) -> AnchorRetentionInterval {
    match network {
        NetworkType::Main => AnchorRetentionInterval::ZIP_318,
        NetworkType::Test | NetworkType::Regtest => {
            AnchorRetentionInterval::custom(TESTNET_ANCHOR_RETENTION_INTERVAL)
        }
    }
}

fn wallet_db<P: Parameters>(
    env: &mut JNIEnv,
    params: P,
    db_data: JString,
) -> anyhow::Result<WalletDb<rusqlite::Connection, P, SystemClock, OsRng>> {
    open_wallet_db(&path_from_jni(env, db_data)?, params)
}

/// How long a wallet connection waits for another connection's write lock before SQLite reports
/// "database is locked" (ZC-3025). The synchronizer commits scanned blocks on its own connection;
/// rusqlite gives a new connection a 5 s busy timeout, so a send or any other JNI write that met a
/// commit lasting longer failed. 15 s, as `migration.rs` uses for its connections. A timeout does
/// not help when our transaction has read first and then needs the write lock (PRO-502).
const WALLET_DB_BUSY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// Opens the wallet database the way `WalletDb::for_path` does (the `rarray` module loaded), with
/// [`WALLET_DB_BUSY_TIMEOUT`] and the anchor grid of `params`' network.
fn open_wallet_db<P: Parameters>(
    path: &std::path::Path,
    params: P,
) -> anyhow::Result<WalletDb<rusqlite::Connection, P, SystemClock, OsRng>> {
    let conn = open_wallet_conn(path)?;
    let retention_interval = anchor_retention_interval(params.network_type());
    Ok(WalletDb::from_connection(conn, params, SystemClock, OsRng)
        .with_anchor_retention_interval(retention_interval))
}

/// The wallet database connection [`open_wallet_db`] wraps: the `rarray` module loaded and
/// [`WALLET_DB_BUSY_TIMEOUT`] set. ZC-3645: the transaction-fetch sweep uses it directly.
fn open_wallet_conn(path: &std::path::Path) -> anyhow::Result<rusqlite::Connection> {
    let conn = rusqlite::Connection::open(path)
        .map_err(|e| anyhow!("Error opening wallet database connection: {}", e))?;
    rusqlite::vtab::array::load_module(&conn)
        .map_err(|e| anyhow!("Error loading SQLite array module: {}", e))?;
    conn.busy_timeout(WALLET_DB_BUSY_TIMEOUT)
        .map_err(|e| anyhow!("Error setting the wallet database busy timeout: {}", e))?;
    Ok(conn)
}

fn block_db(env: &mut JNIEnv, fsblockdb_root: JString) -> anyhow::Result<FsBlockDb> {
    FsBlockDb::for_path(path_from_jni(env, fsblockdb_root)?)
        .map_err(|e| anyhow!("Error opening block source database connection: {:?}", e))
}

/// Initializes global Rust state, such as the logging infrastructure and threadpools.
///
/// When `log_level` defines how the Rust layer logs its events. These values are supported:
/// `trace` - Logs very low priority, often extremely verbose, information
/// `debug` - Logs lower priority information
/// `off` - The logs are completely disabled
///
/// # Panics
///
/// This method panics if called more than once.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_initOnLoad<'local>(
    mut _env: JNIEnv<'local>,
    _: JClass<'local>,
    _log_level: JString<'local>,
) {
    // Set up the Android tracing layer.
    #[cfg(target_os = "android")]
    let android_layer = {
        let log_filter = _env
            .get_string(&_log_level)
            .ok()
            .as_ref()
            .and_then(|s| s.to_str().ok())
            .unwrap_or_else(|| {
                eprintln!("log_level not UTF-8, falling back on 'debug' level");
                "debug"
            })
            .parse()
            .unwrap_or_else(|_| {
                eprintln!("log_level not a valid level, falling back on 'debug' level");
                tracing::level_filters::LevelFilter::DEBUG
            });

        paranoid_android::layer("cash.z.rust.logs")
            .with_ansi(false)
            .with_filter(log_filter)
    };

    // Generate Android trace events from `tracing` spans.
    let (trace_event_layer, reload_handle) = reload::Layer::new(utils::trace::Layer::new(None));

    // Install the `tracing` subscriber.
    let registry = tracing_subscriber::registry();
    #[cfg(target_os = "android")]
    let registry = registry.with(android_layer);
    registry.with(trace_event_layer).init();

    // Log panics instead of writing them to stderr.
    log_panics::init();

    // Load optional NDK APIs. We do this via a reload so that we can capture any errors
    // that occur while trying to dynamically load the NDK.
    if let Err(e) = reload_handle.modify(|layer| match utils::target_ndk::load() {
        Ok(api) => *layer = utils::trace::Layer::new(Some(api)),
        Err(e) => error!("Could not open NDK library or load symbols: {}", e),
    }) {
        error!("Failed to reload tracing subscriber with NDK APIs: {}", e);
    }

    // Manually build the Rayon thread pool, so we can name the threads.
    rayon::ThreadPoolBuilder::new()
        .thread_name(|i| format!("zc-rayon-{}", i))
        .build_global()
        .expect("Only initialized once");

    debug!("Rust backend has been initialized successfully");
    print_debug_state();
}

/// Sets up the internal structure of the blockmeta database.
///
/// Returns 0 if successful, or -1 otherwise.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_initBlockMetaDb<'local>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    fsblockdb_root: JString<'local>,
) -> jint {
    let res = catch_unwind(&mut env, |env| {
        let mut db_meta = block_db(env, fsblockdb_root)?;

        match init_blockmeta_db(&mut db_meta) {
            Ok(()) => Ok(0),
            Err(e) => Err(anyhow!("Error while initializing block metadata DB: {}", e)),
        }
    });
    unwrap_exc_or(&mut env, res, -1)
}

/// Sets up the internal structure of the data database.
///
/// If `seed` is `null`, database migrations will be attempted without it.
///
/// Returns:
/// - 0 if successful.
/// - 1 if the seed must be provided in order to execute the requested migrations.
/// - 2 if the provided seed is not relevant to any of the derived accounts in the wallet.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_initDataDb<'local>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_data: JString<'local>,
    seed: JByteArray<'local>,
    network_id: jint,
) -> jint {
    let res = catch_unwind(&mut env, |env| {
        let network = parse_network(network_id as u32)?;
        let mut db_data = wallet_db(env, network, db_data)
            .map_err(|e| anyhow!("Error while opening data DB: {}", e))?;

        let seed = utils::java_nullable_bytes_to_rust(env, &seed)?.map(SecretVec::new);

        match init_wallet_db(&mut db_data, seed) {
            Ok(()) => Ok(0),
            Err(e)
                if matches!(
                    e.source().and_then(|e| e.downcast_ref()),
                    Some(&WalletMigrationError::SeedRequired)
                ) =>
            {
                Ok(1)
            }
            Err(e)
                if matches!(
                    e.source().and_then(|e| e.downcast_ref()),
                    Some(&WalletMigrationError::SeedNotRelevant)
                ) =>
            {
                Ok(2)
            }
            Err(e) => Err(anyhow!("Error while initializing data DB: {}", e)),
        }
    });
    unwrap_exc_or(&mut env, res, -1)
}

const JNI_ACCOUNT: &str = "cash/z/ecc/android/sdk/internal/model/JniAccount";

fn encode_account<'a, P: Parameters>(
    env: &mut JNIEnv<'a>,
    network: &P,
    account: zcash_client_sqlite::wallet::Account,
) -> jni::errors::Result<JObject<'a>> {
    let ufvk = match account.ufvk() {
        Some(ufvk) => env.new_string(r0::encode_ufvk(ufvk, network))?.into(),
        None => JObject::null(),
    };

    let uivk = match account.ufvk() {
        Some(ufvk) => {
            let uivk = ufvk.to_unified_incoming_viewing_key();
            env.new_string(r0::encode_uivk(&uivk, network))?.into()
        }
        None => JObject::null(),
    };

    let account_name = match account.name() {
        Some(name) => env.new_string(name)?.into(),
        None => JObject::null(),
    };

    let key_source = match account.source().key_source() {
        Some(source) => env.new_string(source)?.into(),
        None => JObject::null(),
    };

    let seed_fingerprint = match account.source().key_derivation() {
        Some(d) => env
            .byte_array_from_slice(&d.seed_fingerprint().to_bytes()[..])?
            .into(),
        None => JObject::null(),
    };

    let hd_account_index = match account.source().key_derivation() {
        Some(d) => JValue::Long(i64::from(u32::from(d.account_index()))),
        // Use -1 to return null across the FFI.
        None => JValue::Long(-1),
    };

    env.new_object(
        JNI_ACCOUNT,
        "(Ljava/lang/String;[BJLjava/lang/String;[BLjava/lang/String;Ljava/lang/String;)V",
        &[
            (&account_name).into(),
            (&env.byte_array_from_slice(account.id().expose_uuid().as_bytes())?).into(),
            hd_account_index,
            (&key_source).into(),
            (&seed_fingerprint).into(),
            (&ufvk).into(),
            (&uivk).into(),
        ],
    )
}

/// Fetches the accounts in the given wallet.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_getAccounts<'local>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_data: JString<'local>,
    network_id: jint,
) -> jobjectArray {
    let res = catch_unwind(&mut env, |env| {
        let network = parse_network(network_id as u32)?;
        let db_data = wallet_db(env, network, db_data)?;

        let accounts = db_data
            .get_account_ids()?
            .into_iter()
            .map(|account_id| {
                db_data
                    .get_account(account_id)
                    .transpose()
                    .expect("account_id exists")
            })
            .collect::<Result<Vec<_>, _>>()?;

        Ok(
            utils::rust_vec_to_java(env, accounts, JNI_ACCOUNT, |env, account| {
                encode_account(env, &network, account)
            })?
            .into_raw(),
        )
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_getAccountForUfvk<'local>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_data: JString<'local>,
    network_id: jint,
    ufvk_string: JString<'local>,
) -> jobject {
    let res = catch_unwind(&mut env, |env| {
        let network = parse_network(network_id as u32)?;
        let db_data = wallet_db(env, network, db_data)?;
        let ufvk = parse_ufvk(env, ufvk_string, &network)?;

        let account = db_data.get_account_for_ufvk(&ufvk)?;

        if let Some(account) = account {
            Ok(encode_account(env, &network, account)?.into_raw())
        } else {
            Ok(ptr::null_mut())
        }
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

fn encode_usk<'a>(
    env: &mut JNIEnv<'a>,
    account_uuid: AccountUuid,
    usk: UnifiedSpendingKey,
) -> jni::errors::Result<JObject<'a>> {
    let encoded = usk.to_bytes(Era::Orchard);
    let bytes = env.byte_array_from_slice(encoded.expose_secret())?;
    env.new_object(
        "cash/z/ecc/android/sdk/internal/model/JniAccountUsk",
        "([B[B)V",
        &[
            (&env.byte_array_from_slice(account_uuid.expose_uuid().as_bytes())?).into(),
            (&bytes).into(),
        ],
    )
}

fn encode_transaction<'a>(
    env: &mut JNIEnv<'a>,
    height: u64,
    txid_bytes: Vec<u8>,
) -> jni::errors::Result<JObject<'a>> {
    let java_byte_array = env.byte_array_from_slice(&txid_bytes)?;
    env.new_object(
        "cash/z/ecc/android/sdk/internal/model/JniTransaction",
        "(J[B)V",
        &[JValue::Long(height as jlong), (&java_byte_array).into()],
    )
}

fn decode_usk(env: &JNIEnv, usk: JByteArray) -> anyhow::Result<UnifiedSpendingKey> {
    let usk_bytes = secret_from_jni(env, usk)?;

    // The remainder of the function is safe.
    UnifiedSpendingKey::from_bytes(Era::Orchard, usk_bytes.expose_secret()).map_err(|e| match e {
        DecodingError::EraMismatch(era) => anyhow!(
            "Spending key was from era {:?}, but {:?} was expected.",
            era,
            Era::Orchard
        ),
        e => anyhow!(
            "An error occurred decoding the provided unified spending key: {:?}",
            e
        ),
    })
}

/// Adds the next available account-level spend authority, given the current set of
/// [ZIP 316] account identifiers known, to the wallet database.
///
/// Returns the newly created [ZIP 316] account identifier, along with the binary encoding
/// of the [`UnifiedSpendingKey`] for the newly created account. The caller should store
/// the returned spending key in a secure fashion.
///
/// If `seed` was imported from a backup and this method is being used to restore a
/// previous wallet state, you should use this method to add all of the desired
/// accounts before scanning the chain from the seed's birthday height.
///
/// By convention, wallets should only allow a new account to be generated after funds
/// have been received by the currently-available account (in order to enable
/// automated account recovery).
///
/// [ZIP 316]: https://zips.z.cash/zip-0316
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_createAccount<'local>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_data: JString<'local>,
    network_id: jint,
    account_name: JString<'local>,
    key_source: JString<'local>,
    seed: JByteArray<'local>,
    treestate: JByteArray<'local>,
    recover_until: jlong,
) -> jobject {
    let res = catch_unwind(&mut env, |env| {
        let network = parse_network(network_id as u32)?;
        let mut db_data = wallet_db(env, network, db_data)?;
        let seed = secret_from_jni(env, seed)?;
        let treestate = parse_treestate(env, treestate)?;
        let recover_until = recover_until.try_into().ok();

        let birthday =
            AccountBirthday::from_treestate(treestate, recover_until).map_err(|e| match e {
                BirthdayError::HeightInvalid(e) => {
                    anyhow!("Invalid TreeState: Invalid height: {}", e)
                }
                BirthdayError::Decode(e) => {
                    anyhow!("Invalid TreeState: Invalid frontier encoding: {}", e)
                }
                // `BirthdayError` is `#[non_exhaustive]`; this arm is unreachable
                // against enum versions that expose only the variants above.
                #[allow(unreachable_patterns)]
                _ => anyhow!("Invalid TreeState: unrecognized birthday error"),
            })?;

        let account_name = java_string_to_rust(env, &account_name)?;
        let key_source = java_nullable_string_to_rust(env, &key_source)?;

        let (account_uuid, usk) = db_data
            .create_account(
                &account_name,
                &seed,
                &birthday,
                key_source.as_ref().map(|s| s.as_ref()),
            )
            .map_err(|e| anyhow!("Error while initializing accounts: {}", e))?;

        Ok(encode_usk(env, account_uuid, usk)?.into_raw())
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

/// Marker prefix for an `import_account_ufvk` failure caused by
/// [`SqliteClientError::CorruptedData`] cross-pool checkpoint-parity errors raised by
/// `rewind_to_chain_state` (`zcash_client_sqlite::wallet::rewind_to_chain_state`), which are
/// transient rather than genuine database corruption: parity across pools is restored the next
/// time blocks are scanned. Mirrors `ImportAccountErrors` on the Kotlin side, which matches on
/// this exact string via `isCheckpointsNotReady`.
const IMPORT_CHECKPOINTS_NOT_READY_MARKER: &str = "ImportAccountCheckpointsNotReady";

/// Maps an `import_account_ufvk` failure to the JNI-level error.
///
/// The cross-pool checkpoint-parity `CorruptedData` errors raised by `rewind_to_chain_state`
/// are tagged with [`IMPORT_CHECKPOINTS_NOT_READY_MARKER`] so the Kotlin side can distinguish
/// this transient, retryable condition from other, genuinely fatal, import failures. All other
/// errors keep the legacy `"Error while initializing accounts: {}"` wrapping.
fn map_import_account_error(e: SqliteClientError) -> anyhow::Error {
    match &e {
        SqliteClientError::CorruptedData(msg)
            if msg.ends_with("should have the same checkpoints") =>
        {
            anyhow!(
                "{}: the wallet's checkpoints are not yet in sync across shielded pools; this \
                 can happen transiently on newly-imported or recently-upgraded wallets and \
                 typically resolves once more blocks are scanned. Underlying error: {}",
                IMPORT_CHECKPOINTS_NOT_READY_MARKER,
                e
            )
        }
        _ => anyhow!("Error while initializing accounts: {}", e),
    }
}

/// Tells the wallet to track an account using a unified full viewing key.
///
/// Returns details about the imported account, including the unique account identifier for
/// the newly-created wallet database entry. Unlike the other account creation APIs
/// ([`Self::create_account`] and [`Self::import_account_hd`]), no spending key is returned
/// because the wallet has no information about how the UFVK was derived.
///
/// Certain optimizations are possible for accounts which will never be used to spend funds.
/// If `purpose` is 1 (ViewOnly), the wallet may choose to optimize for this case, in which
/// case any attempt to spend funds from the account will result in an error.
///
/// The [`WalletWrite`] trait documentation has more details about account creation and import.
///
/// # Arguments
/// - `account_name`: A human-readable name for the account.
/// - `key_source`: A string identifier or other metadata describing the source of the seed.
///   This is treated as opaque metadata by the wallet backend; it is provided for use by
///   applications which need to track additional identifying information for an account.
/// - `ufvk_str`: The UFVK used to detect transactions involving the account.
/// - `treestate`: The tree state corresponding to the last block prior to the wallet's
///   birthday height.
/// - `recover_until`: An optional height at which the wallet should exit "recovery mode". In
///   order to avoid confusing shifts in wallet balance and spendability that may temporarily be
///   visible to a user during the process of recovering from seed, wallets may optionally set a
///   "recover until" height. The wallet is considered to be in "recovery mode" until there
///   exist no unscanned ranges between the wallet's birthday height and the provided
///   `recover_until` height, exclusive.
/// - `purpose`: 0 (Spending) if data required for spending should be tracked by the wallet,
///   or 1 (ViewOnly) if the account will never be used to spend funds.
/// - `seed_fingerprint_bytes`: the [seed fingerprint]. Only used if `purpose` is 0 (Spending).
/// - `hd_account_index_raw`: the ZIP 32 account index. Only used if `purpose` is 0 (Spending).
///
/// [seed fingerprint]: https://zips.z.cash/zip-0032#seed-fingerprints
///
/// # Panics
///
/// Panics if the length of the seed is not between 32 and 252 bytes inclusive.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_importAccountUfvk<'local>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_data: JString<'local>,
    network_id: jint,
    account_name: JString<'local>,
    key_source: JString<'local>,
    ufvk_str: JString<'local>,
    treestate: JByteArray<'local>,
    recover_until: jlong,
    purpose: jint,
    seed_fingerprint_bytes: JByteArray<'local>,
    hd_account_index_raw: jlong,
) -> jobject {
    let res = catch_unwind(&mut env, |env| {
        let network = parse_network(network_id as u32)?;
        let mut db_data = wallet_db(env, network, db_data)?;
        let ufvk = parse_ufvk(env, ufvk_str, &network)?;
        let treestate = parse_treestate(env, treestate)?;
        let recover_until = recover_until.try_into().ok();

        let birthday =
            AccountBirthday::from_treestate(treestate, recover_until).map_err(|e| match e {
                BirthdayError::HeightInvalid(e) => {
                    anyhow!("Invalid TreeState: Invalid height: {}", e)
                }
                BirthdayError::Decode(e) => {
                    anyhow!("Invalid TreeState: Invalid frontier encoding: {}", e)
                }
                // `BirthdayError` is `#[non_exhaustive]`; this arm is unreachable
                // against enum versions that expose only the variants above.
                #[allow(unreachable_patterns)]
                _ => anyhow!("Invalid TreeState: unrecognized birthday error"),
            })?;

        let account_name = java_string_to_rust(env, &account_name)?;
        let key_source = java_nullable_string_to_rust(env, &key_source)?;

        let purpose = match purpose {
            0 => {
                let seed_fingerprint =
                    utils::java_nullable_bytes_to_rust(env, &seed_fingerprint_bytes)?
                        .and_then(|b| b.as_slice().try_into().ok())
                        .map(SeedFingerprint::from_bytes);

                let hd_account_index = zip32_account_index_from_jlong(hd_account_index_raw).ok();

                let derivation = seed_fingerprint
                    .zip(hd_account_index)
                    .map(|(seed_fp, idx)| Zip32Derivation::new(seed_fp, idx));

                Ok(AccountPurpose::Spending { derivation })
            }
            1 => Ok(AccountPurpose::ViewOnly),
            _ => Err(anyhow!(
                "Account purpose must be either 0 (Spending) or 1 (ViewOnly)"
            )),
        }?;

        let account = db_data
            .import_account_ufvk(
                &account_name,
                &ufvk,
                &birthday,
                purpose,
                key_source.as_ref().map(|s| s.as_ref()),
            )
            .map_err(map_import_account_error)?;

        Ok(encode_account(env, &network, account)?.into_raw())
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

/// Checks whether the given seed is relevant to any of the derived accounts in the wallet.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_isSeedRelevantToAnyDerivedAccounts<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_data: JString<'local>,
    seed: JByteArray<'local>,
    network_id: jint,
) -> jboolean {
    let res = catch_unwind(&mut env, |env| {
        let network = parse_network(network_id as u32)?;
        let db_data = wallet_db(env, network, db_data)?;
        let seed = secret_from_jni(env, seed)?;

        // Replicate the logic from `initWalletDb`.
        Ok(match db_data.seed_relevance_to_derived_accounts(&seed)? {
            SeedRelevance::Relevant { .. } | SeedRelevance::NoAccounts => JNI_TRUE,
            SeedRelevance::NotRelevant | SeedRelevance::NoDerivedAccounts => JNI_FALSE,
        })
    });
    unwrap_exc_or(&mut env, res, JNI_FALSE)
}

/// Deletes the specified account, and all transactions that exclusively involve it, from the
/// wallet database.
///
/// WARNING: This is a destructive operation and may result in the permanent loss of
/// potentially important information that is not recoverable from chain data.
///
/// Returns `true` on success, or `false` if an error is raised.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_deleteAccount<'local>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_data: JString<'local>,
    account_uuid: JByteArray<'local>,
    network_id: jint,
) -> jboolean {
    let res = catch_unwind(&mut env, |env| {
        let network = parse_network(network_id as u32)?;
        let mut db_data = wallet_db(env, network, db_data)?;
        let account_uuid = account_id_from_jni(env, account_uuid)?;

        db_data.delete_account(account_uuid)?;

        Ok(JNI_TRUE)
    });
    unwrap_exc_or(&mut env, res, JNI_FALSE)
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_getCurrentAddress<'local>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_data: JString<'local>,
    account_uuid: JByteArray<'local>,
    network_id: jint,
) -> jstring {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustBackend.getCurrentAddress").entered();
        let network = parse_network(network_id as u32)?;
        let db_data = wallet_db(env, network, db_data)?;
        let account_uuid = account_id_from_jni(env, account_uuid)?;

        match db_data.get_last_generated_address_matching(
            account_uuid,
            UnifiedAddressRequest::AllAvailableKeys,
        ) {
            Ok(Some(addr)) => {
                let addr_str = r0::encode_ua(&addr, &network);
                let output = env
                    .new_string(addr_str)
                    .expect("Couldn't create Java string!");
                Ok(output.into_raw())
            }
            Ok(None) => Err(anyhow!("{:?} is not known to the wallet", account_uuid)),
            Err(e) => Err(anyhow!("Error while fetching address: {}", e)),
        }
    });

    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

fn encode_single_use_taddr<'a>(
    env: &mut JNIEnv<'a>,
    network: &Network,
    address: &TransparentAddress,
    gap_position: u32,
    gap_limit: u32,
) -> jni::errors::Result<JObject<'a>> {
    let address_str = address.encode(&network);
    env.new_object(
        "cash/z/ecc/android/sdk/internal/model/JniSingleUseTransparentAddress",
        "(Ljava/lang/String;II)V",
        &[
            (&env.new_string(address_str)?).into(),
            JValue::Int(i32::try_from(gap_position).expect("child index fits in u31")),
            JValue::Int(i32::try_from(gap_limit).expect("child index fits in u31")),
        ],
    )
}

/// Generates and returns an ephemeral address for one-time use, such as when receiving a swap from
/// a decentralized exchange.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_getSingleUseTaddr<'local>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_data: JString<'local>,
    network_id: jint,
    account_uuid: JByteArray<'local>,
) -> jobject {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustBackend.getSingleUseTaddr").entered();
        let network = parse_network(network_id as u32)?;
        let mut db_data = wallet_db(env, network, db_data)?;
        let account_uuid = account_id_from_jni(env, account_uuid)?;

        match db_data.reserve_next_n_ephemeral_addresses(account_uuid, 1) {
            Ok(addrs) => {
                if let Some((addr, meta)) = addrs.first() {
                    match meta.exposure() {
                        Exposure::Exposed {
                            gap_metadata:
                                GapMetadata::InGap {
                                    gap_position,
                                    gap_limit,
                                },
                            ..
                        } => Ok(encode_single_use_taddr(
                            env,
                            &network,
                            addr,
                            gap_position,
                            gap_limit,
                        )?
                        .into_raw()),
                        _ => Err(anyhow!(
                            "Exposure metadata invalid for a newly generated address."
                        )),
                    }
                } else {
                    Err(anyhow!("Unable to reserve a new one-time-use address"))
                }
            }
            Err(e) => Err(anyhow!(
                "Error while generating one-time-use address: {}",
                e
            )),
        }
    });

    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

bitflags! {
    /// A set of bitflags used to specify the types of receivers a unified address can contain.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct ReceiverFlags: u32 {
        /// The requested address can receive transparent p2pkh outputs.
        const P2PKH = 0b00000001;
        /// The requested address can receive Sapling outputs.
        const SAPLING = 0b00000100;
        /// The requested address can receive Orchard outputs.
        const ORCHARD = 0b00001000;
    }
}

impl ReceiverFlags {
    fn address_request(&self) -> Result<UnifiedAddressRequest, ReceiverRequirementError> {
        UnifiedAddressRequest::custom(
            if self.contains(ReceiverFlags::ORCHARD) {
                ReceiverRequirement::Require
            } else {
                ReceiverRequirement::Omit
            },
            if self.contains(ReceiverFlags::SAPLING) {
                ReceiverRequirement::Require
            } else {
                ReceiverRequirement::Omit
            },
            if self.contains(ReceiverFlags::P2PKH) {
                ReceiverRequirement::Require
            } else {
                ReceiverRequirement::Omit
            },
        )
    }
}

/// Returns a newly-generated unified payment address for the specified account, with the next
/// available diversifier and the specified set of receivers.
///
/// The set of receivers to include in the generated address is specified by a byte which may have
/// any of the following bits set:
/// * P2PKH = 0b00000001
/// * SAPLING = 0b00000100
/// * ORCHARD = 0b00001000
///
/// Note that at present, p2pkh-only unified addresses are not supported.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_getNextAvailableAddress<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_data: JString<'local>,
    account_uuid: JByteArray<'local>,
    receiver_flags: jint,
    network_id: jint,
) -> jstring {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustBackend.getNextAvailableAddress").entered();
        let network = parse_network(network_id as u32)?;
        let mut db_data = wallet_db(env, network, db_data)?;
        let account_uuid = account_id_from_jni(env, account_uuid)?;

        let receiver_flags = <u32>::try_from(receiver_flags)
            .ok()
            .and_then(ReceiverFlags::from_bits)
            .ok_or_else(|| anyhow!("Invalid unified address receiver flags {}", receiver_flags))?;
        let address_request = receiver_flags.address_request().map_err(|_| {
            anyhow!(
                "Could not generate a valid unified address for flags {}",
                receiver_flags.bits()
            )
        })?;

        match db_data.get_next_available_address(account_uuid, address_request) {
            Ok(Some((ua, _))) => {
                let addr_str = r0::encode_ua(&ua, &network);
                let output = env
                    .new_string(addr_str)
                    .expect("Couldn't create Java string!");
                Ok(output.into_raw())
            }
            Ok(None) => Err(anyhow!(
                "No payment address was available for account {:?}",
                account_uuid
            )),
            Err(e) => Err(anyhow!("Error while fetching address: {}", e)),
        }
    });

    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

/// Returns the transparent receiver within the given Unified Address, if any.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_getTransparentReceiverForUnifiedAddress<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    ua: JString<'local>,
) -> jstring {
    let res = catch_unwind(&mut env, |env| {
        let _span =
            tracing::info_span!("RustBackend.getTransparentReceiverForUnifiedAddress").entered();
        let (network, ua) = parse_ua(env, ua)?;

        if let Some(taddr) = ua.transparent() {
            let taddr = match taddr {
                TransparentAddress::PublicKeyHash(data) => {
                    ZcashAddress::from_transparent_p2pkh(network, *data)
                }
                TransparentAddress::ScriptHash(data) => {
                    ZcashAddress::from_transparent_p2sh(network, *data)
                }
            };

            let output = env
                .new_string(taddr.encode())
                .expect("Couldn't create Java string!");
            Ok(output.into_raw())
        } else {
            Err(anyhow!(
                "Unified Address doesn't contain a transparent receiver"
            ))
        }
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

/// Returns the Sapling receiver within the given Unified Address, if any.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_getSaplingReceiverForUnifiedAddress<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    ua: JString<'local>,
) -> jstring {
    let res = catch_unwind(&mut env, |env| {
        let _span =
            tracing::info_span!("RustBackend.getSaplingReceiverForUnifiedAddress").entered();
        let (network, ua) = parse_ua(env, ua)?;

        if let Some(addr) = ua.sapling() {
            let output = env
                .new_string(ZcashAddress::from_sapling(network, addr.to_bytes()).encode())
                .expect("Couldn't create Java string!");
            Ok(output.into_raw())
        } else {
            Err(anyhow!(
                "Unified Address doesn't contain a Sapling receiver"
            ))
        }
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

/// Returns a list of the transparent receivers for the diversified unified addresses that have
/// been allocated for the provided account.
///
/// # Safety
///
/// - `db_data` must be non-null and valid for reads for `db_data_len` bytes, and it must have an
///   alignment of `1`. Its contents must be a string representing a valid system path in the
///   operating system's preferred representation.
/// - The memory referenced by `db_data` must not be mutated for the duration of the function call.
/// - The total size `db_data_len` must be no larger than `isize::MAX`. See the safety
///   documentation of pointer::offset.
/// - Call [`zcashlc_free_keys`] to free the memory associated with the returned pointer
///   when done using it.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_listTransparentReceivers<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_data: JString<'local>,
    account_uuid: JByteArray<'local>,
    network_id: jint,
) -> jobjectArray {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustBackend.listTransparentReceivers").entered();
        let network = parse_network(network_id as u32)?;
        let zcash_network = network.network_type();
        let db_data = wallet_db(env, network, db_data)?;
        let account = account_id_from_jni(env, account_uuid)?;

        // Zashi does not support standalone keys, so we do not request standalone receivers.
        match db_data.get_transparent_receivers(account, true, false) {
            Ok(receivers) => {
                let transparent_receivers = receivers
                    .keys()
                    .map(|taddr| {
                        let taddr = match taddr {
                            TransparentAddress::PublicKeyHash(data) => {
                                ZcashAddress::from_transparent_p2pkh(zcash_network, *data)
                            }
                            TransparentAddress::ScriptHash(data) => {
                                ZcashAddress::from_transparent_p2sh(zcash_network, *data)
                            }
                        };
                        taddr.encode()
                    })
                    .collect::<Vec<_>>();

                Ok(utils::rust_vec_to_java(
                    env,
                    transparent_receivers,
                    "java/lang/String",
                    |env, taddr| env.new_string(taddr),
                )?
                .into_raw())
            }
            Err(e) => Err(anyhow!("Error while fetching address: {}", e)),
        }
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_isValidSpendingKey<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    usk: JByteArray<'local>,
) -> jboolean {
    let res = panic::catch_unwind(|| {
        let _span = tracing::info_span!("RustBackend.isValidSpendingKey").entered();
        let _usk = decode_usk(&env, usk)?;
        Ok(JNI_TRUE)
    });
    unwrap_exc_or(&mut env, res, JNI_FALSE)
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_isValidSaplingAddress<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    addr: JString<'local>,
    network_id: jint,
) -> jboolean {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustBackend.isValidSaplingAddress").entered();
        let network = parse_network(network_id as u32)?;
        let addr = utils::java_string_to_rust(env, &addr)?;

        match Address::decode(&network, &addr) {
            Some(addr) => match addr {
                Address::Sapling(_) => Ok(JNI_TRUE),
                Address::Transparent(_) | Address::Unified(_) | Address::Tex(_) => Ok(JNI_FALSE),
            },
            None => Err(anyhow!("Address is for the wrong network")),
        }
    });
    unwrap_exc_or(&mut env, res, JNI_FALSE)
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_isValidTransparentAddress<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    addr: JString<'local>,
    network_id: jint,
) -> jboolean {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustBackend.isValidTransparentAddress").entered();
        let network = parse_network(network_id as u32)?;
        let addr = utils::java_string_to_rust(env, &addr)?;

        match Address::decode(&network, &addr) {
            Some(addr) => match addr {
                Address::Sapling(_) | Address::Unified(_) | Address::Tex(_) => Ok(JNI_FALSE),
                Address::Transparent(_) => Ok(JNI_TRUE),
            },
            None => Err(anyhow!("Address is for the wrong network")),
        }
    });
    unwrap_exc_or(&mut env, res, JNI_FALSE)
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_isValidUnifiedAddress<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    addr: JString<'local>,
    network_id: jint,
) -> jboolean {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustBackend.isValidUnifiedAddress").entered();
        let network = parse_network(network_id as u32)?;
        let addr = utils::java_string_to_rust(env, &addr)?;

        match Address::decode(&network, &addr) {
            Some(addr) => match addr {
                Address::Unified(_) => Ok(JNI_TRUE),
                Address::Sapling(_) | Address::Transparent(_) | Address::Tex(_) => Ok(JNI_FALSE),
            },
            None => Err(anyhow!("Address is for the wrong network")),
        }
    });
    unwrap_exc_or(&mut env, res, JNI_FALSE)
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_isValidTexAddress<'local>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    addr: JString<'local>,
    network_id: jint,
) -> jboolean {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustBackend.isValidTexAddress").entered();
        let network = parse_network(network_id as u32)?;
        let addr = utils::java_string_to_rust(env, &addr)?;

        match Address::decode(&network, &addr) {
            Some(addr) => match addr {
                Address::Sapling(_) | Address::Transparent(_) | Address::Unified(_) => {
                    Ok(JNI_FALSE)
                }
                Address::Tex(_) => Ok(JNI_TRUE),
            },
            None => Err(anyhow!("Address is for the wrong network")),
        }
    });
    unwrap_exc_or(&mut env, res, JNI_FALSE)
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_getTotalTransparentBalance<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_data: JString<'local>,
    address: JString<'local>,
    network_id: jint,
) -> jlong {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustBackend.getTotalTransparentBalance").entered();
        let network = parse_network(network_id as u32)?;
        let db_data = wallet_db(env, network, db_data)?;
        let addr = utils::java_string_to_rust(env, &address)?;
        let taddr = TransparentAddress::decode(&network, &addr)?;

        let min_confirmations = NonZeroU32::MIN;

        let (target, _) = db_data
            .get_target_and_anchor_heights(min_confirmations)
            .map_err(|e| anyhow!("Error while fetching target height: {}", e))?
            .context("Target height not available; scan required.")?;

        let amount = db_data
            .get_spendable_transparent_outputs(
                &taddr,
                target,
                wallet::ConfirmationsPolicy::MIN,
                CoinbaseFilter::AllTransparentOutputs,
                // Balance display, not a spend selection — show the true total regardless of any
                // lock another in-flight proposal might hold, matching pre-locking behavior.
                LockFilter::Unfiltered,
            )
            .map_err(|e| anyhow!("Error while fetching verified balance: {}", e))?
            .iter()
            .map(|utxo| utxo.txout().value())
            .sum::<Option<Zatoshis>>()
            .ok_or_else(|| anyhow!("Balance overflowed MAX_MONEY"))?;

        Ok(ZatBalance::from(amount).into())
    });

    unwrap_exc_or(&mut env, res, -1)
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_getMemoAsUtf8<'local>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_data: JString<'local>,
    txid_bytes: JByteArray<'local>,
    pool_type: jint,
    output_index: jint,
    network_id: jint,
) -> jstring {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustBackend.getMemoAsUtf8").entered();
        let network = parse_network(network_id as u32)?;
        let db_data = wallet_db(env, network, db_data)?;

        let txid = parse_txid(env, txid_bytes)?;
        let protocol = parse_protocol(pool_type)?;
        let output_index = u16::try_from(output_index)?;

        let memo = db_data
            .get_memo(NoteId::new(txid, protocol, output_index))
            .map_err(|e| anyhow!("An error occurred retrieving the memo, {}", e))
            .and_then(|memo| match memo {
                Some(Memo::Empty) => Ok("".to_string()),
                Some(Memo::Text(memo)) => Ok(memo.into()),
                None => Err(anyhow!("Memo not available")),
                _ => Err(anyhow!("This memo does not contain UTF-8 text")),
            })?;

        let output = env.new_string(memo).expect("Couldn't create Java string!");
        Ok(output.into_raw())
    });

    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

fn encode_blockmeta<'a>(env: &mut JNIEnv<'a>, meta: BlockMeta) -> jni::errors::Result<JObject<'a>> {
    let block_hash = env.byte_array_from_slice(&meta.block_hash.0)?;
    env.new_object(
        "cash/z/ecc/android/sdk/internal/model/JniBlockMeta",
        "(J[BJJJ)V",
        &[
            JValue::Long(i64::from(u32::from(meta.height))),
            (&block_hash).into(),
            JValue::Long(i64::from(meta.block_time)),
            JValue::Long(i64::from(meta.sapling_outputs_count)),
            JValue::Long(i64::from(meta.orchard_actions_count)),
        ],
    )
}

fn decode_blockmeta(env: &mut JNIEnv, obj: JObject) -> anyhow::Result<BlockMeta> {
    fn long_as_u32(env: &mut JNIEnv, obj: &JObject, name: &str) -> anyhow::Result<u32> {
        Ok(u32::try_from(env.get_field(obj, name, "J")?.j()?)?)
    }

    fn byte_array<const N: usize>(
        env: &mut JNIEnv,
        obj: &JObject,
        name: &str,
    ) -> anyhow::Result<[u8; N]> {
        let field = JByteArray::from(env.get_field(obj, name, "[B")?.l()?);
        Ok(utils::java_bytes_to_rust(env, &field)?[..].try_into()?)
    }

    Ok(BlockMeta {
        height: BlockHeight::from_u32(long_as_u32(env, &obj, "height")?),
        block_hash: BlockHash(byte_array(env, &obj, "hash")?),
        block_time: long_as_u32(env, &obj, "time")?,
        sapling_outputs_count: long_as_u32(env, &obj, "saplingOutputsCount")?,
        orchard_actions_count: long_as_u32(env, &obj, "orchardOutputsCount")?,
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_writeBlockMetadata<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_cache: JString<'local>,
    block_meta: JObjectArray<'local>,
) {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustBackend.writeBlockMetadata").entered();
        let block_db = block_db(env, db_cache)?;

        let block_meta = {
            let count = env.get_array_length(&block_meta)?;
            (0..count)
                .scan(env, |env, i| {
                    Some(
                        env.get_object_array_element(&block_meta, i)
                            .map_err(|e| e.into())
                            .and_then(|jobj| decode_blockmeta(env, jobj)),
                    )
                })
                .collect::<Result<Vec<_>, _>>()?
        };

        block_db
            .write_block_metadata(&block_meta)
            .map_err(|e| anyhow!("Failed to write block metadata to FsBlockDb: {:?}", e))
    });
    unwrap_exc_or(&mut env, res, ())
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_getLatestCacheHeight<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    fsblockdb_root: JString<'local>,
) -> jlong {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustBackend.getLatestCacheHeight").entered();
        let block_db = block_db(env, fsblockdb_root)?;

        match block_db.get_max_cached_height() {
            Ok(Some(block_height)) => Ok(i64::from(u32::from(block_height))),
            // Use -1 to return null across the FFI.
            Ok(None) => Ok(-1),
            Err(e) => Err(anyhow!(
                "Failed to read block metadata from FsBlockDb: {:?}",
                e
            )),
        }
    });
    unwrap_exc_or(&mut env, res, -1)
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_findBlockMetadata<'local>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    fsblockdb_root: JString<'local>,
    height: jlong,
) -> jobject {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustBackend.findBlockMetadata").entered();
        let block_db = block_db(env, fsblockdb_root)?;
        let height = BlockHeight::try_from(height)?;

        match block_db.find_block(height) {
            Ok(Some(meta)) => Ok(encode_blockmeta(env, meta)?.into_raw()),
            Ok(None) => Ok(ptr::null_mut()),
            Err(e) => Err(anyhow!(
                "Failed to read block metadata from FsBlockDb: {:?}",
                e
            )),
        }
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_rewindBlockMetadataToHeight<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    fsblockdb_root: JString<'local>,
    height: jlong,
) {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustBackend.rewindBlockMetadataToHeight").entered();
        let block_db = block_db(env, fsblockdb_root)?;
        let height = BlockHeight::try_from(height)?;

        block_db.truncate_to_height(height).map_err(|e| {
            anyhow!(
                "Error while rewinding block metadata DB to height {}: {}",
                height,
                e
            )
        })
    });

    unwrap_exc_or(&mut env, res, ())
}

fn encode_rewind_result<'a>(
    env: &mut JNIEnv<'a>,
    requested_height: BlockHeight,
    rewind_result: Result<BlockHeight, SqliteClientError>,
) -> anyhow::Result<JObject<'a>> {
    match rewind_result {
        Ok(height) => Ok(env.new_object(
            "cash/z/ecc/android/sdk/internal/model/JniRewindResult$Success",
            "(J)V",
            &[JValue::Long(u32::from(height).into())],
        )?),
        Err(SqliteClientError::RequestedRewindInvalid {
            safe_rewind_height: Some(safe_rewind_height),
            ..
        }) => Ok(env.new_object(
            "cash/z/ecc/android/sdk/internal/model/JniRewindResult$Invalid",
            "(JJ)V",
            &[
                JValue::Long(u32::from(safe_rewind_height).into()),
                JValue::Long(u32::from(requested_height).into()),
            ],
        )?),
        Err(e) => Err(anyhow!(
            "Error while rewinding data DB to height {}: {}",
            requested_height,
            e,
        )),
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_rewindToHeight<'local>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_data: JString<'local>,
    height: jlong,
    network_id: jint,
) -> jobject {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustBackend.rewindToHeight").entered();
        let network = parse_network(network_id as u32)?;
        let mut db_data = wallet_db(env, network, db_data)?;

        let height = BlockHeight::try_from(height)?;
        let rewind_result = db_data.truncate_to_height(height);

        Ok(encode_rewind_result(env, height, rewind_result)?.into_raw())
    });

    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

/// Truncates the data database to the specified chain state.
///
/// In contrast to `rewindToHeight`, this function allows the caller to truncate the wallet
/// database to a precise height by providing additional chain state information needed for
/// note commitment tree maintenance after the truncation.
///
/// The `chain_state` parameter is a protobuf-encoded `TreeState` value representing the chain
/// state at the height to which the database should be truncated.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_truncateToChainState<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_data: JString<'local>,
    chain_state: JByteArray<'local>,
    network_id: jint,
) {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustBackend.truncateToChainState").entered();
        let network = parse_network(network_id as u32)?;
        let mut db_data = wallet_db(env, network, db_data)?;
        let chain_state = parse_treestate(env, chain_state)?.to_chain_state()?;

        db_data
            .truncate_to_chain_state(chain_state)
            .map_err(|e| anyhow!("Error while truncating to chain state: {}", e))?;

        Ok(())
    });

    unwrap_exc_or(&mut env, res, ())
}

fn decode_subtree_root<H>(
    env: &mut JNIEnv,
    obj: JObject,
    node_parser: impl FnOnce(&[u8]) -> std::io::Result<H>,
) -> anyhow::Result<CommitmentTreeRoot<H>> {
    fn long_as_u32(env: &mut JNIEnv, obj: &JObject, name: &str) -> anyhow::Result<u32> {
        Ok(u32::try_from(env.get_field(obj, name, "J")?.j()?)?)
    }

    fn byte_array(env: &mut JNIEnv, obj: &JObject, name: &str) -> anyhow::Result<Vec<u8>> {
        let field = JByteArray::from(env.get_field(obj, name, "[B")?.l()?);
        utils::java_bytes_to_rust(env, &field)
    }

    Ok(CommitmentTreeRoot::from_parts(
        BlockHeight::from_u32(long_as_u32(env, &obj, "completingBlockHeight")?),
        node_parser(&byte_array(env, &obj, "rootHash")?[..])?,
    ))
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_putSubtreeRoots<'local>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_data: JString<'local>,
    sapling_start_index: jlong,
    sapling_roots: JObjectArray<'local>,
    orchard_start_index: jlong,
    orchard_roots: JObjectArray<'local>,
    ironwood_start_index: jlong,
    ironwood_roots: JObjectArray<'local>,
    network_id: jint,
) {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustBackend.putSubtreeRoots").entered();
        let network = parse_network(network_id as u32)?;
        let mut db_data = wallet_db(env, network, db_data)?;

        fn parse_roots<H>(
            env: &mut JNIEnv,
            roots: JObjectArray,
            node_parser: impl Fn(&[u8]) -> std::io::Result<H>,
        ) -> anyhow::Result<Vec<CommitmentTreeRoot<H>>> {
            let count = env.get_array_length(&roots)?;
            (0..count)
                .scan(env, |env, i| {
                    Some(
                        env.get_object_array_element(&roots, i)
                            .map_err(|e| e.into())
                            .and_then(|jobj| decode_subtree_root(env, jobj, &node_parser)),
                    )
                })
                .collect::<Result<Vec<_>, _>>()
        }

        let sapling_start_index = if sapling_start_index >= 0 {
            sapling_start_index as u64
        } else {
            return Err(anyhow!("Sapling start index must be nonnegative."));
        };
        let sapling_roots = parse_roots(env, sapling_roots, |n| sapling::Node::read(n))?;

        let orchard_start_index = if orchard_start_index >= 0 {
            orchard_start_index as u64
        } else {
            return Err(anyhow!("Orchard start index must be nonnegative."));
        };
        let orchard_roots = parse_roots(env, orchard_roots, |n| {
            orchard::tree::MerkleHashOrchard::read(n)
        })?;

        // Ironwood is Orchard note-version V3 and shares Orchard's commitment-tree machinery, so
        // its subtree roots are Orchard-shaped too — reuse the same hash type/parser.
        let ironwood_start_index = if ironwood_start_index >= 0 {
            ironwood_start_index as u64
        } else {
            return Err(anyhow!("Ironwood start index must be nonnegative."));
        };
        let ironwood_roots = parse_roots(env, ironwood_roots, |n| {
            orchard::tree::MerkleHashOrchard::read(n)
        })?;

        db_data
            .put_sapling_subtree_roots(sapling_start_index, &sapling_roots)
            .map_err(|e| anyhow!("Error while storing Sapling subtree roots: {}", e))?;

        db_data
            .put_orchard_subtree_roots(orchard_start_index, &orchard_roots)
            .map_err(|e| anyhow!("Error while storing Orchard subtree roots: {}", e))?;

        db_data
            .put_ironwood_subtree_roots(ironwood_start_index, &ironwood_roots)
            .map_err(|e| anyhow!("Error while storing Ironwood subtree roots: {}", e))?;

        Ok(())
    });

    unwrap_exc_or(&mut env, res, ())
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_updateChainTip<'local>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_data: JString<'local>,
    height: jlong,
    network_id: jint,
) {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustBackend.updateChainTip").entered();
        let network = parse_network(network_id as u32)?;
        let mut db_data = wallet_db(env, network, db_data)?;
        let height = BlockHeight::try_from(height)?;

        db_data
            .update_chain_tip(height)
            .map_err(|e| anyhow!("Error while updating chain tip to height {}: {}", height, e))
    });

    unwrap_exc_or(&mut env, res, ())
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_getFullyScannedHeight<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_data: JString<'local>,
    network_id: jint,
) -> jlong {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustBackend.getFullyScannedHeight").entered();
        let network = parse_network(network_id as u32)?;
        let db_data = wallet_db(env, network, db_data)?;

        match db_data.block_fully_scanned() {
            Ok(Some(metadata)) => Ok(i64::from(u32::from(metadata.block_height()))),
            // Use -1 to return null across the FFI.
            Ok(None) => Ok(-1),
            Err(e) => Err(anyhow!(
                "Failed to read block metadata from WalletDb: {:?}",
                e
            )),
        }
    });
    unwrap_exc_or(&mut env, res, -1)
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_getMaxScannedHeight<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_data: JString<'local>,
    network_id: jint,
) -> jlong {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustBackend.getMaxScannedHeight").entered();
        let network = parse_network(network_id as u32)?;
        let db_data = wallet_db(env, network, db_data)?;

        match db_data.block_max_scanned() {
            Ok(Some(metadata)) => Ok(i64::from(u32::from(metadata.block_height()))),
            // Use -1 to return null across the FFI.
            Ok(None) => Ok(-1),
            Err(e) => Err(anyhow!(
                "Failed to read block metadata from WalletDb: {:?}",
                e
            )),
        }
    });
    unwrap_exc_or(&mut env, res, -1)
}

const JNI_ACCOUNT_BALANCE: &str = "cash/z/ecc/android/sdk/internal/model/JniAccountBalance";

fn encode_account_balance<'a>(
    env: &mut JNIEnv<'a>,
    account_uuid: &AccountUuid,
    balance: &AccountBalance,
) -> jni::errors::Result<JObject<'a>> {
    let sapling_verified_balance = ZatBalance::from(balance.sapling_balance().spendable_value());
    let sapling_change_pending =
        ZatBalance::from(balance.sapling_balance().change_pending_confirmation());
    let sapling_value_pending =
        ZatBalance::from(balance.sapling_balance().value_pending_spendability());
    // Value the wallet sees as committed to a transaction proposal or PCZT (e.g. a migration
    // transfer's Orchard input notes from the moment it's proved) — was never plumbed through
    // this JNI boundary before, so the Kotlin side had no way to know this value existed at all,
    // and every *.total on the Kotlin WalletBalance silently omitted it (confirmed live
    // 2026-08-06 — the migration Balance Breakdown's whole "funds vanish" investigation).
    let sapling_locked = ZatBalance::from(balance.sapling_balance().locked_value());

    let orchard_verified_balance = ZatBalance::from(balance.orchard_balance().spendable_value());
    let orchard_change_pending =
        ZatBalance::from(balance.orchard_balance().change_pending_confirmation());
    let orchard_value_pending =
        ZatBalance::from(balance.orchard_balance().value_pending_spendability());
    let orchard_locked = ZatBalance::from(balance.orchard_balance().locked_value());

    let ironwood_verified_balance = ZatBalance::from(balance.ironwood_balance().spendable_value());
    let ironwood_change_pending =
        ZatBalance::from(balance.ironwood_balance().change_pending_confirmation());
    let ironwood_value_pending =
        ZatBalance::from(balance.ironwood_balance().value_pending_spendability());
    let ironwood_locked = ZatBalance::from(balance.ironwood_balance().locked_value());

    let unshielded = ZatBalance::from(balance.unshielded_balance().total());

    env.new_object(
        JNI_ACCOUNT_BALANCE,
        "([BJJJJJJJJJJJJJ)V",
        &[
            (&env.byte_array_from_slice(account_uuid.expose_uuid().as_bytes())?).into(),
            JValue::Long(sapling_verified_balance.into()),
            JValue::Long(sapling_change_pending.into()),
            JValue::Long(sapling_value_pending.into()),
            JValue::Long(sapling_locked.into()),
            JValue::Long(orchard_verified_balance.into()),
            JValue::Long(orchard_change_pending.into()),
            JValue::Long(orchard_value_pending.into()),
            JValue::Long(orchard_locked.into()),
            JValue::Long(ironwood_verified_balance.into()),
            JValue::Long(ironwood_change_pending.into()),
            JValue::Long(ironwood_value_pending.into()),
            JValue::Long(ironwood_locked.into()),
            JValue::Long(unshielded.into()),
        ],
    )
}

/// Returns a `JniWalletSummary` object, provided that `progress_numerator` is
/// nonnegative, `progress_denominator` is positive, and the represented ratio is in the
/// range 0.0 to 1.0 inclusive.
///
/// If these conditions are not met, this fails and leaves an `IllegalArgumentException`
/// pending.
fn encode_wallet_summary<'a>(
    env: &mut JNIEnv<'a>,
    summary: WalletSummary<AccountUuid>,
) -> anyhow::Result<JObject<'a>> {
    let account_balances = summary.account_balances().iter().collect::<Vec<_>>();

    let account_balances = utils::rust_vec_to_java(
        env,
        account_balances,
        JNI_ACCOUNT_BALANCE,
        |env, (account_uuid, balance)| encode_account_balance(env, account_uuid, balance),
    )?;

    let (recovery_progress_numerator, recovery_progress_denominator) =
        if let Some(recovery_progress) = summary.progress().recovery() {
            (
                env.new_object(
                    "java/lang/Long",
                    "(J)V",
                    &[JValue::Long(*recovery_progress.numerator() as i64)],
                )?,
                env.new_object(
                    "java/lang/Long",
                    "(J)V",
                    &[JValue::Long(*recovery_progress.denominator() as i64)],
                )?,
            )
        } else {
            (JObject::null(), JObject::null())
        };

    Ok(env.new_object(
        "cash/z/ecc/android/sdk/internal/model/JniWalletSummary",
        format!(
            "([L{};JJJJLjava/lang/Long;Ljava/lang/Long;JJJ)V",
            JNI_ACCOUNT_BALANCE
        ),
        &[
            (&account_balances).into(),
            JValue::Long(i64::from(u32::from(summary.chain_tip_height()))),
            JValue::Long(i64::from(u32::from(summary.fully_scanned_height()))),
            JValue::Long(*summary.progress().scan().numerator() as i64),
            JValue::Long(*summary.progress().scan().denominator() as i64),
            JValue::Object(&recovery_progress_numerator),
            JValue::Object(&recovery_progress_denominator),
            JValue::Long(summary.next_sapling_subtree_index() as i64),
            JValue::Long(summary.next_orchard_subtree_index() as i64),
            JValue::Long(summary.next_ironwood_subtree_index() as i64),
        ],
    )?)
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_getWalletSummary<'local>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_data: JString<'local>,
    network_id: jint,
) -> jobject {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustBackend.getWalletSummary").entered();
        let network = parse_network(network_id as u32)?;
        let db_data = wallet_db(env, network, db_data)?;

        match db_data
            .get_wallet_summary(wallet::ConfirmationsPolicy::default())
            .map_err(|e| anyhow!("Error while fetching scan progress: {}", e))?
        {
            Some(summary) => Ok(encode_wallet_summary(env, summary)?.into_raw()),
            None => Ok(ptr::null_mut()),
        }
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

fn encode_scan_range<'a>(
    env: &mut JNIEnv<'a>,
    scan_range: ScanRange,
) -> jni::errors::Result<JObject<'a>> {
    let priority = match scan_range.priority() {
        ScanPriority::Ignored => 0,
        ScanPriority::Scanned => 10,
        ScanPriority::Historic => 20,
        ScanPriority::OpenAdjacent => 30,
        ScanPriority::FoundNote => 40,
        ScanPriority::ChainTip => 50,
        ScanPriority::Verify => 60,
    };
    env.new_object(
        "cash/z/ecc/android/sdk/internal/model/JniScanRange",
        "(JJJ)V",
        &[
            JValue::Long(i64::from(u32::from(scan_range.block_range().start))),
            JValue::Long(i64::from(u32::from(scan_range.block_range().end))),
            JValue::Long(priority),
        ],
    )
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_suggestScanRanges<'local>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_data: JString<'local>,
    network_id: jint,
) -> jobjectArray {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustBackend.suggestScanRanges").entered();
        let network = parse_network(network_id as u32)?;
        let db_data = wallet_db(env, network, db_data)?;

        let ranges = db_data
            .suggest_scan_ranges()
            .map_err(|e| anyhow!("Error while fetching suggested scan ranges: {}", e))?;

        Ok(utils::rust_vec_to_java(
            env,
            ranges,
            "cash/z/ecc/android/sdk/internal/model/JniScanRange",
            |env, scan_range| encode_scan_range(env, scan_range),
        )?
        .into_raw())
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

fn encode_scan_summary<'a>(
    env: &mut JNIEnv<'a>,
    scan_summary: ScanSummary,
) -> anyhow::Result<JObject<'a>> {
    let scanned_range = scan_summary.scanned_range();
    Ok(env.new_object(
        "cash/z/ecc/android/sdk/internal/model/JniScanSummary",
        "(JJJJ)V",
        &[
            i64::from(u32::from(scanned_range.start)).into(),
            i64::from(u32::from(scanned_range.end)).into(),
            i64::try_from(scan_summary.spent_sapling_note_count())?.into(),
            i64::try_from(scan_summary.received_sapling_note_count())?.into(),
        ],
    )?)
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_scanBlocks<'local>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_cache: JString<'local>,
    db_data: JString<'local>,
    from_height: jlong,
    from_state: JByteArray<'local>,
    limit: jlong,
    network_id: jint,
) -> jobject {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustBackend.scanBlocks").entered();
        let network = parse_network(network_id as u32)?;
        let db_cache = block_db(env, db_cache)?;
        let mut db_data = wallet_db(env, network, db_data)?;
        let from_height = BlockHeight::try_from(from_height)?;
        let from_state = parse_treestate(env, from_state)?.to_chain_state()?;
        let limit = usize::try_from(limit)?;

        match scan_cached_blocks(
            &network,
            &db_cache,
            &mut db_data,
            from_height,
            &from_state,
            limit,
        ) {
            Ok(scan_summary) => Ok(encode_scan_summary(env, scan_summary)?.into_raw()),
            Err(e) => Err(anyhow!(
                "Rust error while scanning blocks (limit {:?}): {}",
                limit,
                e
            )),
        }
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

const TRANSACTION_STATUS_FILTER: &str =
    "cash/z/ecc/android/sdk/internal/model/JniTransactionStatusFilter";
const OUTPUT_STATUS_FILTER: &str = "cash/z/ecc/android/sdk/internal/model/JniOutputStatusFilter";

fn encode_transaction_data_request<'a>(
    env: &mut JNIEnv<'a>,
    net: NetworkType,
    transaction_data_request: TransactionDataRequest,
) -> jni::errors::Result<JObject<'a>> {
    match transaction_data_request {
        TransactionDataRequest::GetStatus(txid) => env.new_object(
            "cash/z/ecc/android/sdk/internal/model/JniTransactionDataRequest$GetStatus",
            "([B)V",
            &[(&env.byte_array_from_slice(txid.as_ref())?).into()],
        ),
        TransactionDataRequest::Enhancement(txid) => env.new_object(
            "cash/z/ecc/android/sdk/internal/model/JniTransactionDataRequest$Enhancement",
            "([B)V",
            &[(&env.byte_array_from_slice(txid.as_ref())?).into()],
        ),
        TransactionDataRequest::TransactionsInvolvingAddress(txs) => {
            let address = txs.address();
            let block_range_start = txs.block_range_start();
            let block_range_end = txs.block_range_end();
            let request_at = txs.request_at();
            let tx_status_filter = txs.tx_status_filter();
            let output_status_filter = txs.output_status_filter();

            let taddr = match address {
                TransparentAddress::PublicKeyHash(data) => {
                    ZcashAddress::from_transparent_p2pkh(net, data)
                }
                TransparentAddress::ScriptHash(data) => {
                    ZcashAddress::from_transparent_p2sh(net, data)
                }
            };

            let request_at = request_at.map_or(-1, |t| {
                t.duration_since(UNIX_EPOCH)
                    .expect("SystemTime should never be before the epoch")
                    .as_secs()
                    .try_into()
                    .expect("we have time before a SystemTime overflows i64")
            });

            let tx_status_filter = env.new_object(
                format!(
                    "{TRANSACTION_STATUS_FILTER}${}",
                    match tx_status_filter {
                        TransactionStatusFilter::Mined => {
                            "Mined"
                        }
                        TransactionStatusFilter::Mempool => {
                            "Mempool"
                        }
                        TransactionStatusFilter::All => {
                            "All"
                        }
                    }
                ),
                "()V",
                &[],
            )?;

            let output_status_filter = env.new_object(
                format!(
                    "{OUTPUT_STATUS_FILTER}${}",
                    match output_status_filter {
                        OutputStatusFilter::Unspent => {
                            "Unspent"
                        }
                        OutputStatusFilter::All => {
                            "All"
                        }
                    }
                ),
                "()V",
                &[],
            )?;

            env.new_object(
                "cash/z/ecc/android/sdk/internal/model/JniTransactionDataRequest$TransactionsInvolvingAddress",
                format!(
                    "(Ljava/lang/String;JJJL{TRANSACTION_STATUS_FILTER};L{OUTPUT_STATUS_FILTER};)V"
                ),
                &[
                    (&env.new_string(taddr.encode())?).into(),
                    JValue::Long(i64::from(u32::from(block_range_start))),
                    JValue::Long(block_range_end.map(u32::from).map(i64::from).unwrap_or(-1)),
                    JValue::Long(request_at),
                    JValue::Object(&tx_status_filter),
                    JValue::Object(&output_status_filter),
                ],
            )
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_transactionDataRequests<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_data: JString<'local>,
    network_id: jint,
) -> jobjectArray {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustBackend.transactionDataRequests").entered();
        let network = parse_network(network_id as u32)?;
        let db_data = wallet_db(env, network, db_data)?;

        let ranges = db_data
            .transaction_data_requests()
            .map_err(|e| anyhow!("Error while fetching transaction data requests: {}", e))?;

        let net = network.network_type();

        Ok(utils::rust_vec_to_java(
            env,
            ranges,
            "cash/z/ecc/android/sdk/internal/model/JniTransactionDataRequest",
            |env, request| encode_transaction_data_request(env, net, request),
        )?
        .into_raw())
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_fixWitnesses<'local>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_data: JString<'local>,
    network_id: jint,
) {
    let res = catch_unwind(&mut env, |env| {
        let network = parse_network(network_id as u32)?;
        let mut db_data = wallet_db(env, network, db_data)?;

        let corrupt_ranges = db_data.check_witnesses()?;
        if let Some(nel_ranges) = NonEmpty::from_vec(corrupt_ranges) {
            db_data.queue_rescans(nel_ranges, ScanPriority::FoundNote)?;
        }

        Ok(())
    });
    unwrap_exc_or(&mut env, res, ())
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_putUtxo<'local>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_data: JString<'local>,
    txid_bytes: JByteArray<'local>,
    index: jint,
    script: JByteArray<'local>,
    value: jlong,
    height: jlong,
    network_id: jint,
) {
    // debug!("For height {} found consensus branch {:?}", height, branch);
    debug!("preparing to store UTXO in db_data");
    #[allow(deprecated)]
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustBackend.putUtxo").entered();
        let network = parse_network(network_id as u32)?;
        let txid = parse_txid(env, txid_bytes)?;

        let script_pubkey = Script(script::Code(utils::java_bytes_to_rust(env, &script)?));
        let mut db_data = wallet_db(env, network, db_data)?;

        let output = WalletTransparentOutput::from_parts(
            OutPoint::new(*txid.as_ref(), index as u32),
            TxOut {
                value: Zatoshis::from_nonnegative_i64(value)
                    .map_err(|_| anyhow!("Invalid UTXO value"))?,
                script_pubkey,
            },
            Some(BlockHeight::from(height as u32)),
            // This JNI entry point has no account context to attribute the UTXO to.
            None,
            None,
            None,
        )
        .ok_or_else(|| anyhow!("UTXO is not P2PKH or P2SH"))?;

        debug!("Storing UTXO in db_data");
        match db_data.put_received_transparent_utxo(&output) {
            Ok(_) => Ok(()),
            Err(e) => Err(anyhow!("Error while inserting UTXO: {}", e)),
        }
    });
    unwrap_exc_or(&mut env, res, ())
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_decryptAndStoreTransaction<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_data: JString<'local>,
    tx: JByteArray<'local>,
    mined_height: jlong,
    network_id: jint,
) -> jbyteArray {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustBackend.decryptAndStoreTransaction").entered();
        let network = parse_network(network_id as u32)?;
        let mut db_data = wallet_db(env, network, db_data)?;
        let tx_bytes = utils::java_bytes_to_rust(env, &tx)?;
        // The consensus branch ID passed in here does not matter:
        // - v4 and below cache it internally, but all we do with this transaction while
        //   it is in memory is decryption and serialization, neither of which use the
        //   consensus branch ID.
        // - v5 and above transactions ignore the argument, and parse the correct value
        //   from their encoding.
        let tx = Transaction::read(&tx_bytes[..], BranchId::Sapling)?;
        let mined_height = BlockHeight::try_from(mined_height).ok();

        decrypt_and_store_transaction(&network, &mut db_data, &tx, mined_height)
            .map_err(|e| anyhow!("Error while decrypting transaction: {}", e))?;

        Ok(utils::rust_bytes_to_java(env, tx.txid().as_ref())?.into_raw())
    });

    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

/// ZC-3645: stores a transaction fetched for the request of `expected_txid` and returns a
/// [`fetch_all::StoreOutcome`] code (0 stored, 1 txid mismatch, 2 parse failure, 3 not stored).
/// A database or store error is thrown as an exception.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_decryptAndStoreRequestedTransaction<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_data: JString<'local>,
    tx: JByteArray<'local>,
    expected_txid: JByteArray<'local>,
    mined_height: jlong,
    network_id: jint,
) -> jint {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustBackend.decryptAndStoreRequestedTransaction").entered();
        let network = parse_network(network_id as u32)?;
        let mut db_data = wallet_db(env, network, db_data)?;
        let tx_bytes = utils::java_bytes_to_rust(env, &tx)?;
        let expected_txid = parse_txid(env, expected_txid)?;
        let mined_height = BlockHeight::try_from(mined_height).ok();
        let outcome = fetch_all::decrypt_and_store_requested(
            &network,
            &mut db_data,
            &tx_bytes,
            expected_txid,
            mined_height,
        )?;
        Ok(outcome.code())
    });
    unwrap_exc_or(&mut env, res, -1)
}

/// ZC-3645: the sweep run before every `transactionDataRequests()`. Returns the txids it queued.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_queueUnreadTransactions<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_data: JString<'local>,
    network_id: jint,
) -> jobjectArray {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustBackend.queueUnreadTransactions").entered();
        let _network = parse_network(network_id as u32)?;
        let mut conn = open_wallet_conn(&path_from_jni(env, db_data)?)?;
        let txids = fetch_all::queue_unread_mined_transactions(&mut conn)
            .map_err(|e| anyhow!("Error while queueing unread transactions: {}", e))?;
        Ok(utils::rust_vec_to_java(env, txids, "[B", |env, txid| {
            utils::rust_bytes_to_java(env, txid.as_ref())
        })?
        .into_raw())
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_setTransactionStatus<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_data: JString<'local>,
    txid_bytes: JByteArray<'local>,
    status: jlong,
    network_id: jint,
) {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustBackend.setTransactionStatus").entered();
        let network = parse_network(network_id as u32)?;
        let mut db_data = wallet_db(env, network, db_data)?;
        let txid = parse_txid(env, txid_bytes)?;
        let status = match status {
            -2 => TransactionStatus::TxidNotRecognized,
            -1 => TransactionStatus::NotInMainChain,
            height => TransactionStatus::Mined(BlockHeight::try_from(height)?),
        };

        db_data
            .set_transaction_status(txid, status)
            .map_err(|e| anyhow!("Error while setting transaction status: {}", e))
    });

    unwrap_exc_or(&mut env, res, ())
}

/// ZC-2629 (plan v3 D2, addendum K): the change dust threshold. The ZIP 2009 fee rule charges 1,000
/// per action, but change below 5,001 is refused: input selection treats a note worth 5,000 or less
/// (the marginal fee) as uneconomic, so change of exactly 5,000 would be stranded. Set here rather
/// than inherited from the rule's marginal fee, so a later change of the rule cannot move it.
const ZCHAT_CHANGE_DUST_THRESHOLD: Zatoshis = Zatoshis::const_from_u64(5_001);

fn zchat_dust_output_policy() -> DustOutputPolicy {
    DustOutputPolicy::new(DustAction::Reject, Some(ZCHAT_CHANGE_DUST_THRESHOLD))
}

/// ZC-2629 (plan v3 FEE-13): the fee of the shipped ZIP 317 rule for `logical_actions` logical
/// actions at `target_height` on network `network_id` (0 testnet, 1 mainnet), as the app reads it
/// back at Synchronizer start.
fn conventional_fee(
    network_id: i32,
    logical_actions: i32,
    target_height: i64,
) -> anyhow::Result<i64> {
    let network = parse_network(
        u32::try_from(network_id).map_err(|_| anyhow!("Invalid network id {}", network_id))?,
    )?;
    let actions = usize::try_from(logical_actions)
        .map_err(|_| anyhow!("Invalid logical action count {}", logical_actions))?;
    let height = u32::try_from(target_height)
        .map_err(|_| anyhow!("Invalid target height {}", target_height))?;
    let fee = StandardFeeRule::Zip317
        .fee_required(
            &network,
            BlockHeight::from_u32(height),
            std::iter::empty::<zcash_primitives::transaction::fees::transparent::InputSize>(),
            std::iter::empty::<usize>(),
            0,
            0,
            actions,
            0,
        )
        .map_err(|e| anyhow!("Error computing the conventional fee: {}", e))?;
    Ok(i64::try_from(u64::from(fee))?)
}

/// ZC-2629 (plan v3 D3): stores the process-wide legacy-fee override. Returns `JNI_TRUE` when the
/// stored value now equals `legacy` (first call, or a repeat with the same value), `JNI_FALSE` when
/// another value was already stored (also by the first fee computation, which stores `false`).
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustFeeRule_setLegacyFeeOverride<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    legacy: jboolean,
) -> jboolean {
    let res = catch_unwind(&mut env, |_env| {
        Ok(
            match zcash_primitives::transaction::fees::zip317::set_legacy_fee_override(
                legacy == JNI_TRUE,
            ) {
                Ok(()) => JNI_TRUE,
                Err(e) => {
                    error!("{}", e);
                    JNI_FALSE
                }
            },
        )
    });
    unwrap_exc_or(&mut env, res, JNI_FALSE)
}

/// ZC-2629 (plan v3 FEE-13): see [`conventional_fee`]. Throws for an invalid argument.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustFeeRule_conventionalFee<'local>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    network_id: jint,
    logical_actions: jint,
    target_height: jlong,
) -> jlong {
    let res = catch_unwind(&mut env, |_env| {
        conventional_fee(network_id, logical_actions, target_height)
    });
    unwrap_exc_or(&mut env, res, -1)
}

fn zip317_helper<DbT>(
    change_memo: Option<MemoBytes>,
) -> (
    MultiOutputChangeStrategy<StandardFeeRule, DbT>,
    GreedyInputSelector<DbT>,
) {
    (
        MultiOutputChangeStrategy::new(
            StandardFeeRule::Zip317,
            change_memo,
            ShieldedPool::Orchard,
            zchat_dust_output_policy(),
            SplitPolicy::with_min_output_value(
                NonZeroUsize::new(4).expect("4 is nonzero"),
                Zatoshis::const_from_u64(1000_0000),
            ),
        ),
        GreedyInputSelector::new(),
    )
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_proposeTransferFromUri<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_data: JString<'local>,
    account_uuid: JByteArray<'local>,
    payment_uri: JString<'local>,
    network_id: jint,
) -> jbyteArray {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustBackend.proposeTransfer").entered();
        let network = parse_network(network_id as u32)?;
        let mut db_data = wallet_db(env, network, db_data)?;
        let account_uuid = account_id_from_jni(env, account_uuid)?;
        let payment_uri = utils::java_string_to_rust(env, &payment_uri)?;

        // Always use ZIP 317 fees
        let (change_strategy, input_selector) = zip317_helper(None);

        let request = TransactionRequest::from_uri(&payment_uri)
            .map_err(|e| anyhow!("Error creating transaction request: {:?}", e))?;

        let proposal = propose_transfer::<_, _, _, _, Infallible>(
            &mut db_data,
            &network,
            account_uuid,
            &input_selector,
            &change_strategy,
            request,
            wallet::ConfirmationsPolicy::default(),
            &SpendPolicy::default(),
            None,
            None,
        )
        .map_err(|e| anyhow!("Error creating transaction proposal: {}", e))?;

        Ok(utils::rust_bytes_to_java(
            env,
            Proposal::from_standard_proposal(&proposal)
                .encode_to_vec()
                .as_ref(),
        )?
        .into_raw())
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_proposeTransfer<'local>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_data: JString<'local>,
    account_uuid: JByteArray<'local>,
    to: JString<'local>,
    value: jlong,
    memo: JByteArray<'local>,
    network_id: jint,
) -> jbyteArray {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustBackend.proposeTransfer").entered();
        let network = parse_network(network_id as u32)?;
        let mut db_data = wallet_db(env, network, db_data)?;
        let account_uuid = account_id_from_jni(env, account_uuid)?;
        let to = utils::java_string_to_rust(env, &to)?;
        let value = Zatoshis::from_nonnegative_i64(value)
            .map_err(|_| anyhow!("Invalid amount, out of range"))?;

        let to = to
            .parse()
            .map_err(|e| anyhow!("Can't parse recipient address: {}", e))?;

        let memo = utils::java_nullable_bytes_to_rust(env, &memo)?
            .as_deref()
            .map(MemoBytes::from_bytes)
            .transpose()
            .map_err(|e| anyhow!("Invalid MemoBytes: {}", e))?;

        // Always use ZIP 317 fees
        let (change_strategy, input_selector) = zip317_helper(None);

        let request = TransactionRequest::new(vec![
            Payment::new(to, Some(value), memo, None, None, vec![])
                .map_err(|e| anyhow!("Unable to construct payment: {}.", e))?,
        ])
        .map_err(|e| anyhow!("Error creating transaction request: {:?}", e))?;

        let proposal = propose_transfer::<_, _, _, _, Infallible>(
            &mut db_data,
            &network,
            account_uuid,
            &input_selector,
            &change_strategy,
            request,
            wallet::ConfirmationsPolicy::default(),
            &SpendPolicy::default(),
            None,
            None,
        )
        .map_err(|e| anyhow!("Error creating transaction proposal: {}", e))?;

        Ok(utils::rust_bytes_to_java(
            env,
            Proposal::from_standard_proposal(&proposal)
                .encode_to_vec()
                .as_ref(),
        )?
        .into_raw())
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_proposeShielding<'local>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_data: JString<'local>,
    account_uuid: JByteArray<'local>,
    shielding_threshold: jlong,
    memo: JByteArray<'local>,
    transparent_receiver: JString<'local>,
    network_id: jint,
) -> jbyteArray {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustBackend.proposeShielding").entered();
        let network = parse_network(network_id as u32)?;
        let mut db_data = wallet_db(env, network, db_data)?;
        let account_uuid = account_id_from_jni(env, account_uuid)?;
        let shielding_threshold = Zatoshis::from_nonnegative_i64(shielding_threshold)
            .map_err(|_| anyhow!("Invalid shielding threshold, out of range"))?;
        let confirmations_policy = wallet::ConfirmationsPolicy::MIN;
        let transparent_receiver =
            match utils::java_nullable_string_to_rust(env, &transparent_receiver)? {
                None => Ok(None),
                Some(addr) => match Address::decode(&network, &addr) {
                    None => Err(anyhow!("Transparent receiver is for the wrong network")),
                    Some(addr) => match addr {
                        Address::Sapling(_) | Address::Unified(_) | Address::Tex(_) => {
                            Err(anyhow!("Transparent receiver is not a transparent address"))
                        }
                        Address::Transparent(addr) => {
                            // Zashi does not support standalone keys, so we do not request standalone receivers.
                            if db_data
                                .get_transparent_receivers(account_uuid, true, false)?
                                .contains_key(&addr)
                            {
                                Ok(Some(addr))
                            } else {
                                Err(anyhow!("Transparent receiver does not belong to account"))
                            }
                        }
                    },
                },
            }?;

        let account_receivers = db_data
            .get_target_and_anchor_heights(NonZeroU32::MIN)
            .map_err(|e| anyhow!("Error while fetching anchor height: {}", e))
            .and_then(|opt| {
                opt.map(|(target, _)| target) // Include unconfirmed funds.
                    .ok_or_else(|| anyhow!("height not available; scan required."))
            })
            .and_then(|target_height| {
                db_data
                    .get_transparent_balances(account_uuid, target_height, confirmations_policy)
                    .map_err(|e| {
                        anyhow!(
                            "Error while fetching transparent balances for {:?}: {}",
                            account_uuid,
                            e,
                        )
                    })
            })?;

        // If a specific address is specified, or balance only exists for one address, select the
        // value for that address.
        //
        // Otherwise, if there are any non-ephemeral addresses, select value for all those
        // addresses. See the warnings associated with the documentation of the
        // `transparent_receiver` argument in the method documentation for privacy considerations.
        //
        // Finally, if there are only ephemeral addresses, select value for exactly one of those
        // addresses.
        let from_addrs: Vec<TransparentAddress> = match transparent_receiver {
            Some(addr) => account_receivers
                .get(&addr)
                .and_then(|(_, balance)| {
                    (balance.spendable_value() >= shielding_threshold).then_some(addr)
                })
                .into_iter()
                .collect(),
            None => {
                let (ephemeral, non_ephemeral): (Vec<_>, Vec<_>) = account_receivers
                    .into_iter()
                    .filter(|(_, (_, balance))| balance.spendable_value() >= shielding_threshold)
                    .partition(|(_, (origin, _))| matches!(origin, TransparentKeyOrigin::Derived { scope } if *scope == TransparentKeyScope::EPHEMERAL));

                if non_ephemeral.is_empty() {
                    ephemeral
                        .into_iter()
                        .take(1)
                        .map(|(addr, _)| addr)
                        .collect()
                } else {
                    non_ephemeral.into_iter().map(|(addr, _)| addr).collect()
                }
            }
        };

        if from_addrs.is_empty() {
            // There are no transparent funds to shield; don't create a proposal.
            return Ok(ptr::null_mut());
        };

        let memo = utils::java_nullable_bytes_to_rust(env, &memo)?
            .as_deref()
            .map(MemoBytes::from_bytes)
            .transpose()
            .map_err(|e| anyhow!("Invalid MemoBytes: {}", e))?;

        // Always use ZIP 317 fees
        let (change_strategy, input_selector) = zip317_helper(memo);

        let proposal = propose_shielding::<_, _, _, _, Infallible>(
            &mut db_data,
            &network,
            &input_selector,
            &change_strategy,
            shielding_threshold,
            &from_addrs,
            account_uuid,
            confirmations_policy,
            CoinbaseFilter::AllTransparentOutputs,
            None,
        )
        .map_err(|e| anyhow!("Error while shielding transaction: {}", e))?;

        Ok(utils::rust_bytes_to_java(
            env,
            Proposal::from_standard_proposal(&proposal)
                .encode_to_vec()
                .as_ref(),
        )?
        .into_raw())
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_createProposedTransactions<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_data: JString<'local>,
    proposal: JByteArray<'local>,
    usk: JByteArray<'local>,
    spend_params: JString<'local>,
    output_params: JString<'local>,
    network_id: jint,
) -> jobjectArray {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustBackend.createProposedTransaction").entered();
        let network = parse_network(network_id as u32)?;
        let mut db_data = wallet_db(env, network, db_data)?;
        let usk = decode_usk(env, usk)?;
        let spend_params = path_from_jni(env, spend_params)?;
        let output_params = path_from_jni(env, output_params)?;

        let prover = LocalTxProver::new(&spend_params, &output_params);

        let proposal = Proposal::decode(utils::java_bytes_to_rust(env, &proposal)?.as_slice())
            .map_err(|e| anyhow!("Invalid proposal: {}", e))?
            .try_into_standard_proposal(&network, &db_data)?;

        let txids = create_proposed_transactions::<_, _, Infallible, _, Infallible, _>(
            &mut db_data,
            &network,
            &SystemClock,
            &mut OsRng,
            &prover,
            &prover,
            &wallet::SpendingKeys::from_unified_spending_key(usk),
            OvkPolicy::Sender,
            &proposal,
            None,
        )
        .map_err(|e| anyhow!("Error while creating transactions: {}", e))?;

        Ok(
            utils::rust_vec_to_java(env, txids.into(), "[B", |env, txid| {
                utils::rust_bytes_to_java(env, txid.as_ref())
            })?
            .into_raw(),
        )
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

/// Creates a partially-created (unsigned without proofs) transaction from the given proposal.
///
/// Returns the partially created transaction in its serialized format.
///
/// Do not call this multiple times in parallel, or you will generate PCZT instances that, if
/// finalized, would double-spend the same notes.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_createPcztFromProposal<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_data: JString<'local>,
    account_uuid: JByteArray<'local>,
    proposal: JByteArray<'local>,
    network_id: jint,
) -> jbyteArray {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustBackend.createPcztFromProposal").entered();
        let network = parse_network(network_id as u32)?;
        let mut db_data = wallet_db(env, network, db_data)?;
        let account_id = account_id_from_jni(env, account_uuid)?;

        let proposal = Proposal::decode(utils::java_bytes_to_rust(env, &proposal)?.as_slice())
            .map_err(|e| anyhow!("Invalid proposal: {}", e))?
            .try_into_standard_proposal(&network, &db_data)?;

        if proposal.steps().len() == 1 {
            let pczt = create_pczt_from_proposal::<_, _, Infallible, _, Infallible, _>(
                &mut db_data,
                &network,
                &SystemClock,
                &mut OsRng,
                account_id,
                OvkPolicy::Sender,
                &proposal,
                None,
                BundlePadding::DEFAULT,
            )
            .map_err(|e| anyhow!("Error creating PCZT from single-step proposal: {}", e))?;

            Ok(utils::rust_bytes_to_java(
                env,
                &pczt
                    .serialize()
                    .map_err(|e| anyhow!("PCZT encoding error: {:?}", e))?,
            )?
            .into_raw())
        } else {
            Err(anyhow!(
                "Multi-step proposals are not yet supported for PCZT generation."
            ))
        }
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

/// Redacts information from the given PCZT that is unnecessary for the Signer role.
///
/// Returns the updated PCZT in its serialized format.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_redactPcztForSignerRole<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    pczt: JByteArray<'local>,
) -> jbyteArray {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustBackend.redactPcztForSignerRole").entered();

        let pczt = parse_pczt(env, pczt)?;

        // Keystone's ordinary send flow signs the full (non-compacted) signer
        // view: deployed firmware predates the compact view and, for v5
        // transactions, the v2 PCZT encoding (which `Pczt::serialize` only
        // selects when the content requires it). Do not switch this to
        // `SignerView::Compact` without confirming the target signer supports
        // it — the compact view caused missing-signature failures at
        // extraction in zcash-swift-wallet-sdk#1863, which this mirrors.
        let pczt_with_proofs = redact_pczt_for_signer(&pczt, SignerView::Full);

        Ok(utils::rust_bytes_to_java(
            env,
            &pczt_with_proofs
                .serialize()
                .map_err(|e| anyhow!("PCZT encoding error: {:?}", e))?,
        )?
        .into_raw())
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

/// Returns `true` if this PCZT requires Sapling proofs (and thus the caller needs to have
/// downloaded them).
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_requiresSaplingProofs<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    pczt: JByteArray<'local>,
) -> jboolean {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustBackend.pcztRequiresSaplingProofs").entered();

        let pczt = parse_pczt(env, pczt)?;

        let prover = Prover::new(pczt);

        Ok(if prover.requires_sapling_proofs() {
            JNI_TRUE
        } else {
            JNI_FALSE
        })
    });
    unwrap_exc_or(&mut env, res, JNI_TRUE)
}

/// Adds proofs to the given PCZT.
///
/// Returns the updated PCZT in its serialized format.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_addProofsToPczt<'local>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    pczt: JByteArray<'local>,
    spend_params: JString<'local>,
    output_params: JString<'local>,
) -> jbyteArray {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustBackend.addProofsToPczt").entered();

        let pczt = parse_pczt(env, pczt)?;

        // The Orchard-family circuit versions are fixed by the consensus branch under
        // which the transaction will be mined; derive them from the branch id carried by
        // the PCZT, per value pool.
        //
        // `BundleVersion::circuit_version` is documented as many-to-one, deriving only
        // from the `ProtocolVersion`, so under NU6.3 the Orchard and Ironwood pools share
        // the post-NU6.3 circuit. Each proof still derives its circuit from its own pool:
        // `bundle_version_for_branch(_, ValuePool::Ironwood)` is `None` before NU6.3, but
        // an Ironwood proof is only required post-NU6.3, so the per-pool lookup is total
        // on the branches that can actually require that proof.
        let consensus_branch_id = BranchId::try_from(*pczt.global().consensus_branch_id()).ok();
        let circuit_version_for = |pool: orchard::ValuePool| {
            consensus_branch_id
                .and_then(|branch_id| bundle_version_for_branch(branch_id, pool))
                .map(|bundle_version| bundle_version.circuit_version())
        };

        let mut prover = Prover::new(pczt);

        if prover.requires_orchard_proof() {
            let circuit_version = circuit_version_for(orchard::ValuePool::Orchard).ok_or_else(|| {
                anyhow!("PCZT requires an Orchard proof but its consensus branch does not support Orchard")
            })?;
            // `cached_orchard_proving_key` is a process-wide cache keyed on the circuit
            // version: building a proving key is expensive, and this entry point runs on
            // every ordinary shielded send, not only on migrations.
            prover = prover
                .create_orchard_proof(OsRng, cached_orchard_proving_key(circuit_version))
                .map_err(|e| anyhow!("Failed to create Orchard proof for PCZT: {:?}", e))?;
        }
        assert!(!prover.requires_orchard_proof());

        if prover.requires_ironwood_proof() {
            let circuit_version = circuit_version_for(orchard::ValuePool::Ironwood).ok_or_else(|| {
                anyhow!("PCZT requires an Ironwood proof but its consensus branch does not support Ironwood")
            })?;
            prover = prover
                .create_ironwood_proof(OsRng, cached_orchard_proving_key(circuit_version))
                .map_err(|e| anyhow!("Failed to create Ironwood proof for PCZT: {:?}", e))?;
        }
        assert!(!prover.requires_ironwood_proof());

        if prover.requires_sapling_proofs() {
            let spend_params = path_from_jni(env, spend_params)?;
            let output_params = path_from_jni(env, output_params)?;
            let local_prover = LocalTxProver::new(&spend_params, &output_params);

            prover = prover
                .create_sapling_proofs(OsRng, &local_prover, &local_prover)
                .map_err(|e| anyhow!("Failed to create Sapling proofs for PCZT: {:?}", e))?;
        }
        assert!(!prover.requires_sapling_proofs());

        let pczt_with_proofs = prover.finish();

        Ok(utils::rust_bytes_to_java(
            env,
            &pczt_with_proofs
                .serialize()
                .map_err(|e| anyhow!("PCZT encoding error: {:?}", e))?,
        )?
        .into_raw())
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

/// Takes a PCZT that has been separately proven and signed, finalizes it, and stores it
/// in the wallet.
///
/// Returns the txid of the completed transaction.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_extractAndStoreTxFromPczt<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_data: JString<'local>,
    pczt_with_proofs: JByteArray<'local>,
    pczt_with_signatures: JByteArray<'local>,
    spend_params: JString<'local>,
    output_params: JString<'local>,
    network_id: jint,
) -> jbyteArray {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustBackend.extractAndStoreTxFromPczt").entered();
        let network = parse_network(network_id as u32)?;
        let mut db_data = wallet_db(env, network, db_data)?;

        let pczt_with_proofs = parse_pczt(env, pczt_with_proofs)
            .map_err(|e| anyhow!("Invalid PCZT-with-proofs: {:?}", e))?;

        let pczt_with_signatures = parse_pczt(env, pczt_with_signatures)
            .map_err(|e| anyhow!("Invalid PCZT-with-signatures: {:?}", e))?;

        let spend_params = path_from_jni(env, spend_params)?;
        let output_params = path_from_jni(env, output_params)?;
        let prover = LocalTxProver::new(&spend_params, &output_params);
        let (spend_vk, output_vk) = prover.verifying_keys();

        let pczt = Combiner::new(vec![pczt_with_proofs, pczt_with_signatures])
            .combine()
            .map_err(|e| anyhow!("Failed to combine PCZTs: {:?}", e))?;

        let txid = extract_and_store_transaction_from_pczt::<_, ()>(
            &mut db_data,
            &SystemClock,
            &mut OsRng,
            pczt,
            Some((&spend_vk, &output_vk)),
            Some(&orchard::circuit::VerifyingKey::build(
                orchard::circuit::OrchardCircuitVersion::PostNu6_3,
            )),
        )
        .map_err(|e| anyhow!("Failed to extract transaction from PCZT: {:?}", e))?;

        Ok(utils::rust_bytes_to_java(env, txid.as_ref())?.into_raw())
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_branchIdForHeight<'local>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    height: jlong,
    network_id: jint,
) -> jlong {
    let res = panic::catch_unwind(|| {
        let _span = tracing::info_span!("RustBackend.branchIdForHeight").entered();
        let network = parse_network(network_id as u32)?;
        let branch: BranchId = BranchId::for_height(&network, BlockHeight::from(height as u32));
        let branch_id: u32 = u32::from(branch);
        debug!(
            "For height {} found consensus branch {:?} with id {}",
            height, branch, branch_id
        );
        Ok(branch_id.into())
    });
    unwrap_exc_or(&mut env, res, -1)
}

//
// Derivation tool
//

/// Derives and returns a unified spending key from the given seed for the given account ID.
///
/// Returns the newly created [ZIP 316] account identifier, along with the binary encoding
/// of the [`UnifiedSpendingKey`] for the newly created account. The caller should store
/// the returned spending key in a secure fashion.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustDerivationTool_deriveSpendingKey<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    seed: JByteArray<'local>,
    account_index: jlong,
    network_id: jint,
) -> jbyteArray {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustDerivationTool.deriveSpendingKey").entered();
        let network = parse_network(network_id as u32)?;
        let seed = secret_from_jni(env, seed)?;
        let account = zip32_account_index_from_jlong(account_index)?;

        let usk = UnifiedSpendingKey::from_seed(&network, seed.expose_secret(), account)
            .map_err(|e| anyhow!("error generating unified spending key from seed: {:?}", e))?;

        let encoded = usk.to_bytes(Era::Orchard);
        Ok(utils::rust_bytes_to_java(env, encoded.expose_secret())?.into_raw())
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustDerivationTool_deriveUnifiedFullViewingKeysFromSeed<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    seed: JByteArray<'local>,
    accounts: jint,
    network_id: jint,
) -> jobjectArray {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustDerivationTool.deriveUnifiedFullViewingKeysFromSeed")
            .entered();
        let network = parse_network(network_id as u32)?;
        let seed = secret_from_jni(env, seed)?;
        let accounts = if accounts > 0 {
            accounts as u32
        } else {
            return Err(anyhow!("accounts argument must be greater than zero"));
        };

        let ufvks: Vec<_> = (0..accounts)
            .map(|account| {
                let account_id = zip32::AccountId::try_from(account)
                    .map_err(|_| anyhow!("Invalid account ID"))?;
                UnifiedSpendingKey::from_seed(&network, seed.expose_secret(), account_id)
                    .map_err(|e| {
                        anyhow!("error generating unified spending key from seed: {:?}", e)
                    })
                    .map(|usk| r0::encode_ufvk(&usk.to_unified_full_viewing_key(), &network))
            })
            .collect::<Result<_, _>>()?;

        Ok(
            utils::rust_vec_to_java(env, ufvks, "java/lang/String", |env, ufvk| {
                env.new_string(ufvk)
            })?
            .into_raw(),
        )
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustDerivationTool_deriveUnifiedAddressFromSeed<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    seed: JByteArray<'local>,
    account_index: jlong,
    network_id: jint,
) -> jstring {
    let res = panic::catch_unwind(|| {
        let _span =
            tracing::info_span!("RustDerivationTool.deriveUnifiedAddressFromSeed").entered();
        let network = parse_network(network_id as u32)?;
        let seed = secret_from_jni(&env, seed)?;
        let account_id = zip32_account_index_from_jlong(account_index)?;

        let ufvk = UnifiedSpendingKey::from_seed(&network, seed.expose_secret(), account_id)
            .map_err(|e| anyhow!("error generating unified spending key from seed: {:?}", e))
            .map(|usk| usk.to_unified_full_viewing_key())?;

        let (ua, _) = ufvk
            .find_address(
                DiversifierIndex::new(),
                UnifiedAddressRequest::AllAvailableKeys,
            )
            .expect("At least one Unified Address should be derivable");
        let address_str = r0::encode_ua(&ua, &network);
        let output = env
            .new_string(address_str)
            .expect("Couldn't create Java string!");
        Ok(output.into_raw())
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustDerivationTool_deriveUnifiedAddressFromViewingKey<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    ufvk_string: JString<'local>,
    network_id: jint,
) -> jstring {
    let res = catch_unwind(&mut env, |env| {
        let _span =
            tracing::info_span!("RustDerivationTool.deriveUnifiedAddressFromViewingKey").entered();
        let network = parse_network(network_id as u32)?;
        let ufvk = parse_ufvk(env, ufvk_string, &network)?;

        // Derive the default Unified Address (containing the default Sapling payment
        // address that older SDKs used).
        let (ua, _) = ufvk.default_address(UnifiedAddressRequest::AllAvailableKeys)?;
        let address_str = r0::encode_ua(&ua, &network);
        let output = env
            .new_string(address_str)
            .expect("Couldn't create Java string!");
        Ok(output.into_raw())
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustDerivationTool_deriveUnifiedFullViewingKey<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    usk: JByteArray<'local>,
    network_id: jint,
) -> jstring {
    let res = panic::catch_unwind(|| {
        let _span = tracing::info_span!("RustDerivationTool.deriveUnifiedFullViewingKey").entered();
        let usk = decode_usk(&env, usk)?;
        let network = parse_network(network_id as u32)?;

        let ufvk = usk.to_unified_full_viewing_key();

        let output = env
            .new_string(r0::encode_ufvk(&ufvk, &network))
            .expect("Couldn't create Java string!");

        Ok(output.into_raw())
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

fn encode_metadata_key<'a>(
    env: &mut JNIEnv<'a>,
    key: zip32::registered::SecretKey,
) -> anyhow::Result<JObject<'a>> {
    Ok(env.new_object(
        "cash/z/ecc/android/sdk/internal/model/JniMetadataKey",
        "([B[B)V",
        &[
            (&env.byte_array_from_slice(key.data())?).into(),
            (&env.byte_array_from_slice(key.chain_code().as_bytes())?).into(),
        ],
    )?)
}

/// The ZIP 325 account metadata key for `account` (the derivation behind
/// `deriveAccountMetadataKeyFromSeed`).
fn account_metadata_key(
    seed: &[u8],
    coin_type: u32,
    account: zip32::AccountId,
) -> anyhow::Result<zip32::registered::SecretKey> {
    Ok(zip32::registered::SecretKey::from_subpath(
        b"MetadataKeys",
        seed,
        // TODO: Change this to whatever ZIP number is assigned to the metadata key ZIP draft.
        325,
        &[
            PathElement::new(ChildIndex::hardened(coin_type), &[]),
            PathElement::new(ChildIndex::hardened(account.into()), &[]),
        ],
    )?)
}

/// The private-use metadata keys under `account_metadata_key` (the derivation behind
/// `derivePrivateUseMetadataKey`): the inherent subtree's single key when `ufvk_string` is
/// `None`, otherwise one key per FVK item of the UFVK, in preference order.
fn private_use_metadata_keys(
    account_metadata_key: &zip32::registered::SecretKey,
    ufvk_string: Option<&str>,
    expected_net: NetworkType,
    private_use_subject: &[u8],
) -> anyhow::Result<Vec<zip32::registered::SecretKey>> {
    let keys = match ufvk_string {
        // For the inherent subtree, there is only ever one key.
        None => vec![
            account_metadata_key
                .derive_child_with_tag(ChildIndex::hardened(0), &[])
                .derive_child_with_tag(ChildIndex::PRIVATE_USE, private_use_subject),
        ],
        // For the external subtree, we derive keys from the UFVK's items.
        Some(ufvk_string) => {
            // The revision (R0 `uview` or R2 `uvf`) does not affect the derivation: `items()`
            // returns the FVK data items only, in preference order, for either revision.
            let (net, _revision, ufvk) =
                unified::Ufvk::decode(ufvk_string).map_err(|e| anyhow!("{e}"))?;
            if net != expected_net {
                return Err(anyhow!(
                    "UFVK is for network {:?} but we expected {:?}",
                    net,
                    expected_net,
                ));
            }

            // Any metadata should always be associated with the key derived from the
            // most preferred FVK item. However, we don't know which FVK items the
            // UFVK contained the last time we were asked to derive keys. So we derive
            // every key and return them to the caller in preference order. If the
            // caller finds data associated with an older FVK item, they will migrate
            // it to the first key we return.
            ufvk.items()
                .into_iter()
                .map(|fvk_item| {
                    account_metadata_key
                        .derive_child_with_tag(ChildIndex::hardened(1), &[])
                        .derive_child_with_tag(ChildIndex::hardened(0), &fvk_item.typed_encoding())
                        .derive_child_with_tag(ChildIndex::PRIVATE_USE, private_use_subject)
                })
                .collect()
        }
    };
    Ok(keys)
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustDerivationTool_deriveAccountMetadataKeyFromSeed<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    seed: JByteArray<'local>,
    account_index: jlong,
    network_id: jint,
) -> jobject {
    let res = catch_unwind(&mut env, |env| {
        let _span =
            tracing::info_span!("RustDerivationTool.deriveAccountMetadataKeyFromSeed").entered();
        let network = parse_network(network_id as u32)?;
        let seed = secret_from_jni(env, seed)?;
        let account = zip32_account_index_from_jlong(account_index)?;

        let key = account_metadata_key(seed.expose_secret(), network.coin_type(), account)?;

        Ok(encode_metadata_key(env, key)?.into_raw())
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustDerivationTool_derivePrivateUseMetadataKey<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    account_metadata_key_sk: JByteArray<'local>,
    account_metadata_key_c: JByteArray<'local>,
    ufvk_string: JString<'local>,
    private_use_subject: JByteArray<'local>,
    network_id: jint,
) -> jobjectArray {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustDerivationTool.derivePrivateUseMetadataKey").entered();
        let account_metadata_key_sk = utils::java_bytes_to_rust(env, &account_metadata_key_sk)?;
        let account_metadata_key_c = utils::java_bytes_to_rust(env, &account_metadata_key_c)?;
        let ufvk_string = utils::java_nullable_string_to_rust(env, &ufvk_string)?;
        let private_use_subject = utils::java_bytes_to_rust(env, &private_use_subject)?;
        let network = parse_network(network_id as u32)?;

        let account_metadata_key = {
            let sk = account_metadata_key_sk
                .as_slice()
                .try_into()
                .map_err(|_| anyhow!("Incorrect length for account_metadata_key_sk"))?;

            let chain_code = ChainCode::new(
                account_metadata_key_c
                    .as_slice()
                    .try_into()
                    .map_err(|_| anyhow!("Incorrect length for account_metadata_key_c"))?,
            );

            zip32::registered::SecretKey::from_parts(sk, chain_code)
        };

        let private_use_keys = private_use_metadata_keys(
            &account_metadata_key,
            ufvk_string.as_deref(),
            network.network_type(),
            &private_use_subject,
        )?;

        Ok(
            utils::rust_vec_to_java(env, private_use_keys, "[B", |env, key| {
                utils::rust_bytes_to_java(env, key.data())
            })?
            .into_raw(),
        )
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

/// Returns the ZIP 316 Revision 0 form of a Unified Address, UFVK or UIVK string, or the string
/// unchanged if it is anything else.
///
/// The Kotlin layer passes address strings it reads from the wallet database through this, so
/// that it returns the same string for an address whether the row was written by SDK 3.0.0
/// (Revision 0) or by this build (Revision 2).
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustUnifiedEncoding_toRevision0<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    encoded: JString<'local>,
) -> jstring {
    let res = catch_unwind(&mut env, |env| {
        let encoded = java_string_to_rust(env, &encoded)?;
        Ok(env.new_string(r0::to_revision_0(encoded))?.into_raw())
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustDerivationTool_deriveArbitraryWalletKeyFromSeed<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    context_string: JByteArray<'local>,
    seed: JByteArray<'local>,
) -> jbyteArray {
    let res = panic::catch_unwind(|| {
        let _span =
            tracing::info_span!("RustDerivationTool.deriveArbitraryWalletKeyFromSeed").entered();
        let context_string = utils::java_bytes_to_rust(&env, &context_string)?;
        let seed = secret_from_jni(&env, seed)?;

        let key =
            zip32::arbitrary::SecretKey::from_path(&context_string, seed.expose_secret(), &[]);

        Ok(utils::rust_bytes_to_java(&env, key.data())?.into_raw())
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustDerivationTool_deriveArbitraryAccountKeyFromSeed<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    context_string: JByteArray<'local>,
    seed: JByteArray<'local>,
    account_index: jlong,
    network_id: jint,
) -> jbyteArray {
    let res = panic::catch_unwind(|| {
        let _span =
            tracing::info_span!("RustDerivationTool.deriveArbitraryAccountKeyFromSeed").entered();
        let network = parse_network(network_id as u32)?;
        let context_string = utils::java_bytes_to_rust(&env, &context_string)?;
        let seed = secret_from_jni(&env, seed)?;
        let account = zip32_account_index_from_jlong(account_index)?;

        let key = zip32::arbitrary::SecretKey::from_path(
            &context_string,
            seed.expose_secret(),
            &[
                ChildIndex::hardened(32),
                ChildIndex::hardened(network.coin_type()),
                ChildIndex::hardened(account.into()),
            ],
        );

        Ok(utils::rust_bytes_to_java(&env, key.data())?.into_raw())
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

//
// Tor support
//

/// Creates a Tor runtime
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_model_TorClient_createTorRuntime<'local>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    tor_dir: JString<'local>,
) -> jlong {
    let res = catch_unwind(&mut env, |env| {
        let tor_dir = path_from_jni(env, tor_dir)?;

        let tor = crate::tor::TorRuntime::create(&tor_dir)?;

        Ok(Box::into_raw(Box::new(tor)).expose_provenance() as jlong)
    });
    unwrap_exc_or(&mut env, res, -1)
}

/// Frees a Tor runtime.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_model_TorClient_freeTorRuntime<'local>(
    _: JNIEnv<'local>,
    _: JClass<'local>,
    ptr: jlong,
) {
    let ptr = std::ptr::with_exposed_provenance_mut::<crate::tor::TorRuntime>(ptr as usize);
    if !ptr.is_null() {
        let s = unsafe { Box::from_raw(ptr) };
        drop(s);
    }
}

/// Returns a new isolated `TorClient` handle.
///
/// The two `TorClient`s will share internal state and configuration, but their streams
/// will never share circuits with one another.
///
/// Use this method when you want separate parts of your program to each have a
/// `TorClient` handle, but where you don't want their activities to be linkable to one
/// another over the Tor network.
///
/// Calling this method is usually preferable to creating a completely separate
/// `TorClient` instance, since it can share its internals with the existing `TorClient`.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_model_TorClient_isolatedClient<'local>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    tor_runtime: jlong,
) -> jlong {
    let res = panic::catch_unwind(|| {
        let tor_runtime =
            ptr::with_exposed_provenance_mut::<crate::tor::TorRuntime>(tor_runtime as usize);
        let tor_runtime =
            unsafe { tor_runtime.as_mut() }.ok_or_else(|| anyhow!("A Tor runtime is required"))?;

        let isolated_client = tor_runtime.isolated_client();

        Ok(Box::into_raw(Box::new(isolated_client)).expose_provenance() as jlong)
    });
    unwrap_exc_or(&mut env, res, -1)
}

/// Changes the client's current dormant mode, putting background tasks to sleep or waking
/// them up as appropriate.
///
/// This can be used to conserve CPU usage if you aren’t planning on using the client for
/// a while, especially on mobile platforms.
///
/// The `mode` argument specifies what level of sleep to put a Tor client into:
/// - 0: Normal - The client functions as normal, and background tasks run periodically.
/// - 1: Soft - Background tasks are suspended, conserving CPU usage. Attempts to use the
///   client will wake it back up again.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_model_TorClient_setDormant<'local>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    tor_runtime: jlong,
    mode: jint,
) {
    let res = panic::catch_unwind(|| {
        let tor_runtime =
            ptr::with_exposed_provenance_mut::<crate::tor::TorRuntime>(tor_runtime as usize);
        let tor_runtime =
            unsafe { tor_runtime.as_mut() }.ok_or_else(|| anyhow!("A Tor runtime is required"))?;
        let mode = parse_tor_dormant_mode(mode as u32)?;

        tor_runtime.set_dormant(mode);

        Ok(())
    });
    unwrap_exc_or(&mut env, res, ())
}

const JNI_HTTP_HEADER: &str = "cash/z/ecc/android/sdk/internal/model/JniHttpHeader";

fn encode_http_header<'a>(
    env: &mut JNIEnv<'a>,
    name: &http::HeaderName,
    value: &str,
) -> jni::errors::Result<JObject<'a>> {
    let name = JObject::from(env.new_string(name.as_str())?);
    let value = JObject::from(env.new_string(value)?);

    env.new_object(
        JNI_HTTP_HEADER,
        "(Ljava/lang/String;Ljava/lang/String;)V",
        &[(&name).into(), (&value).into()],
    )
}

fn encode_http_response_bytes<'a>(
    env: &mut JNIEnv<'a>,
    response: http::Response<Bytes>,
) -> anyhow::Result<JObject<'a>> {
    let (parts, body) = response.into_parts();

    let version = JObject::from(env.new_string(format!("{:?}", parts.version))?);

    let headers = parts
        .headers
        .iter()
        .map(|(name, value)| {
            value
                .to_str()
                .map_err(|e| anyhow!(e))
                .map(|value| (name, value))
        })
        .collect::<Result<Vec<_>, _>>()?;

    let headers = utils::rust_vec_to_java(env, headers, JNI_HTTP_HEADER, |env, (name, value)| {
        encode_http_header(env, name, value)
    })?;

    Ok(env.new_object(
        "cash/z/ecc/android/sdk/internal/model/JniHttpResponseBytes",
        format!("(ILjava/lang/String;[L{};[B)V", JNI_HTTP_HEADER),
        &[
            JValue::Int(parts.status.as_u16().into()),
            (&version).into(),
            (&headers).into(),
            (&env.byte_array_from_slice(&body)?).into(),
        ],
    )?)
}

/// Makes an HTTP GET request over Tor.
///
/// `retry_limit` is the maximum number of times that a failed request should be retried.
/// You can disable retries by setting this to 0.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_model_TorClient_httpGet<'local>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    tor_runtime: jlong,
    url: JString<'local>,
    headers: JObjectArray<'local>,
    retry_limit: jint,
) -> jobject {
    let res = catch_unwind(&mut env, |env| {
        let tor_runtime =
            std::ptr::with_exposed_provenance_mut::<crate::tor::TorRuntime>(tor_runtime as usize);
        let tor_runtime =
            unsafe { tor_runtime.as_mut() }.ok_or_else(|| anyhow!("A Tor runtime is required"))?;

        let url = utils::java_string_to_rust(env, &url)?
            .try_into()
            .map_err(|e| anyhow!("Invalid URL: {e}"))?;
        let headers = parse_http_headers(env, headers)?;
        let retry_limit =
            u8::try_from(retry_limit).map_err(|e| anyhow!("retryLimit is too large: {e}"))?;

        let response = tor_runtime.runtime().block_on(async {
            tor_runtime
                .client()
                .http_get(
                    url,
                    |builder| {
                        headers
                            .iter()
                            .fold(builder, |builder, (key, value)| builder.header(key, value))
                    },
                    |body| async { Ok(body.collect().await.map_err(HttpError::from)?.to_bytes()) },
                    retry_limit,
                    |res| {
                        res.is_err()
                            .then_some(zcash_client_backend::tor::http::Retry::Same)
                    },
                )
                .await
        })?;

        Ok(encode_http_response_bytes(env, response)?.into_raw())
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

/// Makes an HTTP POST request over Tor.
///
/// `retry_limit` is the maximum number of times that a failed request should be retried.
/// You can disable retries by setting this to 0.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_model_TorClient_httpPost<'local>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    tor_runtime: jlong,
    url: JString<'local>,
    headers: JObjectArray<'local>,
    body: JByteArray<'local>,
    retry_limit: jint,
) -> jobject {
    let res = catch_unwind(&mut env, |env| {
        let tor_runtime =
            std::ptr::with_exposed_provenance_mut::<crate::tor::TorRuntime>(tor_runtime as usize);
        let tor_runtime =
            unsafe { tor_runtime.as_mut() }.ok_or_else(|| anyhow!("A Tor runtime is required"))?;

        let url = utils::java_string_to_rust(env, &url)?
            .try_into()
            .map_err(|e| anyhow!("Invalid URL: {e}"))?;
        let headers = parse_http_headers(env, headers)?;
        let body = utils::java_bytes_to_rust(env, &body)?;
        let retry_limit =
            u8::try_from(retry_limit).map_err(|e| anyhow!("retryLimit is too large: {e}"))?;

        let response = tor_runtime.runtime().block_on(async {
            tor_runtime
                .client()
                .http_post(
                    url,
                    |builder| {
                        headers
                            .iter()
                            .fold(builder, |builder, (key, value)| builder.header(key, value))
                    },
                    http_body_util::Full::new(io::Cursor::new(body)),
                    |body| async { Ok(body.collect().await.map_err(HttpError::from)?.to_bytes()) },
                    retry_limit,
                    |res| {
                        res.is_err()
                            .then_some(zcash_client_backend::tor::http::Retry::Same)
                    },
                )
                .await
        })?;

        Ok(encode_http_response_bytes(env, response)?.into_raw())
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

/// Fetches the current ZEC-USD exchange rate over Tor.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_model_TorClient_getExchangeRateUsd<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    tor_runtime: jlong,
) -> jobject {
    let res = catch_unwind(&mut env, |env| {
        let tor_runtime =
            std::ptr::with_exposed_provenance_mut::<crate::tor::TorRuntime>(tor_runtime as usize);
        let tor_runtime =
            unsafe { tor_runtime.as_mut() }.ok_or_else(|| anyhow!("A Tor runtime is required"))?;

        let exchanges = cryptex::Exchanges::builder(cryptex::exchanges::Gemini::unauthenticated())
            .with(cryptex::exchanges::Binance::unauthenticated())
            .with(cryptex::exchanges::Coinbase::unauthenticated())
            .with(cryptex::exchanges::Kraken::unauthenticated())
            .with(cryptex::exchanges::KuCoin::unauthenticated())
            .with(cryptex::exchanges::Mexc::unauthenticated())
            .build();

        let rate = tor_runtime.runtime().block_on(async {
            tor_runtime
                .client()
                .get_latest_zec_to_usd_rate(&mut OsRng, &exchanges)
                .await
        })?;

        let mantissa = env.byte_array_from_slice(&rate.mantissa().to_be_bytes())?;
        let unscaled_val =
            env.new_object("java/math/BigInteger", "([B)V", &[(&mantissa).into()])?;

        Ok(env
            .new_object(
                "java/math/BigDecimal",
                "(Ljava/math/BigInteger;I)V",
                &[
                    JValue::Object(&unscaled_val),
                    JValue::Int(rate.scale() as i32),
                ],
            )?
            .into_raw())
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

/// Connects to the lightwalletd server at the given endpoint.
///
/// Each connection returned by this method is isolated from any other Tor usage.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_model_TorClient_connectToLightwalletd<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    tor_runtime: jlong,
    endpoint: JString<'local>,
) -> jlong {
    let res = catch_unwind(&mut env, |env| {
        let tor_runtime =
            ptr::with_exposed_provenance_mut::<crate::tor::TorRuntime>(tor_runtime as usize);
        let tor_runtime =
            unsafe { tor_runtime.as_mut() }.ok_or_else(|| anyhow!("A Tor runtime is required"))?;

        let endpoint = utils::java_string_to_rust(env, &endpoint)?;
        let lwd_conn = tor_runtime.connect_to_lightwalletd(
            endpoint
                .try_into()
                .map_err(|e| anyhow!("Invalid lightwalletd endpoint: {e}"))?,
        )?;

        Ok(Box::into_raw(Box::new(lwd_conn)).expose_provenance() as jlong)
    });
    unwrap_exc_or(&mut env, res, -1)
}

/// Frees a lightwalletd connection.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_model_TorWalletClient_freeLightwalletdConnection<
    'local,
>(
    _: JNIEnv<'local>,
    _: JClass<'local>,
    lwd_conn: jlong,
) {
    let lwd_conn = ptr::with_exposed_provenance_mut::<crate::tor::LwdConn>(lwd_conn as usize);
    if !lwd_conn.is_null() {
        let s = unsafe { Box::from_raw(lwd_conn) };
        drop(s);
    }
}

/// Starts a server-streaming lightwalletd call over this Tor connection (ZC-3069): `method` is one of the
/// `TorWalletClient.STREAM_*` numbers and `request` the protobuf-encoded request message. Returns a handle that
/// `nextStreamMessage` reads and `freeStream` frees; it stays valid after the connection is freed.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_model_TorWalletClient_openStream<'local>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    lwd_conn: jlong,
    method: jint,
    request: JByteArray<'local>,
) -> jlong {
    let res = catch_unwind(&mut env, |env| {
        let lwd_conn = ptr::with_exposed_provenance_mut::<crate::tor::LwdConn>(lwd_conn as usize);
        let lwd_conn = unsafe { lwd_conn.as_mut() }
            .ok_or_else(|| anyhow!("A Tor lightwalletd connection is required"))?;

        let method = crate::tor::StreamMethod::try_from(method)?;
        let request = utils::java_bytes_to_rust(env, &request)?;
        let stream = lwd_conn.open_stream(method, &request)?;

        Ok(Box::into_raw(Box::new(stream)).expose_provenance() as jlong)
    });
    unwrap_exc_or(&mut env, res, -1)
}

/// Returns the next message of a stream started with `openStream`, protobuf-encoded, or `null` when the server
/// has ended the stream.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_model_TorWalletClient_nextStreamMessage<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    stream: jlong,
) -> jbyteArray {
    let res = catch_unwind(&mut env, |env| {
        let stream = ptr::with_exposed_provenance_mut::<crate::tor::LwdStream>(stream as usize);
        let stream =
            unsafe { stream.as_mut() }.ok_or_else(|| anyhow!("A Tor lightwalletd stream is required"))?;

        match stream.next_message()? {
            Some(message) => Ok(utils::rust_bytes_to_java(env, &message)?.into_raw()),
            None => Ok(ptr::null_mut()),
        }
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

/// Frees a stream started with `openStream`.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_model_TorWalletClient_freeStream<'local>(
    _: JNIEnv<'local>,
    _: JClass<'local>,
    stream: jlong,
) {
    let stream = ptr::with_exposed_provenance_mut::<crate::tor::LwdStream>(stream as usize);
    if !stream.is_null() {
        let s = unsafe { Box::from_raw(stream) };
        drop(s);
    }
}

/// Returns information about this lightwalletd instance and the blockchain.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_model_TorWalletClient_getServerInfo<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    lwd_conn: jlong,
) -> jbyteArray {
    let res = catch_unwind(&mut env, |env| {
        let lwd_conn = ptr::with_exposed_provenance_mut::<crate::tor::LwdConn>(lwd_conn as usize);
        let lwd_conn = unsafe { lwd_conn.as_mut() }
            .ok_or_else(|| anyhow!("A Tor lightwalletd connection is required"))?;

        let info = lwd_conn.get_lightd_info()?;

        Ok(utils::rust_bytes_to_java(env, &info.encode_to_vec())?.into_raw())
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

/// Returns information about this lightwalletd instance and the blockchain.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_model_TorWalletClient_getLatestBlock<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    lwd_conn: jlong,
) -> jbyteArray {
    let res = catch_unwind(&mut env, |env| {
        let lwd_conn = ptr::with_exposed_provenance_mut::<crate::tor::LwdConn>(lwd_conn as usize);
        let lwd_conn = unsafe { lwd_conn.as_mut() }
            .ok_or_else(|| anyhow!("A Tor lightwalletd connection is required"))?;

        let block_id = lwd_conn.get_latest_block()?;

        Ok(utils::rust_bytes_to_java(env, &block_id.encode_to_vec())?.into_raw())
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

/// Fetches the transaction with the given ID.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_model_TorWalletClient_fetchTransaction<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    lwd_conn: jlong,
    txid_bytes: JByteArray<'local>,
) -> jobject {
    let res = catch_unwind(&mut env, |env| {
        let lwd_conn = ptr::with_exposed_provenance_mut::<crate::tor::LwdConn>(lwd_conn as usize);
        let lwd_conn = unsafe { lwd_conn.as_mut() }
            .ok_or_else(|| anyhow!("A Tor lightwalletd connection is required"))?;

        // This means we have to serialize back into a `Vec<u8>` next, but it is cheap and
        // we may as well confirm we were actually passed something shaped correctly.
        let txid = parse_txid(env, txid_bytes)?;

        let (tx, height) = lwd_conn.get_transaction(txid)?;

        Ok(encode_transaction(env, height, tx)?.into_raw())
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

/// Submits a transaction to the Zcash network via the given lightwalletd connection.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_model_TorWalletClient_submitTransaction<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    lwd_conn: jlong,
    tx_bytes: JByteArray<'local>,
) {
    let res = catch_unwind(&mut env, |env| {
        let lwd_conn = ptr::with_exposed_provenance_mut::<crate::tor::LwdConn>(lwd_conn as usize);
        let lwd_conn = unsafe { lwd_conn.as_mut() }
            .ok_or_else(|| anyhow!("A Tor lightwalletd connection is required"))?;

        let tx_bytes = utils::java_bytes_to_rust(env, &tx_bytes)?;

        lwd_conn.send_transaction(tx_bytes)
    });
    unwrap_exc_or(&mut env, res, ())
}

/// Fetches the note commitment tree state corresponding to the given block height.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_model_TorWalletClient_getTreeState<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    lwd_conn: jlong,
    height: jlong,
) -> jbyteArray {
    let res = catch_unwind(&mut env, |env| {
        let lwd_conn = ptr::with_exposed_provenance_mut::<crate::tor::LwdConn>(lwd_conn as usize);
        let lwd_conn = unsafe { lwd_conn.as_mut() }
            .ok_or_else(|| anyhow!("A Tor lightwalletd connection is required"))?;

        let height = BlockHeight::try_from(height)?;

        let treestate = lwd_conn.get_tree_state(height)?;

        Ok(utils::rust_bytes_to_java(env, &treestate.encode_to_vec())?.into_raw())
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

/// Checks to find any single-use ephemeral addresses exposed in the past day that have not yet
/// received funds, excluding any whose next check time is in the future. This will then choose the
/// address that is most overdue for checking, retrieve any UTXOs for that address over Tor, and
/// add them to the wallet database. If no such UTXOs are found, the check will be rescheduled
/// following an expoential-backoff-with-jitter algorithm.
///
/// Returns the address for which UTXOs were added to the wallet, or `null` otherwise.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_model_TorWalletClient_checkSingleUseTaddr<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    lwd_conn: jlong,
    db_data: JString<'local>,
    network_id: jint,
    account_uuid: JByteArray<'local>,
) -> jstring {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustBackend.checkSingleUseTaddr").entered();
        let network = parse_network(network_id as u32)?;
        let mut db_data = wallet_db(env, network, db_data)?;
        let account_uuid = account_id_from_jni(env, account_uuid)?;

        let lwd_conn = ptr::with_exposed_provenance_mut::<crate::tor::LwdConn>(lwd_conn as usize);
        let lwd_conn = unsafe { lwd_conn.as_mut() }
            .ok_or_else(|| anyhow!("A Tor lightwalletd connection is required"))?;

        // one day's worth of blocks.
        let max_exposure_depth = (24 * 60 * 60) / 75;
        let addrs =
            db_data.get_ephemeral_transparent_receivers(account_uuid, max_exposure_depth, true)?;

        // pick the address with the minimum check time that is less than or equal to now (or
        // absent)
        let now = SystemTime::now();
        let selected_addr_meta = addrs
            .into_iter()
            .filter(|(_, meta)| {
                meta.next_check_time().iter().all(|t| t <= &now)
                    && matches!(meta.exposure(), Exposure::Exposed { .. })
            })
            .min_by_key(|(_, meta)| meta.next_check_time());

        let cur_height = db_data
            .chain_height()?
            .ok_or(SqliteClientError::ChainHeightUnknown)?;

        let mut found = None;
        if let Some((addr, meta)) = selected_addr_meta {
            lwd_conn.with_taddress_transactions(
                &network,
                addr,
                match meta.exposure() {
                    Exposure::Exposed { at_height, .. } => at_height,
                    Exposure::Unknown | Exposure::CannotKnow => {
                        panic!("unexposed addresses should have already been filtered out");
                    }
                },
                Some(cur_height + 1),
                |tx_data, mined_height| {
                    found = Some(addr);
                    let consensus_branch_id =
                        BranchId::for_height(&network, mined_height.unwrap_or(cur_height + 1));

                    let tx = Transaction::read(&tx_data[..], consensus_branch_id)?;
                    decrypt_and_store_transaction(&network, &mut db_data, &tx, mined_height)?;

                    Ok(())
                },
            )?;

            if found.is_none() {
                let blocks_since_exposure = match meta.exposure() {
                    Exposure::Exposed { at_height, .. } => {
                        f64::from(std::cmp::max(cur_height - at_height, 1))
                    }
                    Exposure::Unknown => 1.0,
                    Exposure::CannotKnow => 1.0,
                };

                // We will schedule the next check to occur after approximately
                // log2(blocks_since_exposure) additional blocks.
                let offset_blocks = blocks_since_exposure.log2();
                // Convert the offset in blocks to an offset in seconds; this will always fit in a
                // u32.
                let offset_seconds = (offset_blocks * 75.0).round() as u32;
                db_data.schedule_next_check(&addr, offset_seconds)?;
            }
        }

        match found {
            Some(address) => {
                let address_str = address.encode(&network);
                Ok(env.new_string(address_str)?.into_raw())
            }
            None => Ok(ptr::null_mut()),
        }
    });

    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

fn encode_address_check_result<'a, P: Parameters>(
    env: &mut JNIEnv<'a>,
    network: &P,
    found: Option<TransparentAddress>,
) -> jni::errors::Result<JObject<'a>> {
    match found {
        None => {
            let nf_class = env.find_class(
                "cash/z/ecc/android/sdk/internal/model/JniAddressCheckResult$NotFound",
            )?;

            let instance_sig =
                "Lcash/z/ecc/android/sdk/internal/model/JniAddressCheckResult$NotFound;";

            let value = env.get_static_field(nf_class, "INSTANCE", instance_sig)?;
            value.l()
        }
        Some(address) => env.new_object(
            "cash/z/ecc/android/sdk/internal/model/JniAddressCheckResult$Found",
            "(Ljava/lang/String;)V",
            &[(&env.new_string(address.encode(network))?).into()],
        ),
    }
}

/// Retrieves transactions corresponding to the given t-address from the light wallet server that
/// were mined within the given block range, and adds them to the wallet using
/// [`decrypt_and_store_transaction`].
///
/// The start height must be in the range of a valid u32.
///
/// The end height is optional; to omit the end height for the query range use the sentinel value
/// `-1`. If any other value is specified, it must be in the range of a valid u32. Note that older
/// versions of `lightwalletd` will return an error if the end height is not specified.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_model_TorWalletClient_updateTransparentAddressTransactions<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    lwd_conn: jlong,
    db_data: JString<'local>,
    address: JString<'local>,
    start: jlong,
    end: jlong,
    network_id: jint,
) -> jobject {
    let res = catch_unwind(&mut env, |env| {
        let lwd_conn = ptr::with_exposed_provenance_mut::<crate::tor::LwdConn>(lwd_conn as usize);
        let lwd_conn = unsafe { lwd_conn.as_mut() }
            .ok_or_else(|| anyhow!("A Tor lightwalletd connection is required"))?;

        let network = parse_network(network_id as u32)?;
        let mut db_data = wallet_db(env, network, db_data)
            .map_err(|e| anyhow!("Error while opening data DB: {}", e))?;

        let address = match Address::decode(&network, &utils::java_string_to_rust(env, &address)?) {
            None => Err(anyhow!("Address is for the wrong network")),
            Some(addr) => match addr {
                Address::Sapling(_) | Address::Unified(_) | Address::Tex(_) => {
                    Err(anyhow!("Address is not a transparent address"))
                }
                Address::Transparent(addr) => Ok(addr),
            },
        }?;
        let start = parse_optional_height(start)?
            .ok_or_else(|| anyhow!("Start height for address queries is non-optional."))?;
        let end = parse_optional_height(end)?;

        let mut found = None;
        lwd_conn.with_taddress_transactions(
            &network,
            address,
            start,
            end,
            |tx_bytes, mined_height| {
                // The consensus branch ID passed in here does not matter:
                // - v4 and below cache it internally, but all we do with this transaction
                //   while it is in memory is decryption and serialization, neither of
                //   which use the consensus branch ID.
                // - v5 and above transactions ignore the argument, and parse the correct
                //   value from their encoding.
                let tx = Transaction::read(&tx_bytes[..], BranchId::Sapling)?;
                found = Some(address);

                decrypt_and_store_transaction(&network, &mut db_data, &tx, mined_height)
                    .map_err(|e| anyhow!("Error while decrypting transaction: {}", e))
            },
        )?;

        Ok(encode_address_check_result(env, &network, found)?.into_raw())
    });

    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

/// Queries the light wallet server to find any UTXOs associated with the given transparent
/// address, and adds any UTXOs discovered to the wallet.
///
/// This check will cover the block range starting at the exposure height for that address, if
/// known, or otherwise at the birthday height of the specified account.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_model_TorWalletClient_fetchUtxosByAddress<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    lwd_conn: jlong,
    db_data: JString<'local>,
    network_id: jint,
    account_uuid: JByteArray<'local>,
    address: JString<'local>,
) -> jobject {
    let res = catch_unwind(&mut env, |env| {
        let lwd_conn = ptr::with_exposed_provenance_mut::<crate::tor::LwdConn>(lwd_conn as usize);
        let lwd_conn = unsafe { lwd_conn.as_mut() }
            .ok_or_else(|| anyhow!("A Tor lightwalletd connection is required"))?;

        let network = parse_network(network_id as u32)?;
        let mut db_data = wallet_db(env, network, db_data)
            .map_err(|e| anyhow!("Error while opening data DB: {}", e))?;

        let account_uuid = account_id_from_jni(env, account_uuid)?;
        let address = match Address::decode(&network, &utils::java_string_to_rust(env, &address)?) {
            None => Err(anyhow!("Address is for the wrong network")),
            Some(addr) => match addr {
                Address::Sapling(_) | Address::Unified(_) | Address::Tex(_) => {
                    Err(anyhow!("Address is not a transparent address"))
                }
                Address::Transparent(addr) => Ok(addr),
            },
        }?;

        let mut found = None;
        if let Some(meta) = db_data.get_transparent_address_metadata(account_uuid, &address)? {
            lwd_conn.with_taddress_utxos(
                &network,
                address,
                match meta.exposure() {
                    Exposure::Exposed { at_height, .. } => Some(at_height),
                    Exposure::Unknown | Exposure::CannotKnow => {
                        Some(db_data.get_account_birthday(account_uuid)?)
                    }
                },
                None,
                |output| {
                    found = Some(address);
                    db_data.put_received_transparent_utxo(&output)?;
                    Ok(())
                },
            )?;
        }

        Ok(encode_address_check_result(env, &network, found)?.into_raw())
    });

    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

//
// Utility functions
//

fn parse_protocol(code: i32) -> anyhow::Result<ShieldedPool> {
    match code {
        2 => Ok(ShieldedPool::Sapling),
        3 => Ok(ShieldedPool::Orchard),
        // Must match ZcashProtocol.kt's poolCode and zcash_client_sqlite's own pool-type
        // encoding (wallet/encoding.rs) exactly.
        4 => Ok(ShieldedPool::Ironwood),
        _ => Err(anyhow!("Shielded protocol not recognized: {code}")),
    }
}

fn parse_network(value: u32) -> anyhow::Result<Network> {
    match value {
        0 => Ok(TestNetwork),
        1 => Ok(MainNetwork),
        _ => Err(anyhow!(
            "Invalid network type: {}. Expected either 0 or 1 for Testnet or Mainnet, respectively.",
            value
        )),
    }
}

fn parse_optional_height(value: i64) -> anyhow::Result<Option<BlockHeight>> {
    Ok(match value {
        -1 => None,
        _ => Some(BlockHeight::try_from(value)?),
    })
}

fn path_from_jni(env: &mut JNIEnv, path: JString) -> anyhow::Result<PathBuf> {
    Ok(PathBuf::from(env.get_string(&path)?.to_str()?))
}

fn secret_from_jni(env: &JNIEnv, secret_bytes: JByteArray) -> anyhow::Result<SecretVec<u8>> {
    Ok(SecretVec::new(utils::java_bytes_to_rust(
        env,
        &secret_bytes,
    )?))
}

fn zip32_account_index_from_jlong(account_index: jlong) -> anyhow::Result<zip32::AccountId> {
    u32::try_from(account_index)
        .map_err(|_| ())
        .and_then(|id| zip32::AccountId::try_from(id).map_err(|_| ()))
        .map_err(|_| anyhow!("Invalid account ID"))
}

fn account_id_from_jni(env: &JNIEnv, account_uuid: JByteArray) -> anyhow::Result<AccountUuid> {
    Ok(AccountUuid::from_uuid(Uuid::from_slice(
        &utils::java_bytes_to_rust(env, &account_uuid)?,
    )?))
}

fn parse_txid(env: &JNIEnv, txid_bytes: JByteArray) -> anyhow::Result<TxId> {
    let txid_bytes = utils::java_bytes_to_rust(env, &txid_bytes)?;
    Ok(TxId::read(&txid_bytes[..])?)
}

fn parse_treestate(env: &JNIEnv, treestate: JByteArray) -> anyhow::Result<TreeState> {
    TreeState::decode(utils::java_bytes_to_rust(env, &treestate)?.as_slice())
        .map_err(|e| anyhow!("Invalid TreeState: {}", e))
}

fn parse_pczt(env: &JNIEnv, pczt: JByteArray) -> anyhow::Result<Pczt> {
    Pczt::parse(&utils::java_bytes_to_rust(env, &pczt)?)
        .map_err(|e| anyhow!("Invalid PCZT: {:?}", e))
}

fn parse_ufvk(
    env: &mut JNIEnv,
    ufvk_string: JString,
    network: &Network,
) -> anyhow::Result<UnifiedFullViewingKey> {
    let ufvk_string = utils::java_string_to_rust(env, &ufvk_string)?;
    UnifiedFullViewingKey::decode(network, &ufvk_string)
        .map_err(|e| anyhow!("Value \"{ufvk_string}\" did not decode as a valid UFVK: {e}"))
}

struct UnifiedAddressParser((NetworkType, UnifiedAddress));

impl zcash_address::TryFromAddress for UnifiedAddressParser {
    type Error = anyhow::Error;

    fn try_from_unified(
        net: NetworkType,
        data: zcash_address::unified::Address,
    ) -> Result<Self, zcash_address::ConversionError<Self::Error>> {
        data.try_into()
            .map(|ua| (net, ua))
            .map(UnifiedAddressParser)
            .map_err(|e| anyhow!("Invalid Unified Address: {}", e).into())
    }
}

fn parse_ua(env: &mut JNIEnv, ua: JString) -> anyhow::Result<(NetworkType, UnifiedAddress)> {
    let ua_str = utils::java_string_to_rust(env, &ua)?;
    match ZcashAddress::try_from_encoded(&ua_str) {
        Ok(addr) => addr
            .convert::<UnifiedAddressParser>()
            .map_err(|e| anyhow!("Not a Unified Address: {}", e))
            .map(|ua| ua.0),
        Err(e) => Err(anyhow!("Invalid Zcash address: {}", e)),
    }
}

fn parse_tor_dormant_mode(value: u32) -> anyhow::Result<DormantMode> {
    match value {
        0 => Ok(DormantMode::Normal),
        1 => Ok(DormantMode::Soft),
        _ => Err(anyhow!(
            "Invalid Tor dormant mode: {value}. Expected either 0 for Normal or 1 for Soft."
        )),
    }
}

fn parse_http_headers(
    env: &mut JNIEnv,
    headers: JObjectArray,
) -> anyhow::Result<Vec<(String, String)>> {
    let count = env.get_array_length(&headers)?;
    (0..count)
        .scan(env, |env, i| {
            Some(
                env.get_object_array_element(&headers, i)
                    .map_err(|e| e.into())
                    .and_then(|obj| {
                        let key = {
                            let jkey = JString::from(
                                env.get_field(&obj, "key", "Ljava/lang/String;")?.l()?,
                            );
                            utils::java_string_to_rust(env, &jkey)?
                        };

                        let value = {
                            let jvalue = JString::from(
                                env.get_field(&obj, "value", "Ljava/lang/String;")?.l()?,
                            );
                            utils::java_string_to_rust(env, &jvalue)?
                        };

                        Ok((key, value))
                    }),
            )
        })
        .collect()
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_proposeOrchardToIronwoodMigration<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_data: JString<'local>,
    account_uuid: JByteArray<'local>,
    network_id: jint,
) -> jbyteArray {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustBackend.proposeOrchardToIronwoodMigration").entered();
        let network = parse_network(network_id as u32)?;
        let mut db_data = wallet_db(env, network, db_data)?;
        let account_uuid = account_id_from_jni(env, account_uuid)?;

        let proposal = crate::migration_send_max::propose_orchard_to_ironwood(
            &mut db_data,
            &network,
            account_uuid,
        )?;

        Ok(utils::rust_bytes_to_java(
            env,
            Proposal::from_standard_proposal(&proposal)
                .encode_to_vec()
                .as_ref(),
        )?
        .into_raw())
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// ZC-2629 (plan v3 D2, addendum K): the fee drops to 1,000 per action, but change below
    /// 5,001 stays refused, set explicitly rather than inherited from the marginal fee (5,000), so
    /// it cannot move with a later change of the rule. 5,001, not 5,000: input selection treats a
    /// note worth 5,000 or less as uneconomic, so change of exactly 5,000 would be stranded.
    #[test]
    fn change_dust_threshold_is_explicitly_5_001() {
        use zcash_client_backend::fees::DustAction;
        let policy = zchat_dust_output_policy();
        assert_eq!(
            policy.dust_threshold(),
            Some(Zatoshis::const_from_u64(5_001))
        );
        assert!(matches!(policy.action(), DustAction::Reject));
    }

    /// Inputs and outputs for quoting with the production change strategy in the tests below.
    mod production {
        use super::*;
        use zcash_client_backend::{
            data_api::{
                AccountMeta, ChangeReceivers, PoolMeta,
                anchor_retention::{AnchorRetentionInterval, PoolMigrationParams},
                testing::MockWalletDb,
                wallet::TargetHeight,
            },
            fees::{
                ChangeError, ChangeStrategy, TransactionBalance, orchard as orchard_fees,
                sapling as sapling_fees,
            },
        };
        use zcash_primitives::transaction::fees::zip317::FeeError;

        pub(super) const HEIGHT: u32 = 3_600_000;

        pub(super) struct In(pub(super) Zatoshis);
        impl orchard_fees::InputView<u32> for In {
            fn note_id(&self) -> &u32 {
                &0
            }
            fn value(&self) -> Zatoshis {
                self.0
            }
        }
        impl sapling_fees::InputView<u32> for In {
            fn note_id(&self) -> &u32 {
                &0
            }
            fn value(&self) -> Zatoshis {
                self.0
            }
        }
        pub(super) struct Out(pub(super) Zatoshis);
        impl orchard_fees::OutputView for Out {
            fn value(&self) -> Zatoshis {
                self.0
            }
        }
        #[derive(Debug)]
        pub(super) struct TIn(
            pub(super) transparent::bundle::OutPoint,
            pub(super) transparent::bundle::TxOut,
        );
        impl zcash_primitives::transaction::fees::transparent::InputView for TIn {
            fn outpoint(&self) -> &transparent::bundle::OutPoint {
                &self.0
            }
            fn coin(&self) -> &transparent::bundle::TxOut {
                &self.1
            }
        }

        pub(super) fn zat(v: u64) -> Zatoshis {
            Zatoshis::const_from_u64(v)
        }

        pub(super) fn ufvk() -> UnifiedFullViewingKey {
            UnifiedSpendingKey::from_seed(&MainNetwork, &[0; 32], zip32::AccountId::ZERO)
                .unwrap()
                .to_unified_full_viewing_key()
        }

        /// Quotes with `zip317_helper(None).0` (MultiOutputChangeStrategy, the shipped dust
        /// policy and split policy) at mainnet `HEIGHT`, paying `ironwood_out` from the given
        /// inputs.
        pub(super) fn quote(
            t_in: &[TIn],
            sapling_in: &[In],
            orchard_in: &[In],
            ironwood_in: &[In],
            ironwood_out: &[Out],
        ) -> Result<TransactionBalance, ChangeError<FeeError, u32>> {
            let height = BlockHeight::from_u32(HEIGHT);
            let branch = BranchId::for_height(&MainNetwork, height);
            let ov = bundle_version_for_branch(branch, orchard::ValuePool::Orchard).unwrap();
            let iv = bundle_version_for_branch(branch, orchard::ValuePool::Ironwood).unwrap();
            let receivers = ChangeReceivers::from_uivk(&ufvk().to_unified_incoming_viewing_key());
            let (strategy, _) = zip317_helper::<MockWalletDb>(None);
            let some = || Some(PoolMeta::new(1, zat(100_000)));
            strategy.compute_balance::<_, u32>(
                &MainNetwork,
                TargetHeight::from(height),
                BlockHeight::from_u32(HEIGHT - 10),
                &PoolMigrationParams::new(
                    zcash_protocol::zip318::BlockSpacing::UNIFORM,
                    AnchorRetentionInterval::ZIP_318,
                ),
                t_in,
                &[] as &[transparent::bundle::TxOut],
                &(
                    ::sapling::builder::BundleType::DEFAULT,
                    sapling_in,
                    &[] as &[std::convert::Infallible],
                ),
                &(ov, orchard_in, &[] as &[std::convert::Infallible]),
                &(iv, ironwood_in, ironwood_out),
                None,
                &AccountMeta::new(some(), some(), some(), receivers),
            )
        }
    }

    /// ZC-2629 addendum K (ZC-3079: through the production strategy): a 10,000 Ironwood note
    /// paying a 5,000 handshake (two 1,000 Ironwood outputs and, after 3,590,000, a fee of 3
    /// actions = 3,000: one Ironwood bundle of 1 spend and 3 outputs, change staying in Ironwood)
    /// would leave exactly 5,000 of change, which input selection could never spend. The quote
    /// refuses it with the exact shortfall of 1 zatoshi; it would accept it with a threshold of
    /// 5,000.
    #[test]
    fn ten_thousand_note_for_a_5_000_handshake_never_leaves_5_000_change() {
        use production::{In, Out, quote, zat};
        use zcash_client_backend::fees::ChangeError;
        let payments = [Out(zat(1_000)), Out(zat(1_000))];

        // The shape and its fee, with room for change.
        let roomy = quote(&[], &[], &[], &[In(zat(100_000))], &payments).unwrap();
        assert_eq!(roomy.fee_required(), zat(3_000), "{roomy:?}");
        assert_eq!(roomy.proposed_change().len(), 1, "{roomy:?}");
        assert_eq!(
            roomy.proposed_change()[0].output_pool(),
            zcash_protocol::PoolType::Shielded(ShieldedPool::Ironwood)
        );
        assert_eq!(roomy.proposed_change()[0].value(), zat(95_000));

        let result = quote(&[], &[], &[], &[In(zat(10_000))], &payments);
        match result {
            Err(ChangeError::InsufficientFunds {
                available,
                required,
            }) => {
                assert_eq!(available, zat(10_000));
                assert_eq!(required, zat(10_001));
            }
            other => panic!("10,000 note: expected a refusal short by 1, got {other:?}"),
        }
    }

    /// ZC-2629 addendum K (ZC-3079, moved here from tests/zip2009_fee_rule.rs so that it uses the
    /// shipped policy): change of 1, 4,999 and exactly 5,000 is refused with the exact shortfall,
    /// 5,001 is allowed, on the 3-action Ironwood shape (fee 3,000).
    #[test]
    fn shipped_policy_refuses_change_of_1_to_5_000() {
        use production::{In, Out, quote, zat};
        use zcash_client_backend::fees::ChangeError;
        let payments = [Out(zat(1_000)), Out(zat(1_000))];
        for change in [1u64, 4_999, 5_000] {
            let funding = 2_000 + 3_000 + change;
            match quote(&[], &[], &[], &[In(zat(funding))], &payments) {
                Err(ChangeError::InsufficientFunds {
                    available,
                    required,
                }) => {
                    assert_eq!(available, zat(funding), "change {change}");
                    assert_eq!(required, zat(funding + 5_001 - change), "change {change}");
                }
                other => panic!("change {change}: expected a refusal, got {other:?}"),
            }
        }
        let ok = quote(&[], &[], &[], &[In(zat(2_000 + 3_000 + 5_001))], &payments).unwrap();
        assert_eq!(ok.fee_required(), zat(3_000));
        assert_eq!(ok.proposed_change().len(), 1);
        assert_eq!(ok.proposed_change()[0].value(), zat(5_001));
    }

    /// ZC-2629 (Fable review of .4): the quote of the production change strategy
    /// (`zip317_helper`: MultiOutputChangeStrategy with `zchat_dust_output_policy`) equals the fee
    /// the transaction builder charges for the same shape (`build_for_pczt` balances only at the
    /// exact fee), for an Orchard-funded and a Sapling-funded message (two 1,000 Ironwood outputs)
    /// at a mainnet height after 3,590,000, change outputs included in the pools the quote names.
    #[test]
    fn production_quote_equals_built_fee_for_orchard_and_sapling_funding() {
        use incrementalmerkletree::{Hashable, Level, MerklePath, Position};
        use std::convert::Infallible;
        use zcash_client_backend::{
            data_api::{
                AccountMeta, ChangeReceivers, PoolMeta,
                anchor_retention::{AnchorRetentionInterval, PoolMigrationParams},
                testing::MockWalletDb,
                wallet::TargetHeight,
            },
            fees::{ChangeStrategy, orchard as orchard_fees, sapling as sapling_fees},
        };
        use zcash_primitives::transaction::builder::{BuildConfig, Builder};
        use zcash_protocol::{PoolType, memo::MemoBytes};

        struct In(Zatoshis);
        impl orchard_fees::InputView<u32> for In {
            fn note_id(&self) -> &u32 {
                &0
            }
            fn value(&self) -> Zatoshis {
                self.0
            }
        }
        impl sapling_fees::InputView<u32> for In {
            fn note_id(&self) -> &u32 {
                &0
            }
            fn value(&self) -> Zatoshis {
                self.0
            }
        }
        struct Out(Zatoshis);
        impl orchard_fees::OutputView for Out {
            fn value(&self) -> Zatoshis {
                self.0
            }
        }

        let height = BlockHeight::from_u32(3_600_000);
        let branch = BranchId::for_height(&MainNetwork, height);
        let orchard_version =
            bundle_version_for_branch(branch, orchard::ValuePool::Orchard).unwrap();
        let ironwood_version =
            bundle_version_for_branch(branch, orchard::ValuePool::Ironwood).unwrap();
        let usk =
            UnifiedSpendingKey::from_seed(&MainNetwork, &[0; 32], zip32::AccountId::ZERO).unwrap();
        let ufvk = usk.to_unified_full_viewing_key();
        let receivers = ChangeReceivers::from_uivk(&ufvk.to_unified_incoming_viewing_key());
        let orchard_fvk = ufvk.orchard().unwrap().clone();
        let orchard_addr = orchard_fvk.address_at(0u32, orchard::keys::Scope::External);
        let sapling_dfvk = ufvk.sapling().unwrap().clone();
        let (_, sapling_addr) = sapling_dfvk.default_address();
        let payments = [
            Out(Zatoshis::const_from_u64(1_000)),
            Out(Zatoshis::const_from_u64(1_000)),
        ];
        let funding = Zatoshis::const_from_u64(100_000);

        for funded_by in ["orchard", "sapling"] {
            let (strategy, _) = zip317_helper::<MockWalletDb>(None);
            let inputs = [In(funding)];
            let none: [In; 0] = [];
            let (sapling_in, orchard_in): (&[In], &[In]) = if funded_by == "sapling" {
                (&inputs, &none)
            } else {
                (&none, &inputs)
            };
            let balance = strategy
                .compute_balance::<_, u32>(
                    &MainNetwork,
                    TargetHeight::from(height),
                    BlockHeight::from_u32(3_599_990),
                    &PoolMigrationParams::new(
                        zcash_protocol::zip318::BlockSpacing::UNIFORM,
                        AnchorRetentionInterval::ZIP_318,
                    ),
                    &[] as &[std::convert::Infallible],
                    &[] as &[transparent::bundle::TxOut],
                    &(
                        ::sapling::builder::BundleType::DEFAULT,
                        sapling_in,
                        &[] as &[Infallible],
                    ),
                    &(orchard_version, orchard_in, &[] as &[Infallible]),
                    &(ironwood_version, &[] as &[In], &payments[..]),
                    None,
                    &AccountMeta::new(
                        Some(PoolMeta::new(1, funding)),
                        Some(PoolMeta::new(1, funding)),
                        Some(PoolMeta::new(0, Zatoshis::ZERO)),
                        receivers,
                    ),
                )
                .unwrap_or_else(|e| panic!("{funded_by}: quote failed: {e:?}"));
            let quoted = u64::from(balance.fee_required());
            // ZC-3079: the exact fee, as ZIP 317 sums logical actions across the bundles (a max
            // over pools would give 2,000 or 3,000). Orchard-funded: change stays in Orchard (the
            // turnstile holds: change < Orchard in), Orchard 1 spend + 1 change -> 2 actions, plus
            // Ironwood 2 outputs -> 2: 4,000. Sapling-funded: change goes to Ironwood, Sapling 1
            // spend padded to 2 outputs -> 2, plus Ironwood 2 payments + change -> 3: 5,000.
            let expected = if funded_by == "orchard" { 4_000 } else { 5_000 };
            assert_eq!(quoted, expected, "{funded_by}: {balance:?}");

            // Build the same shape: one spend of `funding`, the two payments, the quoted change.
            let mut sapling_anchor = None;
            let mut orchard_anchor = Some(orchard::Anchor::empty_tree());
            let sapling_note = ::sapling::Note::from_parts(
                sapling_addr,
                ::sapling::value::NoteValue::from_raw(u64::from(funding)),
                ::sapling::Rseed::AfterZip212([3; 32]),
            );
            let sapling_path = MerklePath::<::sapling::Node, 32>::from_parts(
                (0..32)
                    .map(|i| ::sapling::Node::empty_root(Level::from(i)))
                    .collect(),
                Position::from(0u64),
            )
            .unwrap();
            let rho = orchard::note::Rho::from_bytes(&[1; 32]).unwrap();
            let rseed = (0u8..=255)
                .find_map(|b| orchard::note::RandomSeed::from_bytes([b; 32], &rho).into_option())
                .unwrap();
            let orchard_note = orchard::Note::from_parts(
                orchard_addr,
                orchard::value::NoteValue::from_raw(u64::from(funding)),
                rho,
                rseed,
                orchard::note::NoteVersion::V2,
            )
            .unwrap();
            let zero = orchard::tree::MerkleHashOrchard::from_bytes(&[0; 32]).unwrap();
            let orchard_path = orchard::tree::MerklePath::from_parts(0, [zero; 32]);
            if funded_by == "sapling" {
                sapling_anchor = Some(::sapling::Anchor::from(
                    sapling_path.root(::sapling::Node::from_cmu(&sapling_note.cmu())),
                ));
            } else {
                orchard_anchor = Some(orchard_path.root(
                    orchard::note::ExtractedNoteCommitment::from(orchard_note.commitment()),
                ));
            }
            let mut builder = Builder::new(
                MainNetwork,
                height,
                BuildConfig::Standard {
                    sapling_anchor,
                    orchard_anchor,
                    ironwood_anchor: Some(orchard::Anchor::empty_tree()),
                    orchard_padding: BundlePadding::DEFAULT,
                    ironwood_padding: BundlePadding::DEFAULT,
                },
            );
            if funded_by == "sapling" {
                builder
                    .add_sapling_spend::<Infallible>(
                        sapling_dfvk.fvk().clone(),
                        sapling_note,
                        sapling_path,
                    )
                    .unwrap();
            } else {
                builder
                    .add_orchard_spend::<Infallible>(
                        orchard_fvk.clone(),
                        orchard_note,
                        orchard_path,
                    )
                    .unwrap();
            }
            for p in &payments {
                builder
                    .add_ironwood_output::<Infallible>(None, orchard_addr, p.0, MemoBytes::empty())
                    .unwrap();
            }
            for change in balance.proposed_change() {
                match change.output_pool() {
                    PoolType::Shielded(ShieldedPool::Sapling) => builder
                        .add_sapling_output::<Infallible>(
                            None,
                            sapling_addr,
                            change.value(),
                            MemoBytes::empty(),
                        )
                        .unwrap(),
                    // After Ironwood an Orchard bundle takes only wallet-controlled change.
                    PoolType::Shielded(ShieldedPool::Orchard) => builder
                        .add_orchard_change_output::<Infallible>(
                            orchard_fvk.clone(),
                            None,
                            orchard_fvk.address_at(0u32, orchard::keys::Scope::Internal),
                            change.value(),
                            MemoBytes::empty(),
                        )
                        .unwrap(),
                    PoolType::Shielded(ShieldedPool::Ironwood) => builder
                        .add_ironwood_output::<Infallible>(
                            None,
                            orchard_addr,
                            change.value(),
                            MemoBytes::empty(),
                        )
                        .unwrap(),
                    other => panic!("{funded_by}: unexpected change pool {other:?}"),
                }
            }
            let built = u64::from(builder.get_fee(&StandardFeeRule::Zip317).unwrap());
            builder
                .build_for_pczt(crate::rng::OsRng, &StandardFeeRule::Zip317)
                .unwrap_or_else(|e| panic!("{funded_by}: build failed: {e:?}"));
            assert_eq!(
                quoted, built,
                "{funded_by}: quote {quoted} vs built {built}"
            );
            assert_eq!(quoted % 1_000, 0, "{funded_by}: {quoted}");
            assert!(
                quoted < 10_000,
                "{funded_by}: still the old price: {quoted}"
            );
        }
    }

    /// ZC-3079: the production quote equals the built fee for a shielding transaction: one P2PKH
    /// coin of 100,000 into the account's own shielded pool. Change may not enter Orchard after
    /// Ironwood (no Orchard spend), so it goes to Ironwood: transparent 1 input of 150 bytes -> 1
    /// action, Ironwood 1 output padded to 2 -> 2; fee 3,000. A miscounted input size (e.g. as
    /// P2SH) or a max over the pools changes it.
    #[test]
    fn production_quote_equals_built_fee_for_a_transparent_shield() {
        use production::{HEIGHT, TIn, quote, ufvk, zat};
        use std::convert::Infallible;
        use transparent::{
            address::TransparentAddress,
            bundle::{OutPoint, TxOut},
            keys::{NonHardenedChildIndex, TransparentKeyScope},
        };
        use zcash_primitives::transaction::builder::{BuildConfig, Builder};
        use zcash_protocol::{PoolType, memo::MemoBytes};

        let ufvk = ufvk();
        let pubkey = ufvk
            .p2pkh()
            .unwrap()
            .derive_address_pubkey(TransparentKeyScope::EXTERNAL, NonHardenedChildIndex::ZERO)
            .unwrap();
        let coin = TxOut::new(
            zat(100_000),
            TransparentAddress::from_pubkey(&pubkey).script().into(),
        );
        let outpoint = OutPoint::new([1; 32], 0);
        let balance = quote(&[TIn(outpoint.clone(), coin.clone())], &[], &[], &[], &[]).unwrap();
        assert_eq!(balance.fee_required(), zat(3_000), "{balance:?}");
        assert_eq!(balance.proposed_change().len(), 1, "{balance:?}");
        let change = &balance.proposed_change()[0];
        assert_eq!(
            change.output_pool(),
            PoolType::Shielded(ShieldedPool::Ironwood)
        );
        assert_eq!(change.value(), zat(97_000));

        let orchard_addr = ufvk
            .orchard()
            .unwrap()
            .address_at(0u32, orchard::keys::Scope::Internal);
        let mut builder = Builder::new(
            MainNetwork,
            BlockHeight::from_u32(HEIGHT),
            BuildConfig::Standard {
                sapling_anchor: None,
                orchard_anchor: None,
                ironwood_anchor: Some(orchard::Anchor::empty_tree()),
                orchard_padding: BundlePadding::DEFAULT,
                ironwood_padding: BundlePadding::DEFAULT,
            },
        );
        builder
            .add_transparent_p2pkh_input(pubkey, outpoint, coin)
            .unwrap();
        builder
            .add_ironwood_output::<Infallible>(
                None,
                orchard_addr,
                change.value(),
                MemoBytes::empty(),
            )
            .unwrap();
        let built = builder.get_fee(&StandardFeeRule::Zip317).unwrap();
        assert_eq!(built, zat(3_000));
        builder
            .build_for_pczt(crate::rng::OsRng, &StandardFeeRule::Zip317)
            .expect("inputs = outputs + change + fee");
    }

    /// ZC-3025: a send failed with "database is locked" when the synchronizer committed first.
    /// `open_wallet_db` must wait while another connection holds the exclusive lock of a long
    /// commit (here 6 s) instead of failing. rusqlite gives every new connection a 5 s busy timeout
    /// (not SQLite's 0), so the old connection failed only for commits longer than 5 s; the wallet
    /// connection now waits up to 15 s, as the `migration.rs` connections do.
    ///
    /// Not covered, and not fixable by a timeout (registered, PRO-502): a transaction of ours that
    /// has already read and then needs the write lock while another connection holds RESERVED
    /// (`BEGIN IMMEDIATE`) gets SQLITE_BUSY at once; SQLite skips the busy handler there because
    /// waiting could deadlock.
    #[test]
    fn wallet_db_waits_for_a_concurrent_writer() {
        use std::time::Duration;
        use zcash_client_backend::data_api::WalletWrite;

        let dir = std::env::temp_dir().join(format!("zc3025-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("data.sqlite");
        let _ = std::fs::remove_file(&path);
        {
            let mut db = open_wallet_db(&path, MainNetwork).unwrap();
            zcash_client_sqlite::wallet::init::init_wallet_db(&mut db, None).unwrap();
        }

        let other = rusqlite::Connection::open(&path).unwrap();
        other.execute_batch("BEGIN EXCLUSIVE").unwrap();
        let writer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(6));
            other.execute_batch("COMMIT").unwrap();
        });

        let mut db = open_wallet_db(&path, MainNetwork).unwrap();
        let result = db.update_chain_tip(BlockHeight::from_u32(3_600_000));
        writer.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(result.is_ok(), "{result:?}");
    }

    /// ZC-2629 (plan v3 FEE-13): the fee the app reads back at Synchronizer start
    /// (`RustFeeRule.conventionalFee`) is the shipped rule's fee for that many actions at that
    /// height.
    #[test]
    fn conventional_fee_read_back() {
        assert_eq!(conventional_fee(1, 2, 3_600_001).unwrap(), 2_000);
        assert_eq!(conventional_fee(1, 3, 3_600_001).unwrap(), 3_000);
        assert_eq!(conventional_fee(1, 1, 3_600_001).unwrap(), 2_000);
        assert_eq!(conventional_fee(1, 3, 3_589_999).unwrap(), 15_000);
        // ZC-3079: the exact activation boundary on both networks, so a wrong height literal fails.
        assert_eq!(conventional_fee(1, 2, 3_589_999).unwrap(), 10_000);
        assert_eq!(conventional_fee(1, 2, 3_590_000).unwrap(), 2_000);
        assert_eq!(conventional_fee(0, 2, 4_465_026).unwrap(), 2_000);
        assert_eq!(conventional_fee(0, 2, 4_465_025).unwrap(), 10_000);
        assert!(conventional_fee(1, -1, 3_600_001).is_err());
        assert!(conventional_fee(1, 2, -5).is_err());
        assert!(conventional_fee(1, 2, i64::from(u32::MAX) + 1).is_err());
        assert!(conventional_fee(7, 2, 1).is_err());
    }

    /// What `branchIdForHeight` reports around NU7, for the network ids Kotlin passes. Testnet
    /// activates NU7 at 4,465,026 (ZIP 259); mainnet has no NU7 height in this librustzcash pin
    /// (it is set on 20 Oct 2026), so this test must change when the pin moves to one that has it.
    #[test]
    fn branch_ids_around_nu7() {
        use zcash_protocol::consensus::NetworkUpgrade;

        const NU6_3: u32 = 0x37a5_165b;
        const NU7: u32 = 0x7719_0ad9;
        let branch = |network_id: u32, height: u32| {
            u32::from(BranchId::for_height(
                &parse_network(network_id).unwrap(),
                BlockHeight::from(height),
            ))
        };
        assert_eq!(branch(0, 4_465_025), NU6_3);
        assert_eq!(branch(0, 4_465_026), NU7);
        // ZC-4068: the NU7 epoch ends at NU8 (testnet 4,726,000; nu8_tests.rs).
        assert_eq!(branch(0, 4_725_999), NU7);
        // Mainnet NU7 at 3,543,405 (ZIP 259; zcash_protocol 0.11.0), live since 6 Nov 2026.
        assert_eq!(branch(1, 3_543_404), NU6_3);
        assert_eq!(branch(1, 3_543_405), NU7);
        // ZC-4068: the NU7 epoch ends at NU8 (mainnet 3,685,000; nu8_tests.rs).
        assert_eq!(branch(1, 3_684_999), NU7);
        assert_eq!(
            TestNetwork.activation_height(NetworkUpgrade::Nu7),
            Some(BlockHeight::from(4_465_026))
        );
        assert_eq!(
            MainNetwork.activation_height(NetworkUpgrade::Nu7),
            Some(BlockHeight::from(3_543_405))
        );
    }

    /// ZIP 325 metadata keys must stay byte-identical to SDK 3.0.0, or apps can no longer decrypt
    /// the metadata they stored under them. The account's UFVK reaches
    /// `derivePrivateUseMetadataKey` as Revision 0 (what this build returns) or, from data written
    /// by another SDK, Revision 2; both must give the same keys.
    #[test]
    // The Revision 2 UFVK string is an input here: other SDKs store and pass that form.
    #[allow(clippy::disallowed_methods)]
    fn metadata_keys_match_sdk_3_0_0() {
        use crate::test_vectors::{SUBJECT, digest, expected, seed};
        for (tag, network) in [
            ("main", Network::MainNetwork),
            ("test", Network::TestNetwork),
        ] {
            for name in ["Alice", "Ben"] {
                let seed = seed(name);
                let account = zip32::AccountId::ZERO;
                let ak = account_metadata_key(&seed, network.coin_type(), account).unwrap();
                assert_eq!(digest(ak.data()), expected(name, tag, "mk_account_sk"));
                assert_eq!(
                    digest(ak.chain_code().as_bytes()),
                    expected(name, tag, "mk_account_c")
                );

                let inherent =
                    private_use_metadata_keys(&ak, None, network.network_type(), SUBJECT).unwrap();
                assert_eq!(inherent.len(), 1);
                assert_eq!(
                    digest(inherent[0].data()),
                    expected(name, tag, "mk_inherent")
                );

                let ufvk = UnifiedSpendingKey::from_seed(&network, &seed, account)
                    .unwrap()
                    .to_unified_full_viewing_key();
                for ufvk_string in [
                    r0::encode_ufvk(&ufvk, &network),
                    ufvk.encode_revision(&network, zcash_address::unified::Revision::R2).expect("R2 encodes"),
                ] {
                    let keys = private_use_metadata_keys(
                        &ak,
                        Some(&ufvk_string),
                        network.network_type(),
                        SUBJECT,
                    )
                    .unwrap();
                    let digests: Vec<String> = keys.iter().map(|k| digest(k.data())).collect();
                    assert_eq!(digests.join(","), expected(name, tag, "mk_external"));
                }
            }
        }
    }

    #[test]
    fn map_import_account_error_tags_checkpoint_parity_failures() {
        for msg in [
            "Sapling and Orchard should have the same checkpoints",
            "Sapling and Ironwood should have the same checkpoints",
        ] {
            let mapped =
                map_import_account_error(SqliteClientError::CorruptedData(msg.to_string()));
            let mapped_msg = mapped.to_string();
            assert!(
                mapped_msg.starts_with(IMPORT_CHECKPOINTS_NOT_READY_MARKER),
                "expected marker prefix for {msg:?}, got {mapped_msg:?}"
            );
            assert!(
                mapped_msg.contains(msg),
                "expected the original error message to be preserved for {msg:?}, got {mapped_msg:?}"
            );
        }
    }

    #[test]
    fn map_import_account_error_passes_through_other_corrupted_data() {
        let mapped = map_import_account_error(SqliteClientError::CorruptedData(
            "some other database corruption".to_string(),
        ));
        let mapped_msg = mapped.to_string();
        assert!(
            !mapped_msg.starts_with(IMPORT_CHECKPOINTS_NOT_READY_MARKER),
            "did not expect the marker prefix, got {mapped_msg:?}"
        );
        assert!(mapped_msg.starts_with("Error while initializing accounts: "));
    }

    #[test]
    fn map_import_account_error_passes_through_non_corrupted_data_errors() {
        let mapped = map_import_account_error(SqliteClientError::AccountUnknown);
        let mapped_msg = mapped.to_string();
        assert!(
            !mapped_msg.starts_with(IMPORT_CHECKPOINTS_NOT_READY_MARKER),
            "did not expect the marker prefix, got {mapped_msg:?}"
        );
        assert!(mapped_msg.starts_with("Error while initializing accounts: "));
    }
}
