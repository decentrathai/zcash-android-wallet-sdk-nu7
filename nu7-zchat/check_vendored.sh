#!/usr/bin/env bash
# check_vendored.sh [--crate <name>] — proves every crate under backend-lib/vendor/ is the crates.io release
# named in nu7-zchat/vendored.txt plus exactly its committed patch, and nothing else.
#
# For each line "<name> <version> <patch file or ->" of vendored.txt:
#   1. take <name>-<version>.crate from the cargo registry cache (or download it from static.crates.io);
#   2. its SHA-256 must equal the one VENDORED-SHA256SUMS records for "<name>-<version>.crate", which is the
#      checksum crates.io and the .3 Cargo.lock (a99a745e) give for that release;
#   3. extract it, apply the patch file (if any) with `patch -p1`, and compare the result with
#      backend-lib/vendor/<name>-<version>/ byte for byte (`diff -r`, which also catches added or missing files).
# Exit 0 when every crate matches; 1 on any difference; 2 on a usage or download error. Light and read-only.
set -euo pipefail
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
ROOT=$(cd "$HERE/.." && pwd)
# Fixed paths, no environment override (ZC-3079): the check is about the folder that is compiled.
MANIFEST=$HERE/vendored.txt
SUMS=$HERE/VENDORED-SHA256SUMS
VENDOR=$ROOT/backend-lib/vendor
only=""
if [ "${1:-}" = "--crate" ]; then only=${2:?usage: check_vendored.sh [--crate <name>]}; fi
CARGO_HOME=${CARGO_HOME:-$HOME/.cargo}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
fail=0
seen=0
while read -r name version patchfile; do
  case "$name" in ''|'#'*) continue ;; esac
  sum=$(awk -v f="$name-$version.crate" '$2 == f {print $1}' "$SUMS")
  [ -n "$sum" ] || { echo "FAIL: no SHA-256 for $name-$version.crate in $SUMS"; fail=1; continue; }
  [ -n "$only" ] && [ "$name" != "$only" ] && continue
  seen=$((seen + 1))
  crate=$(ls "$CARGO_HOME"/registry/cache/*/"$name-$version.crate" 2>/dev/null | head -1 || true)
  if [ -z "$crate" ]; then
    crate=$work/$name-$version.crate
    curl -fsSL -o "$crate" "https://static.crates.io/crates/$name/$name-$version.crate" \
      || { echo "ERROR: cannot get $name-$version.crate"; exit 2; }
  fi
  got=$(sha256sum "$crate" | cut -d' ' -f1)
  if [ "$got" != "$sum" ]; then
    echo "FAIL: $name-$version.crate sha256 ${got:0:16}…, expected ${sum:0:16}…"; fail=1; continue
  fi
  mkdir -p "$work/x"
  tar -xzf "$crate" -C "$work/x"
  expected=$work/x/$name-$version
  label=""; [ "$patchfile" != "-" ] && label=" + $patchfile"
  if [ "$patchfile" != "-" ]; then
    [ -f "$ROOT/$patchfile" ] || { echo "FAIL: $name: patch file $patchfile missing"; fail=1; continue; }
    (cd "$expected" && patch -p1 -s --no-backup-if-mismatch <"$ROOT/$patchfile") \
      || { echo "FAIL: $name: $patchfile does not apply to the release"; fail=1; continue; }
  fi
  if [ ! -d "$VENDOR/$name-$version" ]; then
    echo "FAIL: $VENDOR/$name-$version missing"; fail=1; continue
  fi
  if diff -r "$expected" "$VENDOR/$name-$version" >"$work/diff.txt"; then
    echo "OK: $name-$version = crates.io release (sha256 ${sum:0:16}…)$label"
  else
    echo "FAIL: $name-$version differs from the release$label:"
    sed 's/^/  /' "$work/diff.txt" | head -40
    fail=1
  fi
  rm -rf "$work/x"
done <"$MANIFEST"
# A directory under vendor/ that the manifest does not name is an unchecked crate.
if [ -z "$only" ] && [ -d "$VENDOR" ]; then
  for d in "$VENDOR"/*/; do
    [ -d "$d" ] || continue
    base=$(basename "$d")
    grep -qE "^${base%-*} ${base##*-} " "$MANIFEST" || { echo "FAIL: vendor/$base is not in vendored.txt"; fail=1; }
  done
fi
[ "$seen" -gt 0 ] || { echo "ERROR: no crate checked"; exit 2; }
exit $fail
