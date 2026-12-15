#!/usr/bin/env bash
# publish_central.sh [--dry-run] <version> <so-dir> — upload the four SDK artifacts of this commit, signed, to the
# Maven Central Portal as ONE deployment that is NOT released: the deployment waits in central.sonatype.com until
# someone presses "Publish" there (or drops it). Nothing else is pushed.
#
# What is uploaded (ZC-3081): the sixteen files of build_aar.sh (.aar, .pom, .module, -sources.jar of each artifact)
# exactly as built, checked against EXPECTED-SHA256SUMS before anything is signed, so the sums on Maven Central are
# the sums an app pins from the two-build record. Maven Central also asks for a -javadoc.jar per artifact: those come
# from a second build_aar.sh run with the javadoc jars on and are added as plain extra files. They are not in the
# .module files (Gradle never resolves them) and are not reproducible (Dokka orders deprecated.html differently per
# run), so they are the only uploaded files without an EXPECTED-SHA256SUMS line. Before .5 the Gradle plugin built
# and uploaded the files itself, with .module files that recorded the javadoc jars, so Central's .module sums
# differed from the pinned ones.
#
# The script signs (gpg, detached ASCII .asc), adds .md5/.sha1/.sha256/.sha512 checksums, zips the Maven layout into
# one bundle and uploads it with the Central Portal Publisher API (publishingType=USER_MANAGED: never released by
# this script). Gradle never sees the credentials or the key.
#
# --dry-run: everything except the upload. No credentials are read; the files are signed with a throwaway key made
# for this run (and deleted with it), and a checkout without the version tag is allowed. The bundle and the records
# stay in nu7-zchat/out/central-<version>/ for inspection.
#
# Credentials (real run) come only from the environment, never from a file in this repository. They are not
# ORG_GRADLE_PROJECT_* variables (every Gradle run on the machine would read those), and the fork's Gradle build
# refuses its Maven Central tasks altogether:
#   ZCHAT_CENTRAL_USERNAME, ZCHAT_CENTRAL_PASSWORD   (Portal user token)
#   ZCHAT_CENTRAL_SIGNING_KEY            (base64 of the ASCII-armored secret signing key, on ONE line)
#   ZCHAT_CENTRAL_SIGNING_KEY_PASSWORD   (its passphrase; empty for none)
# CENTRAL_PORTAL_URL overrides https://central.sonatype.com only together with NU7_PUBLISH_CENTRAL_TEST=1 (tests);
# curl talks HTTPS only (--proto =https).
set -euo pipefail
USAGE='usage: publish_central.sh [--dry-run] <version> <so-dir>'
DRY_RUN=0
if [ "${1:-}" = --dry-run ]; then DRY_RUN=1; shift; fi
VERSION=${1:?$USAGE}
SO_DIR=$(cd "${2:?$USAGE}" && pwd)
SDK=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
PORTAL=https://central.sonatype.com
if [ -n "${CENTRAL_PORTAL_URL:-}" ] && [ "$CENTRAL_PORTAL_URL" != "$PORTAL" ]; then
  [ "${NU7_PUBLISH_CENTRAL_TEST:-}" = 1 ] ||
    { echo "publish_central: CENTRAL_PORTAL_URL is for the tests only (NU7_PUBLISH_CENTRAL_TEST=1)" >&2; exit 2; }
  PORTAL=$CENTRAL_PORTAL_URL
fi
ARTIFACTS=(lightwallet-client zcash-android-backend zcash-android-sdk zcash-android-sdk-incubator)
CRED_VARS=(ZCHAT_CENTRAL_USERNAME ZCHAT_CENTRAL_PASSWORD ZCHAT_CENTRAL_SIGNING_KEY ZCHAT_CENTRAL_SIGNING_KEY_PASSWORD
  ORG_GRADLE_PROJECT_mavenCentralUsername ORG_GRADLE_PROJECT_mavenCentralPassword
  ORG_GRADLE_PROJECT_ZCASH_ASCII_GPG_KEY ORG_GRADLE_PROJECT_ZCASH_ASCII_GPG_KEY_PASSWORD)

if [ "$DRY_RUN" = 0 ]; then
  for v in ZCHAT_CENTRAL_USERNAME ZCHAT_CENTRAL_PASSWORD ZCHAT_CENTRAL_SIGNING_KEY; do
    [ -n "${!v:-}" ] || { echo "publish_central: $v is not set" >&2; exit 2; }
  done
fi
[ -z "$(git -C "$SDK" status --porcelain)" ] || { echo "publish_central: the checkout is not clean" >&2; exit 2; }
[[ $VERSION =~ ^3\.0\.0-nu7-zchat\.[0-9]+$ ]] || { echo "publish_central: version must be 3.0.0-nu7-zchat.N" >&2; exit 2; }
HEAD_SHA=$(git -C "$SDK" rev-parse HEAD)
# The POM's SCM points at the public repository: upload only a commit that a tag of this version names.
if [ "$(git -C "$SDK" rev-parse -q --verify "refs/tags/v$VERSION^{commit}" || true)" != "$HEAD_SHA" ]; then
  if [ "$DRY_RUN" = 0 ]; then
    echo "publish_central: HEAD is not the commit of tag v$VERSION (clone the pushed tag)" >&2
    exit 2
  fi
  echo "publish_central: dry run: HEAD is not the commit of tag v$VERSION (a real run refuses this)"
fi
OUT=$SDK/nu7-zchat/out/central-$VERSION
[ ! -e "$OUT" ] || { echo "publish_central: $OUT exists; use a fresh clone" >&2; exit 2; }
GROUP_PATH=$(sed -n 's/^ZCASH_PUBLISH_GROUP=//p' "$SDK/gradle.properties" | tr . /)
[ -n "$GROUP_PATH" ] || { echo "publish_central: no ZCASH_PUBLISH_GROUP in gradle.properties" >&2; exit 2; }
EXPECTED=$SDK/nu7-zchat/EXPECTED-SHA256SUMS
# The sixteen pinned files of this version must all be recorded before anything is built for upload.
expected_lines=$(grep -v '^#' "$EXPECTED" | grep -F "/$VERSION/" || true)
[ "$(printf '%s\n' "$expected_lines" | grep -c .)" = 16 ] ||
  { echo "publish_central: EXPECTED-SHA256SUMS does not hold the sixteen $VERSION files" >&2; exit 2; }
for abi in arm64-v8a armeabi-v7a x86 x86_64; do
  "$SDK/nu7-zchat/verify_so.sh" "$SO_DIR/$abi/libzcashwalletsdk.so"
done
mkdir -p "$OUT"
GNUPGHOME=$(mktemp -d "$OUT/gnupg.XXXXXX")
export GNUPGHOME
chmod 700 "$GNUPGHOME"
trap 'gpgconf --kill gpg-agent >/dev/null 2>&1 || true; rm -rf "$GNUPGHOME"' EXIT

# 1. The reproducible files, built without credentials in Gradle's environment.
no_creds() { env $(printf -- '-u %s ' "${CRED_VARS[@]}") "$@"; }
REPRO=$OUT/repo
no_creds "$SDK/nu7-zchat/build_aar.sh" "$VERSION" "$REPRO" "$SO_DIR"
problems=0
while read -r sum path; do
  got=$(sha256sum "$REPRO/$path" 2>/dev/null | cut -d' ' -f1 || true)
  [ "$got" = "$sum" ] || { echo "differs from EXPECTED-SHA256SUMS: $path"; problems=$((problems + 1)); }
done <<<"$expected_lines"
[ "$problems" = 0 ] ||
  { echo "publish_central: $problems built file(s) differ from the record; nothing signed or uploaded" >&2; exit 1; }

# 2. The javadoc jars Maven Central asks for, from a second run with them on; only the jars are taken from it.
JAVADOC=$OUT/javadoc-repo
no_creds "GRADLE_ARGS=${GRADLE_ARGS:-} -PZCASH_PUBLISH_JAVADOC_JAR=true" "$SDK/nu7-zchat/build_aar.sh" \
  "$VERSION" "$JAVADOC" "$SO_DIR" :lightwallet-client-lib:publishToMavenLocal :backend-lib:publishToMavenLocal \
  :sdk-lib:publishToMavenLocal :sdk-incubator-lib:publishToMavenLocal

# 3. The upload layout: the sixteen files unchanged, plus the four javadoc jars.
STAGE=$OUT/bundle
for artifact in "${ARTIFACTS[@]}"; do
  dir=$GROUP_PATH/$artifact/$VERSION
  mkdir -p "$STAGE/$dir"
  for suffix in .aar .pom .module -sources.jar; do
    cp "$REPRO/$dir/$artifact-$VERSION$suffix" "$STAGE/$dir/"
  done
  jar=$JAVADOC/$dir/$artifact-$VERSION-javadoc.jar
  [ -s "$jar" ] || { echo "publish_central: no javadoc jar built for $artifact" >&2; exit 1; }
  cp "$jar" "$STAGE/$dir/"
done

# 4. Signatures and checksums.
if [ "$DRY_RUN" = 1 ]; then
  gpg --batch --quiet --pinentry-mode loopback --passphrase '' --quick-gen-key "nu7-zchat publish dry run <dry-run@invalid>" ed25519 sign 1d
  sign() { gpg --batch --quiet --yes --armor --detach-sign --output "$1.asc" "$1"; }
else
  printf '%s' "$ZCHAT_CENTRAL_SIGNING_KEY" | base64 -d | gpg --batch --quiet --import
  sign() {
    gpg --batch --quiet --yes --pinentry-mode loopback --passphrase-fd 3 --armor --detach-sign --output "$1.asc" "$1" \
      3<<<"${ZCHAT_CENTRAL_SIGNING_KEY_PASSWORD:-}"
  }
fi
mapfile -t FILES < <(cd "$STAGE" && find . -type f | sed 's|^\./||' | sort)
[ ${#FILES[@]} = 20 ] || { echo "publish_central: expected 20 files to upload, found ${#FILES[@]}" >&2; exit 1; }
for f in "${FILES[@]}"; do
  sign "$STAGE/$f"
  gpg --batch --quiet --verify "$STAGE/$f.asc" "$STAGE/$f" 2>/dev/null ||
    { echo "publish_central: the signature of $f does not verify" >&2; exit 1; }
  for alg in md5 sha1 sha256 sha512; do
    "${alg}sum" "$STAGE/$f" | cut -d' ' -f1 | tr -d '\n' >"$STAGE/$f.$alg"
  done
done

# 5. The record of what goes up, and the last check of the pinned files: the bundle is built from these very files.
(cd "$STAGE" && sha256sum "${FILES[@]}") >"$OUT/SHA256SUMS-central-$VERSION"
while read -r sum path; do
  [ "$(sha256sum "$STAGE/$path" | cut -d' ' -f1)" = "$sum" ] ||
    { echo "publish_central: $path in the bundle differs from EXPECTED-SHA256SUMS" >&2; exit 1; }
done <<<"$expected_lines"
BUNDLE=$OUT/bundle-$VERSION.zip
python3 - "$STAGE" "$BUNDLE" <<'PY'
import os, sys, zipfile
stage, bundle = sys.argv[1], sys.argv[2]
names = sorted(os.path.relpath(os.path.join(d, f), stage) for d, _, fs in os.walk(stage) for f in fs)
with zipfile.ZipFile(bundle, "w", zipfile.ZIP_DEFLATED) as z:
    for n in names:
        info = zipfile.ZipInfo(n, date_time=(1980, 1, 1, 0, 0, 0))
        info.compress_type = zipfile.ZIP_DEFLATED
        info.external_attr = 0o644 << 16
        with open(os.path.join(stage, n), "rb") as f:
            z.writestr(info, f.read())
print(f"bundle: {len(names)} entries")
PY
{
  echo "version=$VERSION"
  echo "sdk_head=$HEAD_SHA"
  echo "dry_run=$DRY_RUN"
  echo "bundle_sha256=$(sha256sum "$BUNDLE" | cut -d' ' -f1)"
  echo "pinned_files_match_EXPECTED=16/16"
} >"$OUT/BUILD-INFO-central-$VERSION.txt"
cat "$OUT/BUILD-INFO-central-$VERSION.txt"

if [ "$DRY_RUN" = 1 ]; then
  echo "publish_central: dry run done, nothing uploaded; bundle $BUNDLE, record $OUT/SHA256SUMS-central-$VERSION"
  exit 0
fi

# 6. Upload: one deployment, USER_MANAGED (it waits for Publish on central.sonatype.com). The token goes to curl
# on its standard input, never on its command line.
TOKEN=$(printf '%s:%s' "$ZCHAT_CENTRAL_USERNAME" "$ZCHAT_CENTRAL_PASSWORD" | base64 -w0)
DEPLOYMENT=$(printf 'header = "Authorization: Bearer %s"\n' "$TOKEN" |
  curl --proto =https --silent --show-error --fail --config - \
    --form "bundle=@$BUNDLE" \
    "$PORTAL/api/v1/publisher/upload?name=nu7-zchat-$VERSION&publishingType=USER_MANAGED")
unset TOKEN
[[ $DEPLOYMENT =~ ^[0-9a-fA-F-]{16,64}$ ]] ||
  { echo "publish_central: unexpected answer from the Portal (no deployment id)" >&2; exit 1; }
echo "deployment=$DEPLOYMENT" >>"$OUT/BUILD-INFO-central-$VERSION.txt"
echo "publish_central: uploaded $VERSION as unreleased deployment $DEPLOYMENT; check it on central.sonatype.com" \
  "(Deployments: it must reach VALIDATED) before pressing Publish; compare its files with $OUT/SHA256SUMS-central-$VERSION"
