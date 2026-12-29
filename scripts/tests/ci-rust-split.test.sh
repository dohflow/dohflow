#!/usr/bin/env bash
#
# Contract test for the split Rust tests (personal-cfo-wtylc). The root workspace's tests run in
# two Linux jobs (`rust-rest`, `rust-db`) and the job `rust` owns the required name
# `Rust (workspace)`. These assertions pin that shape, run the verdict and the run-mode decision
# for every outcome, and run the feature-parity guard against a stubbed cargo. CI-safe: no
# network, no Rust toolchain.

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd -P)"
CI="$REPO_ROOT/.github/workflows/ci.yml"
VERDICT="$REPO_ROOT/scripts/ci-rust-verdict.sh"
PARITY="$REPO_ROOT/scripts/ci-rust-feature-parity.sh"

for file in "$CI" "$VERDICT" "$PARITY"; do
  [ -f "$file" ] || { echo "FAIL — missing file: $file" >&2; exit 1; }
done

CASES=0
ok() { CASES=$((CASES + 1)); echo "    ok   — $1"; }
bad() { echo "    FAIL — $1" >&2; exit 1; }
has() { grep -Fq -- "$2" <<<"$1"; }
require_in() { if has "$2" "$3"; then ok "$1"; else bad "$1 (missing: $3)"; fi; }
reject_in() { if has "$2" "$3"; then bad "$1 (found: $3)"; else ok "$1"; fi; }

# job_text <job id>: from its key to the next top-level job.
job_text() {
  awk -v key="  $1:" '$0 == key { on = 1; print; next } on && /^  [a-z0-9-]+:$/ { exit } on { print }' "$CI"
}
REST="$(job_text rust-rest)"
DB="$(job_text rust-db)"
RUST="$(job_text rust)"
[ -n "$REST" ] && [ -n "$DB" ] && [ -n "$RUST" ] || bad "the rust, rust-rest and rust-db jobs must all exist"
ok "the verdict job and both worker jobs exist"

# --- one required name, owned by the verdict job --------------------------------------
[ "$(grep -cF 'name: Rust (workspace)' "$CI")" -eq 1 ] && ok "the required name appears once" || bad "the required name must appear exactly once"
require_in "the verdict job carries the required name" "$RUST" "    name: Rust (workspace)"
require_in "the verdict job runs on Linux" "$RUST" "runs-on: ubuntu-24.04"
require_in "the verdict job is short" "$RUST" "timeout-minutes: 5"
require_in "the verdict job waits for both workers" "$RUST" "needs: [rust-rest, rust-db]"
require_in "the verdict job runs after a failed worker, inside the visibility and schedule guard" "$RUST" \
  "if: \${{ always() && (github.event_name == 'workflow_dispatch' || (github.event.repository.private == false && github.event_name != 'schedule')) }}"
require_in "the verdict job reads the rest result" "$RUST" 'REST_RESULT: ${{ needs.rust-rest.result }}'
require_in "the verdict job reads the db result" "$RUST" 'DB_RESULT: ${{ needs.rust-db.result }}'
require_in "the verdict job reads the rest mode" "$RUST" 'REST_MODE: ${{ needs.rust-rest.outputs.mode }}'
require_in "the verdict job reads the db mode" "$RUST" 'DB_MODE: ${{ needs.rust-db.outputs.mode }}'
require_in "the verdict job runs the verdict script" "$RUST" "run: bash scripts/ci-rust-verdict.sh verdict"
reject_in "the verdict job does not ignore a failure" "$RUST" "continue-on-error"

# --- the two workers --------------------------------------------------------------------
filter_of() { awk '/^          filters: \|$/ { on = 1; next } on && /^              - / { print; next } on && /^            code:$/ { next } on { exit }' <<<"$1"; }
WANT_PATHS="              - 'crates/**'
              - 'Cargo.toml'
              - 'Cargo.lock'
              - 'rust-toolchain.toml'
              - 'deny.toml'
              - '.github/workflows/ci.yml'"
for pair in "rest:$REST" "db:$DB"; do
  w="${pair%%:*}"
  text="${pair#*:}"
  require_in "$w runs on the pinned Linux image" "$text" "runs-on: ubuntu-24.04"
  require_in "$w keeps the 65-minute limit" "$text" "timeout-minutes: 65"
  require_in "$w keeps the visibility and schedule guard" "$text" \
    "    if: github.event_name == 'workflow_dispatch' || (github.event.repository.private == false && github.event_name != 'schedule')"
  reject_in "$w does not wait for another job" "$text" "    needs:"
  reject_in "$w does not ignore a failure" "$text" "continue-on-error"
  [ "$(filter_of "$text")" = "$WANT_PATHS" ] && ok "$w filters on the six Rust paths" || bad "$w path filter differs"
  for needle in "fetch-depth: 2" "run: rustup show" "run: bash scripts/ci-disk.sh free" "Swatinem/rust-cache@" \
    'echo "Bootstrap phase: no member crates yet' 'bash scripts/ci-rust-feature-parity.sh "${selection[@]}"' \
    'cargo test "${selection[@]}"' 'mode: ${{ steps.mode.outputs.mode }}' "id: tests" \
    'TESTS_OUTCOME: ${{ steps.tests.outcome }}' 'CODE_CHANGED: ${{ steps.filter.outputs.code }}' \
    "run: bash scripts/ci-rust-verdict.sh mode"; do
    require_in "$w has: $needle" "$text" "$needle"
  done
  last="$(grep '^      - ' <<<"$text" | tail -n 1)"
  [ "$last" = "      - name: Report the run mode" ] && ok "$w reports its mode as its last step" || bad "$w must report its mode last (got: $last)"
  reject_in "$w reports its mode only after every earlier step succeeded" "$(sed -n '/- name: Report the run mode/,$p' <<<"$text")" "if:"
done

selection_of() { sed -n 's/^      RUST_TEST_SELECTION: //p' <<<"$1"; }
[ "$(selection_of "$REST")" = "--workspace --exclude db-worker --exclude csv-importer" ] && ok "rest tests the workspace without the two crates" || bad "rest selection: $(selection_of "$REST")"
[ "$(selection_of "$DB")" = "-p db-worker -p csv-importer --features serde_json/raw_value" ] && ok "db tests exactly the two excluded crates, with the workspace's serde_json feature" || bad "db selection: $(selection_of "$DB")"

# --- every gate that was in the one job is still in rust-rest ----------------------------
for needle in "cargo fmt --all -- --check" "cargo clippy --workspace --all-targets -- -D warnings" \
  "- name: Disk after the Rust gates" "- name: Declared MSRV builds (root workspace)" \
  "- name: Forbid floating-point in money-critical crates" "- name: layer2.rs public API boundaries stay integer-cent" \
  "- name: Enforce pure-types crate boundaries" "- name: Read model is written only by the projection module" \
  "- name: Only db-worker may depend on rusqlite" "- name: Enforce connector-core compile barrier" \
  "- name: Forbid the connector mock in production dependencies" "- name: Connector registry review cadence (warning only)" \
  "- name: Enforce importer isolation boundaries" "- name: Disk at the end of the job"; do
  require_in "rest keeps: $needle" "$REST" "$needle"
done

# --- the run mode: emitted only for a state that is known ----------------------------------
# mode <wanted> <event> <code changed> <tests outcome>
mode() {
  local out got
  out="$(mktemp)"
  if EVENT="$2" CODE_CHANGED="$3" TESTS_OUTCOME="$4" GITHUB_OUTPUT="$out" bash "$VERDICT" mode >/dev/null 2>&1; then
    got="$(cat "$out")"
  else
    got=error
    [ ! -s "$out" ] || bad "a refused mode must not write an output"
  fi
  rm -f "$out"
  [ "$got" = "$1" ] && ok "mode event='$2' code='$3' tests='$4': $1" || bad "mode event='$2' code='$3' tests='$4' (wanted $1, got $got)"
}
mode mode=full push "" success
mode mode=full merge_group "" success
mode mode=full workflow_dispatch "" success
mode mode=full pull_request true success
mode mode=filtered pull_request false skipped
mode error pull_request "" skipped
mode error pull_request "" success
mode error pull_request maybe success
mode error pull_request true skipped
mode error pull_request true failure
mode error pull_request false success
mode error push "" skipped
mode error merge_group "" cancelled
mode error workflow_dispatch "" ""
mode error schedule "" success
mode error "" "" success

# --- the verdict: green only for two successes that agree with the event --------------------
# verdict <wanted exit> <event> <rest result> <db result> <rest mode> <db mode>
verdict() {
  local got=0
  EVENT="$2" REST_RESULT="$3" DB_RESULT="$4" REST_MODE="$5" DB_MODE="$6" bash "$VERDICT" verdict >/dev/null 2>&1 || got=1
  [ "$got" = "$1" ] && ok "verdict $2 $3/$4 $5/$6: exit $1" || bad "verdict $2 results $3/$4 modes $5/$6 (wanted exit $1, got $got)"
}
for event in push merge_group workflow_dispatch pull_request; do
  verdict 0 "$event" success success full full
done
verdict 0 pull_request success success filtered filtered
for event in push merge_group workflow_dispatch; do
  verdict 1 "$event" success success filtered filtered
done
for result in failure cancelled skipped ""; do
  verdict 1 push "$result" success full full
  verdict 1 push success "$result" full full
  verdict 1 pull_request "$result" "$result" filtered filtered
done
verdict 1 pull_request success success full filtered
verdict 1 pull_request success success filtered full
verdict 1 pull_request success success "" ""
verdict 1 push success success full ""
verdict 1 push success success "" full
verdict 1 pull_request success success partial partial
verdict 1 schedule success success full full
verdict 1 "" success success full full

# --- the feature-parity guard, against a stubbed cargo --------------------------------------
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
cat >"$TMP/cargo" <<'STUB'
#!/usr/bin/env bash
[ "$1" = tree ] || exit 9
case " $* " in
  *" -p "* | *" --exclude "*) file="$STUB_SELECTION" ;;
  *) file="$STUB_WORKSPACE" ;;
esac
[ -f "$file" ] || exit 101
cat "$file"
STUB
chmod +x "$TMP/cargo"
printf '%s\n' 'serde v1.0.0 derive,std' 'serde_json v1.0.1 raw_value,std' 'other v2.0.0 ' '' 'serde v1.0.0 derive,std (*)' >"$TMP/workspace"
# parity <wanted exit> <label> <selection rows...>
parity() {
  local want="$1" label="$2" got=0
  shift 2
  printf '%s\n' "$@" >"$TMP/selection"
  PATH="$TMP:$PATH" STUB_WORKSPACE="$TMP/workspace" STUB_SELECTION="$TMP/selection" bash "$PARITY" -p a >/dev/null 2>&1 || got=1
  [ "$got" = "$want" ] && ok "parity: $label" || bad "parity: $label (wanted exit $want, got $got)"
}
parity 0 "a subset with the workspace's features passes (repeats and blanks ignored)" 'serde v1.0.0 derive,std' 'serde_json v1.0.1 raw_value,std (*)' ''
parity 1 "a lost feature fails" 'serde v1.0.0 derive,std' 'serde_json v1.0.1 std'
parity 1 "an added feature fails" 'serde v1.0.0 alloc,derive,std'
parity 1 "a package the workspace does not resolve fails" 'serde v1.0.0 derive,std' 'extra v0.1.0 '
parity 1 "another version fails" 'serde v1.0.9 derive,std'
parity 1 "an empty selection fails" ''
# A package the workspace builds twice (host and target) must be built the same two ways.
printf '%s\n' 'serde v1.0.0 derive,std' 'serde v1.0.0 std' >"$TMP/workspace"
parity 1 "one of a package's two workspace variants missing fails" 'serde v1.0.0 std'
parity 0 "both variants present passes" 'serde v1.0.0 std' 'serde v1.0.0 derive,std'
rm "$TMP/workspace"
parity 1 "a failing cargo tree fails" 'serde v1.0.0 std'
got=0
PATH="$TMP:$PATH" bash "$PARITY" >/dev/null 2>&1 || got=1
[ "$got" = 1 ] && ok "parity: no selection is refused" || bad "parity: no selection must be refused"

echo "PASS — $CASES split Rust test contract assertions, 0 failures"
