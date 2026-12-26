#!/usr/bin/env bash
#
# The release cut `release-v0.4.2` gets the FULL technical gates (personal-cfo-md8h2.28):
# every pull request into it and every push to it runs everything, whatever paths changed,
# with the advisory scans forced on. main keeps its path filtering. The decision scripts are
# read out of the workflows and run for real. CI-safe: no network, no macOS needed.

# The `check && pass || fail` lines are if-then-else on purpose: pass() always returns 0.
# shellcheck disable=SC2015,SC2016
set -uo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd -P)"
CI="$REPO_ROOT/.github/workflows/ci.yml"
IOS="$REPO_ROOT/.github/workflows/ios-kernel.yml"
CUT=release-v0.4.2

TMP="$(cd "$(mktemp -d)" && pwd -P)"
trap 'cd /; find "$TMP" -depth -mindepth 1 \( -type f -o -type l \) -exec unlink {} \; 2>/dev/null; find "$TMP" -depth -type d -exec rmdir {} \; 2>/dev/null' EXIT

FAILURES=0
pass() { echo "    ok   — $*"; }
fail() { echo "    FAIL — $*" >&2; FAILURES=$((FAILURES + 1)); }

# run_block <file> <step name>: the step's `run: |` script.
run_block() {
  awk -v n="      - name: $2" '
    $0 == n { step = 1; next }
    step && /^      - / { exit }
    step && $0 == "        run: |" { body = 1; next }
    body && /^          / { print substr($0, 11); next }
    body && $0 == "" { print; next }
    body { exit }' "$1"
}
has_line() { grep -qxF -- "$2" "$1"; }

echo "[1] both workflows trigger on pull requests into and pushes to the cut"
has_line "$CI" "    branches: [main, $CUT]" && [ "$(grep -cxF "    branches: [main, $CUT]" "$CI")" = 2 ] \
  && pass "ci.yml: pull_request and push" || fail "ci.yml must list the cut for pull_request and push"
on_block="$(awk '/^on:/{f=1;next} f&&/^[a-z]/{exit} f' "$IOS")"
[[ "$on_block" == *"pull_request:"$'\n'"    branches: [main, $CUT]"* ]] && pass "iOS: pull_request" || fail "iOS pull_request must list the cut"
[[ "$on_block" == *"push:"$'\n'"    branches: [$CUT]"* ]] && pass "iOS: push to the cut only" || fail "iOS needs a push trigger for the cut"

echo "[2] no path filter can skip a step on the cut"
# Every filtered step must also run whenever the pull request base is not main (base_ref is
# empty outside pull requests), so a frontend-only or version-only diff skips nothing.
bad="$(grep -nE '^ +if: .*steps\.filter\.outputs\.code' "$CI" | grep -vF "steps.filter.outputs.code == 'true' || github.base_ref != 'main'")"
[ -z "$bad" ] && pass "every filtered step runs off main pull requests" || fail "steps a cut pull request would skip:"$'\n'"$bad"
[ "$(grep -cF "steps.filter.outputs.code == 'true' || github.base_ref != 'main'" "$CI")" -ge 30 ] \
  && pass "the filtered steps are still there" || fail "filtered steps went missing"
filters="$(grep -A2 -xF '        id: filter' "$CI" | grep -F 'if:')"
[ "$(grep -c . <<<"$filters")" = 5 ] && [ "$(grep -cxF "        if: github.base_ref == 'main'" <<<"$filters")" = 5 ] \
  && pass "the path filter runs for main pull requests only" || fail "path filters must run only when base_ref is main: $filters"

echo "[3] pushes to the cut keep one run per commit and are never cancelled"
grep -qF "github.ref == 'refs/heads/$CUT' && format('$CUT-{0}', github.sha)" "$CI" && pass "ci.yml keys cut pushes by SHA" || fail "ci.yml concurrency group"
has_line "$CI" "  cancel-in-progress: \${{ github.ref != 'refs/heads/main' && github.ref != 'refs/heads/$CUT' }}" \
  && pass "ci.yml never cancels main or the cut" || fail "ci.yml cancel-in-progress"
has_line "$IOS" "  group: ios-kernel-\${{ github.event_name }}-\${{ github.ref }}\${{ github.event_name == 'push' && format('-{0}', github.sha) || '' }}" \
  && pass "iOS keys pushes by SHA" || fail "iOS concurrency group"
has_line "$IOS" "  cancel-in-progress: \${{ github.event_name != 'push' }}" && pass "iOS never cancels a push" || fail "iOS cancel-in-progress"

# decide <file> <event> <private> <base_ref> <code_changed> <simulator_changed>: the outputs.
decide() {
  local out="$TMP/out"
  : >"$out"
  run_block "$1" "$STEP" | sed 's|\${{ github\.repository }}|o/r|g' >"$TMP/step.sh"
  [ -s "$TMP/step.sh" ] || { echo missing-step; return; }
  GITHUB_OUTPUT="$out" EVENT="$2" PRIVATE="$3" BASE_REF="$4" CODE_CHANGED="$5" SIMULATOR_CHANGED="$6" WANT_SIMULATOR="" \
    bash "$TMP/step.sh" >/dev/null 2>&1 || { echo error; return; }
  tr '\n' ' ' <"$out"
}
expect() {
  local want="$1" label="$2" got
  shift 2
  got="$(decide "$@")"
  [ "$got" = "$want" ] && pass "$label" || fail "$label (wanted '$want', got '$got')"
}

echo "[4] the desktop pool decision"
STEP="Decide whether the build runs"
expect "check=true " "cut pull request with no matching path builds" "$CI" pull_request false "$CUT" "" ""
expect "check=false " "main pull request with no matching path does not" "$CI" pull_request false main false ""
expect "check=true " "cut push builds" "$CI" push false "" "" ""
expect "check=false " "a private repository builds nothing" "$CI" pull_request true "$CUT" "" ""
grep -qxF '          BASE_REF: ${{ github.base_ref }}' "$CI" && pass "ci.yml passes the base ref" || fail "ci.yml must pass BASE_REF"

echo "[5] the iOS decision"
STEP="Decide which jobs run"
expect "check=true simulator=false " "cut push checks, no simulator" "$IOS" push false "" "" ""
expect "check=false simulator=false " "private push does nothing" "$IOS" push true "" "" ""
expect "check=true simulator=false " "cut pull request with no matching path checks" "$IOS" pull_request false "$CUT" false false
expect "check=true simulator=true " "cut pull request keeps the simulator trigger" "$IOS" pull_request false "$CUT" false true
expect "check=false simulator=false " "main pull request with no matching path does not" "$IOS" pull_request false main false false
grep -qxF '          BASE_REF: ${{ github.base_ref }}' "$IOS" && pass "iOS passes the base ref" || fail "iOS must pass BASE_REF"
grep -qxF '          base: ${{ github.base_ref }}' "$IOS" && pass "iOS compares with the pull request's base" || fail "iOS filter base"

echo "[5b] a missing or unknown input fails the gate instead of skipping the builds"
for STEP in "Decide whether the build runs" "Decide which jobs run"; do
  if [ "$STEP" = "Decide which jobs run" ]; then file="$IOS"; else file="$CI"; fi
  expect error "$STEP: missing event" "$file" "" false "$CUT" false false
  expect error "$STEP: unknown event" "$file" pull_request_target false "$CUT" false false
  expect error "$STEP: missing visibility on a pull request" "$file" pull_request "" "$CUT" false false
  expect error "$STEP: missing visibility on a push" "$file" push "" "" "" ""
  expect error "$STEP: unknown visibility in the merge queue" "$file" merge_group maybe "" "" ""
  expect error "$STEP: missing base ref on a pull request" "$file" pull_request false "" false false
done
STEP="Decide whether the build runs"
expect "check=true " "desktop: manual dispatch still builds" "$CI" workflow_dispatch "" "" "" ""
expect "check=true " "desktop: merge group still builds" "$CI" merge_group false "" "" ""
STEP="Decide which jobs run"
expect "check=true simulator=true " "iOS: manual dispatch still checks and simulates" "$IOS" workflow_dispatch "" "" "" ""
expect "check=true simulator=false " "iOS: merge group still checks" "$IOS" merge_group false "" "" ""
printf '#!/bin/sh\necho false\n' >"$TMP/gh"
chmod +x "$TMP/gh"
got="$(PATH="$TMP:$PATH" decide "$IOS" schedule "" "" "" "")"
[ "$got" = "check=false simulator=true " ] && pass "iOS: schedule still runs the simulator only" || fail "iOS schedule (got '$got')"

echo "[5c] a cut build cannot pass on two skipped pools"
for pair in "$CI|Decide whether the build runs" "$IOS|Decide which jobs run"; do
  STEP="${pair#*|}"
  for event in pull_request push; do
    base=""
    [ "$event" = pull_request ] && base="$CUT"
    got="$(decide "${pair%%|*}" "$event" false "$base" false false)"
    wanted="${got#check=}"
    wanted="${wanted%% *}"
    [ "$wanted" = true ] && ! bash "$REPO_ROOT/scripts/macos-pools-verdict.sh" success "$wanted" skipped skipped >/dev/null 2>&1 \
      && pass "$STEP, cut $event: two skips fail" || fail "$STEP, cut $event: two skips pass (wanted='$wanted')"
  done
done

echo "[6] the advisory scans are forced on for the cut"
mkdir -p "$TMP/bin" "$TMP/repo/scripts"
cp "$REPO_ROOT/scripts/advisory-scans-required.sh" "$REPO_ROOT/scripts/dependency-change-check.sh" "$TMP/repo/scripts/"
# A diff that touches no dependency (the frontend-only case).
printf '#!/bin/sh\necho apps/desktop/src/App.tsx\n' >"$TMP/bin/git"
chmod +x "$TMP/bin/git"
run_block "$CI" "Decide whether the advisory scans are required" >"$TMP/deps.sh"
advisory() { # <event> <base_ref> <merge group base ref> <ref>
  : >"$TMP/out"
  (cd "$TMP/repo" && PATH="$TMP/bin:$PATH" GITHUB_OUTPUT="$TMP/out" EVENT="$1" BASE_REF="$2" MG_BASE_REF="$3" REF="$4" \
    MG_BASE=b MG_HEAD=h bash "$TMP/deps.sh" >/dev/null 2>&1) || { echo error; return; }
  cat "$TMP/out"
}
[ "$(advisory pull_request "$CUT" "" refs/pull/1/merge)" = advisory=true ] && pass "cut pull request" || fail "cut pull request not forced"
[ "$(advisory merge_group "" "refs/heads/$CUT" refs/heads/gh-readonly-queue/x)" = advisory=true ] && pass "cut merge group" || fail "cut merge group not forced"
[ "$(advisory push "" "" "refs/heads/$CUT")" = advisory=true ] && pass "cut push" || fail "cut push not forced"
[ "$(advisory pull_request main "" refs/pull/1/merge)" = advisory=false ] && pass "main pull request unchanged" || fail "main pull request changed"
[ "$(advisory merge_group "" refs/heads/main refs/heads/gh-readonly-queue/x)" = advisory=false ] && pass "main merge group unchanged" || fail "main merge group changed"
for line in 'BASE_REF: ${{ github.base_ref }}' 'MG_BASE_REF: ${{ github.event.merge_group.base_ref }}' 'REF: ${{ github.ref }}'; do
  grep -qxF "          $line" "$CI" && pass "ci.yml passes ${line%%:*}" || fail "ci.yml must pass $line"
done

echo "[7] the Review gate is told the base and the event head"
RG="$REPO_ROOT/.github/workflows/review-gate.yml"
grep -qF 'BASE_REF: ${{ github.event.pull_request.base.ref }}' "$RG" && grep -qF 'EVENT_HEAD: ${{ github.event.pull_request.head.sha }}' "$RG" \
  && grep -qF -- '--base "$BASE_REF" --head "$EVENT_HEAD"' "$RG" && pass "review-gate.yml passes both" || fail "review-gate.yml must pass --base and --head"

[ "$FAILURES" -eq 0 ] && { echo "PASS — cut branch CI"; exit 0; }
echo "FAIL — $FAILURES failed assertions" >&2
exit 1
