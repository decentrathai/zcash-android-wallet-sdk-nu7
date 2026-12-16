# NU7 build of the Zcash Android SDK 3.0.0 (ZChat)

This branch (`publish/nu7-zchat-7`, built on `publish/nu7-zchat-6`) is the [Zcash Android wallet SDK](https://github.com/zcash/zcash-android-wallet-sdk)
v3.0.0 (MIT) with its native library rebuilt against the NU7 releases of librustzcash and one small Kotlin change
that goes with it. It is built and used by ZChat. It is **not** an Electric Coin Co. or ZODL release; if the official
SDK ships NU7 support in time, ZChat moves to it.

Version `3.0.0-nu7-zchat.7` is built from this branch (`.6` from `publish/nu7-zchat-6`, `.5` from `publish/nu7-zchat-5`, `.4` from `publish/nu7-zchat-4`,
`.3` from `publish/nu7-zchat-3`; what `.4` to `.7` add is listed under "Changes in .4" to
"Changes in .7" below): `zcash-android-backend`, `zcash-android-sdk`,
`zcash-android-sdk-incubator` and `lightwallet-client`, each as `.aar`, `.pom`, `.module` and `-sources.jar`. An app
changes the SDK version and adds the repository that holds these files; no app code changes. (Version `.1` was the
official 3.0.0 AARs with only the native libraries replaced; `package_aar.py` built it and stays here for that.
Version `.2` used the NU7 pre-release crates and had no mainnet NU7 height.)

The artifacts are meant for Maven Central under the group `io.github.decentrathai` (gradle.properties
`ZCASH_PUBLISH_GROUP`), not under the official `cash.z.ecc.android` group, so they never replace the official SDK
by accident.

## What changes compared with 3.0.0

- **NU7**: consensus branch `0x77190ad9`; testnet activation at height 4,465,026 and mainnet activation at height
  3,543,405 (ZIP 259).
- **librustzcash**: the published NU7 releases from crates.io: zcash_client_backend 0.25.0,
  zcash_client_sqlite 0.23.0, pczt 0.10.0, zip321 0.10.0, zcash_pool_migration 0.2.0, zcash_keys 0.17.0,
  zcash_primitives and zcash_proofs 0.31.0, zcash_protocol and zcash_transparent 0.11.0, zcash_address 0.14.0. They
  bring wallet changes besides NU7, including three new one-way
  wallet-database migrations and transparent output and spend detection during block scanning.
- **Address strings**: the SDK keeps returning ZIP 316 Revision 0 Unified Addresses and viewing keys (`u1…`,
  `uview1…`, `uivk1…`; `utest1…` etc. on testnet), as 3.0.0 did, although `zcash_keys 0.17` produces Revision 2
  (`zu…`, `tu…`, `uvf…`, `uvi…`). That includes the strings the wallet database stores: addresses created by this
  build are stored in Revision 2, and `Synchronizer.getRecipients` and `getTransactionOutputs` return them in
  Revision 0. Stored rows are never rewritten. The crates decode both forms (tested for addresses and viewing keys).
- **Kotlin layer**: three source files differ from 3.0.0.
  - `backend-lib`: new `cash.z.ecc.android.sdk.internal.jni.RustUnifiedEncoding` with one JNI function,
    `toRevision0(String): String`. It needs the native library to be loaded, like every other JNI call.
  - `sdk-lib`: new internal `StoredAddressNormalizer` (the 512 most recently used strings are cached in front of
    that function); `TxOutputsView` passes `v_tx_outputs.to_address` through it.
  - The version is part of `BuildConfig.LIBRARY_VERSION` and of the Kotlin module name of `zcash-android-sdk`. So
    the SDK's wallet check that runs once per SDK version (`fixWitnesses`) runs once after an app switches to this
    build, and the JVM names of Kotlin `internal` members end in `$zcash_android_sdk_3_0_0_nu7_zchat_3_release`.
- **Compared with the official 3.0.0 AARs**, file by file: `lightwallet-client` and `zcash-android-sdk-incubator`
  are byte-identical to them. In `zcash-android-backend` the 421 files of `classes.jar` are byte-identical, and
  `RustUnifiedEncoding.class` and the four rebuilt libraries are new. In `zcash-android-sdk` the public and
  protected API (`javap` over every class) differs only by the internal classes named above.
- **Build files**: publications are signed only when a signing key is configured, and a build can leave the javadoc
  jar out (`-PZCASH_PUBLISH_JAVADOC_JAR=false`); the group, POM project page and SCM come from `gradle.properties`
  (`ZCASH_PUBLISH_GROUP`, `ZCASH_PUBLISH_GITHUB_REPO`); the signing key may have a passphrase
  (`ZCASH_ASCII_GPG_KEY_PASSWORD`), and a Maven Central publish without a key stops before uploading.
- Unchanged: the public Kotlin API, the JNI functions of 3.0.0 (the libraries export those 121 and `toRevision0`),
  `DEFAULT_TX_EXPIRY_DELTA` (40), ZIP 325 metadata keys.

## Changes in .4

- **ZIP 2009 fee (ZC-2629)**: `zcash_primitives` 0.31.0 is vendored byte for byte under `backend-lib/vendor/`
  and patched (`patches/zcash_primitives-0.31.0-zip2009-nu8.patch`): `zip317::FeeRule::standard()` charges 1,000
  zatoshis per logical action (2,000 at least) from height 3,590,000 on mainnet and 4,465,026 on testnet (never on
  regtest), 5,000 below. `marginal_fee()`, `MARGINAL_FEE` and `MINIMUM_FEE` stay 5,000 / 10,000, so dust and
  uneconomic-input thresholds do not move. Change of 1 to 5,000 zatoshis is refused (the change dust threshold is
  set explicitly to 5,001, plan addendum K): input selection treats a note of 5,000 or less as uneconomic, so such
  change could never be spent. A process-wide
  legacy override (stored once; the first fee computation stores `false`) restores 5,000 per action.
  New Kotlin API: `cash.z.ecc.android.sdk.tool.FeeRuleTool` (`setLegacyFeeOverride`, `conventionalFee`) over the
  JNI object `RustFeeRule`. An app pinned back to `.3` must drop its calls to them.
- **Wallet database busy timeout (ZC-3025)**: the JNI wallet connection waits up to 15 s (rusqlite's default
  is 5 s) for another connection's commit. Not covered: the lock-upgrade case (PRO-502).
- **Tor and Choose Server (ZC-3024)**: with Tor on, `FastestServerFetcher` ranks servers by the latency of its
  Tor calls and fetches no block range directly.
- **Dependencies (ZC-3022, ZC-3023)**: `zcash_client_backend` 0.25.0 vendored with arti-client 0.48,
  tor-rtcompat 0.48 and fs-mistrust 0.16 (`patches/zcash_client_backend-0.25.0-arti-0.48.patch`, three version
  lines); `xz2` replaced by `liblzma` 0.4 (static); lock bumps of rustls 0.23.46, rustls-webpki 0.103.17,
  webpki-roots 1.0.10, h2 0.4.16, url 2.5.9, ctutils 0.4.4, zstd. `audit_gate.sh` (cargo audit, offline, with the
  reasoned exceptions of `audit-ignore.txt`) passes.
- **Vendored crates**: `vendored.txt` names each with the SHA-256 of its crates.io `.crate` (the `.3` lock's
  checksum) and its patch; `check_vendored.sh` proves each directory is that release plus that patch.
  `so_sources.py` (run by `verify_so.sh`) proves the library was compiled from them and not from the registry.
- **Build scripts (ZC-724)**: `build_so.sh` resolves a relative output directory before it changes directory,
  takes the library from the path cargo reports, refuses an NDK whose revision is not `ANDROID_NDK_VERSION`, runs
  `check_vendored.sh` first and stops if it fails, and remaps the effective `CARGO_HOME`, `RUSTUP_HOME` and an
  outside target directory. `build_aar.sh` accepts only `3.0.0-nu7-zchat.<n>`; refuses libraries whose
  `build-info.txt` names another commit, says `dirty=yes`, or records another `so_sha256` than the file has; and
  writes `SHA256SUMS`/`BUILD-INFO` only when every artifact was published from this commit by this script.
  `package_aar.py` refuses a version that is not `3.0.0-nu7-zchat.<n>` and an input its pin file lacks.
  `verify_so.sh` fails on a NEEDED entry other than libc, libdl, liblog and libm (the `.3` set) and on an empty
  NEEDED list. `check_vendored.sh` reads only the committed manifest, sums and `backend-lib/vendor` (no
  environment override).

## Changes in .5

- **Tor covers every lightwalletd call (ZC-3069)**: with Tor on, `CompactBlockProcessor` made six lightwalletd calls
  directly, so the server saw the user's IP address next to the wallet's transparent addresses. Each now goes
  through Tor when Tor is on (`sdkFlags ifTor ...`), and stays direct when Tor is off:
  - block download (`GetBlockRange`), tree state (`GetTreeState`) and subtree roots (`GetSubtreeRoots`): the
    default Tor connection, like the chain-tip and server-info calls of sync;
  - UTXOs of the transparent receivers (`GetAddressUtxosStream`) and the transactions of one t-address
    (`GetTaddressTxids`): a new Tor connection for each call, freed after it. The UTXO request names all
    transparent receivers of the account in one call, as 3.0.0 does: Tor hides the IP address, but the server
    still sees that these addresses belong together (ZC-3208; unchanged, documented here);
  - the mempool stream (`GetMempoolStream`): a Tor connection of its own (group `CompactBlockProcessor.mempool`),
    reopened after each block like the direct stream; while no Tor connection can be made it keeps trying (1 s,
    1 s, then every 30 s, the direct observer's waits; ZC-3205).
  The five server-streaming calls had no Tor path: `CombinedWalletClientImpl` refused every Tor mode for them. The
  native library now streams them over the Tor lightwalletd connection (`tor.rs` `LwdConn::open_stream` /
  `LwdStream::next_message`; JNI `TorWalletClient.openStream`, `nextStreamMessage`, `freeStream`, which
  `verify_so.sh` requires): the Kotlin side sends the same request message the direct client sends, reads one
  message at a time (each start and each message waits at most 90 s, the direct client's streaming deadline) and
  keeps the server's gRPC status code in its failures, so a server without a pool's subtree roots is still
  accepted. If Tor cannot be used, the call fails as a Tor failure; it never falls back to a direct call. After
  Fable's review of the first `.5` record (f540e6a9): a stream brings no more messages than its request can ask
  for (a block range of n heights at most n blocks; subtree roots at most the request's limit and 65,536; UTXOs,
  t-address and mempool transactions at most 100,000 per stream) or it fails (ZC-3203); a stream opened while its
  caller is cancelled is freed (ZC-3204); a new UniqueTor connection is made without holding the client-wide
  lock (ZC-3206); invalid requests are refused before a Tor connection is made (ZC-3209); the Orchard migration's
  broadcast and tip calls with Tor asked for fail instead of going direct when its Tor client is missing
  (ZC-3210). `lightwallet-client` changes only in the documentation of `CombinedWalletClient` (every service mode
  is served).
  Not covered: the Sapling parameter download from download.z.cash (`SaplingParamTool`) is still direct (ZC-3167).
- **Maven Central upload (ZC-3081)**: `publish_central.sh` uploads the sixteen `build_aar.sh` files unchanged (all
  of them, `.module` included, must equal `EXPECTED-SHA256SUMS` before anything is signed) plus the javadoc jars as
  extra files, through the Central Portal API, so the sums on Maven Central are the sums an app pins. Before, the
  Gradle plugin rebuilt the files with the javadoc jars on and the `.module` files recorded them.
  `publish_central.sh --dry-run` builds and signs the same bundle with a throwaway key and uploads nothing. The
  credentials are `ZCHAT_CENTRAL_USERNAME`, `ZCHAT_CENTRAL_PASSWORD`, `ZCHAT_CENTRAL_SIGNING_KEY` and
  `ZCHAT_CENTRAL_SIGNING_KEY_PASSWORD` (not `ORG_GRADLE_PROJECT_*`, which every Gradle run reads); the Gradle build
  refuses its own Maven Central tasks; curl uses HTTPS only.

## Changes in .6

- **Every transaction of the wallet's own is fetched and read in full (ZC-3645, W-358)**. After a restore, a spend
  that shows the wallet no output in its compact block is found only from the nullifier map, when the note it spends
  is scanned; `zcash_client_sqlite` 0.23.0 creates its row without queueing a fetch, so the row stayed without its raw
  transaction for good and an app could not read its memo. A spend this SDK builds always has a change output to the
  wallet (zero-valued when nothing is left, `zcash_client_backend` 0.25), so the compact scan sees it; the case comes
  from a spend made by another wallet holding the same seed, or by a build that did not add that output. Four more paths left a mined own row unread: the
  transparent twin (spend found by outpoint, ZC-3650), a "not found" reply (also through the public
  `Synchronizer.enhanceTransaction`) deleting the request (ZC-3651), a `Mined` status deleting it, and
  `put_transparent_output` (ZC-3656). Instead of patching `zcash_client_sqlite`, `backend-lib` keeps one invariant:
  every mined row of `transactions` has `raw` or an Enhancement request. A sweep (`fetch_all.rs`,
  `queue_unread_mined_transactions`, JNI `RustBackend.queueUnreadTransactions`) runs before every
  `transactionDataRequests()`: one IMMEDIATE transaction inserting an Enhancement request (query type 1) for each
  mined row without `raw` and without one. It also heals databases a `.5` build left behind. No schema change, no
  migration; a `.6` database stays readable by `.5`.
- **A fetched transaction is checked and its store reported by kind** (ZC-3652): JNI
  `RustBackend.decryptAndStoreRequestedTransaction` takes the requested txid and returns `Stored`, `TxidMismatch`
  (nothing stored), `TxParse` (nothing stored) or `NotStored` (the store returned but the row still has no `raw`);
  a database or store error is thrown (`Store`). `verify_so.sh` requires both new exports.
- **A failing fetch never fails a sync range (ZC-3655)**. Before, one failed fetch or store was emitted as
  `EnhanceFailed`, which ended the range; five in a row stopped the processor. Now an internal scheduler
  (`TxFetchScheduler`) owns every fetch failure: full-jitter backoff per request (uniform in
  `[0, min(30 min, 30 s * 2^(n-1))]` after the n-th failure), never given up. A first attempt starts at once and
  takes no slot; at most two failed requests are retried per cycle (the longest-due first). A row the sweep queued
  and the scheduler has no record of (after a restart, or a spend found from the nullifier map) waits a random first
  delay of up to 2 min, and at most ten such rows start per cycle. A request that leaves the list keeps its failure
  record for up to 2 h (the last 1024 such requests), so its backoff survives the sweep queueing it again. A sweep
  that fails, a request list that cannot be read, a failed request about a transparent address and a fallback client
  that cannot be created are logged too; none is emitted as `EnhanceFailed`, so none counts toward the processor's
  stop after five failures in a row. A failure of the wallet's own reply (not
  found, download or Tor failure, another txid, bytes that do not parse) moves the next attempt to the next server;
  a store error stays on the same server. Logs carry counts and kinds only, never a txid.
- **Other servers, Tor only (Fable critique, change 6)**: `Synchronizer.new` takes `fetchFallbackEndpoints`, the
  app's bundled server list (default empty). A transaction fetch falls back to the other bundled servers only with
  Tor on and only when the synchronizer's own server is one of them; with Tor off, or with a server the user chose
  that the app does not bundle, a txid is never sent to a host the user did not pick. An entry without TLS or named
  by an IP address is refused (`IllegalArgumentException`). Each fallback client is created on first use and
  disposed on `close()`.
- **Tor connections per fetch**: with Tor on, each transaction fetch (wallet server and fallback) uses a new Tor
  connection that is closed after the call (`ServiceMode.UniqueTor`); before, a `Group("fetch-<txid>")` connection
  stayed open per txid until an error. (A `Group` name was only a key of the client's local connection cache,
  never sent; `UniqueTor` has none.) A fallback server refuses every other mode before its client is created.
- **Nothing in an enhancement cycle stops the sync**: in addition to the failures listed above, a status reply whose
  height cannot be converted counts as a failed attempt, and a transaction count that cannot be read is logged; the
  cycle goes on.
- Unchanged: the public API except the new optional parameter; the wire, stored formats and every 3.0.0 JNI
  function.
- Not covered: Ironwood has no pool tester in the test crates, so C1/C6/C7 run for Sapling and Orchard only (the
  sweep and the store are pool-independent); a mined transaction that no server serves keeps its request and is
  asked again for good (ZC-3654).

## Changes in .7

- **NU8 (ZIP 280, ZC-4068)**. NU8 activates on testnet at 4,726,000 (11 Dec 2026) and on mainnet at 3,685,000
  (about 17 Dec 2026), consensus branch ID `0x42E13092`. `.6` used `zcash_protocol` 0.11.0, which knows no NU8: after
  activation every transaction it signs carries the NU7 branch (nodes reject it, ZIP 244 sighash), a transaction
  whose header names NU8 cannot be read (its memos stay unread), and the server check (`branchIdForHeight` against
  `GetLightdInfo.consensusBranchId`) fails. The NU8 releases (`zcash_protocol` 0.12.0, `zcash_primitives` 0.32.0,
  14 Dec 2026) change the API this tree is written against and no `zcash_client_backend`/`zcash_client_sqlite`
  release uses them, so `.7` vendors `zcash_protocol` 0.11.0 and `pczt` 0.10.0 (`vendored.txt`) and adds only:
  - `zcash_protocol`: `NetworkUpgrade::Nu8`, `BranchId::Nu8` (`0x42E13092`, both directions), the two heights,
    `UPGRADES_IN_ORDER`, and every exhaustive match (`has_sprout` false; Sapling, Orchard true; Orchard revision V3).
    `LocalNetwork` gets no new field (crates build it with struct literals): NU8 never activates on a local network.
    This is a decision, not an omission: ZChat runs only on mainnet and testnet, the local network is used only by
    the crates' own test fixtures, and a new field would break every `LocalNetwork { .. }` literal in
    `zcash_client_backend` (vendored here, `vendored.txt`) and `zcash_client_sqlite` (not vendored). Upstream 0.12.0
  made the fields private (with an `nu8` field) so that a `LocalNetwork` always activates its upgrades in order
  (its changelog), an API change this tree cannot take.
  - `zcash_primitives` (patch `zcash_primitives-0.31.0-zip2009-nu8.patch`, the `.4` fee patch plus this): NU8
    suggests v6; v5 and v6 are valid, v4 is not; the default expiry delta stays 120 blocks; Ironwood stays allowed.
    ZIP 219 (Sapling withdrawal-only from NU8): the builder refuses a transaction whose Sapling outputs exceed its
    Sapling spends at an NU8 target height (`Error::SaplingPoolDeposit`), instead of signing one that every node
    rejects.
  - `pczt`: the Creator maps NU8 to v6 and the Updater accepts it.
  All values come from the MIT/Apache upstream releases `zcash_protocol` 0.12.0 and `zcash_primitives` 0.32.0.
- Not covered: v7 transactions (ZIP 248) cannot be read or built; a v7 transaction sent to this wallet by another
  wallet is not read (its memo stays unread). ZIP 317 revision 3 (fee for transparent inputs from NU8, not consensus)
  is not applied; the ZChat fee rule is unchanged.
- Tests: `backend-lib/src/main/rust/nu8_tests.rs` (6: branch at H-1/H/H+1 on both networks and through
  `parse_network`; the branch ID parses; heights; a v6 transaction built and signed through the PCZT roles at H and
  H+1 carries `0x42E13092`, expires 120 blocks later and reads back, at H-1 NU7; a transaction with NU8 in its header
  reads; a Sapling deposit is refused from H), RED at b6d9653c; and 7 added after the Fable and GPT reviews: ZIP 219
  through `Builder::build` (mock provers) and `build_for_pczt` on both networks at H-1/H/H+1 (negative balance
  refused from H, zero and positive always build); Ironwood at H on both paths; a shielded build at H reads back and
  Orchard keeps the NU7 rule (no output to another address); an Orchard spend into Ironwood and a transparent-only
  build at H on both networks; the PCZT Updater gets a PCZT on the NU8 branch, sets Orchard and Ironwood anchors at H
  and refuses a conflicting one;
  v5 and v6 are valid at NU8 (a v5 built at H reads back), v4 is refused and a v7 header (ZIP 248 version group `0x8787A320`) does not parse; and
  `nu8_digest_fixture`, whose output the separate `digestcheck` crate (ZChat evidence, upstream `zcash_primitives`
  0.32.0) reads: the txid and the ZIP 244 authorizing-data digest of NU8 v5 and v6 transactions (transparent and
  Ironwood) and of the same bytes with the NU7 branch are equal in the fork and upstream (6/6), and the NU7 header
  changes the txid. `verify_so.sh`/`so_constants.py` also require the NU7-NU8 branch-ID table, the `Nu6_3Nu7Nu8`
  name table and both NU8 heights. One more after the final review, ported from `.30`: through `zcash_client_backend`'s
  `propose_transfer` and `create_proposed_transactions` with the production selector and change strategy, a wallet
  holding Sapling and Orchard notes, or Sapling only, pays a [Sapling, Orchard] UA through Ironwood with no Sapling
  change and a Sapling value balance of zero or more. It runs on a `LocalNetwork` (NU7 active, NU8 never activates
  there); the testnet phone run closes the NU8-active case.

## Rebuild

Needs Linux x86_64, rustup, JDK 17, the Android SDK with NDK 27.0.12077973 (`ANDROID_HOME`), Python 3 and network
access to crates.io, GitHub, Google's Maven repository and Maven Central. Build from a clean checkout of the commit
(`build-info.txt` and `BUILD-INFO-<version>.txt` then say `dirty=no`).

```bash
rustup toolchain install 1.92.0
rustup target add --toolchain 1.92.0 \
  aarch64-linux-android armv7-linux-androideabi i686-linux-android x86_64-linux-android
export ANDROID_HOME=/path/to/android-sdk
for abi in arm64-v8a armeabi-v7a x86 x86_64; do
  nu7-zchat/build_so.sh "$abi"
  nu7-zchat/verify_so.sh "nu7-zchat/out/$abi/libzcashwalletsdk.so"
done
nu7-zchat/build_aar.sh 3.0.0-nu7-zchat.7 /path/to/maven-repo nu7-zchat/out
```

- `build_so.sh` mirrors the Gradle `cargo {}` block of `backend-lib/build.gradle.kts` (release profile, API 27,
  `-Wl,-z,max-page-size=16384`) and adds `--locked`, source-path remapping and a fixed `SOURCE_DATE_EPOCH` (the time
  of the last commit that touches `backend-lib`).
- `verify_so.sh` checks one library, before or after stripping: 16 KB alignment of every LOAD segment; the
  network-upgrade name tables list `Nu7` and, from `.7`, `Nu8` (`Nu6_3Nu7Nu8`); the consensus branch-id table
  continues with `0x77190ad9` and, from `.7`, `0x42e13092`; the testnet and mainnet NU7 and (from `.7`) NU8 heights
  and the mainnet fee-reduction height are compiled in (`so_constants.py`); the vendored
  crates are compiled from `backend-lib/vendor` (`so_sources.py`); the wallet crates are exactly the stable releases
  named above (any `-pre`, `-rc`, `-alpha` or `-beta` crate fails); no path of the
  build machine; `RustUnifiedEncoding.toRevision0` and `RustFeeRule.setLegacyFeeOverride`/`conventionalFee` are exported. The libraries of the official 3.0.0 AAR fail it.
- `build_aar.sh` runs the SDK's own Gradle build once: it publishes the four artifacts into the directory with
  `publishToMavenLocal` and runs the unit tests of `backend-lib` and `sdk-lib`. The libraries are the `build_so.sh`
  outputs; the Android Gradle Plugin strips them (`llvm-strip --strip-unneeded` of the NDK). It writes
  `SHA256SUMS-<version>` and `BUILD-INFO-<version>.txt` beside the artifacts. No javadoc jars: Dokka writes the
  sections of `deprecated.html` in an order that changes from run to run, so those jars and the `.module` files
  that record their hashes would differ between two builds of one commit.
- Compare your outputs with `EXPECTED-SHA256SUMS` (it holds `.1` to `.7`; `.7` (built from 147c9be0 on the second
  PC) has libraries identical to the laptop build of the same commit, and the second clean build of the commit that
  records it gave the same four libraries and the sixteen files `publish_central.sh --dry-run` checks; `.6` was built
  the same way; `.5` (built from 1712a881) was built from a clean clone and
  checked against a second clean clone's build; `.4`'s libraries came out identical from two
  clean clones and its sixteen files identical on two PCs; `.3` was built twice from two clean
  clones under the `io.github.decentrathai` group, since the group is part of every `.pom` and `.module`). What was
  checked is written at its top: the `.3` .aar and sources jars came out identical on two PCs. The `.aar` files are
  compressed zip files, so on a machine with another zlib they may differ in their bytes while every entry is the
  same.

### Use from an app

From Maven Central (`mavenCentral()` in the app's repositories):

```kotlin
implementation("io.github.decentrathai:zcash-android-sdk:3.0.0-nu7-zchat.3")
// optional, as with the official SDK:
implementation("io.github.decentrathai:zcash-android-sdk-incubator:3.0.0-nu7-zchat.3")
```

The backend and the lightwallet client follow as dependencies; `kotlin-bip39` stays
`cash.z.ecc.android:kotlin-bip39` from Maven Central. The `.module` files offer the API, runtime and sources
variants. The Kotlin packages are the official ones (`cash.z.ecc.android.sdk...`), so app code does not change.

Do not also depend on the official `cash.z.ecc.android:zcash-android-sdk` (directly or through another library):
the groups differ, so Gradle does not pick one of them, and the build fails with duplicate classes. Check with
`./gradlew :app:dependencies`, or run `verify_so.sh` on the `libzcashwalletsdk.so` of the built APK.

A local directory filled by `build_aar.sh` is a Maven repository too: add `maven { url = uri("/path/to/maven-repo") }`
before `mavenCentral()`, ideally inside `exclusiveContent { ... filter { includeGroup("io.github.decentrathai") } }`.

### Memory

`build_aar.sh` gives the Gradle JVM `-Xmx3g -XX:MaxMetaspaceSize=1g` on the command line, the values of this
repository's `gradle.properties`, because a user-level `~/.gradle/gradle.properties` overrides the project file. A
512 MiB Metaspace cap from such a file stopped this build with `OutOfMemoryError: Metaspace`. Measured on the build
machine (one Gradle JVM, Kotlin compiler in-process, two workers, every task executed): 330 MiB of Metaspace
without the javadoc jars and 511 MiB with them, a heap of up to 1.2 GB in use, and up to 2.8 GB resident memory for
that JVM; the unit-test JVM has a 512 MB heap. No Kotlin daemon is started.

## Tests

- Rust: `cd backend-lib && cargo +1.92.0 test --locked --all-features`: 121 pass in six binaries (at the publish commit, two
  runs on the second PC), 14 are ignored (the live-wallet migration tests, which need a real wallet database). The ZIP 2009
  tests are `tests/zip2009_*.rs`; each legacy-override state has its own binary. `cargo clippy --tests --all-features --
  -D warnings -A deprecated` passes (without `-A deprecated` it stops at the deprecated `BLOCKS_PER_HOUR` in
  `migration.rs`); `backend-lib/clippy.toml` forbids the Revision 2 encoders outside `r0.rs`, but clippy reports
  three of its paths as unreachable, so those three are not guarded (ZC-3675).
- Scripts and lock policy: `python3 -m unittest discover -s nu7-zchat/tests` (sandboxed, nothing is built);
  `nu7-zchat/audit_gate.sh`; `nu7-zchat/check_vendored.sh`.
- Rust, new in `.6`: `fetch_all::tests` (9: C1, C6, C7 for Sapling and Orchard, C2 transparent row, C5 on a
  database made by `init_wallet_db`, parse fixtures for every mainnet transaction version through NU7).
- Kotlin, run by `build_aar.sh`: `:sdk-lib:testReleaseUnitTest` 173 tests, 21 of them new in `.6`
  (`CompactBlockProcessorFetchAllTest` 11, `TxFetchSchedulerTest` 7, `TxFetchSourcesTest` 3); `.5` had 152
  (`CompactBlockProcessorTorTest` 2 new in `.5`; `FeeRuleToolTest` 4 and `FastestServerFetcherTorTest` 2 new in
  `.4`). `:backend-lib:testReleaseUnitTest` 51 tests, as in `.5` (`CombinedWalletClientImplTorTest` 4 new in `.5`). Rust: `tor::stream_tests` (3, new in `.5`) checks the
  stream method numbers, the request decoding and the status codes the Kotlin side reads.
  `nu7-zchat/tests/test_publish_central.py` (5, new in `.5`) runs `publish_central.sh` in a sandbox. One upstream class, `ConversionsTest`, is written for
  JUnit 5 and is not picked up by the module's JUnit 4 runner; that is unchanged from 3.0.0.
- Not covered by these: the JNI call from Kotlin (`RustUnifiedEncoding.toRevision0` is tested in Rust, and its
  export is checked in each library, but no instrumented test calls it on a device), and the SDK's own
  `androidTest` suites, which need a device or emulator.
- FEE-6 (`backend-lib/tests/fee6_schema_and_keys.rs`): `.4` keeps `.3`'s wallet database and keys. The test
  compares the `schemer_migrations` UUIDs and `sqlite_master` of a fresh wallet database and, for three constant
  test seeds, mainnet and testnet, accounts 0 and 1, the UFVK, UIVK, default unified, Sapling, Orchard and
  transparent addresses (8-byte SHA-256 prefixes) with `tests/golden/fee6_nu7-zchat-3.txt`. That file was
  written by the same test run on a checkout of `a99a745e` (the `.3` commit) with `FEE6_WRITE_GOLDEN=<path>`.
- `groundtruth-016/` derives the reference digests in `backend-lib/src/main/rust/test_vectors.rs` with the crate
  versions of SDK 3.0.0's lock (`cargo run -- <path to sdk-incubator-lib/.../fixture/WalletFixture.kt>`).

## Licences

The SDK and librustzcash are MIT / MIT-or-Apache-2.0. `cargo deny check licenses` with `backend-lib/deny.toml`
passes on `backend-lib/Cargo.lock` (cargo-deny 0.20.2): every crate is under a licence on its allow list, which has
no copyleft licence (no GPL, LGPL or AGPL). `THIRD-PARTY-LICENSES.md` lists the 589 crates (with the root crate) that reach the four
Android targets, with their licence texts; it is generated by cargo-about 0.9.3 with `about.toml` and `about.hbs`:

    cargo about generate --locked -c nu7-zchat/about.toml -m backend-lib/Cargo.toml \
      -o nu7-zchat/THIRD-PARTY-LICENSES.md nu7-zchat/about.hbs
