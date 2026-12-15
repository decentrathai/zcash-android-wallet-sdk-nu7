#!/usr/bin/env python3
"""Tests of the nu7-zchat build scripts (ZC-724, ZC-2629): python3 -m unittest discover -s nu7-zchat/tests

Each test copies the scripts into a fresh sandbox checkout (its own git repository) and runs them there with fake
`cargo`, `rustc`, `gradlew`, NDK and Android SDK, so no test builds anything, downloads anything or touches the
real checkout. Light: a few seconds.

ZC-724 (GPT, 6 Oct): the scripts could produce or accept a wrong artifact when run another way than documented:
  * build_so.sh: a relative output directory was resolved after `cd backend-lib`;
  * build_so.sh: with CARGO_TARGET_DIR set, the library of an older build was copied from backend-lib/target;
  * build_so.sh: an NDK other than ANDROID_NDK_VERSION was used when ANDROID_NDK_HOME pointed elsewhere;
  * build_so.sh: a CARGO_HOME outside ~/.cargo was not remapped, so its paths stayed in the library;
  * build_aar.sh: a version that is a path or carries `..`/`/` went into Gradle and the repository layout;
  * build_aar.sh: SHA256SUMS/BUILD-INFO were written over artifacts that an earlier run built from another commit,
    and over libraries that build_so.sh built from another commit;
  * package_aar.py: a version given as an absolute path made it delete that folder; a pin file that lacks an
    input accepted that input unchecked.
ZC-2629: so_constants.py also requires the mainnet fee-reduction height (3,590,000) of the vendored fee rule, and
so_sources.py proves the vendored crates (nu7-zchat/vendored.txt) are the ones compiled in.
"""
import os
import pathlib
import shutil
import struct
import subprocess
import sys
import tempfile
import textwrap
import unittest

HERE = pathlib.Path(__file__).resolve().parent
NU7 = HERE.parent
REPO = NU7.parent
NDK_VERSION = "27.0.12077973"
JAVA_HOME = os.environ.get("JAVA_HOME", "/usr/lib/jvm/java-17-openjdk-amd64")


def write(path, text, mode=None):
    path = pathlib.Path(path)
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(textwrap.dedent(text).lstrip())
    if mode:
        path.chmod(mode)
    return path


def git(cwd, *args):
    return subprocess.run(["git", *args], cwd=cwd, check=True, capture_output=True, text=True).stdout.strip()


class Sandbox:
    """A throwaway SDK checkout holding copies of the scripts, plus fake tools on PATH."""

    def __init__(self):
        self.root = pathlib.Path(tempfile.mkdtemp(prefix="nu7-scripts-"))
        self.sdk = self.root / "sdk"
        (self.sdk / "nu7-zchat").mkdir(parents=True)
        for name in ("build_so.sh", "build_aar.sh", "package_aar.py", "so_constants.py", "verify_so.sh",
                     "vendored.txt", "so_sources.py"):
            src = NU7 / name
            if src.exists():
                shutil.copy2(src, self.sdk / "nu7-zchat" / name)
        shutil.copy2(REPO / "gradle.properties", self.sdk / "gradle.properties")
        write(self.sdk / "gradle/wrapper/gradle-wrapper.properties",
              "distributionUrl=https\\://services.gradle.org/distributions/gradle-9.0-bin.zip\n")
        write(self.sdk / "backend-lib/Cargo.lock", "# lock\n")
        write(self.sdk / "backend-lib/src/lib.rs", "// sdk\n")
        self.calls = self.root / "calls.log"
        self.bin = self.root / "bin"
        self.make_ndk(self.root / "android-sdk/ndk" / NDK_VERSION, NDK_VERSION)
        self.make_fake_tools()
        write(self.sdk / "nu7-zchat/check_vendored.sh",
              f"#!/bin/sh\necho check_vendored >>'{self.calls}'\nexit ${{STUB_VENDORED_RC:-0}}\n", 0o755)
        git(self.sdk, "init", "-q")
        git(self.sdk, "-c", "user.email=t@t", "-c", "user.name=t", "add", "-A")
        git(self.sdk, "-c", "user.email=t@t", "-c", "user.name=t", "commit", "-qm", "c1")

    def commit(self, message):
        (self.sdk / "backend-lib/src/lib.rs").write_text(f"// {message}\n")
        git(self.sdk, "-c", "user.email=t@t", "-c", "user.name=t", "commit", "-qam", message)
        return git(self.sdk, "rev-parse", "HEAD")

    def make_ndk(self, ndk, revision):
        write(ndk / "source.properties", f"Pkg.Desc = Android NDK\nPkg.Revision = {revision}\n")
        tc = ndk / "toolchains/llvm/prebuilt/linux-x86_64/bin"
        for clang in ("aarch64-linux-android27-clang", "aarch64-linux-android27-clang++"):
            write(tc / clang, "#!/bin/sh\necho 'fake clang version 1'\n", 0o755)
        # llvm-readelf: 16 KB LOAD segments, no symbols, and the NEEDED entries named in $FAKE_NEEDED.
        write(tc / "llvm-readelf", """#!/usr/bin/env bash
            case "$*" in
              *-lW*) echo "  LOAD 0x0 0x0 0x0 0x1 0x1 R E 0x4000" ;;
              *-dW*) [ "${FAKE_NEEDED:-libc.so}" = none ] || for n in ${FAKE_NEEDED:-libc.so}; do echo " 0x1 (NEEDED) Shared library: [$n]"; done ;;
            esac
            """.replace("            ", ""), 0o755)
        write(tc / "llvm-strings", "#!/bin/sh\nexit 0\n", 0o755)
        return ndk

    def make_fake_tools(self):
        # cargo: records its environment, writes a fresh library where a real cargo would (CARGO_TARGET_DIR or
        # backend-lib/target) and reports it in a cargo JSON message, as `--message-format=json` does.
        write(self.bin / "cargo", f"""
            #!/usr/bin/env bash
            echo "cargo $*" >>"{self.calls}"
            env | grep -E '^(CARGO_TARGET_.*RUSTFLAGS|CFLAGS_.*)=' >>"{self.calls}"
            [ "$2" = "metadata" ] && {{ echo '{{"target_directory":"'"${{CARGO_TARGET_DIR:-$PWD/target}}"'"}}'; exit 0; }}
            [ "$2" = "-V" ] && {{ echo "cargo 1.92.0 (fake)"; exit 0; }}
            dir=${{CARGO_TARGET_DIR:-$PWD/target}}/aarch64-linux-android/release
            mkdir -p "$dir"
            echo "fresh library" >"$dir/libzcashwalletsdk.so"
            echo '{{"reason":"compiler-artifact","target":{{"name":"zcashwalletsdk","kind":["staticlib","cdylib"]}},"filenames":["'"$dir"'/libzcashwalletsdk.a","'"$dir"'/libzcashwalletsdk.so"]}}'
            echo '{{"reason":"build-finished","success":true}}'
            """, 0o755)
        write(self.bin / "rustc", "#!/bin/sh\necho 'rustc 1.92.0 (fake)'\n", 0o755)

    def env(self, **extra):
        env = dict(os.environ)
        for key in ("CARGO_TARGET_DIR", "ANDROID_NDK_HOME", "CARGO_HOME", "GRADLE_ARGS"):
            env.pop(key, None)
        env.update(PATH=f"{self.bin}:{env['PATH']}", ANDROID_HOME=str(self.root / "android-sdk"),
                   JAVA_HOME=JAVA_HOME, HOME=str(self.root / "home"))
        env.update({k: str(v) for k, v in extra.items()})
        (self.root / "home").mkdir(exist_ok=True)
        return env

    def run(self, args, cwd=None, **env):
        return subprocess.run(args, cwd=cwd or self.sdk, env=self.env(**env), capture_output=True, text=True,
                              timeout=120)

    def calls_text(self):
        return self.calls.read_text() if self.calls.exists() else ""

    def close(self):
        shutil.rmtree(self.root, ignore_errors=True)


class BuildSoTest(unittest.TestCase):
    def setUp(self):
        self.box = Sandbox()

    def tearDown(self):
        self.box.close()

    def test_relative_output_dir_is_resolved_from_the_callers_directory(self):
        r = self.box.run(["nu7-zchat/build_so.sh", "arm64-v8a", "relout"])
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        self.assertTrue((self.box.sdk / "relout/arm64-v8a/libzcashwalletsdk.so").exists(), r.stdout)
        self.assertFalse((self.box.sdk / "backend-lib/relout").exists())

    def test_library_comes_from_the_directory_cargo_reports(self):
        stale = self.box.sdk / "backend-lib/target/aarch64-linux-android/release/libzcashwalletsdk.so"
        write(stale, "stale library of an older build\n")
        other_target = self.box.root / "elsewhere-target"
        out = self.box.root / "out"
        r = self.box.run(["nu7-zchat/build_so.sh", "arm64-v8a", str(out)], CARGO_TARGET_DIR=other_target)
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        self.assertEqual((out / "arm64-v8a/libzcashwalletsdk.so").read_text(), "fresh library\n")

    def test_another_ndk_revision_is_refused_before_cargo_runs(self):
        other = self.box.make_ndk(self.box.root / "other-ndk", "26.1.10909125")
        r = self.box.run(["nu7-zchat/build_so.sh", "arm64-v8a", str(self.box.root / "out")],
                         ANDROID_NDK_HOME=other)
        self.assertNotEqual(r.returncode, 0, r.stdout)
        self.assertNotIn("cargo +", self.box.calls_text())
        self.assertIn(NDK_VERSION, r.stdout + r.stderr)

    def test_check_vendored_runs_before_cargo_and_stops_the_build(self):
        r = self.box.run(["nu7-zchat/build_so.sh", "arm64-v8a", str(self.box.root / "out")])
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        calls = self.box.calls_text()
        self.assertIn("check_vendored", calls)
        self.assertLess(calls.index("check_vendored"), calls.index("cargo +"))
        self.box.calls.unlink()
        r = self.box.run(["nu7-zchat/build_so.sh", "arm64-v8a", str(self.box.root / "out2")], STUB_VENDORED_RC=1)
        self.assertNotEqual(r.returncode, 0, r.stdout)
        self.assertNotIn("cargo +", self.box.calls_text())

    def test_the_effective_cargo_home_is_remapped(self):
        cargo_home = self.box.root / "cargo-home"
        r = self.box.run(["nu7-zchat/build_so.sh", "arm64-v8a", str(self.box.root / "out")], CARGO_HOME=cargo_home)
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        calls = self.box.calls_text()
        self.assertIn(f"--remap-path-prefix={cargo_home}/registry/src=/cargo/registry/src", calls)
        self.assertIn(f"-ffile-prefix-map={cargo_home}=/cargo", calls)


class BuildAarTest(unittest.TestCase):
    ARTIFACTS = {
        ":lightwallet-client-lib:publishToMavenLocal": "lightwallet-client",
        ":backend-lib:publishToMavenLocal": "zcash-android-backend",
        ":sdk-lib:publishToMavenLocal": "zcash-android-sdk",
        ":sdk-incubator-lib:publishToMavenLocal": "zcash-android-sdk-incubator",
    }

    def setUp(self):
        self.box = Sandbox()
        # gradlew: publishes the four files of each artifact whose task it is given, stamped with the HEAD.
        mapping = " ".join(f"{t}={a}" for t, a in self.ARTIFACTS.items())
        write(self.box.sdk / "gradlew", f"""
            #!/usr/bin/env bash
            echo "gradlew $*" >>"{self.box.calls}"
            repo=; version=
            for arg in "$@"; do
              case $arg in -Dmaven.repo.local=*) repo=${{arg#*=}} ;; -PLIBRARY_VERSION=*) version=${{arg#*=}} ;; esac
            done
            group=$(sed -n 's/^ZCASH_PUBLISH_GROUP=//p' gradle.properties | tr . /)
            head=$(git rev-parse HEAD)
            for arg in "$@"; do
              for pair in {mapping}; do
                [ "$arg" = "${{pair%%=*}}" ] || continue
                art=${{pair#*=}}; dir=$repo/$group/$art/$version; mkdir -p "$dir"
                for s in .aar .pom .module -sources.jar; do echo "$art $head" >"$dir/$art-$version$s"; done
              done
            done
            """, 0o755)
        git(self.box.sdk, "add", "gradlew")
        git(self.box.sdk, "-c", "user.email=t@t", "-c", "user.name=t", "commit", "-qm", "gradlew")
        self.so_dir = self.box.root / "so"
        self.repo = self.box.root / "maven"
        self.write_so_dir(git(self.box.sdk, "rev-parse", "HEAD"))

    def tearDown(self):
        self.box.close()

    def write_so_dir(self, head, dirty="no", wrong_hash_abi=None):
        import hashlib
        for abi in ("arm64-v8a", "armeabi-v7a", "x86", "x86_64"):
            so = write(self.so_dir / abi / "libzcashwalletsdk.so", f"so {abi}\n")
            digest = hashlib.sha256(so.read_bytes()).hexdigest()
            if abi == wrong_hash_abi:
                digest = "0" * 64
            write(self.so_dir / abi / "build-info.txt",
                  f"abi={abi}\nsdk_head={head} dirty={dirty}\nso_sha256={digest} bytes={so.stat().st_size}\n")

    def build_aar(self, version, *tasks):
        return self.box.run(["nu7-zchat/build_aar.sh", version, str(self.repo), str(self.so_dir), *tasks])

    def test_a_version_that_is_a_path_is_refused_before_gradle(self):
        for bad in (str(self.box.root / "victim"), "3.0.0-nu7-zchat.4/../x", "../3.0.0-nu7-zchat.4", "3.0.0"):
            r = self.build_aar(bad)
            self.assertNotEqual(r.returncode, 0, f"{bad}: {r.stdout}")
            self.assertNotIn("gradlew", self.box.calls_text(), bad)

    def test_complete_build_writes_the_sums(self):
        r = self.build_aar("3.0.0-nu7-zchat.4")
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        self.assertTrue((self.repo / "SHA256SUMS-3.0.0-nu7-zchat.4").exists(), r.stdout)

    def test_no_sums_over_artifacts_built_from_another_commit(self):
        r = self.build_aar("3.0.0-nu7-zchat.4")
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        (self.repo / "SHA256SUMS-3.0.0-nu7-zchat.4").unlink()
        (self.repo / "BUILD-INFO-3.0.0-nu7-zchat.4.txt").unlink()
        head = self.box.commit("c2")
        self.write_so_dir(head)
        r = self.build_aar("3.0.0-nu7-zchat.4", ":sdk-lib:publishToMavenLocal")
        self.assertFalse((self.repo / "SHA256SUMS-3.0.0-nu7-zchat.4").exists(), r.stdout)
        self.assertFalse((self.repo / "BUILD-INFO-3.0.0-nu7-zchat.4.txt").exists(), r.stdout)

    def test_libraries_from_a_dirty_tree_are_refused(self):
        self.write_so_dir(git(self.box.sdk, "rev-parse", "HEAD"), dirty="yes")
        r = self.build_aar("3.0.0-nu7-zchat.4")
        self.assertNotEqual(r.returncode, 0, r.stdout)
        self.assertNotIn("gradlew", self.box.calls_text())

    def test_a_library_that_is_not_the_one_build_so_recorded_is_refused(self):
        self.write_so_dir(git(self.box.sdk, "rev-parse", "HEAD"), wrong_hash_abi="x86")
        r = self.build_aar("3.0.0-nu7-zchat.4")
        self.assertNotEqual(r.returncode, 0, r.stdout)
        self.assertNotIn("gradlew", self.box.calls_text())

    def test_libraries_built_from_another_commit_are_refused(self):
        self.write_so_dir("0" * 40)
        r = self.build_aar("3.0.0-nu7-zchat.4")
        self.assertNotEqual(r.returncode, 0, r.stdout)
        self.assertNotIn("gradlew", self.box.calls_text())


class PackageAarTest(unittest.TestCase):
    def setUp(self):
        self.box = Sandbox()
        official = NU7 / "official-3.0.0"
        if official.is_dir():
            shutil.copytree(official, self.box.sdk / "nu7-zchat/official-3.0.0")
        shutil.copy2(NU7 / "official-3.0.0.sha256", self.box.sdk / "nu7-zchat/official-3.0.0.sha256")

    def tearDown(self):
        self.box.close()

    def package(self, *args):
        return self.box.run([sys.executable, "nu7-zchat/package_aar.py", *args])

    def test_an_absolute_version_never_deletes_that_folder(self):
        victim = self.box.root / "victim"
        write(victim / "keep.txt", "the owner's file\n")
        r = self.package("--version", str(victim), "--repo", str(self.box.root / "repo"))
        self.assertNotEqual(r.returncode, 0)
        self.assertTrue((victim / "keep.txt").exists(), r.stdout + r.stderr)

    def test_a_pin_file_missing_an_input_is_refused(self):
        pins = self.box.sdk / "nu7-zchat/official-3.0.0.sha256"
        lines = pins.read_text().splitlines(keepends=True)
        pins.write_text("".join(lines[1:]))
        missing = lines[0].split()[1]
        r = self.package("--version", "3.0.0-nu7-zchat.1", "--repo", str(self.box.root / "repo"))
        self.assertNotEqual(r.returncode, 0)
        self.assertIn(f"no pin for {missing}", r.stdout + r.stderr)


def fake_elf(machine, *chunks):
    header = bytearray(64)
    header[:4] = b"\x7fELF"
    struct.pack_into("<H", header, 18, machine)
    return bytes(header) + b"\0" * 16 + b"".join(chunks)


class SoConstantsTest(unittest.TestCase):
    def run_on(self, data):
        with tempfile.NamedTemporaryFile(suffix=".so", delete=False) as f:
            f.write(data)
        try:
            return subprocess.run([sys.executable, str(NU7 / "so_constants.py"), f.name], capture_output=True,
                                  text=True)
        finally:
            os.unlink(f.name)

    def nu7(self):
        u32 = lambda v: struct.pack("<I", v)  # noqa: E731
        return [u32(0x37A5165B) + u32(0x77190AD9) + u32(0x42E13092), u32(4_465_026), u32(3_543_405),
                u32(4_726_000), u32(3_685_000)]

    def test_nu8_is_required(self):
        # ZC-4068: a .7 library without NU8 (ZIP 280) is the .6 library: refused.
        u32 = lambda v: struct.pack("<I", v)  # noqa: E731
        r = self.run_on(fake_elf(62, u32(0x37A5165B) + u32(0x77190AD9), u32(4_465_026), u32(3_543_405),
                                 u32(3_590_000)))
        self.assertEqual(r.returncode, 1, r.stdout)
        self.assertIn("(NU7, NU8): 0", r.stdout)
        self.assertIn("testnet NU8 height 4726000: 0", r.stdout)

    def test_the_mainnet_fee_reduction_height_is_required(self):
        r = self.run_on(fake_elf(62, *self.nu7()))
        self.assertEqual(r.returncode, 1, r.stdout)
        self.assertIn("fee-reduction height 3590000", r.stdout)

    def test_all_constants_present_pass(self):
        r = self.run_on(fake_elf(62, *self.nu7(), struct.pack("<I", 3_590_000)))
        self.assertEqual(r.returncode, 0, r.stdout)


class VerifySoNeededTest(unittest.TestCase):
    """verify_so.sh: every NEEDED entry is on the allow-list of the .3 libraries (libc, libdl, liblog, libm)."""

    def setUp(self):
        self.box = Sandbox()
        self.so = write(self.box.root / "lib.so", "not a real library\n")

    def tearDown(self):
        self.box.close()

    def verify(self, needed):
        return self.box.run(["bash", "nu7-zchat/verify_so.sh", str(self.so)], FAKE_NEEDED=needed)

    def test_the_libraries_of_3_pass(self):
        r = self.verify("libdl.so liblog.so libm.so libc.so")
        self.assertNotIn("FAIL: NEEDED", r.stdout)

    def test_any_other_needed_library_fails(self):
        r = self.verify("libdl.so liblog.so libm.so libc.so libz.so")
        self.assertIn("FAIL: NEEDED libz.so", r.stdout)
        self.assertNotEqual(r.returncode, 0)


class VerifySoTorStreamExportsTest(VerifySoNeededTest):
    """ZC-3069: the Tor stream functions TorWalletClient calls are exported (the fake library exports none)."""

    def test_the_libraries_of_3_pass(self):
        pass

    def test_any_other_needed_library_fails(self):
        pass

    def test_the_tor_stream_functions_are_required(self):
        r = self.verify("libdl.so liblog.so libm.so libc.so")
        for fn in ("openStream", "nextStreamMessage", "freeStream"):
            self.assertIn(f"FAIL: TorWalletClient.{fn} is not exported", r.stdout)
        self.assertNotEqual(r.returncode, 0)


class VerifySoEmptyNeededTest(VerifySoNeededTest):
    """ZC-3079: a library with no NEEDED entry at all is not what build_so.sh links (libc, libm, ...): fail."""

    def test_the_libraries_of_3_pass(self):
        pass

    def test_any_other_needed_library_fails(self):
        pass

    def test_an_empty_needed_list_fails(self):
        r = self.verify("none")
        self.assertIn("FAIL: no NEEDED entry", r.stdout)
        self.assertNotEqual(r.returncode, 0)


class CheckVendoredEnvTest(unittest.TestCase):
    """ZC-3079: environment variables cannot point check_vendored.sh away from the vendored folder that is compiled
    (backend-lib/vendor) or from the committed manifest and sums."""

    def test_vendored_env_vars_are_ignored(self):
        empty = pathlib.Path(tempfile.mkdtemp(prefix="nu7-empty-"))
        try:
            write(empty / "vendored.txt", "# nothing\n")
            write(empty / "SUMS", "")
            env = dict(os.environ, VENDORED_DIR=str(empty), VENDORED_MANIFEST=str(empty / "vendored.txt"),
                       VENDORED_SUMS=str(empty / "SUMS"))
            r = subprocess.run([str(NU7 / "check_vendored.sh")], env=env, capture_output=True, text=True, timeout=300)
            self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
            self.assertIn("OK: zcash_primitives-0.31.0", r.stdout)
            self.assertIn("OK: zcash_client_backend-0.25.0", r.stdout)
        finally:
            shutil.rmtree(empty, ignore_errors=True)


class SoSourcesTest(unittest.TestCase):
    """so_sources.py: the vendored crates are compiled in from backend-lib/vendor, never from the registry."""

    def run_on(self, *paths):
        data = fake_elf(183, *(p.encode() + b"\0" for p in paths))
        with tempfile.NamedTemporaryFile(suffix=".so", delete=False) as f:
            f.write(data)
        try:
            return subprocess.run([sys.executable, str(NU7 / "so_sources.py"), f.name], capture_output=True,
                                  text=True)
        finally:
            os.unlink(f.name)

    def vendored(self):
        rows = [line.split() for line in (NU7 / "vendored.txt").read_text().splitlines()
                if line.strip() and not line.startswith("#")]
        return [(name, version) for name, version, *_ in rows]

    def test_vendored_paths_pass(self):
        paths = [f"/sdk/backend-lib/vendor/{n}-{v}/src/lib.rs" for n, v in self.vendored()]
        r = self.run_on(*paths)
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)

    def test_a_registry_copy_of_a_vendored_crate_fails(self):
        (name, version), *_ = self.vendored()
        paths = [f"/sdk/backend-lib/vendor/{n}-{v}/src/lib.rs" for n, v in self.vendored()]
        paths.append(f"/cargo/registry/src/index.crates.io-1949cf8c6b5b557f/{name}-{version}/src/lib.rs")
        r = self.run_on(*paths)
        self.assertEqual(r.returncode, 1, r.stdout)

    def test_paths_relative_to_backend_lib_pass(self):
        # ZC-4068 (.7): rustc keeps a crate's panic paths relative to backend-lib (the cargo directory, which the
        # /sdk remap does not touch) when the code is instantiated there: "vendor/zcash_protocol-0.11.0/src/memo.rs"
        # right after a NUL. That is the vendored copy too.
        paths = [f"vendor/{n}-{v}/src/lib.rs" for n, v in self.vendored()]
        r = self.run_on(*paths)
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)

    def test_a_relative_path_inside_another_path_does_not_count(self):
        (name, version), *_ = self.vendored()
        r = self.run_on(f"/elsewhere/vendor/{name}-{version}/src/lib.rs")
        self.assertEqual(r.returncode, 1, r.stdout)

    def test_a_missing_vendored_crate_fails(self):
        r = self.run_on("/cargo/registry/src/index.crates.io-1949cf8c6b5b557f/zcash_keys-0.17.0/src/lib.rs")
        self.assertEqual(r.returncode, 1, r.stdout)


if __name__ == "__main__":
    unittest.main()
