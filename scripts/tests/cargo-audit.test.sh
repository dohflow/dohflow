#!/usr/bin/env bash
#
# Contract test for scripts/cargo-audit.py (personal-cfo-md8h2.13): the one scoped, dated
# exception for RUSTSEC-2026-0381 on webpki-roots 0.26.11 is matched by advisory + crate +
# version (never by id alone), expires, and cannot go stale. No network; fixtures only.

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd -P)"
SCRIPT="$REPO_ROOT/scripts/cargo-audit.py"
WORK="$(cd "$(mktemp -d)" && pwd -P)"
# Remove only the files this test made (no recursive delete), then the directory.
trap 'cd /; find "$WORK" -depth -mindepth 1 \( -type f -o -type l \) -exec unlink {} \; 2>/dev/null; find "$WORK" -depth -type d -exec rmdir {} \; 2>/dev/null' EXIT
CASES=0

report() {  # report FILE then (id crate version)...
  local file="$1"; shift
  python3 -I - "$file" "$@" <<'PY'
import json, sys
out, items = sys.argv[1], sys.argv[2:]
lst = []
for i in range(0, len(items), 3):
    lst.append({"advisory": {"id": items[i]}, "package": {"name": items[i + 1], "version": items[i + 2]}})
json.dump({"vulnerabilities": {"found": bool(lst), "count": len(lst), "list": lst}, "warnings": {}}, open(out, "w"))
PY
}

expect() {  # expect LABEL WANT_EXIT -- args...
  local label="$1" want="$2"; shift 3
  CASES=$((CASES + 1))
  set +e
  python3 -I "$SCRIPT" "$@" >"$WORK/out.txt" 2>&1
  local got=$?
  set -e
  if [ "$got" -ne "$want" ]; then
    echo "    FAIL — $label (exit $got, wanted $want)" >&2
    cat "$WORK/out.txt" >&2
    exit 1
  fi
  echo "    ok   — $label"
}

# The real exception list is empty, so the mechanism is exercised with a fixture list holding
# the entry that used to be there. EXC is that fixture.
cat > "$WORK/exceptions.json" <<'JSON'
[{"id": "RUSTSEC-2026-0381", "crate": "webpki-roots", "version": "0.26.11",
  "expires": "2026-12-31", "removed_by": "personal-cfo-pxi.23",
  "decision": "fixture", "reason": "fixture"}]
JSON
EXC="$WORK/exceptions.json"
NEW=RUSTSEC-2026-0381
report "$WORK/clean.json"
report "$WORK/shim.json" $NEW webpki-roots 0.26.11
report "$WORK/shim-and-other.json" $NEW webpki-roots 0.26.11 RUSTSEC-2099-0001 foo 1.0.0
report "$WORK/real-crate.json" $NEW webpki-roots 1.0.9
report "$WORK/other-crate.json" $NEW some-other-crate 0.26.11
echo "not json" > "$WORK/garbage.json"

expect "the shim finding in both lockfiles is allowed" 0 -- --exceptions-file "$EXC" --json-file "$WORK/shim.json" --json-file "$WORK/shim.json" --today 2026-11-01
expect "the shim finding in one lockfile is allowed" 0 -- --exceptions-file "$EXC" --json-file "$WORK/shim.json" --json-file "$WORK/clean.json" --today 2026-11-01
expect "any other vulnerability still fails" 1 -- --exceptions-file "$EXC" --json-file "$WORK/shim-and-other.json" --today 2026-11-01
expect "the same advisory on the 1.x crate is NOT excepted" 1 -- --exceptions-file "$EXC" --json-file "$WORK/real-crate.json" --today 2026-11-01
expect "the same advisory on another crate is NOT excepted" 1 -- --exceptions-file "$EXC" --json-file "$WORK/other-crate.json" --today 2026-11-01
expect "the exception expires" 1 -- --exceptions-file "$EXC" --json-file "$WORK/shim.json" --today 2027-01-01
expect "an exception that matches nothing fails, so it gets removed" 1 -- --exceptions-file "$EXC" --json-file "$WORK/clean.json" --json-file "$WORK/clean.json" --today 2026-11-01
expect "unreadable audit output is an error, not a pass" 2 -- --exceptions-file "$EXC" --json-file "$WORK/garbage.json" --today 2026-11-01

# The real list holds two exceptions, each matched by advisory + crate + version like any other:
# RUSTSEC-2026-0459 on libsqlite3-sys 0.38.2 until 2026-12-10 (personal-cfo-5vto5) and
# RUSTSEC-2026-0620 on curve25519-dalek 4.1.3 until 2027-01-15 (personal-cfo-7ie.23). Every report
# below carries the dalek finding too, so that exception is used and the SQLite cases keep testing
# the SQLite entry alone; the dalek cases follow.
SQLITE=RUSTSEC-2026-0459
DALEK=RUSTSEC-2026-0620
report "$WORK/sqlite.json" $SQLITE libsqlite3-sys 0.38.2 $DALEK curve25519-dalek 4.1.3
report "$WORK/sqlite-newer.json" $SQLITE libsqlite3-sys 0.39.0 $DALEK curve25519-dalek 4.1.3
report "$WORK/sqlite-other-crate.json" $SQLITE rusqlite 0.38.2 $DALEK curve25519-dalek 4.1.3
expect "the real list allows the SQLite finding in both lockfiles" 0 -- --json-file "$WORK/sqlite.json" --json-file "$WORK/sqlite.json" --today 2026-11-10
expect "the real list allows it on its last day" 0 -- --json-file "$WORK/sqlite.json" --json-file "$WORK/sqlite.json" --today 2026-12-10
expect "the real exception expires" 1 -- --json-file "$WORK/sqlite.json" --json-file "$WORK/sqlite.json" --today 2026-12-11
expect "a fixed libsqlite3-sys release is not excepted" 1 -- --json-file "$WORK/sqlite-newer.json" --json-file "$WORK/sqlite-newer.json" --today 2026-11-10
expect "the same advisory on another crate is not excepted" 1 -- --json-file "$WORK/sqlite-other-crate.json" --json-file "$WORK/sqlite-other-crate.json" --today 2026-11-10
expect "the real list does not allow the old webpki finding" 1 -- --json-file "$WORK/shim.json" --today 2026-11-10
expect "a clean report fails: the exceptions match nothing and must be removed" 1 -- --json-file "$WORK/clean.json" --json-file "$WORK/clean.json" --today 2026-11-10

# RUSTSEC-2026-0620 (personal-cfo-7ie.23): scripts/check-dalek-backend.py keeps it true while it stands.
report "$WORK/dalek.json" $SQLITE libsqlite3-sys 0.38.2 $DALEK curve25519-dalek 4.1.3
report "$WORK/dalek-patched-version.json" $SQLITE libsqlite3-sys 0.38.2 $DALEK curve25519-dalek 4.1.4
report "$WORK/dalek-other-crate.json" $SQLITE libsqlite3-sys 0.38.2 $DALEK curve25519-dalek-ng 4.1.3
expect "the real list allows the dalek finding in both lockfiles" 0 -- --json-file "$WORK/dalek.json" --json-file "$WORK/dalek.json" --today 2026-12-02
expect "once the SQLite exception has expired the run fails even though the dalek one still stands" 1 -- --json-file "$WORK/dalek.json" --json-file "$WORK/dalek.json" --today 2026-12-11
expect "a different curve25519-dalek version is not excepted" 1 -- --json-file "$WORK/dalek-patched-version.json" --today 2026-12-02
expect "the same advisory on another crate is not excepted (dalek)" 1 -- --json-file "$WORK/dalek-other-crate.json" --today 2026-12-02

CASES=$((CASES + 1))
python3 -I - "$SCRIPT" <<'PY' || { echo "    FAIL — the real exception is incomplete" >&2; exit 1; }
import importlib.util, sys
spec = importlib.util.spec_from_file_location("cargo_audit", sys.argv[1])
module = importlib.util.module_from_spec(spec)
spec.loader.exec_module(module)
by_id = {e["id"]: e for e in module.EXCEPTIONS}
assert sorted(by_id) == ["RUSTSEC-2026-0459", "RUSTSEC-2026-0620"], sorted(by_id)
entry = by_id["RUSTSEC-2026-0459"]
assert (entry["id"], entry["crate"], entry["version"]) == ("RUSTSEC-2026-0459", "libsqlite3-sys", "0.38.2"), entry
assert entry["expires"] == "2026-12-10" and entry["removed_by"] == "personal-cfo-5vto5", entry
assert "Yes, approve" in entry["decision"] and "2026-11-10" in entry["decision"], entry
assert entry["reason"].strip(), entry
entry = by_id["RUSTSEC-2026-0620"]
assert (entry["crate"], entry["version"]) == ("curve25519-dalek", "4.1.3"), entry
assert entry["expires"] == "2027-01-15" and entry["removed_by"] == "personal-cfo-7ie.22", entry
assert "planning's plan for the exception, approve until jan 15" in entry["decision"] and "2026-12-02" in entry["decision"], entry
assert "check-dalek-backend.py" in entry["reason"] and "nightly" in entry["reason"], entry
PY
echo "    ok   — the real exceptions carry their id, crate, version, expiry, bead, the owner's words and a reason"

CASES=$((CASES + 1))
if grep -q "RUSTSEC-2026-0381" "$REPO_ROOT/.github/workflows/ci.yml"; then
  echo "    FAIL — ci.yml must call the wrapper, not name the advisory itself" >&2; exit 1
fi
grep -q "scripts/cargo-audit.py" "$REPO_ROOT/.github/workflows/ci.yml" || { echo "    FAIL — ci.yml does not run scripts/cargo-audit.py" >&2; exit 1; }
echo "    ok   — ci.yml runs the wrapper"
echo "cargo-audit.test.sh: $CASES cases passed"
