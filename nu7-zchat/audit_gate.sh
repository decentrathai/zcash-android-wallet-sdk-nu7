#!/usr/bin/env bash
# audit_gate.sh [Cargo.lock] — ZC-3022: no known vulnerability in the native library's dependencies, except the ones
# audit-ignore.txt names with a reason. Light and offline: `cargo audit --no-fetch` against the newest local copy of
# the RustSec advisory database (cargo-deny's under ~/.cargo/advisory-dbs, else cargo-audit's ~/.cargo/advisory-db;
# ADVISORY_DB overrides). Fetch it first (`cargo deny fetch` or `cargo audit fetch`): a copy older than
# MAX_DB_AGE_DAYS (default 14) fails the gate, so a stale database never passes silently.
#
# Prints every vulnerability with its crate, version and fix; unmaintained/unsound warnings are listed, not failed.
# Exit 0 when every vulnerability is ignored with a reason; 1 otherwise (also for an ignore entry that matches
# nothing: remove it); 2 on a usage or tool error.
set -euo pipefail
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
LOCK=${1:-$HERE/../backend-lib/Cargo.lock}
IGNORE=${AUDIT_IGNORE:-$HERE/audit-ignore.txt}
MAX_AGE=${MAX_DB_AGE_DAYS:-14}
DB=${ADVISORY_DB:-}
if [ -z "$DB" ]; then
  DB=$(ls -dt "$HOME"/.cargo/advisory-dbs/advisory-db-* 2>/dev/null | head -1 || true)
  [ -n "$DB" ] || DB=$HOME/.cargo/advisory-db
fi
[ -d "$DB" ] || { echo "ERROR: no advisory database at $DB" >&2; exit 2; }
db_time=$(git -C "$DB" log -1 --format=%ct 2>/dev/null || echo 0)
age_days=$(( ($(date +%s) - db_time) / 86400 ))
echo "advisory db: $DB ($(git -C "$DB" log -1 --format='%h %cI' 2>/dev/null || echo unknown), $age_days days old)"
[ "$age_days" -le "$MAX_AGE" ] || { echo "FAIL: the advisory database is older than $MAX_AGE days; fetch it"; exit 1; }
json=$(cargo audit --no-fetch --db "$DB" --file "$LOCK" --json 2>/dev/null || true)
[ -n "$json" ] || { echo "ERROR: cargo audit produced no report" >&2; exit 2; }
AUDIT_JSON=$json python3 - "$IGNORE" <<'PY'
import json, os, sys
report = json.loads(os.environ["AUDIT_JSON"])
ignored = {}
for line in open(sys.argv[1]):
    line = line.strip()
    if not line or line.startswith("#"):
        continue
    head, _, reason = line.partition("|")
    ident, crate = head.split()[:2]
    if not reason.strip():
        sys.exit(f"ERROR: {ident} in {sys.argv[1]} has no reason")
    ignored[(ident, crate)] = reason.strip()
fail = False
seen = set()
for v in report["vulnerabilities"]["list"]:
    a, p = v["advisory"], v["package"]
    key = (a["id"], p["name"])
    fix = ", ".join(v["versions"]["patched"]) or "no fixed release"
    if key in ignored:
        seen.add(key)
        print(f"ignored  {a['id']} {p['name']} {p['version']} (fix: {fix}): {ignored[key]}")
    else:
        fail = True
        print(f"FAIL     {a['id']} {p['name']} {p['version']} (fix: {fix}): {a['title']}")
for kind, items in (report.get("warnings") or {}).items():
    for w in items:
        a = w.get("advisory") or {}
        print(f"warning  {kind} {a.get('id', '')} {w['package']['name']} {w['package']['version']}")
for key in sorted(set(ignored) - seen):
    fail = True
    print(f"FAIL     stale ignore entry {key[0]} {key[1]}: it matches nothing in this lock file; remove it")
print("audit gate:", "FAIL" if fail else "PASS")
sys.exit(1 if fail else 0)
PY
