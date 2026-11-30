#!/usr/bin/env bash
# build_so.sh <abi> — release build of libzcashwalletsdk.so for one Android ABI from the NU7 SDK checkout.
#
# Mirrors the SDK's own Gradle `cargo {}` block (backend-lib/build.gradle.kts): profile release, no extra features,
# API level ANDROID_MIN_SDK_VERSION (27), NDK 27.0.12077973 clang as linker and C compiler, and the 16 KB page-size
# link argument (`-Wl,-z,max-page-size=16384`, which the Gradle plugin passes as RUST_ANDROID_GRADLE_CC_LINK_ARG).
# Adds, for reproducible output: `--locked`, path remapping for Rust and C sources, and SOURCE_DATE_EPOCH = the
# time of the last commit touching backend-lib. Needs rustup with toolchain 1.92.0 and the four Android targets, and NDK 27.0.12077973 at
# $ANDROID_NDK_HOME (or $ANDROID_HOME/ndk/27.0.12077973).
#
# Output: <out>/<abi>/libzcashwalletsdk.so plus build-info.txt (default <out> = nu7-zchat/out). A relative <out> is
# taken from the directory the script is called from.
#
# Refuses (ZC-724): an NDK whose source.properties revision is not ANDROID_NDK_VERSION of gradle.properties, and
# vendored crates that check_vendored.sh does not accept (it runs before cargo). Takes the
# library from the path cargo reports for this build (so CARGO_TARGET_DIR is honoured and a library of an older
# build in backend-lib/target is never copied), and remaps the effective CARGO_HOME, RUSTUP_HOME and target dir.
set -euo pipefail
ABI=${1:?usage: build_so.sh <arm64-v8a|armeabi-v7a|x86|x86_64> [out-dir]}
SDK=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
NDK=${ANDROID_NDK_HOME:-${ANDROID_HOME:?set ANDROID_NDK_HOME or ANDROID_HOME}/ndk/27.0.12077973}
TC=$NDK/toolchains/llvm/prebuilt/linux-x86_64/bin
API=$(sed -n 's/^ANDROID_MIN_SDK_VERSION=//p' "$SDK/gradle.properties")
OUT_BASE=${2:-$SDK/nu7-zchat/out}
mkdir -p "$OUT_BASE"
OUT=$(cd "$OUT_BASE" && pwd)/$ABI                       # resolved before any cd
TOOLCHAIN=1.92.0
NDK_WANT=$(sed -n 's/^ANDROID_NDK_VERSION=//p' "$SDK/gradle.properties")
NDK_HAVE=$(sed -n 's/^Pkg.Revision *= *//p' "$NDK/source.properties" 2>/dev/null || true)
[ -n "$NDK_WANT" ] && [ "$NDK_HAVE" = "$NDK_WANT" ] ||
  { echo "NDK at $NDK is revision '${NDK_HAVE:-unknown}', this build needs $NDK_WANT (gradle.properties)" >&2; exit 2; }
CARGO_HOME_EFF=$(cd "${CARGO_HOME:-$HOME/.cargo}" 2>/dev/null && pwd || echo "${CARGO_HOME:-$HOME/.cargo}")
RUSTUP_HOME_EFF=${RUSTUP_HOME:-$HOME/.rustup}

case "$ABI" in
  arm64-v8a)   TRIPLE=aarch64-linux-android;   CLANG=aarch64-linux-android ;;
  armeabi-v7a) TRIPLE=armv7-linux-androideabi; CLANG=armv7a-linux-androideabi ;;
  x86)         TRIPLE=i686-linux-android;      CLANG=i686-linux-android ;;
  x86_64)      TRIPLE=x86_64-linux-android;    CLANG=x86_64-linux-android ;;
  *) echo "unknown ABI $ABI" >&2; exit 2 ;;
esac
T_ENV=${TRIPLE//-/_}                                  # cc-rs style: CC_aarch64_linux_android
T_CARGO=$(echo "$TRIPLE" | tr 'a-z-' 'A-Z_')          # cargo style: CARGO_TARGET_AARCH64_LINUX_ANDROID_*
CC_BIN=$TC/${CLANG}${API}-clang
[ -x "$CC_BIN" ] || { echo "missing $CC_BIN" >&2; exit 2; }

REMAP="--remap-path-prefix=$CARGO_HOME_EFF/registry/src=/cargo/registry/src --remap-path-prefix=$CARGO_HOME_EFF/git/checkouts=/cargo/git/checkouts --remap-path-prefix=$RUSTUP_HOME_EFF=/rustup --remap-path-prefix=$SDK=/sdk"
CMAP="-ffile-prefix-map=$CARGO_HOME_EFF=/cargo -ffile-prefix-map=$SDK=/sdk -ffile-prefix-map=$NDK=/ndk"
if [ -n "${CARGO_TARGET_DIR:-}" ]; then                 # a target dir outside the checkout is remapped too
  TD=$(mkdir -p "$CARGO_TARGET_DIR" && cd "$CARGO_TARGET_DIR" && pwd)
  case $TD in "$SDK"/*) ;; *) REMAP="$REMAP --remap-path-prefix=$TD=/target"; CMAP="$CMAP -ffile-prefix-map=$TD=/target" ;; esac
fi

export ANDROID_NDK_HOME=$NDK
export "CC_$T_ENV=$CC_BIN"
export "CXX_$T_ENV=${CC_BIN}++"
export "AR_$T_ENV=$TC/llvm-ar"
export "CFLAGS_$T_ENV=$CMAP"
export "CXXFLAGS_$T_ENV=$CMAP"
export "CARGO_TARGET_${T_CARGO}_LINKER=$CC_BIN"
export "CARGO_TARGET_${T_CARGO}_RUSTFLAGS=-C link-arg=-Wl,-z,max-page-size=16384 $REMAP"
export SOURCE_DATE_EPOCH=$(git -C "$SDK" log -1 --format=%ct -- backend-lib)   # tooling commits do not move it
export CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS:-4}

# The vendored crates must be their crates.io releases plus their committed patches, nothing else.
"$SDK/nu7-zchat/check_vendored.sh" || { echo "check_vendored.sh failed: not building" >&2; exit 2; }

cd "$SDK/backend-lib"
# The library is the cdylib file that cargo reports for this build, wherever its target directory is.
SO=$(cargo +$TOOLCHAIN build --locked --release --lib --target "$TRIPLE" --message-format=json-render-diagnostics |
  python3 -c '
import json, sys
found = []
for line in sys.stdin:
    try:
        msg = json.loads(line)
    except ValueError:
        continue
    if msg.get("reason") == "compiler-artifact" and msg.get("target", {}).get("name") == "zcashwalletsdk":
        found += [f for f in msg.get("filenames", []) if f.endswith("/libzcashwalletsdk.so")]
if len(found) != 1:
    sys.exit("cargo reported %d libzcashwalletsdk.so files: %r" % (len(found), found))
print(found[0])')
[ -f "$SO" ] || { echo "cargo reported $SO, which does not exist" >&2; exit 1; }

mkdir -p "$OUT"
cp "$SO" "$OUT/libzcashwalletsdk.so"
{
  echo "abi=$ABI triple=$TRIPLE api=$API"
  echo "sdk_head=$(git -C "$SDK" rev-parse HEAD) dirty=$([ -n "$(git -C "$SDK" status --porcelain)" ] && echo yes || echo no)"
  echo "cargo_lock_sha256=$(sha256sum Cargo.lock | cut -d' ' -f1)"
  echo "rustc=$(rustc +$TOOLCHAIN -V)"
  echo "cargo=$(cargo +$TOOLCHAIN -V)"
  echo "ndk=$(sed -n 's/^Pkg.Revision = //p' "$NDK/source.properties") clang=$("$CC_BIN" --version | head -1)"
  echo "source_date_epoch=$SOURCE_DATE_EPOCH"
  echo "built=$(date -Iseconds)"
  echo "so_sha256=$(sha256sum "$OUT/libzcashwalletsdk.so" | cut -d' ' -f1) bytes=$(stat -c %s "$OUT/libzcashwalletsdk.so")"
} > "$OUT/build-info.txt"
cat "$OUT/build-info.txt"
