#!/usr/bin/env python3
"""Lock-file policy of the native library (backend-lib/Cargo.lock): python3 -m unittest discover -s nu7-zchat/tests

ZC-3023: arti-client before 0.47 (Arti 2.7.0) lacks TROVE-2026-047 (half-stream memory, dropped-cells side channel)
and the bandwidth-weights consensus fix (Tor fails to start when every guard weight is zero), so the Tor path of
zcash_client_backend must run arti-client 0.47 or later, which needs the vendored zcash_client_backend 0.25.0
(crates.io pins arti-client 0.43). Every tor-* and arti crate in the lock must be of one Arti release line, so no
0.43 copy is left beside the new one.
"""
import pathlib
import re
import unittest

LOCK = pathlib.Path(__file__).resolve().parents[2] / "backend-lib/Cargo.lock"


def packages():
    text = LOCK.read_text()
    return re.findall(r'\[\[package\]\]\nname = "([^"]+)"\nversion = "([^"]+)"', text)


def version_tuple(v):
    return tuple(int(x) for x in re.match(r"(\d+)\.(\d+)\.(\d+)", v).groups())


class LockPolicyTest(unittest.TestCase):
    def test_arti_client_is_at_least_0_47(self):
        versions = [v for n, v in packages() if n == "arti-client"]
        self.assertEqual(len(versions), 1, versions)
        self.assertGreaterEqual(version_tuple(versions[0]), (0, 47, 0), versions)

    def test_every_tor_crate_is_on_the_arti_client_line(self):
        # Arti releases its tor-* crates in lockstep with arti-client; any tor-*/arti-* crate on another
        # 0.x line is a second Tor stack beside the patched one.
        arti = version_tuple([v for n, v in packages() if n == "arti-client"][0])[:2]
        other = sorted({f"{n} {v}" for n, v in packages()
                        if (n.startswith("tor-") or n.startswith("arti-")) and version_tuple(v)[:2] != arti})
        self.assertEqual(other, [], f"tor-*/arti-* crates off the arti-client {arti} line")


if __name__ == "__main__":
    unittest.main()
