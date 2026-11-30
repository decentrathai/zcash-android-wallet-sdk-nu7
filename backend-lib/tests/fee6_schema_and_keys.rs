//! FEE-6 (plan v3): `.4` keeps `.3`'s wallet database and keys, so a phone can go from `.3` to `.4`
//! and back (rollback L2) without a migration, and every wallet derives the same addresses.
//!
//! Compares what this build produces with what `3.0.0-nu7-zchat.3` (a99a745e) produced from the
//! same inputs, recorded in `tests/golden/fee6_nu7-zchat-3.txt`:
//! - the `schemer_migrations` UUID set of a freshly initialised wallet database;
//! - its `sqlite_master` (every table, index, view and trigger with its SQL);
//! - for three test seeds (constant bytes, never a phone's phrase), mainnet and testnet, accounts 0
//!   and 1: the UFVK and UIVK strings, the default unified address, the default Sapling address,
//!   the Orchard address at index 0 and the default external transparent address (bip32/hmac, the
//!   path under the ctutils bump). Key material appears only as the first 8 bytes of a SHA-256.
//!
//! The golden file was written by running this same file on the `.3` tree with
//! `FEE6_WRITE_GOLDEN=<path>` (see nu7-zchat/README.md, "FEE-6").

use std::fmt::Write as _;

use rand::{rand_core::UnwrapErr, rngs::SysRng};
use sha2::{Digest, Sha256};
use transparent::{
    address::TransparentAddress,
    keys::{NonHardenedChildIndex, TransparentKeyScope},
};
use zcash_client_backend::keys::{UnifiedAddressRequest, UnifiedSpendingKey};
use zcash_client_sqlite::{WalletDb, util::SystemClock, wallet::init::init_wallet_db};
use zcash_protocol::consensus::{MAIN_NETWORK, Network};

const GOLDEN: &str = include_str!("golden/fee6_nu7-zchat-3.txt");

fn digest(bytes: &[u8]) -> String {
    hex::encode(&Sha256::digest(bytes)[..8])
}

fn schema() -> String {
    let dir = std::env::temp_dir().join(format!(
        "fee6-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("data.sqlite");
    let _ = std::fs::remove_file(&path);
    let mut db = WalletDb::for_path(&path, MAIN_NETWORK, SystemClock, UnwrapErr(SysRng)).unwrap();
    init_wallet_db(&mut db, None).expect("a fresh wallet database initialises");
    drop(db);

    let conn = rusqlite::Connection::open(&path).unwrap();
    let mut out = String::new();
    let mut ids: Vec<String> = conn
        .prepare("SELECT lower(hex(id)) FROM schemer_migrations")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    ids.sort();
    for id in &ids {
        writeln!(out, "migration {id}").unwrap();
    }
    let mut stmt = conn
        .prepare(
            "SELECT type, name, tbl_name, coalesce(sql, '') FROM sqlite_master \
             ORDER BY type, name",
        )
        .unwrap();
    let rows = stmt
        .query_map([], |row| {
            Ok(format!(
                "schema {} {} {} {}",
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?.replace('\n', "\\n")
            ))
        })
        .unwrap();
    for row in rows {
        writeln!(out, "{}", row.unwrap()).unwrap();
    }
    drop(stmt);
    drop(conn);
    let _ = std::fs::remove_dir_all(&dir);
    out
}

// The Revision 2 encoders are what this test compares between .3 and .4 (both encode with
// zcash_keys 0.17); the app never sees these strings (backend-lib/clippy.toml, r0.rs).
#[allow(clippy::disallowed_methods)]
fn keys() -> String {
    let seeds: [(&str, Vec<u8>); 3] = [
        ("zeros32", vec![0u8; 32]),
        ("ones32", vec![1u8; 32]),
        ("a5x64", vec![0xa5u8; 64]),
    ];
    let mut out = String::new();
    for (seed_name, seed) in &seeds {
        for (net_name, net) in [
            ("main", Network::MainNetwork),
            ("test", Network::TestNetwork),
        ] {
            for account in [0u32, 1] {
                let tag = format!("key {seed_name} {net_name} {account}");
                let usk = UnifiedSpendingKey::from_seed(
                    &net,
                    seed,
                    zip32::AccountId::try_from(account).unwrap(),
                )
                .unwrap();
                let ufvk = usk.to_unified_full_viewing_key();
                let line = |out: &mut String, kind: &str, value: &[u8]| {
                    writeln!(out, "{tag} {kind} {}", digest(value)).unwrap()
                };
                line(&mut out, "ufvk", ufvk.encode(&net).unwrap().as_bytes());
                line(
                    &mut out,
                    "uivk",
                    ufvk.to_unified_incoming_viewing_key()
                        .encode(&net)
                        .unwrap()
                        .as_bytes(),
                );
                let (ua, _) = ufvk
                    .default_address(UnifiedAddressRequest::AllAvailableKeys)
                    .unwrap();
                line(&mut out, "ua_all", ua.encode(&net).as_bytes());
                let (_, sapling) = ufvk.sapling().unwrap().default_address();
                line(&mut out, "sapling", &sapling.to_bytes());
                let orchard = ufvk
                    .orchard()
                    .unwrap()
                    .address_at(0u32, orchard::keys::Scope::External);
                line(&mut out, "orchard", &orchard.to_raw_address_bytes());
                let pubkey = ufvk
                    .p2pkh()
                    .unwrap()
                    .derive_address_pubkey(
                        TransparentKeyScope::EXTERNAL,
                        NonHardenedChildIndex::ZERO,
                    )
                    .unwrap();
                let TransparentAddress::PublicKeyHash(hash) =
                    TransparentAddress::from_pubkey(&pubkey)
                else {
                    unreachable!("a public key gives a P2PKH address")
                };
                line(&mut out, "transparent", &hash);
            }
        }
    }
    out
}

#[test]
fn schema_and_keys_equal_nu7_zchat_3() {
    let actual = format!("{}{}", schema(), keys());
    if let Ok(path) = std::env::var("FEE6_WRITE_GOLDEN") {
        std::fs::write(&path, &actual).unwrap();
        // Writing the golden file is not a check: never let this run count as a pass.
        panic!("FEE6_WRITE_GOLDEN: wrote {path}; this run compared nothing");
    }
    let expected: Vec<&str> = GOLDEN.lines().collect();
    let actual: Vec<&str> = actual.lines().collect();
    let missing: Vec<&&str> = expected.iter().filter(|l| !actual.contains(l)).collect();
    let extra: Vec<&&str> = actual.iter().filter(|l| !expected.contains(l)).collect();
    assert!(
        missing.is_empty() && extra.is_empty(),
        "differs from .3: missing {missing:#?}, extra {extra:#?}"
    );
    assert_eq!(expected.len(), actual.len());
}
