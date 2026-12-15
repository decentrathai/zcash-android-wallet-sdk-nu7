#!/usr/bin/env bash
# verify_so.sh <libzcashwalletsdk.so> — release-gate facts about one built native library (light, read-only).
# Works on a build_so.sh output and on the stripped library inside the AAR.
# Prints: LOAD segment alignment (must all be 0x4000 = 16 KB), the network-upgrade names it carries (must include
# Nu7), the NU7 branch id, the NU7 heights and the mainnet fee-reduction height (so_constants.py), the wallet-crate
# versions seen in remapped source paths, that the vendored crates come from backend-lib/vendor (so_sources.py,
# vendored.txt), the exported JNI functions (must include RustUnifiedEncoding.toRevision0, the two RustFeeRule
# functions and the three TorWalletClient stream functions, which the Kotlin layer calls), NEEDED libraries (only libc, libdl, liblog and libm, as in .3; none at all
# fails too) and size.
# Exit 1 if a must fails.
set -u
SO=${1:?usage: verify_so.sh <so>}
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
NDK=${ANDROID_NDK_HOME:-${ANDROID_HOME:?set ANDROID_NDK_HOME or ANDROID_HOME}/ndk/27.0.12077973}
TC=$NDK/toolchains/llvm/prebuilt/linux-x86_64/bin
fail=0
aligns=$("$TC/llvm-readelf" -lW "$SO" | awk '$1=="LOAD"{print $NF}' | sort -u | tr '\n' ' ')
echo "LOAD alignments: $aligns"
[ "$aligns" = "0x4000 " ] || { echo "FAIL: not 16 KB aligned"; fail=1; }
# Rust stores enum variant names back to back ("...CanopyNu5Nu6Nu6_1Nu6_2Nu6_3..."), so a stray "Nu7" in binary
# data proves nothing (SDK 3.0.0 has one); count the network-upgrade name tables that continue with Nu7.
read -r tables with_nu7 < <(python3 -c '
import sys; b=open(sys.argv[1],"rb").read()
print(b.count(b"Nu6_2Nu6_3"), b.count(b"Nu6_2Nu6_3Nu7"))' "$SO")
echo "upgrade-name tables: $tables, of which end ...Nu6_3Nu7: $with_nu7"
[ "$with_nu7" -ge 1 ] || { echo "FAIL: no network-upgrade table lists Nu7"; fail=1; }
# ZC-4068 (.7): the table must continue with Nu8 (ZIP 280).
with_nu8=$(python3 -c 'import sys; print(open(sys.argv[1],"rb").read().count(b"Nu6_3Nu7Nu8"))' "$SO")
echo "upgrade-name tables ending ...Nu6_3Nu7Nu8: $with_nu8"
[ "$with_nu8" -ge 1 ] || { echo "FAIL: no network-upgrade table lists Nu8"; fail=1; }
# The numbers behind the name: consensus branch id 0x77190ad9 and the activation heights 4,465,026 (testnet) and 3,543,405 (mainnet).
constants=$(python3 "$HERE/so_constants.py" "$SO") || fail=1
while IFS= read -r line; do echo "${line#"$SO: "}"; done <<<"$constants"
# The wallet crates must be the stable NU7 releases of 21 Oct 2026 (their versions appear in the remapped source paths).
crates=$("$TC/llvm-strings" -n 8 "$SO" | grep -oE '(zcash_client_backend|zcash_client_sqlite|zcash_keys|zcash_protocol|zcash_primitives|pczt|zcash_pool_migration)-[0-9][0-9a-z.-]*' | sed -E 's/[.-]$//' | sort -u | tr '\n' ' ')
echo "librustzcash crates in paths: ${crates:-none}"
for want in zcash_client_backend-0.25.0 zcash_client_sqlite-0.23.0 zcash_keys-0.17.0 zcash_protocol-0.11.0; do
  echo "$crates" | tr ' ' '\n' | grep -qxF -- "$want" || { echo "FAIL: $want not seen (exact)"; fail=1; }
done
echo "$crates" | grep -qE -- '-(pre|rc|alpha|beta)' && { echo "FAIL: a pre-release wallet crate is compiled in"; fail=1; }
# The crates vendored under backend-lib/vendor (vendored.txt, ZC-2629) must come from there, by path and version,
# and never from the registry: otherwise the [patch.crates-io] entry, and with it the fee rule, did not apply.
sources=$(python3 "$HERE/so_sources.py" "$SO") || fail=1
while IFS= read -r line; do echo "${line#"$SO: "}"; done <<<"$sources"
git_src=$("$TC/llvm-strings" -n 8 "$SO" | grep -c 'git/checkouts/librustzcash' || true)
[ "$git_src" = 0 ] || { echo "FAIL: librustzcash sources from a git checkout ($git_src paths)"; fail=1; }
home_paths=$("$TC/llvm-strings" -n 8 "$SO" | grep -c "$HOME" || true)
echo "unmapped \$HOME paths: $home_paths"
[ "$home_paths" = 0 ] || { echo "FAIL: the library carries paths of the build machine"; fail=1; }
# A JNI function that is missing from the library fails only when Kotlin first calls it (UnsatisfiedLinkError).
jni=$("$TC/llvm-readelf" --dyn-syms -W "$SO" | awk '$4=="FUNC" && $8 ~ /^Java_/ {print $8}')
echo "exported JNI functions: $(echo "$jni" | grep -c '^Java_')"
for fn in RustUnifiedEncoding_toRevision0 RustFeeRule_setLegacyFeeOverride RustFeeRule_conventionalFee \
  RustBackend_queueUnreadTransactions RustBackend_decryptAndStoreRequestedTransaction; do
  echo "$jni" | grep -qx "Java_cash_z_ecc_android_sdk_internal_jni_$fn" ||
    { echo "FAIL: ${fn/_/.} is not exported"; fail=1; }
done
# The Tor streams of TorWalletClient (ZC-3069): without them, sync with Tor on fails at its first block download.
for fn in openStream nextStreamMessage freeStream; do
  echo "$jni" | grep -qx "Java_cash_z_ecc_android_sdk_internal_model_TorWalletClient_$fn" ||
    { echo "FAIL: TorWalletClient.$fn is not exported"; fail=1; }
done
needed=$("$TC/llvm-readelf" -dW "$SO" | awk '/NEEDED/{print $NF}' | tr -d '[]')
echo "NEEDED: $(echo "$needed" | tr '\n' ' ')"
# Only the system libraries the .3 libraries link (all four ABIs): anything else is a new runtime dependency, and no
# NEEDED entry at all is not a build_so.sh library either (ZC-3079).
[ -n "$needed" ] || { echo "FAIL: no NEEDED entry (expected libc, libdl, liblog, libm)"; fail=1; }
for lib in $needed; do
  case $lib in libc.so|libdl.so|liblog.so|libm.so) ;; *) echo "FAIL: NEEDED $lib is not on the allow-list (libc, libdl, liblog, libm)"; fail=1 ;; esac
done
echo "size: $(stat -c %s "$SO") bytes; sha256 $(sha256sum "$SO" | cut -c1-16)…"
exit $fail
