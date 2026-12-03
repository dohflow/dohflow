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
  cat > "$d/$DESK/lib.rs" <<'RS'
mod data_dir;
macro_rules! app_commands {
    () => {
        collect_commands![
            ipc::commands::unlock_vault,
            ipc::commands::list_accounts,
        ]
    };
}
pub fn run() {}
pub fn unlock_options() {}
RS
  printf '%s\n' 'pub struct AppState {' '    controller: Mutex<Controller>,' '    registry: Mutex<Registry>,' '}' 'pub fn status() {}' > "$d/$DESK/state.rs"
  printf '%s\n' 'pub fn run_backup() {}' > "$d/$DESK/backup_job.rs"
  mkdir -p "$d/crates/connectors/src" "$d/crates/platform-client/src" "$d/apps/desktop/src/accounts" "$d/apps/desktop/src-tauri/tests"
  printf '%s\n' 'pub fn sign_in_to_bank() {}' > "$d/crates/connectors/src/lib.rs"
  printf '%s\n' 'pub struct PlatformClient;' > "$d/crates/platform-client/src/lib.rs"
  printf '%s\n' 'export const x = 1;' > "$d/apps/desktop/src/main.ts"
  printf '%s\n' 'export const accounts = [];' > "$d/apps/desktop/src/accounts/list.tsx"
  printf '%s\n' '#[test] fn t() {}' > "$d/apps/desktop/src-tauri/tests/smoke.rs"
  cat > "$d/$DESK/ipc/commands.rs" <<'RS'
pub fn unlock_vault_impl(state: &AppState, password: String) -> Result<(), E> {
    let opened = open(state, password)?;
    Ok(opened)
}
pub fn create_vault_impl(state: &AppState) -> Result<(), E> { Ok(()) }
pub fn restore_backup_impl(state: &AppState) -> Result<(), E> { Ok(()) }
fn after_open_work(state: &AppState) { run_jobs(state); }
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
printf '%s\n' 'pub fn get_account_card() { let c = PlatformClient::new(); let s = AccountState::load(); }' >> "$d/$DESK/ipc/commands.rs"
expect "a function that is not an unlock step is held to it too (fail closed)" 1 "outside the named account modules" "$d"
fresh
printf '%s\n' 'pub fn account_card_state() { let c = PlatformClient::new(); }' >> "$d/$DESK/state.rs"
expect "...and so is one in state.rs" 1 "$DESK/state.rs" "$d"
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
expect "a function after an unlock function is reported on its own line, not as an unlock function" 1 "commands.rs:5: names 'PlatformClient' outside the named account modules" "$d"

echo "fail closed (planning's option A): account code lives only in the named account modules"
# 04c's five probes on the real tree (#375 review): each passed the name-scoped scan.
fresh
python3 -I - "$d/$DESK/ipc/commands.rs" <<'PY'
import sys
p = sys.argv[1]
s = open(p).read().replace("fn after_open_work(state: &AppState) { run_jobs(state); }", "fn after_open_work(state: &AppState) { let c = PlatformClient::new(); run_jobs(state); }")
open(p, "w").write(s)
PY
expect "P1: the platform client built in a helper every unlock runs" 1 "commands.rs:7: names 'PlatformClient' outside the named account modules" "$d"
fresh
printf '%s\n' 'pub fn export_transactions_csv_impl(s: &AppState) -> Result<(), E> {' '    if AccountState::load().plan_phase() == Phase::None { return Ok(()); }' '    Ok(())' '}' >> "$d/$DESK/ipc/commands.rs"
expect "P2: an export gated on the plan phase" 1 "outside the named account modules" "$d"
fresh
printf '%s\n' 'pub fn run_backup() { let s = AccountState::load(); }' > "$d/$DESK/backup_job.rs"
expect "P3: account state read in a file that is in no scope" 1 "$DESK/backup_job.rs:1: names 'AccountState'" "$d"
fresh
python3 -I - "$d/$DESK/ipc/commands.rs" <<'PY'
import sys
p = sys.argv[1]
s = open(p).read()
s = "use platform_client::PlatformClient as Pc;\n" + s.replace("    let opened = open(state, password)?;", "    let opened = open(state, password)?;\n    let c = Pc::new();")
open(p, "w").write(s)
PY
expect "P4: an aliased import, then the alias called in unlock_vault_impl" 1 "commands.rs:1: names 'platform_client' outside the named account modules" "$d"
fresh
python3 -I - "$d/$DESK/ipc/commands.rs" <<'PY'
import sys
p = sys.argv[1]
s = open(p).read().replace("    let opened = open(state, password)?;", "    let opened = open(state, password)?;\n    let g = state.account.lock();")
open(p, "w").write(s)
PY
expect "P5: the AppState account field locked in unlock_vault_impl" 1 "names '.account.lock'" "$d"
fresh
python3 -I - "$d/$DESK/ipc/commands.rs" <<'PY'
import sys
p = sys.argv[1]
s = open(p).read().replace("    let opened = open(state, password)?;", "    let opened = open(state, password)?;\n    let c = PlatformClient::new();")
open(p, "w").write(s)
PY
expect "control: the platform client directly in unlock_vault_impl" 1 "inside unlock-path function unlock_vault_impl" "$d"

echo "every way to reach the account module from outside it fails"
for tok in 'use crate::account::Card;' 'use crate::account;' 'use super::account;' 'use self::account::Card;' 'use crate::{account, other};' \
           'use crate::{other, account::Card};' 'let w = account::load();' 'pub use account::Card;' 'mod account;' 'extern crate platform_client;' \
           'use platform_client as pc;' 'pub use platform_client::PlatformClient;' 'type Aliased = PlatformClient;' \
           'let g = state.account.lock();' 'let g = self.state.account.read();' 'let p = state.account.plan_phase();' 'fn f(s: State<AccountState>) {}'; do
  fresh
  printf '%s\n' "$tok" >> "$d/$DESK/backup_job.rs"
  expect "backup_job.rs: $tok" 1 "$DESK/backup_job.rs:2" "$d"
done
fresh
printf '%s\n' 'pub struct Other { account: u32 }' 'let a = input.account; let b = mapping.account.clone(); let c = create_account_in(k, &x);' >> "$d/$DESK/backup_job.rs"
expect "a bank account field and a bank account module path are not the account module" 0 "ok" "$d"
for f in "crates/connectors/src/lib.rs" "crates/core-ids/src/lib.rs" "apps/desktop/src-tauri/tests/smoke.rs"; do
  fresh
  mkdir -p "$(dirname "$d/$f")"
  printf '%s\n' 'fn x() { let c = PlatformClient::new(); }' >> "$d/$f"
  expect "any crate or test fails closed: $f" 1 "$f:" "$d"
done
fresh
printf '%s\n' 'platform-client = { path = "../platform-client" }' >> "$d/crates/connectors/Cargo.toml" 2>/dev/null || { printf '%s\n' '[dependencies]' 'platform-client = { path = "../platform-client" }' > "$d/crates/connectors/Cargo.toml"; }
expect "a platform-client dependency in any crate manifest fails" 1 "crates/connectors/Cargo.toml" "$d"
fresh
printf '%s\n' 'pub fn x() { let c = PlatformClient::new(); }' > "$d/crates/platform-client/src/lib.rs"
expect "the platform-client crate itself is the fenced thing and is not scanned" 0 "ok" "$d"
fresh
printf '%s\n' 'pub fn sign_in(email: &str) {}' >> "$d/crates/connectors/src/lib.rs"
expect "a connector's own sign_in is not the account sign-in" 0 "ok" "$d"

echo "AppState keeps no account field"
for field in account account_state account_session; do
  fresh
  printf '%s\n' 'pub struct AppState {' "    $field: Mutex<X>," '}' > "$d/$DESK/state.rs"
  expect "an AppState field named $field fails" 1 "state.rs:2:" "$d"
done
fresh
printf '%s\n' 'pub struct AppState {' '    pub(crate) account: Arc<Mutex<X>>,' '}' > "$d/$DESK/state.rs"
expect "...with a visibility modifier too" 1 "AppState has an 'account' field" "$d"
fresh
printf '%s\n' 'pub struct AppState {' '    registry: Mutex<Registry>,' '}' 'pub struct Other { account: u32 }' > "$d/$DESK/state.rs"
expect "a field called account in another struct is fine" 0 "ok" "$d"
fresh
printf '%s\n' 'pub struct State2;' > "$d/$DESK/state.rs"
expect "a missing AppState struct fails (a rename must update the scan)" 1 "struct AppState not found" "$d"

echo "the named account modules and the registration list are the only exceptions"
fresh
mkdir -p "$d/$DESK/account"
printf '%s\n' 'use platform_client::PlatformClient;' 'pub fn load() -> AccountState { AccountState::default() }' 'let t = session_token(); sign_in(); account::x(); let p = plan_phase();' > "$d/$DESK/account/mod.rs"
printf '%s\n' 'let c = PlatformClient::new();' > "$d/$DESK/account/client.rs"
expect "a file inside the named account directory may use all of it" 0 "ok" "$d"
fresh
printf '%s\n' 'use platform_client::PlatformClient; use crate::account::load; fn go() { PlatformClient::new(); }' > "$d/$DESK/ipc/account_commands.rs"
expect "the named account command file may too" 0 "ok" "$d"
fresh
mkdir -p "$d/$DESK/accounts_extra"
printf '%s\n' 'fn go() { PlatformClient::new(); }' > "$d/$DESK/accounts_extra/mod.rs"
expect "a directory that only shares a prefix with a named module is not one" 1 "accounts_extra/mod.rs:1" "$d"
fresh
printf '%s\n' 'fn go() { PlatformClient::new(); }' > "$d/$DESK/account_commands.rs"
expect "a file with the right name in the wrong place is not a named module" 1 "account_commands.rs:1" "$d"
fresh
python3 -I - "$d/$DESK/lib.rs" <<'PY'
import sys
p = sys.argv[1]
s = open(p).read().replace("mod data_dir;", "mod data_dir;\npub(crate) mod account;")
s = s.replace("            ipc::commands::list_accounts,", "            ipc::commands::list_accounts,\n            ipc::account_commands::begin_waitlist_check,\n            ipc::account_commands::account_sign_in_status")
open(p, "w").write(s)
PY
expect "lib.rs: the 'mod account;' declaration and bare commands in the registration list pass" 0 "ok" "$d"
fresh
python3 -I - "$d/$DESK/lib.rs" <<'PY'
import sys
p = sys.argv[1]
s = open(p).read().replace("            ipc::commands::list_accounts,", "            ipc::commands::list_accounts,\n            ipc::account_commands::begin_waitlist_check(),")
open(p, "w").write(s)
PY
expect "a registration entry that calls something is not a bare token" 1 "lib.rs:" "$d"
fresh
python3 -I - "$d/$DESK/lib.rs" <<'PY'
import sys
p = sys.argv[1]
s = open(p).read().replace("            ipc::commands::list_accounts,", "            ipc::commands::list_accounts,\n            platform_client::PlatformClient,")
open(p, "w").write(s)
PY
expect "naming the platform client in the registration list is not a command" 1 "lib.rs:" "$d"
fresh
printf '%s\n' 'collect_commands![' '    ipc::account_commands::begin_waitlist_check,' ']' > "$d/$DESK/backup_job.rs"
expect "a bare token in a collect_commands list outside lib.rs is not the registration list" 1 "backup_job.rs:2" "$d"
fresh
printf '%s\n' 'fn go() { let w = waitlist_status(); }' >> "$d/$DESK/lib.rs"
expect "the same name outside the registration list fails in lib.rs" 1 "lib.rs:" "$d"
fresh
printf '%s\n' 'mod account;' >> "$d/$DESK/state.rs"
expect "'mod account;' outside lib.rs fails" 1 "state.rs" "$d"
fresh
printf '%s\n' 'fn go() { let x = 1; }' 'mod account { pub fn f() { platform_client::go() } }' >> "$d/$DESK/lib.rs"
expect "an inline 'mod account { }' block in lib.rs is not the declaration" 1 "lib.rs" "$d"

echo "TypeScript is held to the same rule"
for tok in "import { PlatformClient } from 'platform-client';" 'const s = accountState();' 'const w = waitlistStatus();' 'const p = planPhase;' \
           'const u = "https://account.dohflow.app/v1/auth/magic-link";' "const u = 'https://account.dohflow.app/v1/account';" 'const t = sessionToken;' \
           'const u = `https://account.dohflow.app/${x}`;'; do
  fresh
  printf '%s\n' "$tok" >> "$d/apps/desktop/src/accounts/list.tsx"
  expect "ts: $tok" 1 "apps/desktop/src/accounts/list.tsx:2" "$d"
done
fresh
printf '%s\n' '// no PlatformClient here, no https://account.dohflow.app' '/* waitlistStatus */ export const y = "a // b";' >> "$d/apps/desktop/src/main.ts"
expect "ts: names in comments pass" 0 "ok" "$d"
fresh
printf '%s\n' "export const u = 'see https://example.test'; export const v = \"https://account.dohflow.app/v1/account\";" >> "$d/apps/desktop/src/main.ts"
expect "ts: a // inside a string does not hide what follows it" 1 "apps/desktop/src/main.ts:2" "$d"
fresh
printf '%s\n' 'export const s = accountState();' > "$d/apps/desktop/src/bindings.ts"
expect "ts: the generated bindings.ts is a declaration list, not a use" 0 "ok" "$d"
fresh
mkdir -p "$d/apps/desktop/src/account"
printf '%s\n' 'export const s = accountState(); export const p = planPhase;' > "$d/apps/desktop/src/account/card.tsx"
expect "ts: the named account directory may use it" 0 "ok" "$d"
fresh
printf '%s\n' 'it("x", () => { accountState(); });' > "$d/apps/desktop/src/main.test.tsx"
expect "ts: a test file outside the named module fails too" 1 "apps/desktop/src/main.test.tsx:1" "$d"
for p in apps/desktop/src crates "$DESK"; do
  fresh
  mv "$d/$p" "$d/$p.gone"
  expect "the broad scan fails closed when $p is missing" 1 "$p: " "$d"
done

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
