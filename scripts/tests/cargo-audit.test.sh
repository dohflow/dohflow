#!/usr/bin/env bash
#
# Contract test for scripts/cargo-audit.py (personal-cfo-md8h2.13): a scoped, dated exception
# is matched by advisory + crate + version (never by id alone), expires, and cannot go stale
# (exercised with a fixture list; the real list is empty). No network; fixtures only.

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

# The mechanism is exercised with a fixture list holding the webpki entry that used to be on the
# real list. EXC is that fixture; the real (empty) list is checked further down.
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

# The real list is empty. RUSTSEC-2026-0459 on libsqlite3-sys 0.38.2 (personal-cfo-5vto5) and
# RUSTSEC-2026-0620 on curve25519-dalek 4.1.3 (personal-cfo-7ie.22) were allowed until their fixes
# landed; neither is allowed now, and a clean report passes (there is no exception left to go stale).
SQLITE=RUSTSEC-2026-0459
DALEK=RUSTSEC-2026-0620
report "$WORK/sqlite.json" $SQLITE libsqlite3-sys 0.38.2
report "$WORK/dalek.json" $DALEK curve25519-dalek 4.1.3
report "$WORK/dalek-patched-version.json" $DALEK curve25519-dalek 5.1.0
expect "the real list does not allow the old SQLite finding" 1 -- --json-file "$WORK/sqlite.json" --json-file "$WORK/sqlite.json" --today 2026-12-03
expect "the real list does not allow the old webpki finding" 1 -- --json-file "$WORK/shim.json" --today 2026-12-03
expect "the real list does not allow the old dalek finding" 1 -- --json-file "$WORK/dalek.json" --json-file "$WORK/dalek.json" --today 2026-12-03
expect "the real list does not allow the dalek finding on a patched version either" 1 -- --json-file "$WORK/dalek-patched-version.json" --today 2026-12-03
expect "a clean report passes: no exception is left to match nothing" 0 -- --json-file "$WORK/clean.json" --json-file "$WORK/clean.json" --today 2026-12-03

CASES=$((CASES + 1))
python3 -I - "$SCRIPT" <<'PY' || { echo "    FAIL — the real exception list is not empty" >&2; exit 1; }
import importlib.util, sys
# Loading the script by path would otherwise leave scripts/__pycache__ in the working tree.
sys.dont_write_bytecode = True
spec = importlib.util.spec_from_file_location("cargo_audit", sys.argv[1])
module = importlib.util.module_from_spec(spec)
spec.loader.exec_module(module)
assert module.EXCEPTIONS == [], module.EXCEPTIONS
PY
echo "    ok   — the real exception list is empty"

CASES=$((CASES + 1))
if grep -q "RUSTSEC-2026-0381" "$REPO_ROOT/.github/workflows/ci.yml"; then
  echo "    FAIL — ci.yml must call the wrapper, not name the advisory itself" >&2; exit 1
fi
grep -q "scripts/cargo-audit.py" "$REPO_ROOT/.github/workflows/ci.yml" || { echo "    FAIL — ci.yml does not run scripts/cargo-audit.py" >&2; exit 1; }
echo "    ok   — ci.yml runs the wrapper"
echo "cargo-audit.test.sh: $CASES cases passed"
