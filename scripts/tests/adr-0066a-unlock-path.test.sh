#!/usr/bin/env bash
#
# Contract test for scripts/check-unlock-path-independence.py (personal-cfo-2bxkg.6 AC10, ADR 0066-A).
# Every kind of unlock path has a fixture that trips the scan, the places where account code IS
# allowed have fixtures that pass, the scan fails closed when it cannot find what it fences, and the
# real repository passes. No network. Fixtures only (the scan's --root points at them).

# The single-quoted fixtures are Rust source with `$`, braces and quotes as literal text on purpose.
# shellcheck disable=SC2016
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd -P)"
SCAN="$REPO_ROOT/scripts/check-unlock-path-independence.py"
WORK="$(cd "$(mktemp -d)" && pwd -P)"
# Remove only the files this test made (no recursive delete), then the directories.
trap 'cd /; find "$WORK" -depth -mindepth 1 \( -type f -o -type l \) -exec unlink {} \; 2>/dev/null; find "$WORK" -depth -type d -exec rmdir {} \; 2>/dev/null' EXIT
CASES=0
N=0
DESK=apps/desktop/src-tauri/src

fixture() {  # fixture DIR: a tree the scan accepts
  local d="$1" c
  for c in vault-crypto finance-kernel db-worker platform-traits platform-macos platform-mock; do
    mkdir -p "$d/crates/$c/src"
    printf '%s\n' '[package]' "name = \"$c\"" > "$d/crates/$c/Cargo.toml"
    printf '%s\n' 'pub fn open() {}' > "$d/crates/$c/src/lib.rs"
  done
  mkdir -p "$d/$DESK/touch_id" "$d/$DESK/ipc"
  printf '%s\n' 'pub fn release() {}' > "$d/$DESK/touch_id/mod.rs"
  printf '%s\n' 'pub fn registry() {}' > "$d/$DESK/vault_registry.rs"
  printf '%s\n' 'pub fn data_dir() {}' > "$d/$DESK/data_dir.rs"
  printf '%s\n' 'pub fn run() {}' 'pub fn unlock_options() {}' > "$d/$DESK/lib.rs"
  printf '%s\n' 'pub struct AppState;' 'pub fn status() {}' > "$d/$DESK/state.rs"
  cat > "$d/$DESK/ipc/commands.rs" <<'RS'
pub fn unlock_vault_impl(state: &AppState, password: String) -> Result<(), E> {
    let opened = open(state, password)?;
    Ok(opened)
}
pub fn create_vault_impl(state: &AppState) -> Result<(), E> { Ok(()) }
pub fn restore_backup_impl(state: &AppState) -> Result<(), E> { Ok(()) }
pub fn list_accounts(state: &AppState) -> Vec<Account> { vec![Account::new("Checking")] }
RS
}

# expect LABEL WANT_EXIT WANT_TEXT DIR: run the scan on DIR; WANT_TEXT must appear in its output.
expect() {
  local label="$1" want="$2" text="$3" dir="$4" got out
  CASES=$((CASES + 1))
  set +e
  out="$(python3 -I "$SCAN" --root "$dir" 2>&1)"
  got=$?
  set -e
  if [ "$got" -ne "$want" ]; then
    echo "    FAIL — $label (exit $got, wanted $want)" >&2
    printf '%s\n' "$out" >&2
    exit 1
  fi
  if [ -n "$text" ] && ! grep -qF -- "$text" <<<"$out"; then
    echo "    FAIL — $label (output lacks: $text)" >&2
    printf '%s\n' "$out" >&2
    exit 1
  fi
  echo "    ok   — $label"
}

fresh() {  # fresh: a new clean fixture; its directory is left in $d (no subshell: N must advance)
  N=$((N + 1))
  d="$WORK/t$N"
  fixture "$d"
}

fresh
expect "a clean tree passes" 0 "ok" "$d"

echo "whole-file scopes: every forbidden name, in every unlock crate and desktop file, fails"
TOKENS=(
  'use platform_client::PlatformClient;'
  'let c = PlatformClient::new();'
  'let s = AccountState::load();'
  'let s = account_state();'
  'use crate::account::Card;'
  'mod account;'
  'let w = account::load();'
  'let s = AccountStore::default();'
  'let w = waitlist_status();'
  'let t = session_token();'
  'let t: SessionToken;'
  'sign_in();'
  'let p: EntitlementPhase;'
  'let p = plan_phase();'
  'let s = subscription_status();'
  'let u = "https://account.dohflow.app/v1/account";'
  'let p = "/v1/auth/poll";'
)
for tok in "${TOKENS[@]}"; do
  fresh
  printf '%s\n' "$tok" >> "$d/crates/vault-crypto/src/lib.rs"
  expect "vault-crypto: $tok" 1 "crates/vault-crypto/src/lib.rs:2: names" "$d"
done
for c in vault-crypto finance-kernel db-worker platform-traits platform-macos platform-mock; do
  fresh
  printf '%s\n' 'let c = PlatformClient::new();' >> "$d/crates/$c/src/lib.rs"
  expect "crate $c fails" 1 "crates/$c/src/lib.rs:2" "$d"
  fresh
  printf '%s\n' 'platform-client = { path = "../platform-client" }' >> "$d/crates/$c/Cargo.toml"
  expect "a platform-client dependency in $c/Cargo.toml fails" 1 "crates/$c/Cargo.toml" "$d"
done
fresh
mkdir -p "$d/crates/finance-kernel/src/deep/er"
printf '%s\n' 'fn x() { let c = PlatformClient::new(); }' > "$d/crates/finance-kernel/src/deep/er/mod.rs"
expect "a nested module fails" 1 "crates/finance-kernel/src/deep/er/mod.rs:1" "$d"
fresh
printf '%s\n' 'fn x() { let c = PlatformClient::new(); }' > "$d/crates/finance-kernel/tests.rs"
expect "a test file in an unlock crate fails" 1 "crates/finance-kernel/tests.rs:1" "$d"
for f in touch_id/mod.rs touch_id/policy.rs vault_registry.rs data_dir.rs; do
  fresh
  mkdir -p "$(dirname "$d/$DESK/$f")"
  printf '%s\n' 'fn x() { sign_in(); }' >> "$d/$DESK/$f"
  expect "desktop $f fails" 1 "$DESK/$f" "$d"
done

echo "function scopes: the unlock-named functions are held to it, the rest of the file is not"
for fn in unlock_vault_impl create_vault_impl restore_backup_impl; do
  fresh
  python3 -I - "$d/$DESK/ipc/commands.rs" "$fn" <<'PY'
import re, sys
path, fn = sys.argv[1], sys.argv[2]
s = open(path).read()
s = re.sub(r"(pub fn " + fn + r"\([^{]*\{)", r"\1\n    let c = PlatformClient::new();", s, count=1)
open(path, "w").write(s)
PY
  expect "$fn naming the platform client fails" 1 "inside unlock-path function $fn" "$d"
done
for name in unlock_options_for_touch_id biometric_hint enroll_device rekey_vault change_password lock_vault open_vault_named call_if_unlocked require_unlocked feature_gate_for; do
  fresh
  printf '%s\n' "pub fn $name() { let a = AccountState::load(); }" >> "$d/$DESK/ipc/commands.rs"
  expect "a function named $name is an unlock-path function" 1 "inside unlock-path function $name" "$d"
done
for f in lib.rs state.rs; do
  fresh
  printf '%s\n' 'pub fn unlock_extra() { let s = session_token(); }' >> "$d/$DESK/$f"
  expect "an unlock function in $f fails" 1 "$DESK/$f" "$d"
done
fresh
printf '%s\n' 'pub fn get_account_card() { let c = PlatformClient::new(); let s = AccountState::load(); sign_in(); }' >> "$d/$DESK/ipc/commands.rs"
expect "a function that is not an unlock step may read account state" 0 "ok" "$d"
fresh
printf '%s\n' 'pub fn account_card_state() { let c = PlatformClient::new(); }' >> "$d/$DESK/state.rs"
expect "...and so may one in state.rs" 0 "ok" "$d"
fresh
python3 -I - "$d/$DESK/ipc/commands.rs" <<'PY'
import sys
p = sys.argv[1]
s = open(p).read().replace("    let opened = open(state, password)?;", "    let opened = open(state, password)?;\n    let helper = || { let inner = |x: u8| { PlatformClient::new() }; inner(1) };")
open(p, "w").write(s)
PY
expect "a closure nested inside an unlock function fails" 1 "inside unlock-path function unlock_vault_impl" "$d"
fresh
python3 -I - "$d/$DESK/ipc/commands.rs" <<'PY'
import sys
p = sys.argv[1]
s = open(p).read().replace("    Ok(opened)\n}", "    Ok(opened)\n}\npub fn render_card() { let c = PlatformClient::new(); }")
open(p, "w").write(s)
PY
expect "a function after an unlock function is not blamed for it" 0 "ok" "$d"

echo "comments are ignored, strings and attributes are not, the Rust lexer keeps its place"
fresh
printf '%s\n' '// the account is a credential: never PlatformClient here' '/* AccountState: not used; /* nested sign_in */ still a comment */' \
  '/// doc: no waitlist_status here' >> "$d/crates/vault-crypto/src/lib.rs"
expect "names in comments pass" 0 "ok" "$d"
fresh
printf '%s\n' 'fn x() { let m = "do not call PlatformClient"; }' >> "$d/crates/vault-crypto/src/lib.rs"
expect "a name in a string literal fails (zero allowlist)" 1 "crates/vault-crypto/src/lib.rs:2" "$d"
fresh
printf '%s\n' 'fn x() { let q = r#"quote " then PlatformClient"#; }' >> "$d/crates/vault-crypto/src/lib.rs"
expect "a name inside a raw string fails" 1 "crates/vault-crypto/src/lib.rs:2" "$d"
fresh
printf '%s\n' "fn x<'a>(s: &'a str) -> char { let c = '}'; let d = '\\''; PlatformClient::new(); c }" >> "$d/crates/vault-crypto/src/lib.rs"
expect "char literals and lifetimes do not hide a name" 1 "crates/vault-crypto/src/lib.rs:2" "$d"
fresh
python3 -I - "$d/$DESK/ipc/commands.rs" <<'PY'
import sys
p = sys.argv[1]
s = open(p).read().replace("    let opened = open(state, password)?;", '    let braces = "}}}{{{"; let c = \'}\';\n    // } } }\n    let opened = open(state, password)?;\n    PlatformClient::new();')
open(p, "w").write(s)
PY
expect "braces in strings, chars and comments do not end a function early" 1 "inside unlock-path function unlock_vault_impl" "$d"
fresh
printf '%s\n' 'let account = Account::new(1); let c = CreateAccount::new(a); let a = finance_account();' >> "$d/crates/finance-kernel/src/lib.rs"
expect "a bank Account is not the account-state store" 0 "ok" "$d"

echo "the scan fails closed when it cannot see what it fences"
for p in crates/vault-crypto crates/finance-kernel crates/db-worker crates/platform-traits crates/platform-macos crates/platform-mock \
         "$DESK/touch_id" "$DESK/vault_registry.rs" "$DESK/data_dir.rs" "$DESK/ipc/commands.rs" "$DESK/lib.rs" "$DESK/state.rs"; do
  fresh
  mv "$d/$p" "$d/$p.gone"
  expect "a missing $p fails" 1 "$p: listed as an unlock path but not found" "$d"
done
for anchor in unlock_vault_impl create_vault_impl restore_backup_impl; do
  fresh
  python3 -I - "$d/$DESK/ipc/commands.rs" "$anchor" <<'PY'
import sys
p, a = sys.argv[1], sys.argv[2]
s = open(p).read().replace(a, a + "_renamed")
open(p, "w").write(s)
PY
  expect "a renamed anchor $anchor fails" 1 "anchor function $anchor not found" "$d"
done

echo "the repository itself"
expect "the real repository passes" 0 "ok" "$REPO_ROOT"

echo "$CASES cases passed"
