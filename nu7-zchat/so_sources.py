#!/usr/bin/env python3
"""so_sources.py <libzcashwalletsdk.so>... — are the vendored crates the ones compiled into a native library?

The crates listed in vendored.txt (beside this script) are built from backend-lib/vendor/<name>-<version>/ through
[patch.crates-io] (ZC-2629: the ZIP 2009 fee rule in zcash_primitives). build_so.sh remaps the checkout to /sdk and
the cargo registry to /cargo/registry/src, and Rust keeps source paths of panic locations in the library (stripped
or not). For each vendored crate this requires at least one path under /sdk/backend-lib/vendor/<name>-<version>/
and none of that crate from the registry (any version): a registry copy means the patch did not apply.

Prints one line per crate and library; exit 1 if a crate fails.
"""
import pathlib
import re
import sys

HERE = pathlib.Path(__file__).resolve().parent


def vendored():
    rows = []
    for line in (HERE / "vendored.txt").read_text().splitlines():
        if line.strip() and not line.lstrip().startswith("#"):
            name, version = line.split()[:2]
            rows.append((name, version))
    return rows


def main(paths):
    if not paths:
        sys.exit(__doc__.strip().splitlines()[0])
    failed = False
    crates = vendored()
    for path in paths:
        data = pathlib.Path(path).read_bytes()
        for name, version in crates:
            # /sdk/backend-lib/vendor/... (remapped absolute path) or vendor/... right after a NUL (a path rustc kept
            # relative to backend-lib, the cargo directory; ZC-4068: zcash_protocol in .7).
            ours = len(re.findall(rb"(?:/sdk/backend-lib/|\x00)vendor/" + re.escape(f"{name}-{version}/".encode()), data))
            registry = len(re.findall(rb"/cargo/registry/src/[^/\x00]+/" + re.escape(name.encode()) + rb"-[0-9]", data))
            ok = ours > 0 and registry == 0
            print(f"{path}: {name} {version}: {ours} vendored source paths, {registry} registry paths"
                  f"{'' if ok else '  FAIL'}")
            failed |= not ok
    if failed:
        print("FAIL: a vendored crate is not the one compiled in")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
