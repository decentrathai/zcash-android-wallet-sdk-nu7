#!/usr/bin/env python3
"""Tests of nu7-zchat/publish_central.sh (ZC-3081): python3 -m unittest discover -s nu7-zchat/tests

ZC-3081 (FEE-15 lane, 30 Nov): the app pins the sums of the sixteen two-build files (.aar, .pom, .module, -sources.jar
of the four artifacts, EXPECTED-SHA256SUMS). publish_central.sh let the Gradle plugin rebuild and upload the files
with the javadoc jars switched on, and the .module files then recorded those jars, so Central's .module sums
differed from the pinned ones and an app build from Maven Central failed dependency verification.

The script runs in a sandbox checkout with a fake build_aar.sh (it writes fixed files, and with
-PZCASH_PUBLISH_JAVADOC_JAR=true a .module that records a javadoc variant, as the real build does), a fake
verify_so.sh and a fake curl. Signing uses the real gpg with throwaway keys. Nothing is built or uploaded.
"""
import base64
import hashlib
import os
import pathlib
import shutil
import subprocess
import tempfile
import textwrap
import unittest
import zipfile

HERE = pathlib.Path(__file__).resolve().parent
NU7 = HERE.parent
VERSION = "3.0.0-nu7-zchat.9"
GROUP_PATH = "io/github/decentrathai"
ARTIFACTS = ("lightwallet-client", "zcash-android-backend", "zcash-android-sdk", "zcash-android-sdk-incubator")
PINNED_SUFFIXES = (".aar", ".pom", ".module", "-sources.jar")
# Fable nit (f540e6a9): the credentials are no longer ORG_GRADLE_PROJECT_* variables, which every Gradle run on the
# machine would read; the old names are listed too, so a test run never carries them either.
CRED_VARS = ("ZCHAT_CENTRAL_USERNAME", "ZCHAT_CENTRAL_PASSWORD", "ZCHAT_CENTRAL_SIGNING_KEY",
             "ZCHAT_CENTRAL_SIGNING_KEY_PASSWORD",
             "ORG_GRADLE_PROJECT_mavenCentralUsername", "ORG_GRADLE_PROJECT_mavenCentralPassword",
             "ORG_GRADLE_PROJECT_ZCASH_ASCII_GPG_KEY", "ORG_GRADLE_PROJECT_ZCASH_ASCII_GPG_KEY_PASSWORD")
FAKE_PORTAL_VALUE = "not-a-real-portal-value"


def content(artifact, suffix, javadoc=False):
    """The bytes the fake build writes. With javadoc on, the .module records a javadoc variant (as Gradle does)."""
    if suffix == ".module" and javadoc:
        return f"{artifact} module with a javadoc variant\n".encode()
    return f"{artifact}{suffix} of the two-build record\n".encode()


def git(cwd, *args):
    return subprocess.run(["git", "-c", "user.email=t@t", "-c", "user.name=t", *args], cwd=cwd, check=True,
                          capture_output=True, text=True).stdout.strip()


FAKE_BUILD_AAR = r"""#!/usr/bin/env bash
# fake build_aar.sh <version> <repo> <so-dir> [tasks]: records its call and which credential variables it saw.
set -eu
echo "build_aar $* GRADLE_ARGS=${GRADLE_ARGS:-}" >>"$CALLS"
for v in ZCHAT_CENTRAL_USERNAME ZCHAT_CENTRAL_PASSWORD ZCHAT_CENTRAL_SIGNING_KEY ZCHAT_CENTRAL_SIGNING_KEY_PASSWORD; do
  [ -z "${!v:-}" ] || echo "build_aar saw $v" >>"$CALLS"
done
javadoc=no; case "${GRADLE_ARGS:-}" in *ZCASH_PUBLISH_JAVADOC_JAR=true*) javadoc=yes ;; esac
for a in lightwallet-client zcash-android-backend zcash-android-sdk zcash-android-sdk-incubator; do
  d=$2/io/github/decentrathai/$a/$1; mkdir -p "$d"
  for s in .aar .pom .module -sources.jar; do printf '%s\n' "$a$s of the two-build record" >"$d/$a-$1$s"; done
  if [ $javadoc = yes ]; then
    printf '%s\n' "$a module with a javadoc variant" >"$d/$a-$1.module"
    printf '%s\n' "$a javadoc" >"$d/$a-$1-javadoc.jar"
  elif [ -n "${FAKE_MODULE_DRIFT:-}" ]; then
    printf '%s\n' "$a module of another build" >"$d/$a-$1.module"
  fi
done
"""

FAKE_CURL = r"""#!/usr/bin/env bash
# fake curl: records its arguments and its standard input (the --config), answers with a deployment id.
{ printf 'curl'; printf ' [%s]' "$@"; echo; } >>"$CALLS"
cat >>"$CALLS.stdin"
echo "0f1e2d3c-4b5a-6978-8796-a5b4c3d2e1f0"
"""


class Sandbox:
    def __init__(self):
        self.root = pathlib.Path(tempfile.mkdtemp(prefix="nu7-publish-"))
        self.sdk = self.root / "sdk"
        nz = self.sdk / "nu7-zchat"
        nz.mkdir(parents=True)
        shutil.copy2(NU7 / "publish_central.sh", nz / "publish_central.sh")
        self.calls = self.root / "calls.log"
        (nz / "build_aar.sh").write_text(FAKE_BUILD_AAR)
        (nz / "verify_so.sh").write_text("#!/bin/sh\nexit 0\n")
        for f in ("build_aar.sh", "verify_so.sh", "publish_central.sh"):
            (nz / f).chmod(0o755)
        lines = ["# record of the two builds"]
        for a in ARTIFACTS:
            for s in PINNED_SUFFIXES:
                path = f"{GROUP_PATH}/{a}/{VERSION}/{a}-{VERSION}{s}"
                lines.append(f"{hashlib.sha256(content(a, s)).hexdigest()}  {path}")
        (nz / "EXPECTED-SHA256SUMS").write_text("\n".join(lines) + "\n")
        (self.sdk / "gradle.properties").write_text("ZCASH_PUBLISH_GROUP=io.github.decentrathai\n")
        (self.sdk / ".gitignore").write_text("nu7-zchat/out/\n")
        self.so = self.root / "so"
        for abi in ("arm64-v8a", "armeabi-v7a", "x86", "x86_64"):
            (self.so / abi).mkdir(parents=True)
            (self.so / abi / "libzcashwalletsdk.so").write_text("lib\n")
        self.bin = self.root / "bin"
        self.bin.mkdir()
        (self.bin / "curl").write_text(FAKE_CURL)
        (self.bin / "curl").chmod(0o755)
        git(self.sdk, "init", "-q")
        git(self.sdk, "add", "-A")
        git(self.sdk, "commit", "-qm", "c1")

    def close(self):
        subprocess.run(["gpgconf", "--kill", "gpg-agent"], env=dict(os.environ, GNUPGHOME=str(self.root / "keys")),
                       capture_output=True)
        shutil.rmtree(self.root, ignore_errors=True)

    def run(self, *args, **env_extra):
        env = {k: v for k, v in os.environ.items() if k not in CRED_VARS and k != "GNUPGHOME"}
        env.update(PATH=f"{self.bin}:{env['PATH']}", CALLS=str(self.calls), HOME=str(self.root / "home"))
        env.update(env_extra)
        (self.root / "home").mkdir(exist_ok=True)
        return subprocess.run(["bash", str(self.sdk / "nu7-zchat/publish_central.sh"), *args, VERSION, str(self.so)],
                              cwd=self.sdk, env=env, capture_output=True, text=True, timeout=300)

    def out(self):
        return self.sdk / "nu7-zchat/out" / f"central-{VERSION}"

    def calls_text(self):
        return self.calls.read_text() if self.calls.exists() else ""

    def signing_key(self):
        """A throwaway signing key, exported the way the script takes it: base64 of the armored secret key."""
        home = self.root / "keys"
        home.mkdir(mode=0o700)
        env = dict(os.environ, GNUPGHOME=str(home))
        subprocess.run(["gpg", "--batch", "--quiet", "--pinentry-mode", "loopback", "--passphrase", "",
                        "--quick-gen-key", "test <t@invalid>", "ed25519", "sign", "1d"], env=env, check=True,
                       capture_output=True)
        armored = subprocess.run(["gpg", "--batch", "--pinentry-mode", "loopback", "--passphrase", "", "--armor",
                                  "--export-secret-keys"], env=env, check=True, capture_output=True).stdout
        return base64.b64encode(armored).decode()


class PublishCentralTest(unittest.TestCase):
    def setUp(self):
        self.box = Sandbox()

    def tearDown(self):
        self.box.close()

    def bundle_files(self):
        bundle = self.box.out() / f"bundle-{VERSION}.zip"
        self.assertTrue(bundle.exists(), f"no bundle {bundle}")
        with zipfile.ZipFile(bundle) as z:
            return {n: z.read(n) for n in z.namelist()}

    def test_dry_run_uploads_the_two_build_files_unchanged(self):
        r = self.box.run("--dry-run")
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        files = self.bundle_files()
        for a in ARTIFACTS:
            d = f"{GROUP_PATH}/{a}/{VERSION}/{a}-{VERSION}"
            for s in PINNED_SUFFIXES:
                # The .module in the upload is the two-build .module, not the javadoc build's.
                self.assertEqual(files[d + s], content(a, s), d + s)
            self.assertIn(d + "-javadoc.jar", files)
            for s in (*PINNED_SUFFIXES, "-javadoc.jar"):
                for ext in (".asc", ".md5", ".sha1"):
                    self.assertIn(d + s + ext, files)
                self.assertEqual(files[d + s + ".sha1"].decode(), hashlib.sha1(files[d + s]).hexdigest())
        self.assertEqual(sum(1 for n in files if n.endswith(".asc")), 20)
        self.assertNotIn("curl", self.box.calls_text(), "a dry run uploads nothing")
        self.assertIn("pinned_files_match_EXPECTED=16/16", r.stdout)

    def test_a_build_that_differs_from_the_record_is_neither_signed_nor_bundled(self):
        r = self.box.run("--dry-run", FAKE_MODULE_DRIFT="1")
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("differs from EXPECTED-SHA256SUMS", r.stdout + r.stderr)
        self.assertFalse((self.box.out() / f"bundle-{VERSION}.zip").exists())
        self.assertNotIn("curl", self.box.calls_text())

    def test_a_real_run_needs_the_credentials(self):
        r = self.box.run()
        self.assertEqual(r.returncode, 2, r.stdout + r.stderr)
        self.assertIn("is not set", r.stderr)
        self.assertNotIn("build_aar", self.box.calls_text())

    def test_a_real_run_needs_the_version_tag(self):
        r = self.box.run(ZCHAT_CENTRAL_USERNAME="user",
                         ZCHAT_CENTRAL_PASSWORD=FAKE_PORTAL_VALUE,
                         ZCHAT_CENTRAL_SIGNING_KEY="a2V5")
        self.assertEqual(r.returncode, 2, r.stdout + r.stderr)
        self.assertIn(f"tag v{VERSION}", r.stderr)

    def test_a_real_run_uploads_one_unreleased_deployment_and_keeps_secrets_off_command_lines(self):
        git(self.box.sdk, "tag", f"v{VERSION}")
        key = self.box.signing_key()
        r = self.box.run(ZCHAT_CENTRAL_USERNAME="user",
                         ZCHAT_CENTRAL_PASSWORD=FAKE_PORTAL_VALUE,
                         ZCHAT_CENTRAL_SIGNING_KEY=key,
                         ZCHAT_CENTRAL_SIGNING_KEY_PASSWORD="",
                         CENTRAL_PORTAL_URL="https://portal.invalid",
                         NU7_PUBLISH_CENTRAL_TEST="1")
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        calls = self.box.calls_text()
        curl = [line for line in calls.splitlines() if line.startswith("curl")]
        self.assertEqual(len(curl), 1, calls)
        self.assertIn("publishingType=USER_MANAGED", curl[0])
        self.assertIn("[--proto] [=https]", curl[0])
        self.assertIn("https://portal.invalid/api/v1/publisher/upload", curl[0])
        self.assertIn(f"bundle=@", curl[0])
        token = base64.b64encode(f"user:{FAKE_PORTAL_VALUE}".encode()).decode()
        self.assertNotIn(token, calls)
        self.assertNotIn(FAKE_PORTAL_VALUE, calls)
        self.assertIn(f"Authorization: Bearer {token}", (self.box.root / "calls.log.stdin").read_text())
        # Gradle (build_aar.sh) never sees the credentials or the key.
        self.assertNotIn("build_aar saw", calls)
        # The uploaded .module files are still the pinned ones.
        files = self.bundle_files()
        for a in ARTIFACTS:
            m = f"{GROUP_PATH}/{a}/{VERSION}/{a}-{VERSION}.module"
            self.assertEqual(files[m], content(a, ".module"))
        self.assertIn("deployment=0f1e2d3c", (self.box.out() / f"BUILD-INFO-central-{VERSION}.txt").read_text())

    def test_another_portal_is_refused_outside_the_tests(self):
        git(self.box.sdk, "tag", f"v{VERSION}")
        r = self.box.run(ZCHAT_CENTRAL_USERNAME="user", ZCHAT_CENTRAL_PASSWORD=FAKE_PORTAL_VALUE,
                         ZCHAT_CENTRAL_SIGNING_KEY="a2V5", CENTRAL_PORTAL_URL="https://portal.invalid")
        self.assertEqual(r.returncode, 2, r.stdout + r.stderr)
        self.assertIn("CENTRAL_PORTAL_URL", r.stderr)
        self.assertNotIn("curl", self.box.calls_text())

    def test_the_old_gradle_credential_names_are_not_read(self):
        git(self.box.sdk, "tag", f"v{VERSION}")
        r = self.box.run(ORG_GRADLE_PROJECT_mavenCentralUsername="user",
                         ORG_GRADLE_PROJECT_mavenCentralPassword=FAKE_PORTAL_VALUE,
                         ORG_GRADLE_PROJECT_ZCASH_ASCII_GPG_KEY="a2V5")
        self.assertEqual(r.returncode, 2, r.stdout + r.stderr)
        self.assertIn("ZCHAT_CENTRAL_USERNAME is not set", r.stderr)


if __name__ == "__main__":
    unittest.main()
