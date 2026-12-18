#!/usr/bin/env bash
#
# Tests for scripts/dev-hygiene.sh (personal-cfo-0rein.6).
#
# CI-safe: builds throwaway git repositories in a temp directory, puts a stub
# `cargo` on PATH that only records its arguments, and never touches a real
# worktree, branch or cargo target. No network, no bead database.
#
# (personal-cfo-0rein.12 adds a fixture scratch tree below: two DohFlow slugs and a
# foreign project, registered and unregistered checkouts, target dirs, a stub gh
# that answers merged / closed / open / unknown, and a running build.)
#
# The properties under test are the safety ones the script promises:
#   - the default (report) mode changes nothing and never runs cargo;
#   - --clean refuses a worktree with uncommitted changes, with unpushed
#     commits, with a running cargo process, that is recently active, or that it
#     is run from;
#   - --clean cleans a clean, pushed, idle worktree, with an explicit
#     --target-dir, and prunes a registration whose directory is gone;
#   - --clean without --yes and without a terminal does nothing;
#   - the script contains no `rm`, `unlink` of a user path, or `find -delete`.

# The `check && pass "…" || fail "…"` lines below are if-then-else on purpose:
# pass() always returns 0, so fail() runs only when the check failed.
# shellcheck disable=SC2015
set -uo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd -P)"
SCRIPT="$REPO_ROOT/scripts/dev-hygiene.sh"
[ -x "$SCRIPT" ] || { echo "missing or not executable: $SCRIPT" >&2; exit 1; }

TMP="$(cd "$(mktemp -d)" && pwd -P)"   # physical path: git and lsof report it
trap 'cd /; unlink "$TMP/.done" 2>/dev/null; chmod -R u+w "$TMP" 2>/dev/null; find "$TMP" -depth -mindepth 1 \( -type f -o -type l \) -exec unlink {} \; 2>/dev/null; find "$TMP" -depth -type d -exec rmdir {} \; 2>/dev/null' EXIT

FAILURES=0
CASES=0
pass() { echo "    ok   — $*"; }
fail() { echo "    FAIL — $*" >&2; FAILURES=$((FAILURES + 1)); }
case_start() { CASES=$((CASES + 1)); echo; echo "[$CASES] $* (${SECONDS}s elapsed)"; }

export GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@example.test
export GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@example.test
export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_SYSTEM=/dev/null
export HOME="$TMP/home"; mkdir -p "$HOME"   # the default named scratch root must never be the real one

# --- a stub cargo that only records what it was asked to do ----------------
BIN="$TMP/bin"; mkdir -p "$BIN"
CALLS="$TMP/cargo-calls"; : > "$CALLS"
cat > "$BIN/cargo" <<STUB
#!/usr/bin/env bash
printf '%s\n' "\$*" >> "$CALLS"
STUB
chmod +x "$BIN/cargo"
# --- a stub gh that answers from canned files and records every call ---------
# gh pr list ... --head BRANCH    -> $GHDATA/pr-BRANCH   (tab-separated: number, STATE, head sha)
# gh api repos/O/R/commits/SHA/pulls -> $GHDATA/api-SHA (number, state, merged_at, merge_commit_sha)
# A data file holding the single word FAIL makes the call exit 1 (no network).
# A missing file prints nothing: no pull request.
GHDATA="$TMP/ghdata"; mkdir -p "$GHDATA"
GHCALLS="$TMP/gh-calls"; : > "$GHCALLS"
cat > "$BIN/gh" <<STUB
#!/usr/bin/env bash
printf '%s\n' "\$*" >> "$GHCALLS"
key=""
if [ "\$1" = pr ] && [ "\$2" = list ]; then
  shift 2
  while [ \$# -gt 0 ]; do [ "\$1" = --head ] && key="pr-\$2"; shift; done
elif [ "\$1" = api ]; then
  sha="\${2#repos/*/*/commits/}"; key="api-\${sha%/pulls}"
fi
[ -n "\$key" ] && [ -f "$GHDATA/\$key" ] || exit 0
if [ "\$(cat "$GHDATA/\$key")" = FAIL ]; then exit 1; fi
cat "$GHDATA/\$key"
STUB
chmod +x "$BIN/gh"
# --- a stub df that can report a nearly full disk (HYGTEST_LOW_DISK=1) -------
REALDF="$(command -v df)"
cat > "$BIN/df" <<STUB
#!/usr/bin/env bash
case "\${HYGTEST_LOW_DISK:-}" in
  1) printf 'Filesystem 1024-blocks Used Available Capacity Mounted on\nx 1000000 950000 50000 95%% /\n' ;;
  0) printf 'Filesystem 1024-blocks Used Available Capacity Mounted on\nx 1000000 200000 800000 20%% /\n' ;;
  *) exec "$REALDF" "\$@" ;;
esac
STUB
chmod +x "$BIN/df"
export PATH="$BIN:$PATH"
export HYGTEST_LOW_DISK=0   # the real disk may be full; the cases that need a low disk say so

# --- a repository with an origin and several worktrees ---------------------
ORIGIN="$TMP/origin.git"
MAIN="$TMP/main"
git init -q --bare "$ORIGIN"
git init -q -b main "$MAIN"
(
  cd "$MAIN" || exit 1
  printf 'target/\n.claude/worktrees/\n' > .gitignore
  printf '[package]\nname = "x"\nversion = "0.0.0"\n' > Cargo.toml
  git add -A && git commit -q -m init
  git remote add origin "$ORIGIN"
  git push -q -u origin main
)

make_wt() {
  # make_wt NAME: a pushed branch checked out in its own worktree, with a fake
  # cargo target dir whose timestamps are 2020 (idle).
  local name="$1" wt="$TMP/wt-$1"
  git -C "$MAIN" worktree add -q -b "br-$name" "$wt" main
  git -C "$wt" push -q -u origin "br-$name" 2>/dev/null
  mkdir -p "$wt/target/debug/deps"
  : > "$wt/target/CACHEDIR.TAG"
  : > "$wt/target/debug/deps/lib.rlib"
  age_wt "$wt" 202001010000
}

age_wt() {
  # age_wt WT STAMP: set every timestamp the script looks at to STAMP.
  local wt="$1" stamp="$2" gitdir
  gitdir="$(git -C "$wt" rev-parse --absolute-git-dir)"
  touch -t "$stamp" "$gitdir/index" "$gitdir/HEAD" "$gitdir/logs/HEAD" 2>/dev/null
  find "$wt/target" -exec touch -t "$stamp" {} \; 2>/dev/null
}

make_wt idle
make_wt dirty
make_wt unpushed
make_wt fresh
make_wt busy
make_wt gone
make_wt outer
# nested: a linked worktree INSIDE the eligible outer one (as .claude/worktrees
# are inside the primary checkout), dirty, with a cargo target of its own
NESTED="$TMP/wt-outer/.claude/worktrees/n1"
mkdir -p "$TMP/wt-outer/.claude/worktrees"
git -C "$MAIN" worktree add -q -b br-n1 "$NESTED" main
mkdir -p "$NESTED/target/debug/deps"
: > "$NESTED/target/CACHEDIR.TAG"
: > "$NESTED/target/debug/deps/lib.rlib"
printf 'edit\n' >> "$NESTED/Cargo.toml"
age_wt "$NESTED" 202001010000
age_wt "$TMP/wt-outer" 202001010000

# dirty: an uncommitted edit (made, then everything re-aged so only the dirty
# check can refuse it)
printf 'edit\n' >> "$TMP/wt-dirty/Cargo.toml"
age_wt "$TMP/wt-dirty" 202001010000
# unpushed: a commit that is on no remote
( cd "$TMP/wt-unpushed" && printf 'x\n' > new.txt && git add new.txt && git commit -q -m local-only )
age_wt "$TMP/wt-unpushed" 202001010000
# fresh: target dir touched now (recent activity)
touch "$TMP/wt-fresh/target/debug/deps/lib.rlib" "$TMP/wt-fresh/target/debug/deps"
# busy: a process named cargo whose cwd is inside the worktree. The script is told to treat the
# name "hygtest-cargo" as "a build is running". Two ways to make a process with that name:
#  1. a symlink to sleep with a unique name (a copied binary would be killed by macOS signing).
#     This fails where `sleep` is a multicall binary that dispatches on argv[0] (the Rust
#     uutils coreutils of Ubuntu 26.04): `hygtest-cargo` is then an unknown applet and exits.
#  2. a tiny shell script of that name that runs sleep as a child. On Linux a script's process
#     name is the script's file name, so `pgrep -x hygtest-cargo` finds it.
# The test tries 1, checks that the process really appears under that name, and falls back to 2.
# HYGTEST_FORCE_SCRIPT=1 forces 2 (Linux only: macOS names a script's process after its
# interpreter, so the fallback is never needed or usable there).
mkdir -p "$TMP/busybin"
export DEV_HYGIENE_PROCESS_NAMES="hygtest-cargo"
start_busy() {
  ( cd "$TMP/wt-busy" && exec "$TMP/busybin/hygtest-cargo" 120 ) >/dev/null 2>&1 </dev/null &
  BUSY_PID=$!
  sleep 1
}
stop_busy() { pkill -P "$BUSY_PID" 2>/dev/null; kill "$BUSY_PID" 2>/dev/null; wait "$BUSY_PID" 2>/dev/null; }
BUSY_PID=""
if [ "${HYGTEST_FORCE_SCRIPT:-0}" != 1 ]; then
  ln -s "$(command -v sleep)" "$TMP/busybin/hygtest-cargo"
  start_busy
  if ! pgrep -x hygtest-cargo >/dev/null 2>&1; then
    stop_busy
    unlink "$TMP/busybin/hygtest-cargo"
  fi
fi
if [ ! -e "$TMP/busybin/hygtest-cargo" ]; then
  # shellcheck disable=SC2016  # the script's own $1, not ours
  printf '#!/bin/sh\nsleep "$1"\n' > "$TMP/busybin/hygtest-cargo"
  chmod +x "$TMP/busybin/hygtest-cargo"
  start_busy
fi
if ! pgrep -x hygtest-cargo >/dev/null 2>&1; then
  echo "    FAIL — test setup: no process named hygtest-cargo is running (the busy-worktree cases cannot be tested here)" >&2
  exit 1
fi
# gone: registered, directory removed behind git's back
GONE_DIR="$TMP/wt-gone"
find "$GONE_DIR" -depth \( -type f -o -type l \) -exec unlink {} \; 2>/dev/null
find "$GONE_DIR" -depth -type d -exec rmdir {} \; 2>/dev/null

# shellcheck disable=SC2329  # invoked by the EXIT trap below
cleanup_busy() { stop_busy; }
trap 'cleanup_busy; cd /; chmod -R u+w "$TMP" 2>/dev/null; find "$TMP" -depth -mindepth 1 \( -type f -o -type l \) -exec unlink {} \; 2>/dev/null; find "$TMP" -depth -type d -exec rmdir {} \; 2>/dev/null' EXIT

run() { ( cd "$TMP" && "$SCRIPT" --repo "$MAIN" --scratch-dir "$TMP/no-scratch" "$@" ); }

snapshot() {
  # A fingerprint of everything --report must not change.
  {
    git -C "$MAIN" worktree list --porcelain
    find "$TMP" -path "$TMP/bin" -prune -o -path "$TMP/origin.git" -prune -o -type f -print 2>/dev/null | sort
    git -C "$MAIN" for-each-ref
  } | cksum
}

# ---------------------------------------------------------------------------
case_start "the default mode is a read-only report"
before="$(snapshot)"
out="$(run 2>&1)"; rc=$?
after="$(snapshot)"
[ "$rc" = 0 ] && pass "exits 0" || fail "exit status $rc"
[ "$before" = "$after" ] && pass "changes nothing (worktrees, files, refs identical)" || fail "report changed something"
[ ! -s "$CALLS" ] && pass "never ran cargo" || fail "report ran cargo: $(cat "$CALLS")"
grep -q "Nothing was changed" <<<"$out" && pass "says nothing was changed" || fail "missing the read-only line"
grep -q "wt-idle" <<<"$out" && pass "lists the worktrees" || fail "idle worktree not listed"
grep -q "UNCOMMITTED CHANGES" <<<"$out" && pass "flags the dirty worktree" || fail "dirty worktree not flagged"
grep -q "1 commit(s) on no remote" <<<"$out" && pass "flags the unpushed commit" || fail "unpushed commit not flagged"
grep -q "directory is gone" <<<"$out" && pass "flags the registration whose directory is gone" || fail "missing-directory registration not flagged"
grep -q "Disk:" <<<"$out" && pass "reports disk space" || fail "no disk line"

case_start "--json is valid JSON and agrees with the text report"
if command -v jq >/dev/null 2>&1; then
  json="$(run --json 2>&1)"
  if printf '%s' "$json" | jq -e . >/dev/null 2>&1; then
    pass "valid JSON"
  else
    fail "invalid JSON: $json"
  fi
  [ "$(printf '%s' "$json" | jq -r '[.worktrees[] | select(.path|endswith("wt-idle")) | .clean_eligible] | first')" = "true" ] && pass "idle worktree is eligible" || fail "idle worktree not eligible in JSON"
  [ "$(printf '%s' "$json" | jq -r '[.worktrees[] | select(.path|endswith("wt-dirty")) | .dirty] | first')" = "true" ] && pass "dirty worktree is dirty in JSON" || fail "dirty flag wrong in JSON"
  [ "$(printf '%s' "$json" | jq -r '[.worktrees[] | select(.path|endswith("wt-unpushed")) | .unpushed_commits] | first')" = "1" ] && pass "unpushed count is 1 in JSON" || fail "unpushed count wrong in JSON"
  [ "$(printf '%s' "$json" | jq -r '[.worktrees[] | select(.path|endswith("wt-gone")) | .directory_missing] | first')" = "true" ] && pass "gone directory flagged in JSON" || fail "directory_missing wrong in JSON"
else
  echo "    skip — jq not installed"
fi

case_start "--clean refuses every unsafe worktree and cleans only the safe one"
: > "$CALLS"
out="$(run --clean --yes 2>&1)"; rc=$?
[ "$rc" = 0 ] && pass "exits 0" || fail "exit status $rc: $out"
n="$(wc -l < "$CALLS" | tr -d ' ')"
[ "$n" = 2 ] && pass "ran cargo clean exactly twice (the idle and the outer worktree)" || fail "ran cargo $n times: $(cat "$CALLS")"
grep -q -- "--target-dir $TMP/wt-outer/target" "$CALLS" && pass "cleaned the outer worktree's own target" || fail "outer worktree not cleaned: $(cat "$CALLS")"
if grep -q "worktrees/n1" "$CALLS"; then fail "cleaned the DIRTY nested worktree's target through its outer worktree: $(cat "$CALLS")"; else pass "did not descend into the nested worktree"; fi
grep -q "worktrees/n1.*uncommitted changes" <<<"$out" && pass "the plan skips the dirty nested worktree" || fail "nested worktree not shown as skipped: $out"
grep -q -- "--target-dir $TMP/wt-idle/target" "$CALLS" && pass "cleaned the idle worktree, with an explicit --target-dir" || fail "wrong or no clean: $(cat "$CALLS")"
grep -q -- "--manifest-path $TMP/wt-idle/Cargo.toml" "$CALLS" && pass "passed the manifest beside the target dir" || fail "no --manifest-path"
grep -q "wt-dirty.*uncommitted changes" <<<"$out" && pass "refused the dirty worktree" || fail "dirty worktree not refused: $out"
grep -q "wt-unpushed.*no remote" <<<"$out" && pass "refused the unpushed worktree" || fail "unpushed worktree not refused"
grep -q "wt-fresh.*active" <<<"$out" && pass "skipped the recently active worktree" || fail "fresh worktree not skipped"
grep -q "wt-busy.*cargo/rustc process" <<<"$out" && pass "skipped the worktree with a running cargo process" || fail "busy worktree not skipped"
grep -q "pruned\|Removing" <<<"$out" && pass "pruned the registration whose directory is gone" || fail "gone registration not pruned"
grep -q "wt-gone" <<<"$(git -C "$MAIN" worktree list --porcelain)" && fail "wt-gone is still registered" || pass "wt-gone is no longer registered"

case_start "--clean removes no worktree, branch or file of the user"
for name in idle dirty unpushed fresh busy; do
  [ -d "$TMP/wt-$name" ] && pass "wt-$name directory still exists" || fail "wt-$name directory was removed"
done
for name in idle dirty unpushed fresh busy gone; do
  git -C "$MAIN" rev-parse --verify -q "refs/heads/br-$name" >/dev/null && pass "branch br-$name still exists" || fail "branch br-$name was removed"
done
[ -f "$TMP/wt-dirty/Cargo.toml" ] && grep -q edit "$TMP/wt-dirty/Cargo.toml" && pass "the uncommitted edit is intact" || fail "uncommitted edit was lost"
grep -q local-only <<<"$(git -C "$TMP/wt-unpushed" log --oneline -1)" && pass "the unpushed commit is intact" || fail "unpushed commit lost"

case_start "--clean never touches the worktree it is run from"
: > "$CALLS"
out="$( cd "$TMP/wt-idle" && "$SCRIPT" --repo "$MAIN" --scratch-dir "$TMP/no-scratch" --clean --yes 2>&1 )"
if grep -q -- "--target-dir $TMP/wt-idle/target" "$CALLS"; then fail "cleaned the worktree it was run from"; else pass "did not clean its own worktree"; fi
grep -q "wt-idle.*runs from" <<<"$out" && pass "said why" || fail "no explanation for skipping the current worktree"

case_start "--clean needs a terminal or --yes"
: > "$CALLS"
out="$(run --clean </dev/null 2>&1)"; rc=$?
[ "$rc" != 0 ] && pass "exits non-zero without --yes and without a terminal" || fail "exit status $rc"
[ ! -s "$CALLS" ] && pass "ran nothing" || fail "ran cargo without confirmation: $(cat "$CALLS")"

case_start "options are validated"
run --idle-days abc >/dev/null 2>&1 && fail "accepted --idle-days abc" || pass "rejects a non-numeric --idle-days"
run --yes >/dev/null 2>&1 && fail "accepted --yes without --clean" || pass "rejects --yes without --clean"
run --clean --json >/dev/null 2>&1 && fail "accepted --clean --json" || pass "rejects --clean with --json"
run --bogus >/dev/null 2>&1 && fail "accepted an unknown option" || pass "rejects an unknown option"

case_start "--clean re-inspects right before cleaning (the prompt can wait)"
HOOK="$TMP/hook.sh"
printf '#!/bin/sh\nprintf "late edit\\n" >> "%s/Cargo.toml"\n' "$TMP/wt-idle" > "$HOOK"
chmod +x "$HOOK"
: > "$CALLS"
out="$(DEV_HYGIENE_TESTING=1 DEV_HYGIENE_AFTER_CONFIRM_HOOK="$HOOK" run --clean --yes 2>&1)"
if grep -q -- "--target-dir $TMP/wt-idle/target" "$CALLS"; then fail "cleaned a worktree that became dirty after the plan: $(cat "$CALLS")"; else pass "did not clean the worktree that became dirty after the plan"; fi
grep -q "wt-idle — changed since the plan" <<<"$out" && pass "said it changed since the plan" || fail "no 'changed since the plan' message: $out"
grep -q -- "--target-dir $TMP/wt-outer/target" "$CALLS" && pass "still cleaned the unchanged outer worktree" || fail "outer worktree not cleaned"

case_start "a long idle threshold cleans nothing"
: > "$CALLS"
out="$(run --clean --yes --idle-days 100000 2>&1)"
[ ! -s "$CALLS" ] && pass "ran no cargo clean" || fail "cleaned despite a huge threshold: $(cat "$CALLS")"

# ===========================================================================
# Every workspace counted, the cap, --cap-check and the snapshot line
# (personal-cfo-0rein.13)
# ===========================================================================
# wt-two has the two cargo workspaces the real repository has: the root one and
# apps/desktop/src-tauri (four levels down). Its files have known, different sizes.
TWO="$TMP/wt-two"
git -C "$MAIN" worktree add -q -b br-two "$TWO" main
git -C "$TWO" push -q -u origin br-two 2>/dev/null
mkdir -p "$TWO/target/debug" "$TWO/apps/desktop/src-tauri/target/debug/deps"
: > "$TWO/target/CACHEDIR.TAG"; : > "$TWO/apps/desktop/src-tauri/target/CACHEDIR.TAG"
head -c 300000 /dev/zero > "$TWO/target/debug/a.bin"
head -c 900000 /dev/zero > "$TWO/apps/desktop/src-tauri/target/debug/deps/b.bin"
# some bytes in the two worktrees the cap-check cases run from, so the cap can sit below them
head -c 100000 /dev/zero > "$TMP/wt-idle/target/debug/deps/big.bin"
head -c 100000 /dev/zero > "$TMP/wt-busy/target/debug/deps/big.bin"
K_ROOT="$(du -sk "$TWO/target" | awk '{print $1}')"
K_DESK="$(du -sk "$TWO/apps/desktop/src-tauri/target" | awk '{print $1}')"
K_SUM=$((K_ROOT + K_DESK))
two_block() { awk '/^  \/.*wt-two$/ { f = 1; print; next } f && /^$/ { exit } f'; }

case_start "the report lists every cargo workspace of a worktree separately, with the worktree total"
out="$(run 2>&1)"
blk="$(two_block <<<"$out")"
grep -q "in 2 cargo target dir(s), every workspace counted" <<<"$blk" && pass "the text row says two target dirs" || fail "target count missing: $blk"
grep -q "^ *[0-9.]* [KMG]iB  target$" <<<"$blk" && pass "lists the root target" || fail "root target not listed: $blk"
grep -q "^ *[0-9.]* [KMG]iB  apps/desktop/src-tauri/target$" <<<"$blk" && pass "lists apps/desktop/src-tauri/target, four levels down" || fail "desktop target not listed: $blk"
if command -v jq >/dev/null 2>&1; then
  json="$(run --json 2>&1)"
  tw() { printf '%s' "$json" | jq -r "[.worktrees[] | select(.path|endswith(\"wt-two\"))] | first | $1"; }
  [ "$(tw '.targets | length')" = 2 ] && pass "JSON carries two targets" || fail "JSON targets: $(tw '.targets')"
  [ "$(tw '[.targets[] | select(.path|endswith("/wt-two/target")) | .kib] | first')" = "$K_ROOT" ] && pass "the root target's size is its own du" || fail "root size wrong"
  [ "$(tw '[.targets[] | select(.path|endswith("src-tauri/target")) | .kib] | first')" = "$K_DESK" ] && pass "the desktop target's size is its own du" || fail "desktop size wrong"
  [ "$(tw '.target_kib')" = "$K_SUM" ] && pass "the worktree total is the sum of both" || fail "total $(tw '.target_kib') is not $K_SUM"
  [ "$(tw '.target_dirs | length')" = 2 ] && pass "target_dirs still lists both" || fail "target_dirs wrong"
  [ "$(printf '%s' "$json" | jq -r '.disk.percent_free != null')" = true ] && pass "the existing disk member is intact" || fail "disk member lost"
else
  echo "    skip — jq not installed"
fi

case_start "the report flags a worktree over the cap: at, below and above"
nover() { grep -c "OVER THE CAP" <<<"$1"; }
out="$(run 2>&1)"
[ "$(nover "$out")" = 0 ] && pass "no worktree is over the default cap" || fail "default cap flagged something: $out"
out="$(DEV_HYGIENE_TESTING=1 DEV_HYGIENE_CAP_KIB=$((K_SUM + 1)) run 2>&1)"
[ "$(nover "$out")" = 0 ] && pass "one KiB under the cap: not flagged" || fail "flagged under the cap"
out="$(DEV_HYGIENE_TESTING=1 DEV_HYGIENE_CAP_KIB="$K_SUM" run 2>&1)"
[ "$(nover "$out")" = 0 ] && pass "exactly at the cap: not flagged" || fail "flagged at the cap"
out="$(DEV_HYGIENE_TESTING=1 DEV_HYGIENE_CAP_KIB=$((K_SUM - 1)) run 2>&1)"
[ "$(nover "$out")" = 1 ] && pass "one KiB over the cap: exactly one worktree flagged" || fail "wrong number flagged: $(nover "$out")"
blk="$(two_block <<<"$out")"
grep -q "OVER THE CAP" <<<"$blk" && pass "and it is wt-two" || fail "wrong worktree flagged: $blk"
grep -q "OVER THE CAP: .* against" <<<"$blk" && grep -q -- "--cap-check" <<<"$blk" && grep -q "cargo clean" <<<"$blk" && pass "the flag shows the size and names the action the role rules name" || fail "flag text: $blk"
if command -v jq >/dev/null 2>&1; then
  json="$(DEV_HYGIENE_TESTING=1 DEV_HYGIENE_CAP_KIB=$((K_SUM - 1)) run --json 2>&1)"
  [ "$(printf '%s' "$json" | jq -r '[.worktrees[] | select(.over_cap)] | length')" = 1 ] && pass "JSON: one worktree over_cap" || fail "over_cap in JSON wrong"
  json="$(DEV_HYGIENE_TESTING=1 DEV_HYGIENE_CAP_KIB="$K_SUM" run --json 2>&1)"
  [ "$(printf '%s' "$json" | jq -r '[.worktrees[] | select(.over_cap)] | length')" = 0 ] && pass "JSON: none over_cap at the cap" || fail "over_cap at the cap"
  json="$(run --target-cap-gib 3 --json 2>&1)"
  [ "$(printf '%s' "$json" | jq -r '.target_cap_kib')" = 3145728 ] && pass "--target-cap-gib 3 is 3145728 KiB" || fail "cap conversion wrong: $(printf '%s' "$json" | jq -r '.target_cap_kib')"
  json="$(run --json 2>&1)"
  [ "$(printf '%s' "$json" | jq -r '.target_cap_kib')" = 16777216 ] && pass "the default cap is 16 GiB" || fail "default cap: $(printf '%s' "$json" | jq -r '.target_cap_kib')"
fi
for bad in 0 abc "" 007 -3 1.5 1048577 99999999999999999999; do
  run --target-cap-gib "$bad" >/dev/null 2>&1; rc=$?
  [ "$rc" = 64 ] && pass "--target-cap-gib '$bad' is a usage error (64)" || fail "--target-cap-gib '$bad' gave $rc"
done

if command -v jq >/dev/null 2>&1; then
  json="$(run --target-cap-gib 1048576 --json 2>&1)"
  [ "$(printf '%s' "$json" | jq -r '.target_cap_kib')" = 1099511627776 ] && pass "the largest accepted cap (1 PiB) converts without overflow" || fail "largest cap: $(printf '%s' "$json" | head -c 200)"
fi

case_start "--cap-check: the worktree it is run from, exit 0 under the cap, 1 over and quiet, 2 over and busy"
cc() {
  # cc DIR [ENV=VAL...]: run --cap-check from DIR; sets CC_OUT and CC_RC.
  local d="$1"; shift
  CC_OUT="$( cd "$d" && env DEV_HYGIENE_TESTING=1 "$@" "$SCRIPT" --cap-check 2>&1 )"; CC_RC=$?
}
mkdir -p "$TMP/lsofstub"
printf '#!/usr/bin/env bash\nexit 1\n' > "$TMP/lsofstub/lsof"
chmod +x "$TMP/lsofstub/lsof"
: > "$CALLS"; before="$(snapshot)"
cc "$TWO"
[ "$CC_RC" = 0 ] && pass "under the cap: exit 0" || fail "under the cap: exit $CC_RC: $CC_OUT"
grep -q "[KMG]iB  target$" <<<"$CC_OUT" && grep -q "[KMG]iB  apps/desktop/src-tauri/target$" <<<"$CC_OUT" && pass "lists each target dir with its size" || fail "targets not listed: $CC_OUT"
grep -q "total .* against the cap of 16.0 GiB" <<<"$CC_OUT" && pass "shows the total against the cap" || fail "no total line: $CC_OUT"
grep -q "none running" <<<"$CC_OUT" && pass "says no cargo/rustc is running" || fail "process line missing"
if grep -q "wt-idle\|wt-busy" <<<"$CC_OUT"; then fail "mentioned another worktree"; else pass "mentions no other worktree"; fi
cc "$TWO" DEV_HYGIENE_CAP_KIB="$K_SUM"
[ "$CC_RC" = 0 ] && pass "exactly at the cap: exit 0" || fail "at the cap: exit $CC_RC"
cc "$TWO" DEV_HYGIENE_CAP_KIB=$((K_SUM - 1))
[ "$CC_RC" = 1 ] && pass "one KiB over and quiet: exit 1" || fail "over and quiet: exit $CC_RC: $CC_OUT"
grep -q "OVER THE CAP, and quiet" <<<"$CC_OUT" && grep -q "cargo clean --manifest-path .*--target-dir .*/wt-two/target" <<<"$CC_OUT" && pass "names the cargo clean for each of its own target dirs" || fail "no action shown: $CC_OUT"
grep -q "src-tauri/Cargo.toml.*src-tauri/target" <<<"$CC_OUT" && pass "including the desktop workspace's" || fail "desktop clean command missing"
cc "$TMP/wt-idle" DEV_HYGIENE_CAP_KIB=1
[ "$CC_RC" = 1 ] && pass "another worktree, over and quiet: exit 1" || fail "wt-idle: exit $CC_RC: $CC_OUT"
cc "$TMP/wt-busy" DEV_HYGIENE_CAP_KIB=1
[ "$CC_RC" = 2 ] && pass "over with a cargo process running in it: exit 2" || fail "busy: exit $CC_RC: $CC_OUT"
grep -q "a build is running: do not clean" <<<"$CC_OUT" && pass "says not to clean while a build runs" || fail "no busy message: $CC_OUT"
if grep -q "cargo clean --manifest-path" <<<"$CC_OUT"; then fail "offered a clean while busy"; else pass "offers no clean while busy"; fi
cc "$TMP/wt-busy"
[ "$CC_RC" = 0 ] && pass "busy but under the cap: exit 0" || fail "busy under the cap: exit $CC_RC"
# A cargo process is running somewhere but where it works cannot be read (an lsof
# that prints nothing): nothing can be ruled out, so over the cap that is busy, never
# permission to clean.
cc "$TWO" PATH="$TMP/lsofstub:$PATH" DEV_HYGIENE_CAP_KIB=1
[ "$CC_RC" = 2 ] && pass "over the cap with an unreadable process list: exit 2" || fail "unreadable process list: exit $CC_RC: $CC_OUT"
grep -q "a build is running: do not clean" <<<"$CC_OUT" && pass "says not to clean when a build cannot be ruled out" || fail "no busy message: $CC_OUT"
if grep -q "cargo clean --manifest-path" <<<"$CC_OUT"; then fail "offered a clean with an unreadable process list"; else pass "offers no clean with an unreadable process list"; fi
cc "$TWO" PATH="$TMP/lsofstub:$PATH"
[ "$CC_RC" = 0 ] && pass "unreadable process list but under the cap: exit 0" || fail "unreadable list, under the cap: exit $CC_RC"
[ ! -s "$CALLS" ] && pass "never ran cargo" || fail "ran cargo: $(cat "$CALLS")"
[ "$before" = "$(snapshot)" ] && pass "deleted and changed nothing" || fail "changed the tree"
( cd "$TWO" && "$SCRIPT" --cap-check --clean ) >/dev/null 2>&1; rc=$?
[ "$rc" = 64 ] && pass "--cap-check with --clean is a usage error (64), not a cap status" || fail "--cap-check --clean gave $rc"
( cd "$TWO" && "$SCRIPT" --cap-check --json ) >/dev/null 2>&1; rc=$?
[ "$rc" = 64 ] && pass "--cap-check with --json is a usage error (64)" || fail "--cap-check --json gave $rc"
( cd "$TWO" && "$SCRIPT" --cap-check --repo "$TWO" ) >/dev/null 2>&1; rc=$?
[ "$rc" = 64 ] && pass "--cap-check with --repo is a usage error (64): it checks the worktree it runs from" || fail "--cap-check --repo gave $rc"
( cd "$TMP" && "$SCRIPT" --cap-check ) >/dev/null 2>&1; rc=$?
[ "$rc" = 64 ] && pass "outside any git worktree: usage error (64)" || fail "outside a worktree gave $rc"
run --bogus >/dev/null 2>&1; rc=$?
[ "$rc" = 64 ] && pass "usage errors exit 64, so 2 means only 'over and busy'" || fail "usage error gave $rc"

case_start "the report says how many Time Machine local snapshots exist, and when they may delay freed space"
cat > "$BIN/tmutil" <<STUB
#!/usr/bin/env bash
printf '%s\n' "\$*" >> "$TMP/tmutil-calls"
[ "\$1" = listlocalsnapshots ] || exit 64
printf 'Snapshots for volume group containing disk /:\n'
i=1
while [ "\$i" -le "\${HYGTEST_SNAPS:-0}" ]; do
  printf 'com.apple.TimeMachine.2026-11-0%s-120000.local\n' "\$i"
  i=\$((i + 1))
done
STUB
chmod +x "$BIN/tmutil"
: > "$TMP/tmutil-calls"
mac() { DEV_HYGIENE_TESTING=1 DEV_HYGIENE_OS=Darwin "$@"; }
out="$(HYGTEST_SNAPS=3 HYGTEST_LOW_DISK=1 mac run 2>&1)"
grep -q "Time Machine local snapshots: 3" <<<"$out" && pass "shows the count" || fail "count missing: $out"
grep -q "may not return until the" <<<"$out" && grep -q "owner-side note in docs/agent/WORKFLOW_ROLES.md" <<<"$out" && pass "with free space under 15%: says freed space may not return, and points to the owner-side note" || fail "delay warning missing: $out"
grep -q "never run thinlocalsnapshots or sudo" <<<"$out" && pass "says agents never thin or use sudo" || fail "no agents-never line"
out="$(HYGTEST_SNAPS=3 HYGTEST_LOW_DISK=0 mac run 2>&1)"
grep -q "Time Machine local snapshots: 3" <<<"$out" && pass "plenty of space: still shows the count" || fail "count missing with plenty of space"
grep -q "may not return" <<<"$out" && fail "warned with plenty of free space" || pass "plenty of space: no delay warning"
out="$(HYGTEST_SNAPS=0 HYGTEST_LOW_DISK=1 mac run 2>&1)"
grep -q "Time Machine local snapshots: 0" <<<"$out" && pass "none present: shows 0" || fail "zero not shown: $out"
grep -q "may not return" <<<"$out" && fail "warned with no snapshots" || pass "none present, low disk: no delay warning"
n_before="$(wc -l < "$TMP/tmutil-calls" | tr -d ' ')"
out="$(HYGTEST_SNAPS=3 HYGTEST_LOW_DISK=1 DEV_HYGIENE_TESTING=1 DEV_HYGIENE_OS=Linux run 2>&1)"
grep -q "Time Machine" <<<"$out" && fail "not macOS: still showed a snapshot line" || pass "not macOS: no snapshot line, silently"
[ "$n_before" = "$(wc -l < "$TMP/tmutil-calls" | tr -d ' ')" ] && pass "not macOS: tmutil was not even called" || fail "called tmutil off macOS"
if command -v jq >/dev/null 2>&1; then
  json="$(HYGTEST_SNAPS=3 HYGTEST_LOW_DISK=1 mac run --json 2>&1)"
  [ "$(printf '%s' "$json" | jq -r '.local_snapshots')" = 3 ] && [ "$(printf '%s' "$json" | jq -r '.snapshots_may_delay_freed_space')" = true ] && pass "JSON: count and delay flag" || fail "JSON snapshot members wrong"
  json="$(HYGTEST_SNAPS=3 HYGTEST_LOW_DISK=1 DEV_HYGIENE_TESTING=1 DEV_HYGIENE_OS=Linux run --json 2>&1)"
  [ "$(printf '%s' "$json" | jq -r '.local_snapshots')" = null ] && pass "JSON: null off macOS" || fail "JSON snapshot not null off macOS"
  # Faking the operating system is for the snapshot line only: how files are
  # stat'ed follows the real one, so the activity times must not change.
  act() { jq -c '[.. | .last_activity? | select(. != null)]'; }
  plain="$(run --json 2>&1 | act)"
  fake_mac="$(DEV_HYGIENE_TESTING=1 DEV_HYGIENE_OS=Darwin run --json 2>&1 | act)"
  fake_lin="$(DEV_HYGIENE_TESTING=1 DEV_HYGIENE_OS=Linux run --json 2>&1 | act)"
  [ -n "$plain" ] && [ "$plain" != "[]" ] && pass "activity times are present to compare" || fail "no activity times to compare: $plain"
  [ "$plain" = "$fake_mac" ] && [ "$plain" = "$fake_lin" ] && pass "faking the OS leaves file stat times alone" || fail "faked OS changed activity times: $plain / $fake_mac / $fake_lin"
fi
odd="$(grep -v -x 'listlocalsnapshots /' "$TMP/tmutil-calls" || true)"
if [ -n "$odd" ]; then fail "ran tmutil with something other than listlocalsnapshots /: $(cat "$TMP/tmutil-calls")"; else pass "tmutil was only ever asked to list"; fi
code="$(grep -v '^[[:space:]]*#' "$SCRIPT")"
cmds="$(grep -E -v '^[[:space:]]*(echo|printf) ' <<<"$code")"
if grep -E -q 'thinlocalsnapshots|deletelocalsnapshots|(^|[^[:alnum:]_.-])sudo([[:space:]]|$)' <<<"$cmds"; then fail "the script can run thinlocalsnapshots, deletelocalsnapshots or sudo"; else pass "no command in the script thins or deletes snapshots, or uses sudo"; fi

# ===========================================================================
# Session scratch (personal-cfo-0rein.12)
# ===========================================================================
# A scratch root with two DohFlow slugs per lane checkout and a foreign project.
# Its worktrees are registered in a SECOND repository, so the repository cases
# above stay about $MAIN. Its origin URL reads https://github.com/dohflow/dohflow
# (rewritten to a local bare repository for pushes), which is what the script
# hands to gh.
SORIGIN="$TMP/sorigin.git"
SMAIN="$TMP/smain"
git init -q --bare "$SORIGIN"
git init -q -b main "$SMAIN"
(
  cd "$SMAIN" || exit 1
  printf 'target/\nsecret.local\n' > .gitignore
  printf '[package]\nname = "x"\nversion = "0.0.0"\n' > Cargo.toml
  git add -A && git commit -q -m init
  git remote add origin https://github.com/dohflow/dohflow.git
  git config url."$SORIGIN".insteadOf https://github.com/dohflow/dohflow.git
  git push -q -u origin main
)

# The scratch cases run against a repository of their own with no worktrees, so
# the repository part of each run costs nothing; the scratch tree is the subject.
TINY="$TMP/tiny"
git init -q -b main "$TINY"
( cd "$TINY" && printf 'x\n' > f && git add f && git commit -q -m init )

SCR="$TMP/scratch"
PFX="-tmp-x-Programs"
S_OLD="$SCR/$PFX-dohflow-review-b/old-1111"         # idle, many worktrees
S_BUSY="$SCR/$PFX-dohflow-review-b/busy-3333"       # idle, but a build runs in it
S_RECENT="$SCR/$PFX-dohflow/recent-2222"            # merged, but active now
S_CUR="$SCR/$PFX-dohflow-escalation-c/cur-4444"     # merged, idle, but the script runs from it
S_FOREIGN="$SCR/$PFX-trophal/for-5555"              # another project
mkdir -p "$S_OLD" "$S_BUSY" "$S_RECENT" "$S_CUR" "$S_FOREIGN"

sw() {
  # sw SESSION NAME PRSTATE [extra]: a registered worktree SESSION/NAME on its own
  # pushed branch with a cargo target dir. PRSTATE merged|closed|open|none|fail
  # sets what the stub gh says about its branch. "extra" adds a pushed commit, so
  # the branch is NOT an ancestor of main (as after a squash merge).
  local s="$1" n="$2" pr="$3" wt="$1/$2" br st
  br="sc-$(basename "$1")-$2"
  git -C "$SMAIN" worktree add -q -b "$br" "$wt" main
  if [ "${4:-}" = extra ]; then
    ( cd "$wt" && printf '%s\n' "$n" > "change-$n.txt" && git add . && git commit -q -m "work $n" )
  fi
  git -C "$wt" push -q -u origin "$br" 2>/dev/null
  mkdir -p "$wt/target/debug/deps"
  : > "$wt/target/CACHEDIR.TAG"
  : > "$wt/target/debug/deps/lib.rlib"
  case "$pr" in merged) st=MERGED ;; closed) st=CLOSED ;; open) st=OPEN ;; *) st="" ;; esac
  if [ -n "$st" ]; then
    printf '7\t%s\t%s\n' "$st" "$(git -C "$wt" rev-parse HEAD)" > "$GHDATA/pr-$br"
  elif [ "$pr" = fail ]; then
    printf 'FAIL\n' > "$GHDATA/pr-$br"
  fi
}

age_session() {
  # age_session DIR: every timestamp the script reads, in the folder and in the
  # git admin directories of the worktrees in it, set to 2020.
  local s="$1" w
  for w in "$s"/*/; do
    [ -e "${w}.git" ] && age_wt "${w%/}" 202001010000
  done
  find "$s" -exec touch -t 202001010000 {} + 2>/dev/null
}

sw "$S_OLD" wt-merged merged extra
sw "$S_OLD" wt-closed closed extra
sw "$S_OLD" wt-open open extra
sw "$S_OLD" wt-unknown none           # a branch at main's tip: merged by ancestry, unknown by PR
sw "$S_OLD" wt-gherr fail extra       # gh fails, as with no network
sw "$S_OLD" wt-dirty merged extra
sw "$S_OLD" wt-unpushed merged extra
sw "$S_OLD" wt-ignored merged extra
sw "$S_OLD" wt-late merged extra
sw "$S_OLD" wt-flip merged extra      # its PR turns open after the plan
sw "$S_OLD" wt-detm merged extra      # detached HEAD, found by SHA
sw "$S_OLD" wt-landing none           # detached at the commit a PR landed as
sw "$S_OLD" wt-moved merged extra     # its branch moved on after the PR merged
sw "$S_OLD" wt-badidx merged extra    # git status cannot read it
printf 'dirty\n' >> "$S_OLD/wt-dirty/Cargo.toml"
# the PR was merged at the head the stub recorded; the branch then gained a pushed commit,
# so the checkout is NOT the merged PR's work and its head is no ancestor of the PR's head
( cd "$S_OLD/wt-moved" && printf 'later\n' > later.txt && git add later.txt && git commit -q -m later && git push -q )
# a corrupt index makes git status fail, which the script must treat as dirty
printf 'not an index\n' > "$(git -C "$S_OLD/wt-badidx" rev-parse --absolute-git-dir)/index"
( cd "$S_OLD/wt-unpushed" && printf 'x\n' > local.txt && git add local.txt && git commit -q -m local-only )
printf '7\tMERGED\t%s\n' "$(git -C "$S_OLD/wt-unpushed" rev-parse HEAD)" > "$GHDATA/pr-sc-old-1111-wt-unpushed"
printf 'keep me\n' > "$S_OLD/wt-ignored/secret.local"
# detached worktrees: the stub gh answers the commits/SHA/pulls call, not pr list
git -C "$S_OLD/wt-detm" checkout -q --detach
DETM_SHA="$(git -C "$S_OLD/wt-detm" rev-parse HEAD)"
rm_data() { unlink "$GHDATA/$1" 2>/dev/null; }
rm_data "pr-sc-old-1111-wt-detm"
printf '9\tclosed\t2026-01-01T00:00:00Z\tffff000000000000000000000000000000000000\n' > "$GHDATA/api-$DETM_SHA"
git -C "$S_OLD/wt-landing" checkout -q --detach
LAND_SHA="$(git -C "$S_OLD/wt-landing" rev-parse HEAD)"
printf '8\tclosed\t2026-01-01T00:00:00Z\t%s\n' "$LAND_SHA" > "$GHDATA/api-$LAND_SHA"
# an unregistered clone of the repository, with a merged PR and a target dir, and
# a loose cargo target dir that belongs to no checkout
git clone -q "$SORIGIN" "$S_OLD/copy-clone"
git -C "$S_OLD/copy-clone" checkout -q -b sc-copy
printf 'copy\n' > "$S_OLD/copy-clone/c.txt"; git -C "$S_OLD/copy-clone" add c.txt
git -C "$S_OLD/copy-clone" commit -q -m copy
git -C "$S_OLD/copy-clone" push -q origin sc-copy 2>/dev/null
git -C "$S_OLD/copy-clone" remote set-url origin https://github.com/dohflow/dohflow.git
git -C "$S_OLD/copy-clone" config url."$SORIGIN".insteadOf https://github.com/dohflow/dohflow.git
printf '5\tMERGED\t%s\n' "$(git -C "$S_OLD/copy-clone" rev-parse HEAD)" > "$GHDATA/pr-sc-copy"
mkdir -p "$S_OLD/copy-clone/target/debug" "$S_OLD/loose/target/debug"
: > "$S_OLD/copy-clone/target/CACHEDIR.TAG"; : > "$S_OLD/loose/target/CACHEDIR.TAG"
: > "$S_OLD/copy-clone/target/debug/a.rlib"; : > "$S_OLD/loose/target/debug/a.rlib"
printf 'x\n' > "$S_OLD/loose/Cargo.toml"
mkdir -p "$S_OLD/scratchpad"; printf 'note\n' > "$S_OLD/scratchpad/notes.txt"

sw "$S_BUSY" wt-b merged extra
sw "$S_RECENT" wt-r merged extra
sw "$S_FOREIGN" wt-f merged extra
for s in "$S_OLD" "$S_BUSY" "$S_FOREIGN"; do age_session "$s"; done
# S_RECENT stays active: its worktree was just made
# a build running inside S_BUSY (a second process named like the first one)
( cd "$S_BUSY" && exec "$TMP/busybin/hygtest-cargo" 120 ) >/dev/null 2>&1 </dev/null &
BUSY2_PID=$!
sleep 1
age_session "$S_BUSY"
# shellcheck disable=SC2329  # invoked by the EXIT trap below
cleanup_busy() { stop_busy; pkill -P "$BUSY2_PID" 2>/dev/null; kill "$BUSY2_PID" 2>/dev/null; wait "$BUSY2_PID" 2>/dev/null; }

scratch_calls() { grep -- "--target-dir $SCR/" "$CALLS"; }
run_s() { ( cd "$TMP" && "$SCRIPT" --repo "$TINY" --scratch-dir "$SCR" "$@" ); }
scratch_fp() {
  # Everything under the scratch root that --report must not change: names,
  # contents, timestamps and the git state of the worktrees.
  {
    find "$SCR" -type f -exec cksum {} + 2>/dev/null | sort
    if [ "$(uname)" = Darwin ]; then find "$SCR" -exec stat -f '%N %m' {} + 2>/dev/null | sort
    else find "$SCR" -exec stat -c '%n %Y' {} + 2>/dev/null | sort; fi
    git -C "$SMAIN" worktree list --porcelain
    git -C "$SMAIN" for-each-ref
  } | cksum
}

# Debugging aid: build the fixture, print where it is, and stop. The caller owns the cleanup.
if [ "${HYGTEST_STOP_AFTER_FIXTURE:-}" = 1 ]; then
  echo "fixture: $TMP (scratch root $SCR, repository $MAIN)"
  trap - EXIT
  exit 0
fi

# ---------------------------------------------------------------------------
case_start "--report lists each DohFlow session folder, what is inside it, and PR state"
before="$(scratch_fp)"; : > "$CALLS"
out="$(run_s --report 2>&1)"; rc=$?
after="$(scratch_fp)"
[ "$rc" = 0 ] && pass "exits 0" || fail "exit status $rc: $out"
[ "$before" = "$after" ] && pass "changed nothing under the scratch root or in its repository" || fail "the report changed the scratch tree"
[ ! -s "$CALLS" ] && pass "ran no cargo" || fail "the report ran cargo: $(cat "$CALLS")"
for sess in old-1111 busy-3333 recent-2222 cur-4444; do
  grep -q "/ $sess " <<<"$out" && pass "lists session $sess" || fail "session $sess missing: $out"
done
grep -q "dohflow-review-b / old-1111" <<<"$out" && grep -q "dohflow-escalation-c / cur-4444" <<<"$out" && pass "names the lane checkout (slug) of each session" || fail "slug not shown"
grep -q "wt-merged.*\[registered\]" <<<"$out" && pass "marks a registered worktree" || fail "registered worktree not marked"
grep -q "copy-clone.*\[unregistered\]" <<<"$out" && pass "marks an unregistered copy" || fail "unregistered copy not marked"
grep -q "sc-old-1111-wt-merged; clean; 0 unpushed; PR #7 MERGED\|sc-old-1111-wt-merged; clean; 0 unpushed; PR #7 merged" <<<"$out" && pass "shows branch, state, unpushed count and the merged PR" || fail "merged worktree line wrong: $out"
grep -q "sc-old-1111-wt-dirty; UNCOMMITTED CHANGES" <<<"$out" && pass "flags uncommitted changes in a scratch worktree" || fail "dirty scratch worktree not flagged"
grep -q "sc-old-1111-wt-unpushed; .*; 1 unpushed" <<<"$out" && pass "counts unpushed commits in a scratch worktree" || fail "unpushed scratch commit not counted"
grep -q "PR #7 closed" <<<"$out" && pass "shows a closed PR" || fail "closed PR not shown"
grep -q "PR #7 open" <<<"$out" && pass "shows an open PR" || fail "open PR not shown"
grep -q "wt-merged/target" <<<"$out" && grep -q "loose/target" <<<"$out" && pass "lists cargo target dirs, including one in no checkout" || fail "target dirs missing"
grep -q "no owning checkout" <<<"$out" && pass "says when a target dir has no owning checkout" || fail "ownerless target not described"
grep -q "wt-detm; clean\|(detached at" <<<"$out" && pass "reports a detached HEAD" || fail "detached worktree not reported"
grep -q "PR #9 merged" <<<"$out" && pass "found a detached worktree's PR by commit SHA (closed with a merge date = merged)" || fail "detached worktree PR not found"

case_start "a squash merge counts as merged through the PR, and unknown is never merged"
# wt-unknown's branch sits at main's tip, so ancestry alone would call it merged.
grep -q "sc-old-1111-wt-unknown; clean; 0 unpushed; PR unknown" <<<"$out" && pass "a branch merged by ancestry only, with no PR, is unknown" || fail "ancestry made it merged: $out"
grep -q "sc-old-1111-wt-gherr; clean; 0 unpushed; PR unknown" <<<"$out" && pass "a failing gh gives unknown" || fail "gh failure not unknown"
grep -q "wt-landing; clean; 0 unpushed; PR unknown\|(detached at ${LAND_SHA:0:8}); clean; 0 unpushed; PR unknown" <<<"$out" && pass "a commit that is a PR's landing commit is not that PR's work: unknown" || fail "landing commit counted as the PR's work"
grep -q "sc-old-1111-wt-moved; clean; 0 unpushed; PR unknown" <<<"$out" && pass "a branch that moved past its merged PR's head is unknown: the checkout is not that PR's work" || fail "moved-on branch counted as merged: $out"
grep -q "status unreadable" <<<"$out" && pass "a checkout whose git status fails is reported as status unreadable, not clean" || fail "unreadable status not reported: $out"
# the PR state for a branch is asked with gh, never derived from ancestry
grep -q "pr list -R dohflow/dohflow --head sc-old-1111-wt-merged" "$GHCALLS" && pass "asked gh for the branch's PR" || fail "gh was not asked: $(cat "$GHCALLS")"
n_before="$(wc -l < "$GHCALLS" | tr -d ' ')"
out2="$(run_s --report --no-pr 2>&1)"
n_after="$(wc -l < "$GHCALLS" | tr -d ' ')"
if grep -E -q "unpushed; PR (#[0-9]+ )?merged" <<<"$out2"; then fail "--no-pr still reported a merged PR"; else pass "--no-pr: nothing is merged"; fi
[ "$n_before" = "$n_after" ] && pass "--no-pr makes no gh call" || fail "--no-pr called gh"

case_start "another project's folder is one size line and is never examined"
grep -q "Other projects under the scratch root" <<<"$out" && grep -Eq "[0-9.]+ [KMG]iB  trophal" <<<"$out" && pass "a size line for the foreign project" || fail "no size line for trophal: $out"
if grep -q "for-5555\|/wt-f/" <<<"$out"; then fail "the report opened the foreign folder"; else pass "nothing inside the foreign folder is listed"; fi
if grep -q "sc-for-5555-wt-f" "$GHCALLS"; then fail "gh was asked about a foreign worktree"; else pass "gh was never asked about the foreign worktree"; fi

case_start "--json carries the same facts"
if command -v jq >/dev/null 2>&1; then
  json="$(run_s --json 2>&1)"
  printf '%s' "$json" | jq -e . >/dev/null 2>&1 && pass "valid JSON" || fail "invalid JSON: $json"
  [ "$(printf '%s' "$json" | jq -r '[.scratch.sessions[] | select(.uuid=="old-1111") | .checkouts[] | select(.path|endswith("wt-merged")) | .pr_state] | first')" = merged ] && pass "merged PR in JSON" || fail "pr_state wrong"
  [ "$(printf '%s' "$json" | jq -r '[.scratch.sessions[] | select(.uuid=="old-1111") | .checkouts[] | select(.path|endswith("copy-clone")) | .registered] | first')" = false ] && pass "unregistered copy in JSON" || fail "registered flag wrong"
  [ "$(printf '%s' "$json" | jq -r '[.scratch.sessions[] | select(.uuid=="old-1111") | .checkouts[] | select(.path|endswith("wt-unknown")) | .pr_state] | first')" = unknown ] && pass "unknown in JSON" || fail "unknown not in JSON"
  [ "$(printf '%s' "$json" | jq -r '[.scratch.sessions[] | select(.uuid=="old-1111") | .targets[] | select(.path|endswith("loose/target")) | .owner] | first')" = null ] && pass "ownerless target has a null owner" || fail "owner wrong"
  [ "$(printf '%s' "$json" | jq -r '.scratch.other_projects | length')" = 1 ] && pass "one foreign project, size only" || fail "other_projects wrong"
  [ "$(printf '%s' "$json" | jq -r '[.scratch.tier2_candidates[] | select(.path|test("wt-merged"))] | length')" = 2 ] && pass "names wt-merged's cargo clean and worktree remove as candidates" || fail "tier2_candidates wrong"
  [ "$(printf '%s' "$json" | jq -r '[.scratch.sessions[] | select(.uuid=="busy-3333") | .cargo_running] | first')" = true ] && pass "a running build is reported" || fail "cargo_running wrong"
else
  echo "    skip — jq not installed"
fi

case_start "the report flags a session folder over the size line, and the scratch total when disk is low"
out3="$(DEV_HYGIENE_TESTING=1 DEV_HYGIENE_BIG_KIB=1 run_s --report 2>&1)"
grep -q "old-1111.*OVER" <<<"$out3" && pass "flags a session over the line" || fail "OVER flag missing"
if grep -q "OVER" <<<"$out"; then fail "flagged a small session by default (20 GiB line)"; else pass "no flag under 20 GiB"; fi
out4="$(HYGTEST_LOW_DISK=1 run_s --report 2>&1)"
grep -q "Free space is under 15% and scratch holds" <<<"$out4" && pass "flags the scratch total when free space is under 15%" || fail "low-disk scratch flag missing: $out4"
if grep -q "Free space is under 15% and scratch" <<<"$out"; then fail "low-disk flag shown with plenty of space"; else pass "no low-disk flag with plenty of space"; fi
grep -q "Safe to clean now under --clean --scratch" <<<"$out" && grep -q "cargo clean *.*wt-merged/target" <<<"$out" && pass "names the candidates the policy calls safe" || fail "candidates not named: $out"

case_start "--clean without --scratch leaves scratch alone"
: > "$CALLS"
out="$(run_s --clean --yes 2>&1)"; rc=$?
[ "$rc" = 0 ] && pass "exits 0" || fail "exit status $rc: $out"
if [ -n "$(scratch_calls)" ]; then fail "cleaned something under scratch without --scratch: $(scratch_calls)"; else pass "no scratch path was cleaned"; fi
[ -d "$S_OLD/wt-merged" ] && pass "no scratch worktree was removed" || fail "removed a scratch worktree without --scratch"
run_s --scratch >/dev/null 2>&1 && fail "accepted --scratch without --clean" || pass "--scratch needs --clean"

case_start "--clean --scratch re-inspects right before acting (the prompt can wait)"
HOOK2="$TMP/hook2.sh"
printf '#!/bin/sh\nprintf "late edit\\n" >> "%s/Cargo.toml"\ntouch -t 202001010000 "%s/Cargo.toml"\nprintf "7\\tOPEN\\t%s\\n" > "%s/pr-sc-old-1111-wt-flip"\n' "$S_OLD/wt-late" "$S_OLD/wt-late" "$(git -C "$S_OLD/wt-flip" rev-parse HEAD)" "$GHDATA" > "$HOOK2"
chmod +x "$HOOK2"
: > "$CALLS"
out="$(DEV_HYGIENE_TESTING=1 DEV_HYGIENE_AFTER_CONFIRM_HOOK="$HOOK2" run_s --clean --scratch --yes 2>&1)"
late_calls="$(scratch_calls)"
if grep -q "wt-late/target\|wt-flip/target" <<<"$late_calls"; then fail "cleaned a worktree that changed after the plan"; else pass "did not clean the worktree that became dirty, nor the one whose PR became open"; fi
[ -d "$S_OLD/wt-late" ] && [ -d "$S_OLD/wt-flip" ] && pass "did not remove either" || fail "removed a worktree that changed after the plan"
grep -q "wt-late.*changed since the plan" <<<"$out" && pass "said the dirty one changed since the plan" || fail "no 'changed since the plan' message for wt-late: $out"
grep -q "wt-flip.*changed since the plan" <<<"$out" && pass "said the one whose PR turned open changed since the plan" || fail "no 'changed since the plan' message for wt-flip: $out"
# the same run also did the real work: that is checked next
SCRATCH_RUN_OUT="$out"; SCRATCH_RUN_CALLS="$(scratch_calls)"

case_start "--clean --scratch acts only where every condition holds"
out="$SCRATCH_RUN_OUT"
for ok in wt-merged wt-closed wt-detm wt-ignored; do
  grep -q -- "--target-dir $S_OLD/$ok/target" <<<"$SCRATCH_RUN_CALLS" && pass "cargo clean ran in $ok" || fail "$ok not cleaned: $SCRATCH_RUN_CALLS"
done
grep -q -- "--manifest-path $S_OLD/wt-merged/Cargo.toml" <<<"$SCRATCH_RUN_CALLS" && pass "with the manifest beside the target dir" || fail "no --manifest-path"
for gone in wt-merged wt-closed wt-detm; do
  [ ! -d "$S_OLD/$gone" ] && pass "$gone was removed with git worktree remove" || fail "$gone still exists"
  grep -q "$S_OLD/$gone" <<<"$(git -C "$SMAIN" worktree list --porcelain)" && fail "$gone is still registered" || pass "$gone is no longer registered"
done
for br in merged closed detm ignored; do
  git -C "$SMAIN" rev-parse --verify -q "refs/heads/sc-old-1111-wt-$br" >/dev/null && pass "branch of wt-$br still exists" || fail "branch of wt-$br was removed"
done
[ -d "$S_OLD/wt-ignored" ] && [ -f "$S_OLD/wt-ignored/secret.local" ] && pass "a worktree holding other ignored files stays, with its file" || fail "wt-ignored or its ignored file was lost"
grep -q "wt-ignored.*cargo clean only" <<<"$out" && pass "the plan says the ignored-files worktree gets cargo clean only" || fail "wt-ignored not explained: $out"

case_start "--clean --scratch refuses everything else, and says why"
n="$(printf '%s\n' "$SCRATCH_RUN_CALLS" | grep -c -- "--target-dir")"
[ "$n" = 4 ] && pass "exactly four cargo clean calls (merged, closed, detached-merged, ignored)" || fail "$n cargo clean calls: $SCRATCH_RUN_CALLS"
refused() {
  # refused PATH PATTERN WHY
  if grep -q -- "--target-dir $1" <<<"$SCRATCH_RUN_CALLS"; then fail "cleaned $3: $1"; else pass "did not clean $3"; fi
  [ -e "$1" ] && pass "left $3 in place" || fail "removed $3: $1"
  grep -q "skip[a-z]* .*$2.*— " <<<"$out" && pass "explained the refusal for $3" || fail "no reason shown for $3: $out"
}
refused "$S_OLD/wt-open/target" "wt-open" "a worktree whose PR is open"
refused "$S_OLD/wt-unknown/target" "wt-unknown" "a worktree whose PR is unknown"
refused "$S_OLD/wt-gherr/target" "wt-gherr" "a worktree when gh failed"
refused "$S_OLD/wt-landing/target" "wt-landing" "a worktree at a PR's landing commit"
refused "$S_OLD/wt-moved/target" "wt-moved" "a worktree whose branch moved past its merged PR"
refused "$S_OLD/wt-badidx/target" "wt-badidx" "a worktree whose git status cannot be read"
refused "$S_OLD/wt-dirty/target" "wt-dirty" "a worktree with uncommitted changes"
refused "$S_OLD/wt-unpushed/target" "wt-unpushed" "a worktree with an unpushed commit"
refused "$S_OLD/wt-late/target" "wt-late" "a worktree that became dirty after the plan"
refused "$S_OLD/wt-flip/target" "wt-flip" "a worktree whose PR turned open after the plan"
refused "$S_OLD/copy-clone/target" "copy-clone" "an unregistered copy, even with a merged PR"
refused "$S_OLD/loose/target" "loose/target" "a target dir that belongs to no checkout"
refused "$S_RECENT/wt-r/target" "wt-r" "a recently active session folder"
refused "$S_BUSY/wt-b/target" "wt-b" "a session folder with a build running"
if grep -q -- "$S_FOREIGN" <<<"$SCRATCH_RUN_CALLS"; then fail "cleaned another project's folder"; else pass "did not clean another project's folder"; fi
[ -d "$S_FOREIGN/wt-f" ] && grep -q "$S_FOREIGN/wt-f" <<<"$(git -C "$SMAIN" worktree list --porcelain)" && pass "left another project's registered worktree in place" || fail "touched another project's worktree"
if grep -q "for-5555\|/wt-f/" <<<"$out"; then fail "the plan opened another project's folder"; else pass "the plan never mentions another project's folder"; fi
grep -q "unregistered copy" <<<"$out" && pass "the unregistered-copy reason names the owner-approval rule" || fail "no unregistered-copy reason"
grep -q "loose/target.*not inside a checkout" <<<"$out" && pass "a target with no owning checkout is refused for that reason, not by a fallback" || fail "ownerless target reason missing: $out"
grep -q "wt-moved.*pull request state is unknown" <<<"$out" && pass "the moved-on branch is refused because its PR does not count, not for another reason" || fail "moved-on branch reason wrong: $out"
grep -q "wt-badidx.*uncommitted changes (or status unreadable)" <<<"$out" && pass "an unreadable git status is refused as dirty, ahead of the PR state" || fail "unreadable status reason wrong: $out"
grep -q "pull request state is open" <<<"$out" && grep -q "pull request state is unknown" <<<"$out" && pass "the PR reasons name the state" || fail "PR reasons missing"
grep -q "uncommitted changes" <<<"$out" && grep -q "commits that exist on no remote" <<<"$out" && pass "dirty and unpushed reasons shown" || fail "dirty/unpushed reasons missing"
grep -q "cargo/rustc process is running" <<<"$out" && pass "the running-build reason shown" || fail "no running-build reason"
grep -q "active 0 day(s) ago" <<<"$out" && pass "the recent-activity reason shown" || fail "no recent-activity reason"
[ -f "$S_OLD/scratchpad/notes.txt" ] && pass "the session's own notes are untouched" || fail "scratchpad notes lost"
[ -f "$S_OLD/wt-dirty/Cargo.toml" ] && grep -q dirty "$S_OLD/wt-dirty/Cargo.toml" && pass "the uncommitted edit is intact" || fail "uncommitted edit lost"
unpushed_log="$(git -C "$S_OLD/wt-unpushed" log --oneline -1)"
grep -q local-only <<<"$unpushed_log" && pass "the unpushed commit is intact" || fail "unpushed commit lost"

case_start "--clean --scratch never touches the folder it is run from"
: > "$CALLS"
sw "$S_CUR" wt-c merged extra; age_session "$S_CUR"
out="$( cd "$S_CUR" && "$SCRIPT" --repo "$TINY" --scratch-dir "$SCR" --clean --scratch --yes 2>&1 )"
grep -q -- "--target-dir $S_CUR/wt-c/target" "$CALLS" && fail "cleaned the session folder it ran from" || pass "did not clean the session it ran from"
[ -d "$S_CUR/wt-c" ] && pass "did not remove its worktree" || fail "removed a worktree of the folder it ran from"
grep -q "runs from" <<<"$out" && pass "said why" || fail "no reason for the current folder: $out"

case_start "--clean --scratch with --no-pr or a long idle threshold does nothing"
: > "$CALLS"
sw "$S_OLD" wt-fresh2 merged extra; age_session "$S_OLD"
run_s --clean --scratch --yes --no-pr >/dev/null 2>&1
[ -z "$(scratch_calls)" ] && pass "--no-pr: every state is unknown, nothing is cleaned" || fail "cleaned with --no-pr: $(scratch_calls)"
[ -d "$S_OLD/wt-fresh2" ] && pass "--no-pr: nothing was removed" || fail "removed with --no-pr"
run_s --clean --scratch --yes --idle-days 100000 >/dev/null 2>&1
[ -z "$(scratch_calls)" ] && pass "a huge idle threshold: nothing is cleaned" || fail "cleaned despite the threshold: $(scratch_calls)"
[ -d "$S_OLD/wt-fresh2" ] && pass "a huge idle threshold: nothing was removed" || fail "removed despite the threshold"

case_start "--clean --scratch needs a terminal or --yes"
: > "$CALLS"
run_s --clean --scratch </dev/null >/dev/null 2>&1; rc=$?
[ "$rc" != 0 ] && pass "exits non-zero without --yes and without a terminal" || fail "exit status $rc"
[ -z "$(scratch_calls)" ] && [ -d "$S_OLD/wt-fresh2" ] && pass "ran nothing" || fail "acted without confirmation"

case_start "a gh that is not installed means unknown, never merged"
NOGH="$TMP/nogh"; mkdir -p "$NOGH"
for tool in bash sh git cargo awk sed tr sort tail head find du df stat date uname cat sleep ps pgrep lsof dirname basename wc grep mkdir id cksum touch readlink cut tee env; do
  src="$(command -v "$tool" 2>/dev/null)"
  [ -n "$src" ] && [ ! -e "$NOGH/$tool" ] && ln -s "$src" "$NOGH/$tool"
done
unlink "$NOGH/gh" 2>/dev/null
: > "$CALLS"
[ -z "$(PATH="$NOGH" command -v gh)" ] && pass "test setup: no gh on this PATH" || fail "test setup: gh is on the stripped PATH"
out="$( cd "$TMP" && PATH="$NOGH" "$SCRIPT" --repo "$TINY" --scratch-dir "$SCR" --clean --scratch --yes 2>&1 )"
[ -z "$(scratch_calls)" ] && [ -d "$S_OLD/wt-fresh2" ] && pass "cleaned nothing without gh" || fail "cleaned without gh: $(scratch_calls)"

# ===========================================================================
# Gutted trees and the named scratch root (personal-cfo-0rein.16)
# ===========================================================================
# macOS empties /private/tmp every night at 00:00 and has left worktrees with
# their .git link or some tracked files gone. --verify-tree says so before a gate
# runs, the report flags such trees, and a named scratch root outside /tmp holds
# the worktrees that must outlive the day.

VT="$TMP/vt"; mkdir -p "$VT"
vt_wt() {
  # vt_wt NAME: a registered worktree VT/NAME on its own pushed branch, tracked files present.
  git -C "$SMAIN" worktree add -q -b "vt-$1" "$VT/$1" main
}
vt_wt whole
vt_wt nogit;   unlink "$VT/nogit/.git"                      # the cleaner removed the .git link
vt_wt dangling; printf 'gitdir: %s/nowhere\n' "$VT" > "$VT/dangling/.git"   # a link to a gone entry
vt_wt deleted; unlink "$VT/deleted/Cargo.toml"              # a tracked file removed from the tree
vt_wt twodel;  unlink "$VT/twodel/Cargo.toml"; unlink "$VT/twodel/.gitignore"
vt_wt staged;  git -C "$VT/staged" rm -q Cargo.toml         # a deliberate, staged deletion
vt_wt goneT                                                 # its directory is removed below
mkdir -p "$VT/plain"; printf 'x\n' > "$VT/plain/f"          # a directory that was never a checkout
mkdir -p "$VT/whole/sub"

verify() { ( cd "$TMP" && "$SCRIPT" --verify-tree "$@" ); }
tree_fp() {
  # Everything --verify-tree must not change: files, timestamps, and git's admin entry.
  local p="$1" gd
  gd="$(git -C "$p" rev-parse --absolute-git-dir 2>/dev/null)"
  {
    find "$p" -type f -not -path '*/.git/*' -exec cksum {} + 2>/dev/null | sort
    if [ "$(uname)" = Darwin ]; then find "$p" ${gd:+"$gd"} -exec stat -f '%N %m' {} + 2>/dev/null | sort
    else find "$p" ${gd:+"$gd"} -exec stat -c '%n %Y' {} + 2>/dev/null | sort; fi
  } | cksum
}

case_start "--verify-tree passes a whole checkout and fails every partly emptied one"
out="$(verify "$VT/whole" 2>&1)"; rc=$?
[ "$rc" = 0 ] && grep -q "ok" <<<"$out" && pass "a clean checkout exits 0 and says ok" || fail "clean checkout: exit $rc: $out"
out="$(verify "$VT/staged" 2>&1)"; rc=$?
[ "$rc" = 0 ] && pass "a deliberate, staged deletion is not a gutted tree (exit 0)" || fail "staged deletion refused: exit $rc: $out"
out="$(verify "$VT/nogit" 2>&1)"; rc=$?
[ "$rc" = 1 ] && grep -q "NOT USABLE" <<<"$out" && grep -q "no .git" <<<"$out" && pass "a tree with no .git exits 1 and says so" || fail "no .git: exit $rc: $out"
grep -q "Recreate the worktree from the PR head" <<<"$out" && pass "and says what to do" || fail "no remedy in: $out"
out="$(verify "$VT/dangling" 2>&1)"; rc=$?
[ "$rc" = 1 ] && grep -q "git cannot read" <<<"$out" && pass "a .git link to a gone entry exits 1" || fail "dangling link: exit $rc: $out"
out="$(verify "$VT/deleted" 2>&1)"; rc=$?
[ "$rc" = 1 ] && grep -q "1 tracked file(s) are deleted" <<<"$out" && grep -q "Cargo.toml" <<<"$out" && pass "a deleted tracked file exits 1 and names it" || fail "deleted file: exit $rc: $out"
out="$(verify "$VT/twodel" 2>&1)"; rc=$?
[ "$rc" = 1 ] && grep -q "2 tracked file(s) are deleted" <<<"$out" && pass "it counts every deleted file" || fail "two deleted: exit $rc: $out"
out="$(verify "$VT/goneT-missing" 2>&1)"; rc=$?
[ "$rc" = 1 ] && grep -q "not a directory" <<<"$out" && pass "a directory that is gone exits 1" || fail "missing directory: exit $rc: $out"
out="$(verify "$VT/plain" 2>&1)"; rc=$?
[ "$rc" = 1 ] && grep -q "no .git" <<<"$out" && pass "a directory that was never a checkout exits 1" || fail "plain directory: exit $rc: $out"
out="$(verify "$VT/whole/sub" 2>&1)"; rc=$?
[ "$rc" = 1 ] && grep -q "not the top of a checkout" <<<"$out" && pass "a subdirectory of a checkout is refused, not blessed" || fail "subdirectory: exit $rc: $out"

case_start "--verify-tree is read-only, takes a relative path, and is a usage error when misused"
before="$(tree_fp "$VT/deleted")$(tree_fp "$VT/whole")"
: > "$CALLS"
verify "$VT/deleted" >/dev/null 2>&1; verify "$VT/whole" >/dev/null 2>&1; verify "$VT/nogit" >/dev/null 2>&1
after="$(tree_fp "$VT/deleted")$(tree_fp "$VT/whole")"
[ "$before" = "$after" ] && pass "it changed no file, timestamp or git entry" || fail "the trees changed under --verify-tree"
[ ! -s "$CALLS" ] && pass "it ran no cargo" || fail "it ran cargo: $(cat "$CALLS")"
out="$( cd "$VT" && "$SCRIPT" --verify-tree whole 2>&1 )"; rc=$?
[ "$rc" = 0 ] && pass "a relative path works from another directory" || fail "relative path: exit $rc: $out"
out="$( cd "$VT/whole" && "$SCRIPT" --verify-tree . 2>&1 )"; rc=$?
[ "$rc" = 0 ] && pass "and the current directory" || fail "dot: exit $rc: $out"
"$SCRIPT" --verify-tree >/dev/null 2>&1; rc=$?
[ "$rc" = 64 ] && pass "no path is a usage error (64)" || fail "no path: exit $rc"
for combo in "--clean" "--json" "--yes" "--scratch" "--cap-check"; do
  "$SCRIPT" --verify-tree "$VT/whole" $combo >/dev/null 2>&1; rc=$?
  [ "$rc" = 64 ] && pass "--verify-tree with $combo is a usage error (64)" || fail "--verify-tree with $combo: exit $rc"
done
"$SCRIPT" --verify-tree "$VT/whole" --repo "$SMAIN" >/dev/null 2>&1; rc=$?
[ "$rc" = 64 ] && pass "--verify-tree with --repo is a usage error (64)" || fail "with --repo: exit $rc"

case_start "--report flags gutted and prunable registered worktrees, in text and JSON"
# a registration whose directory is gone: move the directory aside, which leaves
# the registration prunable with no directory (the tests never delete anything)
mv "$VT/goneT" "$TMP/vt-moved-away"
RUN_V() { ( cd "$TMP" && "$SCRIPT" --repo "$SMAIN" --scratch-dir "$TMP/no-scratch" --scratch-root "$TMP/no-root" --no-pr "$@" ); }
# ctx N PATTERN TEXT: the matching line and the N lines after it. Output is captured first and
# grepped with a here-string: a pipe into grep -q can fail under pipefail (SIGPIPE).
ctx() { grep -A"$1" -- "$2" <<<"$3"; }
out="$(RUN_V 2>&1)"
c="$(ctx 2 "$VT/nogit" "$out")"
grep -q "PRUNABLE and GUTTED" <<<"$c" && pass "the registration whose .git link is gone is flagged prunable and gutted" || fail "nogit not flagged: $out"
c="$(ctx 12 "$VT/deleted\$" "$out")"
grep -q "GUTTED:       1 tracked file(s) are deleted" <<<"$c" && pass "a registered worktree with a deleted tracked file is flagged gutted" || fail "deleted not flagged: $out"
c="$(ctx 12 "$VT/whole\$" "$out" | head -n 12)"
if grep -q GUTTED <<<"$c"; then fail "a whole worktree is flagged gutted"; else pass "a whole worktree is not flagged"; fi
c="$(ctx 2 "$VT/goneT\$" "$out")"
grep -q "directory is gone (prunable)" <<<"$c" && pass "a registration whose directory is gone keeps its own wording" || fail "gone registration wording: $out"
json="$(RUN_V --json 2>&1)"
jq -e --arg p "$VT/nogit" '.worktrees[] | select(.path == $p) | .prunable == true and .gutted == true and .tracked_files_deleted == null' <<<"$json" >/dev/null && pass "JSON: no .git is prunable and gutted" || fail "JSON nogit: $(jq -c --arg p "$VT/nogit" '.worktrees[] | select(.path == $p)' <<<"$json")"
jq -e --arg p "$VT/deleted" '.worktrees[] | select(.path == $p) | .prunable == false and .gutted == true and .tracked_files_deleted == 1' <<<"$json" >/dev/null && pass "JSON: a deleted tracked file is gutted, not prunable, with its count" || fail "JSON deleted: $(jq -c --arg p "$VT/deleted" '.worktrees[] | select(.path == $p)' <<<"$json")"
jq -e --arg p "$VT/whole" '.worktrees[] | select(.path == $p) | .prunable == false and .gutted == false and .tracked_files_deleted == 0' <<<"$json" >/dev/null && pass "JSON: a whole worktree is neither" || fail "JSON whole: $(jq -c --arg p "$VT/whole" '.worktrees[] | select(.path == $p)' <<<"$json")"
jq -e --arg p "$VT/goneT" '.worktrees[] | select(.path == $p) | .prunable == true and .directory_missing == true and .gutted == false' <<<"$json" >/dev/null && pass "JSON: a gone directory is prunable and not gutted" || fail "JSON gone: $(jq -c --arg p "$VT/goneT" '.worktrees[] | select(.path == $p)' <<<"$json")"
case_start "--clean prunes only when every prunable registration's directory is gone, and never otherwise"
registered() { git -C "$SMAIN" worktree list --porcelain | grep -c -F -- "worktree $1"; }
# (1) a gutted tree (directory remains, .git link gone) AND a gone directory: prune nothing at all
[ "$(registered "$VT/nogit")" = 1 ] && [ "$(registered "$VT/goneT")" = 1 ] && pass "setup: both registrations exist" || fail "setup: nogit and goneT are not both registered"
out="$(RUN_V --clean --yes 2>&1)"
grep -q "prune skipped: 1 gutted registration(s) still have a directory; pruning them is the owner's call" <<<"$out" && pass "gutted plus gone: the plan says the prune is skipped, and why" || fail "no skip line: $out"
grep -q "$VT/nogit" <<<"$out" && pass "and lists the gutted registration" || fail "gutted registration not listed: $out"
if grep -q "appeared since the plan" <<<"$out"; then fail "the plan skipped the prune and the apply step also reported a late skip: $out"; else pass "the plan itself dropped the prune (no late skip was needed)"; fi
if grep -q "Registrations to prune" <<<"$out"; then fail "the plan offered a prune beside the skip line: $out"; else pass "and offered no prune beside the skip line"; fi
[ "$(registered "$VT/nogit")" = 1 ] && [ "$(registered "$VT/goneT")" = 1 ] && pass "gutted plus gone: both stay registered (nothing was pruned)" || fail "a registration was pruned although a gutted one exists: $out"
[ -d "$VT/nogit" ] && [ -f "$VT/nogit/Cargo.toml" ] && pass "and the gutted tree's files stay" || fail "--clean touched the gutted tree"
# (2) gone only: the registration is pruned, as before
git -C "$SMAIN" worktree repair "$VT/nogit" >/dev/null 2>&1   # restore the link: nogit is whole again
[ -z "$(git -C "$SMAIN" worktree list --porcelain | grep -A3 -F -- "worktree $VT/nogit" | grep '^prunable')" ] && pass "setup: nogit is no longer prunable" || fail "setup: nogit is still prunable"
out="$(RUN_V --clean --yes 2>&1)"
grep -q "prune skipped" <<<"$out" && fail "skipped the prune with nothing gutted: $out" || pass "gone only: no skip line"
[ "$(registered "$VT/goneT")" = 0 ] && pass "gone only: the registration was pruned" || fail "goneT is still registered: $out"
[ "$(registered "$VT/nogit")" = 1 ] && pass "and the whole worktree stays registered" || fail "nogit lost its registration"
# (3) gutted only: nothing is pruned
vt_wt gutonly; unlink "$VT/gutonly/.git"
out="$(RUN_V --clean --yes 2>&1)"
grep -q "prune skipped: 1 gutted registration(s)" <<<"$out" && pass "gutted only: the prune is skipped with the list" || fail "gutted only: no skip line: $out"
[ "$(registered "$VT/gutonly")" = 1 ] && [ -f "$VT/gutonly/Cargo.toml" ] && pass "gutted only: the registration and the files stay" || fail "gutted only: it was pruned"
git -C "$SMAIN" worktree repair "$VT/gutonly" >/dev/null 2>&1
# (3b) the gutted tree is the LAST record git lists (it sorts by path): the final record must be checked too
vt_wt zzlast; unlink "$VT/zzlast/.git"
last_wt="$(git -C "$SMAIN" worktree list --porcelain | grep '^worktree ' | tail -n 1)"
[ "$last_wt" = "worktree $VT/zzlast" ] && pass "setup: the gutted tree is the last registration listed" || fail "setup: zzlast is not last: $last_wt"
out="$(RUN_V --clean --yes 2>&1)"
grep -q "prune skipped: 1 gutted registration(s)" <<<"$out" && pass "a gutted tree listed last still skips the prune" || fail "last-record gutted tree missed: $out"
[ "$(registered "$VT/zzlast")" = 1 ] && [ -f "$VT/zzlast/Cargo.toml" ] && pass "and its registration and files stay" || fail "the last-record gutted tree was pruned"
git -C "$SMAIN" worktree repair "$VT/zzlast" >/dev/null 2>&1
# (4) the check is repeated after the prompt: a tree gutted while the prompt waited stops the prune
vt_wt late
mv "$VT/late" "$TMP/vt-late-moved"                   # a gone directory: the plan will say "prune"
HOOK3="$TMP/hook3.sh"
vt_wt wake
printf '#!/bin/sh\nunlink "%s/wake/.git"\n' "$VT" > "$HOOK3"; chmod +x "$HOOK3"
out="$(DEV_HYGIENE_TESTING=1 DEV_HYGIENE_AFTER_CONFIRM_HOOK="$HOOK3" RUN_V --clean --yes 2>&1)"
grep -q "Registrations to prune" <<<"$out" && pass "the plan offered to prune the gone registration" || fail "plan did not offer the prune: $out"
grep -q "prune skipped: a gutted registration appeared since the plan" <<<"$out" && pass "after the prompt it saw the newly gutted tree and skipped the prune" || fail "no post-prompt skip: $out"
[ "$(registered "$VT/late")" = 1 ] && pass "so the gone registration was not pruned either" || fail "pruned despite a gutted tree: $out"
git -C "$SMAIN" worktree repair "$VT/wake" >/dev/null 2>&1
git -C "$SMAIN" worktree prune -v >/dev/null 2>&1   # leave the fixture repository tidy for the next cases

# ---- the named scratch root --------------------------------------------------
DUR="$TMP/durable"; mkdir -p "$DUR/02c/task-a" "$DUR/02c/task-b" "$DUR/04c/review-9"
sw "$DUR/02c/task-a" wt-merged merged extra     # merged PR, idle: Tier 2 removes it, as under /tmp
sw "$DUR/02c/task-a" wt-open open extra         # open PR: left alone
sw "$DUR/02c/task-a" wt-gut merged extra        # merged PR, but a tracked file is gone
sw "$DUR/02c/task-a" wt-nogit merged extra      # merged PR, but its .git link points nowhere
sw "$DUR/04c/review-9" wt-recent merged extra   # merged, but the session is active now
sw "$DUR/02c/task-b" wt-other merged extra
unlink "$DUR/02c/task-a/wt-gut/Cargo.toml"
printf 'gitdir: %s/nowhere\n' "$DUR" > "$DUR/02c/task-a/wt-nogit/.git"
for s in "$DUR/02c/task-a" "$DUR/02c/task-b"; do age_session "$s"; done
# a gutted checkout in the /tmp root too
S_GUT="$SCR/$PFX-dohflow-gut/gut-7777"; mkdir -p "$S_GUT"
sw "$S_GUT" wt-del merged extra
unlink "$S_GUT/wt-del/Cargo.toml"
age_session "$S_GUT"

run_d() { ( cd "$TMP" && "$SCRIPT" --repo "$TINY" --scratch-dir "$SCR" --scratch-root "$DUR" "$@" ); }
dur_calls() { grep -- "--target-dir $DUR/" "$CALLS"; }

case_start "the report counts the named scratch root and flags gutted checkouts in both roots"
out="$(run_d 2>&1)"
grep -q "Named scratch root outside /tmp ($DUR)" <<<"$out" && pass "the report has a section for the named root" || fail "no named-root section: $out"
grep -q "02c / task-a" <<<"$out" && grep -q "04c / review-9" <<<"$out" && pass "its session folders are listed, lane and purpose" || fail "session folders missing: $out"
c="$(ctx 1 "$DUR/02c/task-a/wt-merged" "$out")"
grep -q "PR #7 merged" <<<"$c" && pass "each checkout carries its PR state" || fail "PR state missing in the named root"
c="$(ctx 4 "$DUR/02c/task-a/wt-gut" "$out")"
grep -q "GUTTED — 1 tracked file(s) are deleted" <<<"$c" && pass "a deleted tracked file is flagged GUTTED there" || fail "wt-gut not flagged in the named root: $out"
c="$(ctx 4 "$DUR/02c/task-a/wt-nogit" "$out")"
grep -q "GUTTED — git cannot read this tree" <<<"$c" && pass "a dangling .git link is flagged GUTTED there" || fail "wt-nogit not flagged in the named root: $out"
c="$(ctx 4 "$S_GUT/wt-del" "$out")"
grep -q "GUTTED — 1 tracked file(s) are deleted" <<<"$c" && pass "and in the /tmp root" || fail "wt-del not flagged in the /tmp root: $out"
tmp_sec="$(awk '/^Named scratch root outside/ { exit } { print }' <<<"$out")"
dur_sec="$(awk '/^Safe to clean/ { exit } f { print } /^Named scratch root outside/ { f = 1 }' <<<"$out")"
if grep -q "02c / task-a" <<<"$tmp_sec"; then fail "a named-root session is listed in the /tmp section"; else pass "the /tmp section lists no named-root session"; fi
if grep -q -e "$S_GUT" <<<"$dur_sec"; then fail "a /tmp session is listed in the named-root section"; else pass "the named-root section lists no /tmp session"; fi
grep -q "02c / task-a" <<<"$dur_sec" && grep -q "gut-7777" <<<"$tmp_sec" && pass "each root's sessions are in its own section" || fail "sessions are not under their own root's section"
grep -q "macOS empties /private/tmp every night" <<<"$out" && pass "the /tmp root's section says it is emptied nightly" || fail "no nightly warning"
c="$(ctx 4 "$DUR/02c/task-b/wt-other" "$out")"
if grep -q GUTTED <<<"$c"; then fail "a whole checkout is flagged GUTTED"; else pass "a whole checkout is not flagged"; fi
json="$(run_d --json 2>&1)"
jq -e '.scratch.named_root.present == true and .scratch.named_root.kib > 0' <<<"$json" >/dev/null && pass "JSON: named_root is present with a size" || fail "JSON named_root: $(jq -c .scratch.named_root <<<"$json")"
jq -e --arg d "$DUR" '[.scratch.sessions[] | select(.root == $d)] | length == 3' <<<"$json" >/dev/null && pass "JSON: three sessions carry the named root" || fail "JSON sessions by root: $(jq -c '[.scratch.sessions[] | {path, root}]' <<<"$json")"
jq -e --arg p "$DUR/02c/task-a/wt-gut" '.scratch.sessions[].checkouts[] | select(.path == $p) | .gutted == true and .tracked_files_deleted == 1' <<<"$json" >/dev/null && pass "JSON: gutted count on a checkout" || fail "JSON gutted: $(jq -c --arg p "$DUR/02c/task-a/wt-gut" '.scratch.sessions[].checkouts[] | select(.path == $p)' <<<"$json")"
jq -e --arg p "$DUR/02c/task-a/wt-nogit" '.scratch.sessions[].checkouts[] | select(.path == $p) | .gutted == true and .tracked_files_deleted == null' <<<"$json" >/dev/null && pass "JSON: an unreadable tree is gutted with no count" || fail "JSON nogit checkout"
jq -e --arg p "$DUR/02c/task-b/wt-other" '.scratch.sessions[].checkouts[] | select(.path == $p) | .gutted == false and .tracked_files_deleted == 0' <<<"$json" >/dev/null && pass "JSON: a whole checkout is not gutted" || fail "JSON whole checkout"
no_root="$( cd "$TMP" && "$SCRIPT" --repo "$TINY" --scratch-dir "$SCR" --scratch-root "$TMP/never-made" 2>&1 )"
grep -q "Named scratch root outside /tmp ($TMP/never-made): not present" <<<"$no_root" && pass "a root that does not exist yet is reported as not present" || fail "absent root wording: $no_root"
dflt="$( cd "$TMP" && HOME="$TMP/fakehome" "$SCRIPT" --repo "$TINY" --scratch-dir "$SCR" 2>&1 )"
grep -q "Named scratch root outside /tmp ($TMP/fakehome/dohflow-scratch)" <<<"$dflt" && pass "the default root is \$HOME/dohflow-scratch" || fail "default root: $dflt"

case_start "--clean --scratch reaches the named root under the same conditions as /tmp scratch"
: > "$CALLS"
out="$(run_d --clean --scratch --yes 2>&1)"; rc=$?
[ "$rc" = 0 ] && pass "exits 0" || fail "exit $rc: $out"
[ ! -d "$DUR/02c/task-a/wt-merged" ] && pass "a clean, idle worktree with a merged PR was removed (plain git worktree remove)" || fail "wt-merged still there: $out"
grep -q "$DUR/02c/task-a/wt-merged" <<<"$(git -C "$SMAIN" worktree list --porcelain)" && fail "wt-merged is still registered" || pass "and is no longer registered"
git -C "$SMAIN" rev-parse --verify -q "refs/heads/sc-task-a-wt-merged" >/dev/null && pass "its branch stays" || fail "its branch was removed"
dc="$(dur_calls)"
grep -q -- "$DUR/02c/task-a/wt-merged/target" <<<"$dc" && pass "cargo clean ran there with an explicit --target-dir" || fail "no cargo clean in the named root: $dc"
[ -d "$DUR/02c/task-a/wt-open" ] && ! grep -q "wt-open" <<<"$dc" && pass "an open PR is left alone" || fail "an open PR's worktree was touched"
[ -d "$DUR/02c/task-a/wt-gut" ] && [ ! -f "$DUR/02c/task-a/wt-gut/Cargo.toml" ] && ! grep -q "wt-gut" <<<"$dc" && pass "a gutted tree is never cleaned or removed, and nothing is restored" || fail "wt-gut was touched: $dc"
[ -d "$DUR/02c/task-a/wt-nogit" ] && ! grep -q "wt-nogit" <<<"$dc" && pass "a tree git cannot read is never cleaned or removed" || fail "wt-nogit was touched"
grep -q "wt-gut.*gutted: 1 tracked file(s) deleted" <<<"$out" && pass "the plan says why: gutted" || fail "no gutted reason in the plan: $out"
[ -d "$DUR/04c/review-9/wt-recent" ] && ! grep -q "wt-recent" <<<"$dc" && pass "a recently active session in the named root is left alone" || fail "the active session was touched"
[ -d "$S_GUT/wt-del" ] && pass "and the gutted checkout under /tmp stays too" || fail "wt-del removed"
gits="$(find "$DUR" -maxdepth 4 -name '.git')"
[ -n "$gits" ] && pass "nothing outside the planned worktrees was removed from the named root" || fail "named root emptied"

case_start "the report lists the DohFlow project checkouts beside the repository, and counts each cargo target once (personal-cfo-0rein.15)"
# A synthetic projects folder: neutral names, local bare repositories that read as
# their GitHub URLs through url.<bare>.insteadOf, a space and an ampersand in the
# folder name as on the machine, and no network. Every target has a Cargo.toml
# beside it, so only the registration rule could protect a sibling.
PROGS="$TMP/06 Progs & Co"
PROGS2="$TMP/progs-in-repo"
PDUR="$TMP/pdurable"
PLINK="$TMP/progs-link"
PORIG="$TMP/porigins"
TAB="$(printf '\t')"
NL="
"
mkdir -p "$PROGS" "$PORIG" "$PDUR/02a/carry"

prepo() {
  # prepo DIR URL BARE: a repository with a pushed main whose origin reads as URL.
  local d="$1" url="$2" bare="$PORIG/$3.git"
  git init -q --bare -b main "$bare"
  git init -q -b main "$d"
  (
    cd "$d" || exit 1
    printf 'target/\nnode_modules/\nvendor/core/\n' > .gitignore
    printf '[package]\nname = "x"\nversion = "0.0.0"\n' > Cargo.toml
    git add -A && git commit -q -m init
    git remote add origin "$url"
    git config url."$bare".insteadOf "$url"
    git push -q -u origin main 2>/dev/null
  )
}
ptarget() {
  # ptarget DIR tag|untagged BYTES: a cargo-shaped target directory of a known size.
  mkdir -p "$1/debug/deps"
  case "$2" in
    tag) : > "$1/CACHEDIR.TAG" ;;
    *) printf '{}\n' > "$1/.rustc_info.json" ;;
  esac
  head -c "$3" /dev/zero > "$1/debug/deps/lib.rlib"
}
pcommit() {
  # pcommit DIR FILE: a tracked Cargo.toml at FILE, committed and pushed.
  mkdir -p "$(dirname "$1/$2")"
  printf '[package]\nname = "y"\nversion = "0.0.0"\n' > "$1/$2"
  git -C "$1" add -A && git -C "$1" commit -q -m "add $2" && git -C "$1" push -q 2>/dev/null
}
pk() { du -sk "$1" | awk '{ print $1 }'; }

# verified checkouts
prepo "$PROGS/dohflow" https://github.com/dohflow/dohflow.git dohflow
pcommit "$PROGS/dohflow" apps/desktop/src-tauri/Cargo.toml
git -C "$PROGS/dohflow" worktree add -q -b br-impl-a "$PROGS/dohflow-implementation-a" main
git -C "$PROGS/dohflow-implementation-a" push -q -u origin br-impl-a 2>/dev/null
ptarget "$PROGS/dohflow-implementation-a/target" tag 300000
ptarget "$PROGS/dohflow-implementation-a/apps/desktop/src-tauri/target" tag 200000
age_wt "$PROGS/dohflow-implementation-a" 202001010000
find "$PROGS/dohflow-implementation-a/apps/desktop/src-tauri/target" -exec touch -t 202001010000 {} + 2>/dev/null

prepo "$PROGS/dohflow-shell" https://github.com/dohflow/shell-fixture.git shell-fixture
pcommit "$PROGS/dohflow-shell" src-tauri/Cargo.toml
ptarget "$PROGS/dohflow-shell/src-tauri/target" tag 400000
mkdir -p "$PROGS/dohflow-shell/src-tauri/target/aarch64-apple-ios" "$PROGS/dohflow-shell/src-tauri/target/aarch64-apple-ios-sim"
head -c 50000 /dev/zero > "$PROGS/dohflow-shell/src-tauri/target/aarch64-apple-ios/a.rlib"
head -c 50000 /dev/zero > "$PROGS/dohflow-shell/src-tauri/target/aarch64-apple-ios-sim/a.rlib"
# an ignored nested checkout with a target of its own: counted, never opened
git init -q -b main "$PROGS/dohflow-shell/vendor/core"
printf '[package]\nname = "core"\nversion = "0.0.0"\n' > "$PROGS/dohflow-shell/vendor/core/Cargo.toml"
ptarget "$PROGS/dohflow-shell/vendor/core/target" tag 600000

git -C "$PROGS/dohflow-shell" worktree add -q -b br-d25 "$PROGS/dohflow-shell-d25" main
git -C "$PROGS/dohflow-shell-d25" push -q -u origin br-d25 2>/dev/null
ptarget "$PROGS/dohflow-shell-d25/src-tauri/target" untagged 700000
mkdir -p "$PROGS/dohflow-shell-d25/src-tauri/target/aarch64-apple-ios"
printf 'edit\n' >> "$PROGS/dohflow-shell-d25/src-tauri/Cargo.toml"

git clone -q "$PORIG/shell-fixture.git" "$PROGS/dohflow-shell-review-b" 2>/dev/null
git -C "$PROGS/dohflow-shell-review-b" remote set-url origin https://github.com/dohflow/shell-fixture.git
git -C "$PROGS/dohflow-shell-review-b" config url."$PORIG/shell-fixture.git".insteadOf https://github.com/dohflow/shell-fixture.git
ptarget "$PROGS/dohflow-shell-review-b/src-tauri/target" tag 150000
( cd "$PROGS/dohflow-shell-review-b" && printf 'local\n' > local.txt && git add local.txt && git commit -q -m local-only )

prepo "$PROGS/dohflow-svc" git@github.com:dohflow/svc-fixture.git svc-fixture
pcommit "$PROGS/dohflow-svc" crates/svc/Cargo.toml
ptarget "$PROGS/dohflow-svc/crates/svc/target" tag 250000
ptarget "$PROGS/dohflow-svc/node_modules/pkg/target" tag 90000
mkdir -p "$PROGS/dohflow-svc/docs/target"; printf 'not a target\n' > "$PROGS/dohflow-svc/docs/target/readme.txt"
git -C "$PROGS/dohflow-svc" worktree add -q -b br-badidx "$PROGS/dohflow-svc-badidx" main
printf 'not an index\n' > "$(git -C "$PROGS/dohflow-svc-badidx" rev-parse --absolute-git-dir)/index"

# a registered worktree of the main checkout, in a named scratch root, left recently active
git -C "$PROGS/dohflow" worktree add -q -b br-pdur "$PDUR/02a/carry/wt" main
ptarget "$PDUR/02a/carry/wt/target" tag 100000

# named dohflow, not verified
mkdir -p "$PROGS/dohflow-notes/target"; : > "$PROGS/dohflow-notes/target/CACHEDIR.TAG"
for n in fork labs noorigin token; do git init -q -b main "$PROGS/dohflow-$n"; ptarget "$PROGS/dohflow-$n/target" tag 1000; done
git -C "$PROGS/dohflow-fork" remote add origin https://github.com/someone-else/dohflow.git
git -C "$PROGS/dohflow-labs" remote add origin git@github.com:dohflow-labs/dohflow.git
git -C "$PROGS/dohflow-token" remote add origin https://user:tok3n@github.com/dohflow/dohflow.git
mkdir -p "$PROGS/dohflow-broken"; printf 'gitdir: %s/nowhere\n' "$TMP" > "$PROGS/dohflow-broken/.git"
ln -s "$PROGS/dohflow-shell" "$PROGS/dohflow-link"

# every other directory is only counted; a regular file is not
git init -q -b main "$PROGS/trophal"; ptarget "$PROGS/trophal/target" tag 1000
git -C "$PROGS/trophal" remote add origin https://github.com/dohflow/dohflow.git
mkdir -p "$PROGS/Dohflow-caps/target" "$PROGS/notes"; : > "$PROGS/Dohflow-caps/target/CACHEDIR.TAG"
printf 'readme\n' > "$PROGS/dohflow-readme.txt"

# a projects folder that is itself a checkout, and a link to the real one
git init -q -b main "$PROGS2"; git -C "$PROGS2" remote add origin https://github.com/dohflow/dohflow.git
mkdir -p "$PROGS2/dohflow-sub/target"; : > "$PROGS2/dohflow-sub/target/CACHEDIR.TAG"
ln -s "$PROGS" "$PLINK"

run_p() { ( cd "$TMP" && "$SCRIPT" --repo "$PROGS/dohflow" --scratch-dir "$TMP/no-scratch" --scratch-root "$PDUR" --no-pr "$@" ); }
pfp_of() {
  # pfp_of PATH...: contents, names and timestamps of everything under the paths.
  {
    find "$@" -type f -exec cksum {} + 2>/dev/null | sort
    if [ "$(uname)" = Darwin ]; then find "$@" -exec stat -f '%N %m' {} + 2>/dev/null | sort
    else find "$@" -exec stat -c '%n %Y' {} + 2>/dev/null | sort; fi
  } | cksum
}
pfp_all() {
  {
    pfp_of "$PROGS" "$PROGS2" "$PDUR" "$PORIG"
    for r in "$PROGS/dohflow" "$PROGS/dohflow-shell" "$PROGS/dohflow-svc" "$PROGS/dohflow-shell-review-b"; do
      git -C "$r" worktree list --porcelain; git -C "$r" for-each-ref
    done
  } | cksum
}
pfp_others() {
  # everything in the projects folder except the two checkouts a clean may act on, and PROGS2
  local e
  set --
  for e in "$PROGS"/* "$PROGS"/.[!.]*; do
    [ -e "$e" ] || [ -L "$e" ] || continue
    case "${e##*/}" in dohflow|dohflow-implementation-a) continue ;; esac
    set -- "$@" "$e"
  done
  pfp_of "$@" "$PROGS2"
}
TRACEBIN="$TMP/tracebin"; TRACELOG="$TMP/trace.log"; mkdir -p "$TRACEBIN"
for t in git du find stat; do
  real="$(command -v "$t")"
  cat > "$TRACEBIN/$t" <<STUB
#!/usr/bin/env bash
printf '%s\t%s\t%s\n' "$t" "\$PWD" "\$*" >> "$TRACELOG"
if [ "$t" = du ]; then printf '%s\0' "\$@" >> "$TRACELOG.du"; fi
exec "$real" "\$@"
STUB
  chmod +x "$TRACEBIN/$t"
done
: > "$TRACELOG"

# --- one traced JSON run and one text run, with the fingerprint taken around both ---
before="$(pfp_all)"; : > "$CALLS"; ghbefore="$(wc -l < "$GHCALLS" | tr -d ' ')"
pjson="$( export PATH="$TRACEBIN:$PATH"; run_p --json 2>&1 )"; rcj=$?
ptext="$(run_p 2>&1)"; rct=$?
after="$(pfp_all)"
[ "$rcj" = 0 ] && [ "$rct" = 0 ] && pass "the JSON and the text report both exit 0" || fail "exit $rcj / $rct"
[ "$before" = "$after" ] && pass "read-only: the projects folders, the named root, the origins and every repository's worktrees and refs are identical before and after" || fail "the report changed something"
[ ! -s "$CALLS" ] && pass "never ran cargo" || fail "report ran cargo: $(cat "$CALLS")"
[ "$(wc -l < "$GHCALLS" | tr -d ' ')" = "$ghbefore" ] && pass "made no gh call" || fail "gh was called"

# --- the text report -----------------------------------------------------------------
psec="$(awk '/^DohFlow project checkouts/ { f = 1 } /^Idle threshold for --clean/ { f = 0 } f' <<<"$ptext")"
psec="$(sed "s|$TMP|TMP|g" <<<"$psec")"
grep -q -F -- "DohFlow project checkouts under TMP/06 Progs & Co (report only):" <<<"$psec" && pass "text: the section header names the physical projects root" || fail "text: no section header: $psec"
[ "$(grep -c -F -- '[no CACHEDIR.TAG: size only]' <<<"$psec")" = 1 ] || true
n_marked="$(grep -c -F -- '[no CACHEDIR.TAG: size only]' <<<"$psec")"
marked="$(grep -F -- '[no CACHEDIR.TAG: size only]' <<<"$psec")"
[ "$n_marked" = 1 ] && grep -q -F -- 'src-tauri/target  [no CACHEDIR.TAG: size only]' <<<"$marked" && pass "text: only the target without CACHEDIR.TAG carries the size-only marker" || fail "text: marker lines: $marked"
for want in "dohflow-notes — not a git checkout" \
            "dohflow-fork — origin is not a github.com/dohflow repository" \
            "dohflow-labs — origin is not a github.com/dohflow repository" \
            "dohflow-noorigin — origin is not a github.com/dohflow repository" \
            "dohflow-token — origin is not a github.com/dohflow repository" \
            "dohflow-broken — git cannot read it, or it is not the top of its checkout" \
            "dohflow-link — symbolic link, not followed"; do
  grep -q -F -- "  $want" <<<"$psec" && pass "text: $want" || fail "text: missing '$want'"
done
grep -q -F -- "Named dohflow but not verified (not opened, not measured):" <<<"$psec" && pass "text: the not-verified list says it is not opened or measured" || fail "text: no not-verified header"
grep -q -F -- "Other directories under the projects root: 3 (not opened, not measured)." <<<"$psec" && pass "text: other directories are counted, not named" || fail "text: other directories line: $psec"
grep -q -E -- "^Cargo target directories, each counted once: .* in 7 dir\(s\), of which .* in 1 dir\(s\) without CACHEDIR\.TAG\.$" <<<"$psec" && pass "text: the total counts 7 directories once, 1 without CACHEDIR.TAG" || fail "text: total line: $psec"
grep -q -F -- "  A size, not space a clean would return, and not a cleanup list." <<<"$psec" && pass "text: the total says it is a size and not a cleanup list" || fail "text: no size-only sentence"
# the signed sentence above is the one place the word "would" appears; nothing else in the section may
# read as a decision about cleaning
psec_rest="$(grep -v -F -- "  A size, not space a clean would return, and not a cleanup list." <<<"$psec")"
if grep -q -E -- 'WOULD|would|eligible|Safe to clean|OVER|GUTTED|merged|--clean:' <<<"$psec_rest"; then fail "text: the section reads as a cleaning decision: $(grep -E -- 'WOULD|would|eligible|Safe to clean|OVER|GUTTED|merged|--clean:' <<<"$psec_rest")"; else pass "text: no WOULD, would, eligible, Safe to clean, OVER, GUTTED, merged or --clean: in the section"; fi
pclosing="$(awk '/^Idle threshold for --clean/ { f = 1 } f' <<<"$ptext")"
grep -q -F -- "Nothing was changed." <<<"$pclosing" && pass "text: the section sits before the closing read-only line" || fail "text: closing line missing"
pboth="$ptext$NL$pjson"
for forbidden in trophal Dohflow-caps tok3n vendor/core node_modules docs/target; do
  if grep -q -F -- "$forbidden" <<<"$pboth"; then fail "output names or opens '$forbidden'"; else pass "no output line contains '$forbidden'"; fi
done

if command -v jq >/dev/null 2>&1; then
  # --- JSON: shape and compatibility ------------------------------------------------
  printf '%s' "$pjson" | jq -e . >/dev/null 2>&1 && pass "JSON: valid" || fail "JSON: invalid: $pjson"
  [ "$(jq -r '.projects.root' <<<"$pjson")" = "$PROGS" ] && pass "JSON: the default root is the parent of the repository's main worktree, as a physical path" || fail "JSON root: $(jq -c .projects <<<"$pjson" | head -c 300)"
  [ "$(jq -r 'keys_unsorted | join(",")' <<<"$pjson")" = "generated_at,idle_days_threshold,disk,local_snapshots,snapshots_may_delay_freed_space,target_cap_kib,scratch,worktrees,projects,cargo_targets_unique" ] && pass "JSON: the eight existing keys keep their order, and two keys follow" || fail "JSON keys: $(jq -r 'keys_unsorted | join(",")' <<<"$pjson")"
  pnone="$(run_p --json --projects-root "$TMP/never-made" 2>&1)"
  [ "$(jq -S 'del(.generated_at, .projects, .cargo_targets_unique)' <<<"$pjson")" = "$(jq -S 'del(.generated_at, .projects, .cargo_targets_unique)' <<<"$pnone")" ] && pass "JSON: every existing key is identical with the default root and with a root that does not exist" || fail "JSON: an existing key changed with the projects root"
  [ "$(jq -c '.projects | [.present, .report_only, .other_directories, (.checkouts|length), (.not_verified|length)]' <<<"$pnone")" = "[false,true,0,0,0]" ] && pass "JSON: a root that does not exist is present false, with empty lists and 0 other directories" || fail "JSON missing root: $(jq -c .projects <<<"$pnone")"
  [ "$(jq -r '.projects.root' <<<"$pnone")" = "$TMP/never-made" ] && pass "JSON: and its root is the path as given" || fail "JSON missing root path"
  pmiss="$(run_p --projects-root "$TMP/never-made" 2>&1)"; rcm=$?
  # the whole section, not just its first line: one line and nothing after it
  pmiss_sec="$(awk '/^DohFlow project checkouts/ { f = 1 } /^Idle threshold for --clean/ { f = 0 } f' <<<"$pmiss")"
  [ "$rcm" = 0 ] && [ "$pmiss_sec" = "DohFlow project checkouts ($TMP/never-made): not present" ] && pass "text: a root that does not exist is one line, with nothing after it, and exit 0" || fail "text missing root (exit $rcm): $pmiss_sec"
  [ "$(jq -c '.cargo_targets_unique | [.dirs, has("kib"), has("untagged_dirs")]' <<<"$pnone")" = "[3,true,true]" ] && pass "JSON: the total is kept when the projects root does not exist (the three registered-worktree targets, none from the projects folder)" || fail "JSON missing root total: $(jq -c .cargo_targets_unique <<<"$pnone")"

  # --- rows ---------------------------------------------------------------------------
  pnames="$(jq -r '[.projects.checkouts[].name] | join(" ")' <<<"$pjson")"
  pexp=""
  pwant=" dohflow dohflow-implementation-a dohflow-shell dohflow-shell-d25 dohflow-shell-review-b dohflow-svc dohflow-svc-badidx "
  for d in "$PROGS"/*/; do
    d="${d%/}"; d="${d##*/}"
    case "$pwant" in *" $d "*) pexp="$pexp $d" ;; esac
  done
  [ " $pnames" = "$pexp" ] && [ "$(jq '.projects.checkouts | length' <<<"$pjson")" = 7 ] && pass "JSON: exactly the seven verified checkouts, in folder order" || fail "JSON rows: '$pnames' expected '$pexp'"
  while IFS='|' read -r r_name r_repo r_kind r_inwt r_dirty r_unp r_nt r_tag r_nest; do
    [ -n "$r_name" ] || continue
    jq -e --arg n "$r_name" --arg r "$r_repo" --arg k "$r_kind" --arg p "$PROGS/$r_name" --arg t "$r_tag" \
      --argjson w "$r_inwt" --argjson d "$r_dirty" --argjson u "$r_unp" --argjson nt "$r_nt" --argjson ne "$r_nest" '
      .projects.checkouts[] | select(.name == $n)
      | .path == $p and .repo == $r and .kind == $k and .in_worktrees == $w and .dirty == $d
        and .unpushed_commits == $u and (.targets | length) == $nt and .nested_checkouts == $ne
        and .cargo_running == false
        and (if $t == "-" then true else all(.targets[]; .tagged == ($t == "true")) end)' <<<"$pjson" >/dev/null \
      && pass "JSON: $r_name — $r_repo, $r_kind, $r_nt target(s), $r_nest nested" || fail "JSON row $r_name: $(jq -c --arg n "$r_name" '.projects.checkouts[] | select(.name == $n)' <<<"$pjson")"
  done <<ROWS
dohflow|dohflow/dohflow|repository|true|false|0|0|-|0
dohflow-implementation-a|dohflow/dohflow|linked|true|false|0|2|true|0
dohflow-shell|dohflow/shell-fixture|repository|false|false|0|1|true|1
dohflow-shell-d25|dohflow/shell-fixture|linked|false|true|0|1|false|0
dohflow-shell-review-b|dohflow/shell-fixture|repository|false|false|1|1|true|0
dohflow-svc|dohflow/svc-fixture|repository|false|false|0|1|true|0
dohflow-svc-badidx|dohflow/svc-fixture|linked|false|null|0|0|-|0
ROWS
  grep -q -F -- "status unreadable" <<<"$psec" && pass "text: a checkout whose status cannot be read is listed, as unreadable" || fail "text: badidx not listed as unreadable"
  [ "$(jq -r '.projects.checkouts[] | select(.name == "dohflow-svc") | .targets[0].path' <<<"$pjson")" = "$PROGS/dohflow-svc/crates/svc/target" ] && pass "JSON: a target inside node_modules, and a directory named target without markers, are not listed" || fail "JSON svc targets"
  bad=0
  while IFS="$TAB" read -r t_kib t_path; do
    [ "$t_kib" = "$(pk "$t_path")" ] || { bad=1; echo "    kib $t_kib for $t_path, du -sk says $(pk "$t_path")" >&2; }
  done <<KIBS
$(jq -r '.projects.checkouts[].targets[] | [.kib, .path] | @tsv' <<<"$pjson")
KIBS
  [ "$bad" = 0 ] && pass "JSON: every target's kib equals du -sk" || fail "JSON: a target size is not du -sk"
  jq -e 'all(.projects.checkouts[]; .target_kib == ([.targets[].kib] | add // 0) and .untagged_target_kib == ([.targets[] | select(.tagged | not) | .kib] | add // 0))' <<<"$pjson" >/dev/null && pass "JSON: target_kib and untagged_target_kib are the sums of the row's targets" || fail "JSON: row sums"

  # --- fail closed ------------------------------------------------------------------
  got_nv="$(jq -r '.projects.not_verified[] | "\(.name)|\(.reason)"' <<<"$pjson" | sort)"
  exp_nv="$(printf '%s\n' \
    "dohflow-broken|git cannot read it, or it is not the top of its checkout" \
    "dohflow-fork|origin is not a github.com/dohflow repository" \
    "dohflow-labs|origin is not a github.com/dohflow repository" \
    "dohflow-link|symbolic link, not followed" \
    "dohflow-noorigin|origin is not a github.com/dohflow repository" \
    "dohflow-notes|not a git checkout" \
    "dohflow-token|origin is not a github.com/dohflow repository" | sort)"
  [ "$got_nv" = "$exp_nv" ] && pass "JSON: the seven directories named dohflow that fail a check are listed with their reasons" || fail "JSON not_verified: $got_nv"
  [ "$(jq '.projects.other_directories' <<<"$pjson")" = 3 ] && pass "JSON: three other directories counted; the regular file is not" || fail "JSON other_directories: $(jq '.projects.other_directories' <<<"$pjson")"
  pjson2="$(run_p --json --projects-root "$PROGS2" 2>&1)"
  [ "$(jq -c '[(.projects.checkouts | length), (.projects.not_verified | map(.name + "|" + .reason))]' <<<"$pjson2")" = '[0,["dohflow-sub|not a git checkout"]]' ] && pass "a projects folder that is itself a checkout lists nothing from the checkout above it" || fail "projects folder inside a checkout: $(jq -c .projects <<<"$pjson2")"

  # --- counted once -------------------------------------------------------------------
  n_entries="$(jq '([.worktrees[].targets[]] | length) + ([.scratch.sessions[].targets[]] | length) + ([.projects.checkouts[].targets[]] | length)' <<<"$pjson")"
  [ "$n_entries" = 10 ] && pass "the worktree, scratch and project lists hold 10 target entries between them" || fail "entries: $n_entries"
  sum7=0
  for t in "$PROGS/dohflow-implementation-a/target" "$PROGS/dohflow-implementation-a/apps/desktop/src-tauri/target" "$PDUR/02a/carry/wt/target" \
           "$PROGS/dohflow-shell/src-tauri/target" "$PROGS/dohflow-shell-d25/src-tauri/target" "$PROGS/dohflow-shell-review-b/src-tauri/target" \
           "$PROGS/dohflow-svc/crates/svc/target"; do
    sum7=$((sum7 + $(pk "$t")))
  done
  [ "$(jq -c '.cargo_targets_unique | [.dirs, .kib, .untagged_dirs, .untagged_kib]' <<<"$pjson")" = "[7,$sum7,1,$(pk "$PROGS/dohflow-shell-d25/src-tauri/target")]" ] && pass "JSON: cargo_targets_unique counts 7 directories once, with the du -sk sum, 1 of them untagged" || fail "cargo_targets_unique: $(jq -c .cargo_targets_unique <<<"$pjson") expected 7 $sum7"
  plink="$(run_p --json --projects-root "$PLINK" 2>&1)"
  [ "$(jq -c '[.projects.root, [.projects.checkouts[].path], .cargo_targets_unique]' <<<"$plink")" = "$(jq -c '[.projects.root, [.projects.checkouts[].path], .cargo_targets_unique]' <<<"$pjson")" ] && pass "a symbolic link to the projects folder gives the same physical paths and the same total" || fail "projects root through a link differs"

  # --- a size and nothing more -------------------------------------------------------
  d25t="$PROGS/dohflow-shell-d25/src-tauri/target"
  [ "$(jq --arg t "$d25t" '[.worktrees[] | (.targets[]?.path, .target_dirs[]?) | select(. == $t)] | length' <<<"$pjson")" = 0 ] && [ "$(jq --arg t "$d25t" '[.scratch.sessions[].targets[].path | select(. == $t)] | length' <<<"$pjson")" = 0 ] && pass "the target without CACHEDIR.TAG is in no worktree or scratch list" || fail "the untagged target leaked into a cleaning list"
  jq -e 'any(.projects.checkouts[]; has("clean_eligible") or has("skip_reason") or has("over_cap") or has("idle_days") or has("pr_state"))' <<<"$pjson" >/dev/null && fail "a project row carries an eligibility, cap, idle or PR field" || pass "no project row has clean_eligible, skip_reason, over_cap, idle or PR fields"
  [ "$(jq -r '[.worktrees[] | select(.clean_eligible) | .path] | join(",")' <<<"$pjson")" = "$PROGS/dohflow-implementation-a" ] && pass "eligibility in .worktrees[] is as before: only the idle registered worktree" || fail "eligible: $(jq -r '[.worktrees[] | select(.clean_eligible) | .path] | join(",")' <<<"$pjson")"
  [ "$(jq -c '.scratch.tier2_candidates' <<<"$pjson")" = "[]" ] && pass "no scratch candidate" || fail "tier2_candidates: $(jq -c '.scratch.tier2_candidates' <<<"$pjson")"
  cc_out="$( cd "$PROGS/dohflow-shell-d25" && DEV_HYGIENE_TESTING=1 DEV_HYGIENE_CAP_KIB=1 "$SCRIPT" --cap-check 2>&1 )"; rcc=$?
  [ "$rcc" = 0 ] && grep -q -F -- "no cargo target dir" <<<"$cc_out" && pass "--cap-check in the checkout with an untagged target still sees no cargo target dir, and exits 0 over a 1 KiB cap" || fail "--cap-check (exit $rcc): $cc_out"

  # --- nothing foreign is touched --------------------------------------------------
  bad=0
  for nm in dohflow-notes dohflow-link trophal Dohflow-caps notes; do
    if grep -q -F -- "$PROGS/$nm" "$TRACELOG"; then bad=1; echo "    a traced call names $PROGS/$nm: $(grep -F -- "$PROGS/$nm" "$TRACELOG" | head -n 3)" >&2; fi
  done
  [ "$bad" = 0 ] && pass "traced: no git, du, find or stat call names a link, a non-git folder or an other directory" || fail "traced: a foreign path was used"
  bad=0
  for nm in dohflow-fork dohflow-labs dohflow-noorigin dohflow-token dohflow-broken; do
    while IFS= read -r line; do
      [ -n "$line" ] || continue
      case "$line" in
        *"rev-parse --show-toplevel"|*"config --get remote.origin.url") ;;
        *) bad=1; echo "    a traced call on $nm: $line" >&2 ;;
      esac
    done <<TRACED
$(grep -F -- "$PROGS/$nm" "$TRACELOG")
TRACED
  done
  [ "$bad" = 0 ] && pass "traced: a not-verified checkout is touched only by rev-parse --show-toplevel and config --get remote.origin.url" || fail "traced: a not-verified checkout was used further"
  bad=0
  while IFS="$TAB" read -r tool _cwd args; do
    case "$tool" in find|du|stat) ;; *) continue ;; esac
    work="$args"; rest=""
    # (no ${var//"pattern"/} here: bash 3.2 mangles a quoted pattern that holds an ampersand)
    while :; do
      case "$work" in
        *"$PROGS/"*) rest="$rest${work%%"$PROGS/"*}"; work="${work#*"$PROGS/"}" ;;
        *) rest="$rest$work"; break ;;
      esac
    done
    case "$rest" in *"$PROGS"*) bad=1; echo "    $tool is given the projects folder itself: $args" >&2 ;; esac
  done < "$TRACELOG"
  [ "$bad" = 0 ] && pass "traced: no find, du or stat is given the projects folder itself" || fail "traced: the projects folder was walked"
  [ -s "$TRACELOG" ] && pass "traced: the wrappers saw the run (the checks above are not vacuous)" || fail "traced: the log is empty"
  grep -Fq -- "-C $PROGS/dohflow-shell status --porcelain=v2 --branch --ignore-submodules=dirty -- . :(exclude,literal)vendor/core" "$TRACELOG" &&
    ! grep -Fq -- "$PROGS/dohflow-shell/vendor/core" "$TRACELOG" &&
    pass "traced: ignored checkout excluded from parent status" || fail "missing ignored exclusion or nested access"
  grep -Fq -- "-C $PROGS/dohflow-svc-badidx ls-files -s -z" "$TRACELOG" &&
    ! grep -Fq -- "-C $PROGS/dohflow-svc-badidx status" "$TRACELOG" &&
    pass "traced: corrupt index stops status" || fail "index failure did not stop status"

  # --- paths that cannot be split, nested checkouts and options without a value ---------
  # A verified checkout whose tree holds: a target under a directory named with a newline
  # (its last component alone, "notes/target", is a real tagged target of a sibling folder
  # when read relative to the working directory), a node_modules holding a checkout, a nested
  # checkout holding another, and a nested checkout that is itself named target.
  PEDGE="$TMP/progs-edge"
  mkdir -p "$PEDGE"
  prepo "$TMP/pedge-main" https://github.com/dohflow/pedge-main.git pedge-main
  prepo "$PEDGE/dohflow-demo" https://github.com/dohflow/demo-fixture.git demo-fixture
  pcommit "$PEDGE/dohflow-demo" crates/x/Cargo.toml
  ptarget "$PEDGE/dohflow-demo/crates/x/target" tag 120000
  ptarget "$PEDGE/dohflow-demo/build${NL}notes/target" untagged 84000
  ptarget "$PEDGE/notes/target" tag 84000
  mkdir -p "$PEDGE/dohflow-demo/node_modules/test"; git init -q "$PEDGE/dohflow-demo/node_modules/test"
  git init -q "$PEDGE/dohflow-demo/vendor"; git init -q "$PEDGE/dohflow-demo/vendor/inner"
  ptarget "$PEDGE/dohflow-demo/vendor/target" tag 70000
  ptarget "$PEDGE/dohflow-demo/vendor/inner/target" tag 70000
  mkdir -p "$PEDGE/dohflow-demo/sub"; git init -q "$PEDGE/dohflow-demo/sub/target"
  : > "$PEDGE/dohflow-demo/sub/target/CACHEDIR.TAG"; head -c 60000 /dev/zero > "$PEDGE/dohflow-demo/sub/target/blob"
  odd="dohflow-with${TAB}tab${NL}"
  plain="dohflow-x${TAB}y${NL}z"
  mkdir -p "$PEDGE/$plain"
  prepo "$PEDGE/$odd" https://github.com/dohflow/odd.git odd
  ptarget "$PEDGE/$odd/target" tag 48000
  sub=$'x\ty\037"\\n'
  ptarget "$PEDGE/dohflow-demo/$sub/target" untagged 44000
  run_e() { ( cd "$PEDGE" && "$SCRIPT" --repo "$TMP/pedge-main" --projects-root "$PEDGE" --scratch-dir "$TMP/no-scratch" --scratch-root "$TMP/no-durable" --no-pr "$@" ); }
  : > "$TRACELOG"; : > "$TRACELOG.du"
  ejson="$( export PATH="$TRACEBIN:$PATH"; run_e --json 2>&1 )"; rce=$?
  etext="$(run_e 2>&1)"
  [ "$rce" = 0 ] && printf '%s' "$ejson" | jq -e . >/dev/null 2>&1 && pass "JSON: valid when a folder name holds a tab or a newline" || fail "JSON edge (exit $rce): $ejson"
  jq -e --arg odd "$odd" --arg plain "$plain" --arg root "$PEDGE" '.projects |
    [.checkouts[].name] == ["dohflow-demo",$odd] and .other_directories == 1 and
    .checkouts[1].path == ($root+"/"+$odd) and .checkouts[0].nested_checkouts == 2 and
    .not_verified == [{name:$plain,reason:"not a git checkout"}]' <<<"$ejson" >/dev/null &&
    pass "JSON: control characters round-trip in verified and unverified names" || fail "JSON edge membership"
  t1="$PEDGE/dohflow-demo/build${NL}notes/target"; t2="$PEDGE/dohflow-demo/crates/x/target"
  t3="$PEDGE/dohflow-demo/$sub/target"; t4="$PEDGE/$odd/target"
  # du echoes its operand, which can itself span lines. Only the first field is a size.
  edge_kib() { du -sk "$1" | awk 'NR == 1 { print $1 }'; }
  uk=$(( $(edge_kib "$t1") + $(edge_kib "$t3") ))
  total=$(( uk + $(edge_kib "$t2") + $(edge_kib "$t4") ))
  jq -e --arg a "$t1" --arg b "$t2" --arg c "$t3" --arg d "$t4" --argjson k "$total" --argjson u "$uk" '
    [.projects.checkouts[].targets[].path] == [$a,$b,$c,$d] and
    .cargo_targets_unique == {dirs:4,kib:$k,untagged_dirs:2,untagged_kib:$u}' <<<"$ejson" >/dev/null &&
    pass "JSON: intact target paths and exact sizes, including record separators" || fail "JSON edge targets or total"
  printf '%s\0' -sk "$t1" -sk "$t2" -sk "$t3" -sk "$t4" | cmp -s - "$TRACELOG.du" &&
    pass "traced: exactly four intact du operands, no split or sibling path" || fail "unexpected du operands"
  grep -Fxq "  $PEDGE/dohflow-with\ttab\n" <<<"$etext" && grep -Fxq '  dohflow-x\ty\nz — not a git checkout' <<<"$etext" &&
    grep -Fq '  build\nnotes/target  [no CACHEDIR.TAG: size only]' <<<"$etext" &&
    grep -Fq '  x\ty\u001f\"\\n/target  [no CACHEDIR.TAG: size only]' <<<"$etext" &&
    pass "text: escaped paths stay on one line" || fail "text edge paths"
  bad=0
  while IFS="$TAB" read -r tool _cwd args; do
    case "$tool" in find|stat) ;; *) continue ;; esac
    case "$args" in *"$PEDGE"*|*notes/target*|*vendor*) bad=1; echo "    $tool was given: $args" >&2 ;; esac
  done < "$TRACELOG"
  [ "$bad" = 0 ] && pass "traced: no find or stat is given anything under the checkout or the projects folder" || fail "traced: find or stat reached a project path"
  eall="$(sed "s|$TMP|TMP|g" <<<"$ejson$NL$etext")"
  if grep -q -E -- '/notes/target|vendor|node_modules|sub/target|inner' <<<"$eall"; then fail "the output names a foreign or nested path"; else pass "no output line names the sibling, node_modules or nested directories"; fi
  grep -q -F -- "nested checkouts: 2 (counted, not opened)" <<<"$etext" && pass "text: two nested checkouts are counted (the one holding another, and the one named target); the one in node_modules is not" || fail "text nested: $(grep -F nested <<<"$etext")"

  # Neither logical folding of link/.. nor stripping a trailing newline may select PEDGE.
  mkdir -p "$TMP/intended/child" "$PEDGE$NL" "$TMP/search/intended/dohflow-z"
  ln -s "$TMP/intended/child" "$PEDGE/link"
  ln -s "$PEDGE$NL" "$TMP/newline-link"
  check_root() {
    local result
    : > "$TRACELOG"; : > "$TRACELOG.du"
    result="$(cd "$TMP" && CDPATH="$TMP/search" PATH="$TRACEBIN:$PATH" "$SCRIPT" --repo "$TMP/pedge-main" \
      --scratch-dir "$TMP/no-scratch" --scratch-root "$TMP/no-durable" --no-pr --json --projects-root "$1")" &&
      jq -e --arg root "$2" --argjson others "$4" '.projects.root == $root and .projects.present and .projects.checkouts == [] and
        .projects.not_verified == [] and .projects.other_directories == $others and .cargo_targets_unique.dirs == 0' <<<"$result" >/dev/null &&
      [ -s "$TRACELOG" ] && [ ! -s "$TRACELOG.du" ] && ! grep -Fq "$PEDGE/" "$TRACELOG" &&
      pass "physical root: $3, no sibling access" || fail "wrong root or foreign access: $3"
  }
  check_root "$PEDGE/link/.." "$TMP/intended" 'link/..' 1
  check_root "$TMP/newline-link" "$PEDGE$NL" 'alias ending in newline' 0
  check_root intended "$TMP/intended" 'relative path despite CDPATH' 1
  ctext="$(run_p --projects-root "$PEDGE$NL" 2>&1)"
  grep -Fxq "DohFlow project checkouts under $PEDGE\n (report only):" <<<"$ctext" && pass "text: root escaped on one line" || fail "text control root"

  # an option in place of the value is a missing value
  for opt in --json --cap-check --clean --report -x; do
    : > "$CALLS"
    um="$(run_p --projects-root "$opt" 2>&1)"; rcu=$?
    [ "$rcu" = 64 ] && grep -q -F -- "--projects-root needs a path" <<<"$um" && [ ! -s "$CALLS" ] && pass "--projects-root $opt: usage error 64 before anything runs" || fail "--projects-root $opt (exit $rcu): $um"
  done

  # --- --clean, --clean --scratch and --cap-check never use the projects folder ---
  : > "$CALLS"
  um="$(run_p --projects-root "$PROGS" --clean --yes 2>&1)"; rcu=$?
  [ "$rcu" = 64 ] && grep -q -F -- "--projects-root" <<<"$um" && [ ! -s "$CALLS" ] && pass "--projects-root with --clean: usage error 64, nothing run" || fail "--projects-root --clean (exit $rcu): $um"
  um="$( cd "$PROGS/dohflow-shell-d25" && "$SCRIPT" --cap-check --projects-root "$PROGS" 2>&1 )"; rcu=$?
  [ "$rcu" = 64 ] && grep -q -F -- "--projects-root" <<<"$um" && pass "--projects-root with --cap-check: usage error 64" || fail "--projects-root --cap-check (exit $rcu): $um"
  um="$( cd "$TMP" && "$SCRIPT" --verify-tree "$PROGS/dohflow" --projects-root "$PROGS" 2>&1 )"; rcu=$?
  [ "$rcu" = 64 ] && grep -q -F -- "--projects-root" <<<"$um" && pass "--projects-root with --verify-tree: usage error 64" || fail "--projects-root --verify-tree (exit $rcu): $um"
  um="$(run_p --projects-root 2>&1)"; rcu=$?
  [ "$rcu" = 64 ] && pass "--projects-root without a value: usage error 64" || fail "--projects-root alone (exit $rcu): $um"
  um="$(run_p --projects-root "" 2>&1)"; rcu=$?
  [ "$rcu" = 64 ] && pass "--projects-root with an empty value: usage error 64" || fail "--projects-root '' (exit $rcu): $um"
  # --clean anywhere on the line is refused, even when a later --report puts the mode back
  for combo in "--clean --report --projects-root X --json" "--projects-root X --clean --report --json" \
               "--report --projects-root X --clean --report"; do
    : > "$CALLS"; : > "$TRACELOG"
    # the folder name holds spaces, so substitute it for the placeholder word by word
    set --
    for w in $combo; do if [ "$w" = X ]; then set -- "$@" "$PROGS"; else set -- "$@" "$w"; fi; done
    um="$( export PATH="$TRACEBIN:$PATH"; run_p "$@" 2>&1 )"; rcu=$?
    [ "$rcu" = 64 ] && grep -q -F -- "--projects-root" <<<"$um" && [ ! -s "$CALLS" ] && [ ! -s "$TRACELOG" ] &&
      pass "mixed mode ($combo): usage error 64 before any inspection" || fail "mixed mode ($combo) exit $rcu: $um"
  done

  # --- a nested checkout is counted and never opened: a real initialized submodule ---
  # `git status` starts a status of its own inside an initialized submodule and reads that
  # working tree, unless told not to. The checkout below holds one, with a tagged target and an
  # untracked file inside it that only an opened submodule could show.
  PSUB="$TMP/progs-sub"; mkdir -p "$PSUB"
  git init -q -b main "$TMP/sm-src"; git -C "$TMP/sm-src" commit -q --allow-empty -m sm
  prepo "$PSUB/dohflow-sm" https://github.com/dohflow/sm-fixture.git sm-fixture
  git -C "$PSUB/dohflow-sm" -c protocol.file.allow=always submodule add -q "$TMP/sm-src" vendor/sub >/dev/null 2>&1
  git -C "$PSUB/dohflow-sm" commit -q -m "add submodule" && git -C "$PSUB/dohflow-sm" push -q 2>/dev/null
  ptarget "$PSUB/dohflow-sm/vendor/sub/target" tag 33000
  printf 'x\n' > "$PSUB/dohflow-sm/vendor/sub/untracked.txt"
  run_s() { ( cd "$PSUB" && "$SCRIPT" --repo "$TMP/pedge-main" --projects-root "$PSUB" --scratch-dir "$TMP/no-scratch" --scratch-root "$TMP/no-durable" --no-pr "$@" ); }
  T2="$TMP/trace2-sub.json"
  # control: plain git status in that checkout does start a child status in the submodule
  : > "$T2"; GIT_TRACE2_EVENT="$T2" git -C "$PSUB/dohflow-sm" status --porcelain=v2 --branch >/dev/null 2>&1
  if grep -q -F '"argv":["git","status"' "$T2"; then sm_control=1; else sm_control=0; echo "    note — this git does not start a child status in a submodule; the trace check below is not discriminating here" >&2; fi
  : > "$T2"; : > "$TRACELOG"; : > "$TRACELOG.du"
  sjson="$( export PATH="$TRACEBIN:$PATH" GIT_TRACE2_EVENT="$T2"; run_s --json 2>&1 )"; rcs=$?
  [ "$rcs" = 0 ] && jq -e '.projects | .present and ([.checkouts[].name] == ["dohflow-sm"]) and .other_directories == 0 and
      .checkouts[0].nested_checkouts == 1 and .checkouts[0].targets == [] and .checkouts[0].dirty == null and
      .checkouts[0].head != null and .checkouts[0].branch == "main" and
      .checkouts[0].kind == "repository"' <<<"$sjson" >/dev/null &&
    jq -e '.cargo_targets_unique.dirs == 0' <<<"$sjson" >/dev/null &&
    pass "submodule: counted, not compared, no target taken from it" || fail "submodule JSON (exit $rcs): $sjson"
  stext="$(run_s --report)"
  grep -Fq 'main; no own changes; nested checkouts not compared;' <<<"$stext" &&
    pass "text: incomplete comparison is not clean" || fail "missing not-compared state"
  if grep -q -F -e '"argv":["git","status"' -e '"cd":"vendor/sub"' "$T2"; then
    fail "Trace2: git started a status inside the submodule"
  else
    pass "Trace2: no status is started inside the submodule (control ${sm_control}: plain git status does start one)"
  fi
  sm="$PSUB/dohflow-sm"
  [ ! -s "$TRACELOG.du" ] && ! grep -Fq -- "$sm/vendor/sub" "$TRACELOG" &&
    grep -Fq -- "-C $sm status --porcelain=v2 --branch --ignore-submodules=dirty -- . :(exclude,literal)vendor/sub" "$TRACELOG" &&
    pass "traced: submodule excluded from parent status and measurement" || fail "missing submodule exclusion or nested access"
  if [ "$EUID" = 0 ]; then
    echo '    note — root can still read a mode 000 file; skipping permission probe' >&2
  else
    chmod 000 "$sm/vendor/sub/.git"
    git -C "$sm" status --porcelain=v2 --branch --ignore-submodules=dirty >/dev/null 2>&1; control_rc=$?
    denied="$(run_s --json)"; denied_rc=$?
    chmod 644 "$sm/vendor/sub/.git"
    [ "$control_rc" = 128 ] && [ "$denied_rc" = 0 ] &&
      jq -e --argjson before "$sjson" '.projects.checkouts == $before.projects.checkouts' <<<"$denied" >/dev/null &&
      pass "denied submodule metadata breaks unrestricted status but not the report" || fail "denied metadata: control $control_rc, report $denied_rc or row changed"
  fi
  git -C "$PSUB/dohflow-sm/vendor/sub" commit -q --allow-empty -m moved
  sjson2="$(run_s --json 2>&1)"
  jq -e '.projects.checkouts[0] | .dirty == null and .head != null and .nested_checkouts == 1' <<<"$sjson2" >/dev/null &&
    pass "moved submodule is not compared" || fail "moved submodule: $sjson2"
  printf '\n' >> "$sm/Cargo.toml"
  stext="$(run_s --report)"
  grep -Fq 'main; UNCOMMITTED CHANGES;' <<<"$stext" && pass "text: tracked parent edit" || fail "missed tracked parent edit"

  for nm in embedded untracked deep; do
    prepo "$PSUB/dohflow-$nm" "https://github.com/dohflow/$nm.git" "$nm"
  done
  emb="$PSUB/dohflow-embedded"; un="$PSUB/dohflow-untracked"; deep="$PSUB/dohflow-deep"
  git init -q -b main "$emb/inner" && git -C "$emb/inner" commit -q --allow-empty -m init
  git -C "$emb" add inner 2>/dev/null && git -C "$emb" commit -q -m embedded
  git init -q -b main "$un/tools/inner" && git -C "$un/tools/inner" commit -q --allow-empty -m init
  # Index-only gitlinks: no .git marker to guide the walk, including one below a target.
  oid="$(git -C "$deep" rev-parse HEAD)"
  git -C "$deep" update-index --add --cacheinfo "160000,$oid,a/b/c/d/sub" --cacheinfo "160000,$oid,lib" --cacheinfo "160000,$oid,target/sub"
  ptarget "$deep/lib/target" tag 1000; ptarget "$deep/target" tag 1000
  : > "$TRACELOG"; : > "$TRACELOG.du"
  subrows="$(export PATH="$TRACEBIN:$PATH"; run_s --json)"
  jq -e '.projects.checkouts | length == 4 and all(.[]; .head != null and .targets == [] and
    (if .name == "dohflow-sm" then .dirty == true else .dirty == null end) and
    .nested_checkouts == (if .name == "dohflow-deep" then 0 else 1 end))' <<<"$subrows" >/dev/null &&
    pass "parent edit detected; embedded, untracked and index-only paths not compared" || fail "nested rows: $subrows"
  [ ! -s "$TRACELOG.du" ] && grep -Fq ':(exclude,literal)a/b/c/d/sub' "$TRACELOG" &&
    pass "gitlinks excluded even beyond walk depth; no measurement through a gitlink" || fail "deep gitlink boundary"
  : > "$un/tools/x.txt"
  subrows="$(run_s --json)"
  jq -e '.projects.checkouts[] | select(.name == "dohflow-untracked") | .dirty == true' <<<"$subrows" >/dev/null &&
    pass "untracked parent file beside nested checkout detected" || fail "missed untracked parent file"

  # --- a gitlink spelled differently from its directory (a case-insensitive volume) ---
  # Index entries Lib and Build/target/sub; directories lib and build/target hold tagged targets
  # whose size is a payload only du could add. Whether the two spellings name one directory is a
  # property of this volume, so the expectation follows it: the same directory is never measured
  # or listed, and two distinct directories (a case-sensitive volume) still are.
  PAL="$TMP/progs-alias"; mkdir -p "$PAL"
  al="$PAL/dohflow-alias"
  prepo "$al" https://github.com/dohflow/alias-fixture.git alias-fixture
  al_oid="$(git -C "$al" rev-parse HEAD)"
  git -C "$al" update-index --add --cacheinfo "160000,$al_oid,Lib" --cacheinfo "160000,$al_oid,Build/target/sub"
  mkdir -p "$al/lib" "$al/build"
  ptarget "$al/lib/target" tag 98304; ptarget "$al/build/target" tag 98304; ptarget "$al/src/target" tag 4096
  if [ "$al/Lib" -ef "$al/lib" ] && [ "$al/Build" -ef "$al/build" ]; then al_same=1; else al_same=0; fi
  run_a() { ( cd "$PAL" && "$SCRIPT" --repo "$TMP/pedge-main" --projects-root "$PAL" --scratch-dir "$TMP/no-scratch" --scratch-root "$TMP/no-durable" --no-pr "$@" ); }
  : > "$TRACELOG"; : > "$TRACELOG.du"
  ajson="$( export PATH="$TRACEBIN:$PATH"; run_a --json 2>&1 )"; rca=$?
  al_kib=$(( $(pk "$al/src/target") ))
  if [ "$al_same" = 1 ]; then
    [ "$rca" = 0 ] && jq -e --arg a "$al/src/target" --argjson k "$al_kib" '.projects.checkouts[0].targets == [{path:$a,kib:$k,tagged:true}] and
      .cargo_targets_unique.dirs == 1 and .cargo_targets_unique.kib == $k' <<<"$ajson" >/dev/null &&
      printf '%s\0' -sk "$al/src/target" | cmp -s - "$TRACELOG.du" &&
      pass "case alias (this volume folds case): the aliased gitlink and the target above one are never measured or listed; a sibling target is" ||
      fail "case alias: exit $rca $ajson"
  else
    echo "    note — this volume keeps Lib and lib apart; checking that distinct paths are still measured" >&2
    [ "$rca" = 0 ] && jq -e '[.projects.checkouts[0].targets[].path | sub("^.*/dohflow-alias/"; "")] | sort == ["build/target","lib/target","src/target"]' <<<"$ajson" >/dev/null &&
      pass "case-sensitive volume: distinct spellings are distinct paths and stay measured" || fail "case-sensitive alias: exit $rca $ajson"
  fi

  # An index path below a nested checkout must not be resolved while walking
  # a sibling. Trace Bash itself: an external stat wrapper cannot see -ef.
  mkdir -p "$al/tools/inner/sub"
  git init -q -b main "$al/tools/inner"
  git -C "$al" update-index --add --cacheinfo "160000,$al_oid,tools/inner/sub"
  ptarget "$al/src/a/target" tag 4096
  boundary="$(/bin/bash -x "$SCRIPT" --repo "$TMP/pedge-main" --projects-root "$PAL" \
    --scratch-dir "$TMP/no-scratch" --scratch-root "$TMP/no-durable" --no-pr --json 2>"$TMP/walk.trace")"
  jq -e --arg t "$al/src/a/target" '.projects.checkouts[0] | .head != null and .nested_checkouts == 1 and
    any(.targets[]; .path == $t and .kib > 0)' <<<"$boundary" >/dev/null &&
    grep -Fq 'src/a/target' "$TMP/walk.trace" && ! grep -E ' -ef .*tools/inner/sub' "$TMP/walk.trace" >/dev/null &&
    pass "sibling measured without resolving a gitlink through a nested checkout" || fail "crossed pruned parent or missed sibling"

  # The same boundary must be excluded in the index's spelling, even if
  # the parent ignores the on-disk name. A distinct tracked sibling stays visible.
  ax="$PAL/dohflow-prefix"
  prepo "$ax" https://github.com/dohflow/prefix-fixture.git prefix-fixture
  git init -q -b main "$ax/vendor/core"
  mkdir -p "$ax/vendor/Core"
  cp "$ax/Cargo.toml" "$ax/vendor/Core/a.txt"
  blob="$(git -C "$ax" rev-parse HEAD:Cargo.toml)"
  git -C "$ax" update-index --add --cacheinfo "100644,$blob,vendor/Core/a.txt" && git -C "$ax" commit -q -m prefix
  : > "$TRACELOG"
  brow="$(export PATH="$TRACEBIN:$PATH"; run_a --json | jq '.projects.checkouts[] | select(.name == "dohflow-prefix")')"
  if [ "$ax/vendor/Core" -ef "$ax/vendor/core" ]; then
    jq -e '.dirty == null and .branch == "main" and .head != null' <<<"$brow" >/dev/null &&
      grep -Fq ':(exclude,literal)vendor/Core' "$TRACELOG" && grep -Fq ':(exclude,literal)vendor/core' "$TRACELOG" &&
      pass "ignored nested checkout: both spellings excluded, comparison incomplete" || fail "missed tracked alias: $brow"
    printf 'edit\n' >> "$ax/Cargo.toml"
  else
    jq -e '.dirty == false and .head != null' <<<"$brow" >/dev/null && ! grep -Fq ':(exclude,literal)vendor/Core' "$TRACELOG" &&
      pass "distinct tracked sibling compared" || fail "conflated distinct index path: $brow"
    printf 'edit\n' >> "$ax/vendor/Core/a.txt"
  fi
  run_a --json | jq -e '.projects.checkouts[] | select(.name == "dohflow-prefix") | .dirty == true and .head != null' >/dev/null &&
    pass "parent edit outside the excluded directory reported" || fail "lost parent edit beside an exclusion"

  # With no complete index, even finding a target may cross a gitlink. Fail
  # before the first record and after a real prefix, beside a healthy checkout.
  bounds="$TMP/progs-boundaries"
  good="$bounds/dohflow-good"
  prepo "$good" https://github.com/dohflow/good.git good
  for nm in empty partial; do
    badidx="$bounds/dohflow-$nm"
    prepo "$badidx" "https://github.com/dohflow/$nm.git" "$nm"
    oid="$(git -C "$badidx" rev-parse HEAD)"
    git -C "$badidx" update-index --add --cacheinfo "160000,$oid,lib" --cacheinfo "160000,$oid,build/target/sub"
    ptarget "$badidx/lib/target" tag 8192; ptarget "$badidx/build/target" tag 8192
    mkdir -p "$badidx/build/target/sub"
  done
  mkdir "$TMP/fault"
  cat > "$TMP/fault/git" <<STUB
#!/bin/bash
if [ "\$3" = ls-files ] && [ "\$2" = "$bounds/dohflow-partial" ]; then
  "$TRACEBIN/git" "\$@" -- Cargo.toml
  exit 128
fi
if [ "\$3" = ls-files ] && [ "\$2" = "$bounds/dohflow-empty" ]; then
  printf 'empty index failure\\n' >> "$TRACELOG"
  exit 128
fi
exec "$TRACEBIN/git" "\$@"
STUB
  chmod +x "$TMP/fault/git"
  # Both live and dangling links are markers for pruning, never regular
  # Cargo files. Even a dangling tag prevents the no-tag fallback.
  git init -q -b main "$good/vendor/core"
  cp "$good/Cargo.toml" "$good/vendor/core/file"
  for nm in file dangling; do
    ptarget "$good/$nm/target" tag 8192
    ln -s "../vendor/core/$nm" "$good/$nm/.git"
    mkdir -p "$good/tag-$nm/target" "$good/info-$nm/target"
    ln -s "../../vendor/core/$nm" "$good/tag-$nm/target/CACHEDIR.TAG"
    : > "$good/tag-$nm/target/.rustc_info.json"
    ln -s "../../vendor/core/$nm" "$good/info-$nm/target/.rustc_info.json"
  done
  mkdir "$bounds/dohflow-linkgit"
  ln -s "$good/vendor/core/.git" "$bounds/dohflow-linkgit/.git"
  ptarget "$good/src/target" tag 4096; ptarget "$good/test/target" untagged 4096
  : > "$TRACELOG"; : > "$TRACELOG.du"
  bounded="$(PATH="$TMP/fault:$TRACEBIN:$PATH" /bin/bash -x "$SCRIPT" --repo "$TMP/pedge-main" --projects-root "$bounds" \
    --scratch-dir "$TMP/no-scratch" --scratch-root "$TMP/no-durable" --no-pr --json 2>"$TMP/bounds.trace")"
  jq -e '.projects.checkouts | map(select(.name != "dohflow-good")) | length == 2 and
    all(.[]; .head == null and .branch == null and .dirty == null and .targets == [] and .target_kib == 0)' <<<"$bounded" >/dev/null &&
    grep -Fq 'empty index failure' "$TRACELOG" && grep -Fq 'dohflow-partial ls-files -s -z -- Cargo.toml' "$TRACELOG" &&
    ! grep -E 'dohflow-(empty|partial) (status|check-ignore)' "$TRACELOG" >/dev/null &&
    grep -Fq "project_walk $good" "$TMP/bounds.trace" && ! grep -E 'project_walk .*dohflow-(empty|partial)' "$TMP/bounds.trace" >/dev/null &&
    pass "failed and partial indexes: unreadable rows, no walk or status" || fail "walk or comparison without a complete index"
  jq -e --argjson k "$(( $(pk "$good/src/target") + $(pk "$good/test/target") ))" '
    .cargo_targets_unique.dirs == 2 and .cargo_targets_unique.kib == $k and
    .projects.not_verified == [{name:"dohflow-linkgit",reason:"symbolic link, not followed"}] and
    (.projects.checkouts[] | select(.name == "dohflow-good") | .head != null and .nested_checkouts == 3 and
      [.targets[].tagged] == [true,false])' <<<"$bounded" >/dev/null &&
    printf '%s\0' -sk "$good/src/target" -sk "$good/test/target" | cmp -s - "$TRACELOG.du" &&
    ! grep -E ' -[ef] .*/(file|dangling)/\.git ' "$TMP/bounds.trace" >/dev/null &&
    pass "healthy sibling: linked markers pruned without following; only regular markers measured" || fail "marker or sibling measurement boundary"
  GIT_INDEX_FILE="$TMP/pedge-main/.git/index" run_s --json | jq -e '.projects.checkouts[] |
    select(.name == "dohflow-deep") | .targets == [] and .head != null and .dirty == null' >/dev/null &&
    pass "an inherited index cannot hide project gitlinks" || fail "project walk used another index"

  # --- a pathspec mode inherited from the caller must not change the report ---
  : > "$TRACELOG"
  ref="$(run_s --json 2>/dev/null)"
  for mode in GIT_LITERAL_PATHSPECS GIT_GLOB_PATHSPECS GIT_NOGLOB_PATHSPECS GIT_ICASE_PATHSPECS; do
    inherited="$( export "$mode=1"; run_s --json 2>/dev/null )"; rci=$?
    [ "$rci" = 0 ] && [ "$(jq -S -c .projects <<<"$inherited")" = "$(jq -S -c .projects <<<"$ref")" ] &&
      pass "$mode=1 inherited: the projects section is identical to the clean-environment report" || fail "$mode=1 changed the report (exit $rci)"
  done
  # positive control: with the mode inherited, the parent edit made above is still found, while
  # the submodule and the nested checkouts stay out of the comparison
  inherited="$( export GIT_LITERAL_PATHSPECS=1; run_s --json 2>/dev/null )"
  jq -e '(.projects.checkouts[] | select(.name == "dohflow-sm")) | .dirty == true and .head != null and .branch == "main" and .nested_checkouts == 1' <<<"$inherited" >/dev/null &&
    jq -e '(.projects.checkouts[] | select(.name == "dohflow-embedded")) | .dirty == null and .head != null' <<<"$inherited" >/dev/null &&
    pass "GIT_LITERAL_PATHSPECS=1: the parent edit is still found and the nested checkouts are still not compared" || fail "inherited literal mode: positive control"
  for flag in "" "--scratch"; do
    : > "$CALLS"; : > "$TRACELOG"; fp_before="$(pfp_others)"
    # shellcheck disable=SC2086  # $flag is empty or one word
    cout="$( export PATH="$TRACEBIN:$PATH"; run_p --clean $flag --yes 2>&1 )"; rcc=$?
    fp_after="$(pfp_others)"
    [ "$rcc" = 0 ] && pass "--clean ${flag:+$flag }--yes exits 0" || fail "--clean $flag exit $rcc: $cout"
    [ "$(wc -l < "$CALLS" | tr -d ' ')" = 2 ] && [ "$(grep -c -F -- "clean --manifest-path $PROGS/dohflow-implementation-a/" "$CALLS")" = 2 ] && [ "$(grep -c -F -- "--target-dir $PROGS/dohflow-implementation-a/" "$CALLS")" = 2 ] && pass "--clean ${flag:+$flag }: exactly two cargo clean calls, both on the registered idle worktree's targets" || fail "--clean $flag cargo calls: $(cat "$CALLS")"
    bad=0
    for nm in dohflow-shell dohflow-svc dohflow-fork dohflow-labs dohflow-link dohflow-noorigin dohflow-notes dohflow-broken dohflow-token trophal Dohflow-caps; do
      case "$cout" in *"$nm"*) bad=1; echo "    the output names $nm" >&2 ;; esac
    done
    case "$cout" in *"$PROGS/notes"*) bad=1 ;; esac
    [ "$bad" = 0 ] && pass "--clean ${flag:+$flag }: the plan and the output name no project checkout, not-verified or other directory" || fail "--clean $flag output names a project folder: $cout"
    bad=0
    while IFS= read -r line; do
      rest="$line"
      while :; do
        case "$rest" in *"$PROGS/"*) ;; *) break ;; esac
        rest="${rest#*"$PROGS/"}"
        comp="${rest%%[/ "$TAB"]*}"
        case "$comp" in dohflow|dohflow-implementation-a) ;; *) bad=1; echo "    a traced call reaches $PROGS/$comp" >&2 ;; esac
      done
    done < "$TRACELOG"
    [ "$bad" = 0 ] && pass "--clean ${flag:+$flag }: no traced call reaches a path under the projects folder beyond dohflow and dohflow-implementation-a" || fail "--clean $flag reached another project folder"
    [ "$(grep -c -F -- 'worktree remove' "$TRACELOG")" = 0 ] && pass "--clean ${flag:+$flag }: no worktree was removed" || fail "--clean $flag removed a worktree"
    [ "$fp_before" = "$fp_after" ] && pass "--clean ${flag:+$flag }: every other entry of the projects folder, and the folder that is itself a checkout, is unchanged" || fail "--clean $flag changed another project folder"
  done
else
  echo "    skip — jq not installed"
fi

case_start "the script cannot delete user files"
code="$(grep -v '^[[:space:]]*#' "$SCRIPT")"
if grep -E -q '(^|[^[:alnum:]_.-])rm([[:space:]]|$)' <<<"$code"; then fail "script calls rm"; else pass "no rm"; fi
if grep -E -q 'rmdir|-delete|shred|truncate|unlink' <<<"$code"; then fail "script calls a deleting command"; else pass "no rmdir, find -delete, shred, truncate or unlink"; fi
if grep -E -q 'git (branch|push|reset|checkout|clean|stash|gc)|worktree (move|lock|unlock|repair)|--force|git [^|;]* -f( |$)' <<<"$code"; then fail "script changes branches or history, or forces something"; else pass "no branch, push, reset, checkout, clean, stash, gc, move, --force or -f"; fi
n_remove="$(grep -c "worktree remove" <<<"$code")"
[ "$n_remove" = 1 ] && pass "git worktree remove appears exactly once" || fail "git worktree remove appears $n_remove times"
remove_line="$(grep 'worktree remove' <<<"$code")"
grep -q -- '--git-dir="\$common" worktree remove "\$a"; then$' <<<"$remove_line" && pass "and it is the plain call: no flags after remove" || fail "the worktree remove call is not the plain, unforced one"
bash -n "$SCRIPT" && pass "bash -n is clean" || fail "bash -n failed"

echo
if [ "$FAILURES" -eq 0 ]; then
  echo "PASS — $CASES cases, 0 failures"
  exit 0
fi
echo "FAIL — $CASES cases, $FAILURES failed assertions" >&2
exit 1
