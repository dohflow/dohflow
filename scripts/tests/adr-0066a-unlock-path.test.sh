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
           'let g = state.account.lock();' 'let g = state.account().lock();' 'let g = self.state.account ( ) . read();' 'let g = self.state.account.read();' 'let p = state.account.plan_phase();' 'fn f(s: State<AccountState>) {}'; do
  fresh
  printf '%s\n' "$tok" >> "$d/$DESK/backup_job.rs"
  expect "backup_job.rs: $tok" 1 "$DESK/backup_job.rs:2" "$d"
done
fresh
printf '%s\n' 'let a = input.account()?; let b = mapping.account().clone(); let c = row.account().id;' >> "$d/$DESK/backup_job.rs"
expect "a bank account() getter is not the account state" 0 "ok" "$d"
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

echo "the named modules are fenced themselves (04c's X1 to X6, planning's second ruling)"
unlock_body() {  # unlock_body DIR LINE: put LINE inside unlock_vault_impl
  python3 -I - "$1/$DESK/ipc/commands.rs" "$2" <<'PY'
import sys
p, line = sys.argv[1], sys.argv[2]
s = open(p).read().replace("    let opened = open(state, password)?;", "    let opened = open(state, password)?;\n    " + line)
open(p, "w").write(s)
PY
}
fresh
unlock_body "$d" 'let card = super::account_commands::account_card_impl(state);'
expect "X1: a path into account_commands inside unlock_vault_impl" 1 "names 'account_commands' outside the named account modules" "$d"
fresh
python3 -I - "$d/$DESK/ipc/commands.rs" <<'PY'
import sys
p = sys.argv[1]
s = open(p).read()
s = "use super::account_commands::account_card_impl as card;\n" + s.replace("    let opened = open(state, password)?;", "    let opened = open(state, password)?;\n    card(state);")
open(p, "w").write(s)
PY
expect "X2: an alias import of an account_commands function, then the alias called" 1 "commands.rs:1: names 'account_commands'" "$d"
fresh
mkdir -p "$d/$DESK/account"
printf '%s\n' 'pub struct Card;' 'impl crate::state::AppState {' '    pub fn account(&self) -> &Card { todo!() }' '}' > "$d/$DESK/account/mod.rs"
unlock_body "$d" 'let g = state.account().lock();'
expect "X3 and X5: state.account() works only through an impl on AppState inside a named module, which fails" 1 "account/mod.rs:2: impl on 'crate::state::AppState'" "$d"
fresh
mkdir -p "$d/apps/desktop/src/settings"
printf '%s\n' 'import { Card } from "../account/card";' 'export const x = Card;' > "$d/apps/desktop/src/settings/AboutCard.tsx"
expect "X4: a component outside the account directory importing from it" 1 "settings/AboutCard.tsx:1: imports '../account/card'" "$d"
for spec in '../account' '../account/index.ts' '@/account/card' 'src/account/card' '../../src/account/card' './../account/x'; do
  fresh
  mkdir -p "$d/apps/desktop/src/settings"
  printf '%s\n' "import { x } from \"$spec\";" > "$d/apps/desktop/src/settings/A.tsx"
  expect "ts import of $spec fails" 1 "settings/A.tsx:1: imports" "$d"
done
for line in "export * from '../account/card';" "const m = await import('../account/card');" "const m = require('../account/card');" \
            "vi.mock('../account/card', () => ({}));" "const all = import.meta.glob('../account/*.ts');" "import '../account/side-effect';"; do
  fresh
  mkdir -p "$d/apps/desktop/src/settings"
  printf '%s\n' "$line" > "$d/apps/desktop/src/settings/B.ts"
  expect "ts: $line" 1 "settings/B.ts:1: imports" "$d"
done
fresh
printf '%s\n' 'import "./account";' > "$d/apps/desktop/src/main.ts"
expect "ts: ./account from src/ is the named directory" 1 "src/main.ts:1: imports './account'" "$d"
fresh
mkdir -p "$d/apps/desktop/src/settings" "$d/apps/desktop/src/account-card"
printf '%s\n' 'import { a } from "../accounts/list";' 'import "./account.css";' 'import { b } from "../account-card/x";' 'import { c } from "../accounts";' 'const s = "../account";' > "$d/apps/desktop/src/settings/C.tsx"
printf '%s\n' 'import { a } from "./list"; import { z } from "../accounts/other";' > "$d/apps/desktop/src/accounts/new-file.tsx"
sed -i.bak '$d' "$d/apps/desktop/src/settings/C.tsx" && unlink "$d/apps/desktop/src/settings/C.tsx.bak"
expect "X6: the bank-account accounts/ folder, account.css and account-card/ are not the account directory" 0 "ok" "$d"
fresh
mkdir -p "$d/apps/desktop/src/account"
printf '%s\n' 'import { y } from "./other"; import { z } from "../accounts/list"; import { q } from "../lib/x";' > "$d/apps/desktop/src/account/card.tsx"
printf '%s\n' 'export const y = 1;' > "$d/apps/desktop/src/account/other.ts"
expect "ts: files inside the named directory import freely" 0 "ok" "$d"

echo "a named Rust module may not add methods to a type it does not define"
named() {  # named DIR FILE_CONTENT: write DIR's named module with these lines
  local dir="$1"; shift
  mkdir -p "$dir/$DESK/account"
  printf '%s\n' "$@" > "$dir/$DESK/account/mod.rs"
}
for body in 'impl AppState { pub fn account(&self) {} }' 'impl crate::state::AppState {}' 'impl super::AppState {}' \
            'trait AccountExt { fn account(&self); } impl AccountExt for AppState { fn account(&self) {} }' \
            'struct Card; impl From<Card> for Controller { fn from(c: Card) -> Self { todo!() } }' \
            'struct Card; impl<T> Marker for T {}' 'struct Card; impl std::fmt::Display for crate::x::Other {}' \
            'struct Card; impl Tr for Vec<Card> {}' 'struct Card; impl Tr for &Kernel {}' 'struct Card; impl Tr for Box<dyn Kernel> {}' \
            'struct Card; impl Tr for crate::account::Other {}' 'unsafe impl Send for AppState {}' \
            'struct AppState; impl crate::state::AppState {}' 'struct Card; impl crate::elsewhere::Card {}' \
            'struct Card; pub type Shared = crate::state::AppState; impl Shared { pub fn account(&self) -> Card { Card } }' \
            'struct Card; use crate::state::AppState as Shared; impl Shared { pub fn account(&self) {} }' \
            'pub type Shared = AppState; trait Ext { fn account(&self); } impl Ext for Shared { fn account(&self) {} }'; do
  fresh
  named "$d" "$body"
  expect "named module: $body" 1 "account/mod.rs:1: impl on" "$d"
done
for body in 'pub struct Card; impl Card { pub fn new() -> Self { Card } }' 'struct Card; impl Default for Card { fn default() -> Self { Card } }' \
            'struct Card; impl Tr for &Card {} impl Tr for &mut Card {} impl<T> Tr2<T> for Card {}' 'struct Card; #[cfg(test)] impl Card {}' \
            'struct Card; unsafe impl Send for Card {}' 'struct Card; impl self::Card {}' 'enum E { A } impl E {}' \
            'struct Card; fn make() -> impl Iterator<Item = Card> { std::iter::empty() }' 'struct Card; fn take(x: impl Fn(Card)) {}' \
            'struct Card; impl<T: Clone> Wrapper<T> for Card where T: Send { }' 'struct Card<T>(T); impl<T> Card<T> { fn get(&self) {} }'; do
  fresh
  named "$d" "$body"
  expect "named module may: $body" 0 "ok" "$d"
done
fresh
named "$d" 'pub struct Card;'
mkdir -p "$d/$DESK/account/sub"
printf '%s\n' 'impl Card {}' > "$d/$DESK/account/sub/more.rs"
expect "a type defined in one named file is local to the others" 0 "ok" "$d"
fresh
mkdir -p "$d/$DESK/account" "$d/$DESK/ipc"
printf '%s\n' 'impl Unknown {}' > "$d/$DESK/ipc/account_commands.rs"
expect "the named command file is held to it too" 1 "ipc/account_commands.rs:1: impl on 'Unknown'" "$d"

echo "a named module defines no macro, and nothing outside reaches it with an attribute or an include"
for body in '#[macro_export] macro_rules! member_now { () => { $crate::account::current().is_some() } }' \
            'macro_rules! local_only { () => { 1 } }' '#[macro_use] mod helpers;' 'macro_rules! add { ($t:ty) => { impl $t { fn account(&self) {} } } }' \
            'pub macro member_now() { 1 }' '#[macro_export] pub use inner::member_now;'; do
  fresh
  named "$d" 'pub struct Card;' "$body"
  expect "named module macro: $body" 1 "account/mod.rs:2: a named account module may not define or export a macro" "$d"
done
fresh
named "$d" 'pub struct Card;' 'pub type Out = Result<Card, u8>;' 'fn macro_rules_are_not_here() {}'
expect "a type alias of a local or std type, and a name that merely contains the word, are fine" 0 "ok" "$d"
for line in '#[macro_use] mod x;' '#[path = "account/mod.rs"] mod y;' '#[path = "../account/mod.rs"] mod z;' 'include!("account/part.rs");' 'include_str!("../account/x.txt");'; do
  fresh
  printf '%s\n' "$line" > "$d/$DESK/backup_job.rs"
  expect "outside the named modules: $line" 1 "backup_job.rs:1" "$d"
done
fresh
printf '%s\n' '#[path = "support/capability_audit.rs"] mod audit;' 'include!("generated/table.rs");' > "$d/$DESK/backup_job.rs"
expect "a path attribute or include that names no account file is fine" 0 "ok" "$d"

echo "outside the named modules AppState has no account method, and the command module has one declaration"
for m in 'fn account(&self) {}' 'pub fn account_state_ref(&self) {}' 'pub(crate) fn account_card(&self) {}'; do
  fresh
  printf '%s\n' 'impl AppState {' "    $m" '}' >> "$d/$DESK/state.rs"
  expect "AppState method: $m" 1 "state.rs:" "$d"
done
fresh
printf '%s\n' 'impl crate::state::AppState {' '    pub fn account(&self) {}' '}' > "$d/$DESK/backup_job.rs"
expect "...from another file too" 1 "backup_job.rs:" "$d"
fresh
printf '%s\n' 'impl AppState {' '    pub fn locked(&self) -> bool { true }' '    pub fn ledger_accounts(&self) -> usize { 0 }' '}' >> "$d/$DESK/state.rs"
printf '%s\n' 'impl Other { fn account(&self) {} }' >> "$d/$DESK/state.rs"
expect "...but a method on another type, or an AppState method that merely contains the word, is fine" 0 "ok" "$d"
fresh
printf '%s\n' 'pub mod account_commands;' 'pub mod commands;' > "$d/$DESK/ipc/mod.rs"
expect "'mod account_commands;' in ipc/mod.rs is the one declaration" 0 "ok" "$d"
for where in "$DESK/lib.rs" "$DESK/state.rs" "$DESK/ipc/commands.rs"; do
  fresh
  printf '%s\n' 'mod account_commands;' >> "$d/$where"
  expect "'mod account_commands;' in $where fails" 1 "$where:" "$d"
done
fresh
printf '%s\n' 'mod account;' > "$d/$DESK/ipc/mod.rs"
expect "'mod account;' in ipc/mod.rs fails (wrong place)" 1 "ipc/mod.rs:1" "$d"
fresh
printf '%s\n' 'mod account_commands;' 'pub use account_commands::Card;' > "$d/$DESK/ipc/mod.rs"
expect "a re-export of the command module in ipc/mod.rs fails" 1 "ipc/mod.rs:2" "$d"
fresh
printf '%s\n' 'mod account_commands { pub fn f() {} }' > "$d/$DESK/ipc/mod.rs"
expect "an inline account_commands module is not the declaration" 1 "ipc/mod.rs:1" "$d"
fresh
python3 -I - "$d/$DESK/lib.rs" <<'PY'
import sys
p = sys.argv[1]
s = open(p).read().replace("            ipc::commands::list_accounts,", "            ipc::commands::list_accounts,\n            ipc::account_commands::account_card,\n            ipc::account_commands::account_sign_in")
open(p, "w").write(s)
PY
expect "bare account_commands entries in the registration list stay allowed" 0 "ok" "$d"

echo "a TypeScript screen may not call an account command (04c's X8, derived from account_commands.rs)"
commands_file() {  # commands_file DIR: a command file with three commands and a helper
  mkdir -p "$1/$DESK/ipc"
  cat > "$1/$DESK/ipc/account_commands.rs" <<'RS'
#[tauri::command]
#[specta::specta]
pub fn account_card_get(state: State<X>) -> Y { todo!() }

#[tauri::command(rename_all = "snake_case")]
pub async fn account_sign_in_begin(email: String) -> Z { todo!() }

#[tauri::command]
#[specta::specta]
pub(crate) async fn account_sign_out() {}

pub fn account_card_impl() {}
RS
}
for line in "const c = await commands.accountCardGet();" "const c = await commands.accountSignInBegin(email);" "await commands.accountSignOut();" \
            "const f = commands['accountCardGet'];" 'const c = await invoke("account_card_get");' "const { accountSignOut } = commands;" \
            "const names = [\"account_sign_in_begin\"];"; do
  fresh
  commands_file "$d"
  mkdir -p "$d/apps/desktop/src/backup"
  printf '%s\n' 'import { commands } from "../bindings";' "$line" > "$d/apps/desktop/src/backup/probe.ts"
  expect "ts screen: $line" 1 "backup/probe.ts:2: references the account command" "$d"
done
fresh
commands_file "$d"
mkdir -p "$d/apps/desktop/src/backup" "$d/apps/desktop/src/account"
printf '%s\n' 'import { commands } from "../bindings";' 'export const a = commands.accountCardGet; export const b = "accountCardGetter"; export const c = myaccountCardGet;' \
  'export const d = accountCardGetAll; export const e = commands.vaultStatus(); export const f = account_card_impl;' > "$d/apps/desktop/src/backup/probe.ts"
sed -i.bak '2s/export const a = commands.accountCardGet; //' "$d/apps/desktop/src/backup/probe.ts" && unlink "$d/apps/desktop/src/backup/probe.ts.bak"
expect "ts: a longer identifier, a different command and a Rust helper name are not the command" 0 "ok" "$d"
printf '%s\n' 'import { commands } from "../bindings";' 'export const a = commands.accountCardGet();' 'export const b = commands.accountSignOut();' > "$d/apps/desktop/src/account/card.tsx"
expect "ts: the named account directory may call them" 0 "ok" "$d"
printf '%s\n' 'export const a = commands.accountCardGet; export const n = "account_card_get";' > "$d/apps/desktop/src/bindings.ts"
expect "ts: the generated bindings.ts still declares them" 0 "ok" "$d"
fresh
printf '%s\n' 'const c = await commands.accountCardGet();' > "$d/apps/desktop/src/main.ts"
expect "ts: with no account command file there is nothing to fence" 0 "ok" "$d"
fresh
commands_file "$d"
printf '%s\n' '// accountCardGet is not called here' '/* commands.accountSignOut */' >> "$d/apps/desktop/src/main.ts"
expect "ts: a command name in a comment passes" 0 "ok" "$d"
fresh
mkdir -p "$d/$DESK/account"
printf '%s\n' '#[tauri::command]' 'pub fn account_in_the_module_dir() {}' > "$d/$DESK/account/mod.rs"
printf '%s\n' 'const c = commands.accountInTheModuleDir();' > "$d/apps/desktop/src/main.ts"
expect "ts: a command defined anywhere in the named Rust modules is fenced" 1 "references the account command 'accountInTheModuleDir'" "$d"
fresh
mkdir -p "$d/$DESK/ipc"
printf '%s\n' '#[tauri::command] pub fn account_one() {}' '#[cfg(test)] fn account_two() {}' '// #[tauri::command] pub fn account_three() {}' '/* #[tauri::command] pub fn account_four() {} */' > "$d/$DESK/ipc/account_commands.rs"
printf '%s\n' 'const a = accountTwo; const b = accountThree; const c = accountFour;' > "$d/apps/desktop/src/main.ts"
expect "ts: only real command functions are fenced, not a comment's or a plain fn" 0 "ok" "$d"

echo "a TypeScript or Rust file outside the named modules may not name an account event (04c's X13)"
EV=apps/desktop/src
event_fixture() {  # event_fixture DIR BODY...: a named module with this body, and a probe screen dir
  mkdir -p "$1/$DESK/account" "$1/$EV/backup"
  local d="$1"; shift
  printf '%s\n' "$@" > "$d/$DESK/account/mod.rs"
}
named_file() {  # named_file DIR REL LINES...: another file in the desktop source tree (REL is under src-tauri/src)
  local f="$1/$DESK/$2"
  mkdir -p "$(dirname "$f")"
  shift 2
  printf '%s\n' "$@" > "$f"
}
for emit in 'app.emit("account-changed", 1).ok();' 'window.emit("account-changed", payload)?;' 'app.emit_to("main", "account-changed", 1)?;' \
            'Emitter::emit(&app, "account-changed", 1)?;' 'tauri::Emitter::emit(&app, "account-changed", 1)?;' 'app.emit_filter("account-changed", 1, |_| true)?;' \
            'app.emit_str("account-changed", "{}".into())?;' 'app.emit_str_to("main", "account-changed", "{}".into())?;' 'app.emit::<u8>("account-changed", 1)?;' \
            'app . emit ( "account-changed" , 1 ) ;'; do
  for use in 'listen("account-changed", cb)' "once('account-changed', cb)" 'appWindow.listen(`account-changed`, cb)'; do
    fresh
    event_fixture "$d" "fn go(app: &H) { $emit }"
    printf '%s\n' "await $use;" > "$d/$EV/backup/probe.ts"
    expect "emit [$emit] fences [$use]" 1 "backup/probe.ts:1: references the account event 'account-changed'" "$d"
  done
done
fresh
event_fixture "$d" 'fn go(app: &H) { app.emit("account-changed", 1).ok(); app.emit("account-changed", 2).ok(); }' 'fn two(app: &H) { app.emit_to("main", "account-second", 1).ok(); }'
printf '%s\n' 'listen("vault-locked", cb); listen("sync-progress", cb); const s = "account-changes";' '// listen("account-changed")' '/* once("account-second") */' > "$d/$EV/backup/probe.ts"
expect "other event names, a longer name and a comment are not the account event" 0 "ok" "$d"
printf '%s\n' 'import { listen } from "@tauri-apps/api/event";' 'listen("account-second", cb);' > "$d/$EV/backup/probe.ts"
expect "the second derived name is fenced too" 1 "backup/probe.ts:2: references the account event 'account-second'" "$d"
mkdir -p "$d/$EV/account"
rm_probe() { unlink "$d/$EV/backup/probe.ts"; }
rm_probe
printf '%s\n' 'listen("account-changed", cb); listen("account-second", cb);' > "$d/$EV/account/watch.ts"
expect "the named TS directory may listen" 0 "ok" "$d"
printf '%s\n' 'export const e = "account-changed";' > "$d/$EV/bindings.ts"
expect "the generated bindings.ts may declare them" 0 "ok" "$d"
for body in 'app.emit(EVENT_NAME, 1)?;' 'app.emit(&name, 1)?;' 'app.emit(format!("account-{x}"), 1)?;' 'app.emit_to("main", NAME, 1)?;' 'app.emit_filter(NAME, 1, f)?;' \
            'app.emit(r"account-raw", 1)?;' 'app.emit("", 1)?;' 'Emitter::emit(&app, NAME, 1)?;' 'app.emit(concat!("a", "b"), 1)?;'; do
  fresh
  event_fixture "$d" "fn go(app: &H) { $body }"
  expect "a non-literal event name fails closed: $body" 1 "account/mod.rs:1: a named account module emits an event whose name is not a plain string literal" "$d"
done
fresh
event_fixture "$d" '#[derive(Event)] pub struct Own { x: u8 }' 'fn emit(&self, handle: &H) {}' 'fn x() { let emit = 1; }' 'fn go(app: &H) { Own { x: 1 }.emit(app).ok(); Own { x: 2 }.emit_to(app, "main").ok(); Own { x: 3 }.emit_filter(app, f).ok(); Own::emit(&e, &app).ok(); Event::emit_to(&Own { x: 4 }, &app, t).ok(); }'
expect "emit definitions and the typed forms (raw arity minus one) are not raw emits" 0 "ok" "$d"
echo "an emit the scan cannot read fails closed (planning's X13 item 1)"
for body in 'a.emit();' 'a.emit(app, 1, 2);' 'a.emit_to("main", "n", 1, 2);' 'a.emit_filter("n", 1, f, g);' 'a.emit_str(s);' 'a.emit_str(a, b, c);' 'a.emit_str_to("main", "n");' \
            'a.emit_str_filter("n");' 'AppHandle::emit(&app);' 'AppHandle::emit(&app, "n", 1, 2);' 'Emitter::emit_str(&app, s);' 'a.emit::<u8>();'; do
  fresh
  event_fixture "$d" "fn go(a: &A, app: &H) { $body }"
  expect "an emit with an unreadable argument count fails closed: $body" 1 "account/mod.rs:1: a named account module calls" "$d"
done
echo "path-form calls take the receiver as the first argument (planning's X13 item 2)"
for emit in 'AppHandle::emit(&app, "account-changed", 1)?;' '<AppHandle as Emitter>::emit(&app, "account-changed", 1)?;' 'Manager::emit(&app, "account-changed", 1)?;' \
            'tauri::Emitter::emit_to(&app, "main", "account-changed", 1)?;' 'AppHandle::emit_filter(&app, "account-changed", 1, f)?;' 'Emitter::emit::<u8>(&app, "account-changed", 1)?;' \
            'AppHandle::emit_str(&app, "account-changed", s)?;' 'E :: emit ( &app , "account-changed" , 1 ) ;' '<tauri::AppHandle<R> as tauri::Emitter<R>>::emit_str_to(&app, "main", "account-changed", s)?;'; do
  fresh
  event_fixture "$d" "fn go(app: &H) { $emit }"
  printf '%s\n' 'listen("account-changed", cb);' > "$d/$EV/backup/probe.ts"
  expect "path form [$emit] fences the event" 1 "backup/probe.ts:1: references the account event 'account-changed'" "$d"
done
for body in 'AppHandle::emit(&app, NAME, 1)?;' '<AppHandle as Emitter>::emit(&app, &name, 1)?;' 'Manager::emit_to(&app, "main", NAME, 1)?;' 'AppHandle::emit(&app, "", 1)?;'; do
  fresh
  event_fixture "$d" "fn go(app: &H) { $body }"
  expect "a non-literal path-form name fails closed: $body" 1 "account/mod.rs:1: a named account module emits an event whose name is not a plain string literal" "$d"
done
fresh
event_fixture "$d" 'fn go(app: &H) { let f = AppHandle::emit; f(&app, "account-changed", 1).ok(); }'
expect "an emit method passed around without a call fails closed" 1 "account/mod.rs:1: a named account module refers to an emit method without calling it" "$d"
fresh
event_fixture "$d" 'fn go(app: &H) { let f = app.emit_to; }' 
expect "...a method reference too" 1 "refers to an emit method without calling it" "$d"
fresh
event_fixture "$d" 'fn emit_all() {}' 'fn x(emitter: u8, emit_count: u8) { let reemit = emitter + emit_count; }'
expect "a name that merely begins or ends with emit is not a reference" 0 "ok" "$d"
fresh
event_fixture "$d" 'use crate::emit::helper;'
expect "a module path segment named emit fails closed (a named module has no reason to have one)" 1 "refers to an emit method without calling it" "$d"
echo "typed (tauri-specta) events"
for derive in '#[derive(Clone, serde::Serialize, specta::Type, tauri_specta::Event)]' '#[derive(Event)]' '#[derive(Debug, Event, Clone)]
#[allow(dead_code)]'; do
  for use in 'events.accountChanged.listen(cb)' 'events.accountChanged.once(cb)' 'listen("account-changed", cb)' 'const e = AccountChanged;'; do
    fresh
    event_fixture "$d" "$derive" 'pub struct AccountChanged { pub x: u8 }' 'fn go(app: &H) { AccountChanged { x: 1 }.emit(app).ok(); }'
    printf '%s\n' "$use" > "$d/$EV/backup/probe.ts"
    expect "typed event: $use" 1 "backup/probe.ts:1: references the account event" "$d"
  done
done
fresh
event_fixture "$d" '#[derive(Clone, Debug)]' 'pub struct AccountChanged;' '#[derive(Event)]' 'pub struct Other { x: u8 }'
printf '%s\n' 'const e = AccountChanged; events.accountChangedLater.listen(cb); events.other.listen(cb);' > "$d/$EV/backup/probe.ts"
expect "only structs that derive Event are events; a longer accessor is another name" 1 "references the account event 'other'" "$d"
fresh
event_fixture "$d" '#[derive(Clone, Debug)]' 'pub struct NotAnEvent;'
printf '%s\n' 'events.notAnEvent.listen(cb); const n = NotAnEvent;' > "$d/$EV/backup/probe.ts"
expect "a struct without the Event derive is not fenced" 0 "ok" "$d"
fresh
event_fixture "$d" '#[derive(Event)] pub struct AccountChanged { x: u8 }'
printf '%s\n' 'collect_events![' '    AccountChanged,' ']' >> "$d/$DESK/lib.rs"
expect "a bare token in lib.rs's collect_events list is allowed" 0 "ok" "$d"
fresh
event_fixture "$d" '#[derive(Event)] pub struct AccountChanged { x: u8 }'
printf '%s\n' 'collect_events![' '    account::AccountChanged,' ']' >> "$d/$DESK/lib.rs"
expect "an account-pathed entry in lib.rs's collect_events list is a registration token" 0 "ok" "$d"
printf '%s\n' 'collect_events![' '    account::AccountChanged,' ']' > "$d/$DESK/backup_job.rs"
expect "...but the same list outside lib.rs is not" 1 "backup_job.rs:2" "$d"
fresh
printf '%s\n' 'collect_events![' '    platform_client::PlatformClient,' ']' >> "$d/$DESK/lib.rs"
expect "...but a type name there is not an event" 1 "lib.rs:" "$d"
fresh
event_fixture "$d" 'fn go(app: &H) { app.emit("account-a,b", "x,y").ok(); app.emit_to("main", "account-c,d", "p,q").ok(); }'
printf '%s\n' 'listen("account-a,b", cb);' 'listen("account-c,d", cb);' > "$d/$EV/backup/probe.ts"
expect "a comma inside an event name or payload string does not split the arguments" 1 "backup/probe.ts:1: references the account event 'account-a,b'" "$d"
expect "...for every derived name" 1 "probe.ts:2: references the account event 'account-c,d'" "$d"
echo "any item deriving Event is an event, not only a struct (planning's X13 item 3)"
for item in 'pub enum AccountChanged { A, B }' 'pub(crate) enum AccountChanged { A(u8) }' 'enum AccountChanged { A { x: u8 } }' 'pub union AccountChanged { a: u8 }' \
            'pub struct AccountChanged;' 'pub struct AccountChanged(u8);' 'pub struct AccountChanged<T> { x: T }'; do
  for use in 'events.accountChanged.listen(cb)' 'listen("account-changed", cb)' 'type T = AccountChanged;'; do
    fresh
    event_fixture "$d" '#[derive(Clone, Event)]' '#[allow(dead_code)]' "$item"
    printf '%s\n' "$use" > "$d/$EV/backup/probe.ts"
    expect "an item deriving Event: $item; $use" 1 "backup/probe.ts:1: references the account event" "$d"
  done
done
fresh
event_fixture "$d" '#[cfg_attr(feature = "typed", derive(Debug, Event))]' 'pub enum AccountChanged { A }'
printf '%s\n' 'listen("account-changed", cb);' > "$d/$EV/backup/probe.ts"
expect "a derive inside cfg_attr is read too" 1 "references the account event 'account-changed'" "$d"
fresh
event_fixture "$d" '#[derive(Clone)]' '#[tauri_specta(event_name = "x")]' 'pub enum NotAnEvent { A }'
printf '%s\n' 'listen("not-an-event", cb); const n = NotAnEvent; events.notAnEvent.listen(cb);' > "$d/$EV/backup/probe.ts"
expect "an enum without the Event derive is not fenced" 0 "ok" "$d"
fresh
event_fixture "$d" 'impl Event for AccountChanged { const NAME: &'"'"'static str = "account-hand"; }'
expect "an Event implemented by hand fails closed" 1 "account/mod.rs:1: a named account module implements Event by hand" "$d"
fresh
event_fixture "$d" 'impl<T> tauri_specta::Event for AccountChanged<T> where T: Send { const NAME: &'"'"'static str = "account-hand"; }'
expect "...with a path, generics and a where clause too" 1 "implements Event by hand" "$d"
fresh
event_fixture "$d" 'use tauri_specta::Event as Ev;' '#[derive(Ev)]' 'pub struct AccountChanged;'
expect "an Event renamed on import fails closed (the derive could not be recognized)" 1 "account/mod.rs:1: a named account module renames Event on import" "$d"
echo "a typed event's name is the one the pinned derive computes (planning's X13 item 4; heck 0.5.0 as tauri-specta-macros 2.0.0-rc.25 uses it)"
# expected values were produced by the real heck 0.5.0: `kebab` and `lower_camel` of the identifier.
while IFS=' ' read -r ident kebab camel; do
  fresh
  event_fixture "$d" '#[derive(Event)]' "pub struct $ident { x: u8 }"
  printf '%s\n' "listen(\"$kebab\", cb);" > "$d/$EV/backup/probe.ts"
  expect "$ident is the event \"$kebab\"" 1 "backup/probe.ts:1: references the account event '$kebab'" "$d"
  printf '%s\n' "events.$camel.listen(cb);" > "$d/$EV/backup/probe.ts"
  expect "$ident has the accessor events.$camel" 1 "backup/probe.ts:1: references the account event '$camel'" "$d"
  printf '%s\n' "const t = $ident;" > "$d/$EV/backup/probe.ts"
  expect "$ident is the generated type name" 1 "references the account event '$ident'" "$d"
done <<'NAMES'
HTTPDone http-done httpDone
HTTPSDone https-done httpsDone
XMLHttpRequest xml-http-request xmlHttpRequest
V2Event v2-event v2Event
HTTP2Done http2-done http2Done
Foo2Bar foo2-bar foo2Bar
AccountID account-id accountId
OAuth2Done o-auth2-done oAuth2Done
Account_Changed account-changed accountChanged
NAMES
fresh
event_fixture "$d" '#[derive(Event)]' 'pub struct HTTPDone;'
printf '%s\n' 'listen("h-t-t-p-done", cb); listen("httpdone", cb); events.hTTPDone.listen(cb); events.httpdone.listen(cb);' > "$d/$EV/backup/probe.ts"
expect "the wrong acronym splits are not the event" 0 "ok" "$d"
fresh
event_fixture "$d" '#[derive(Event)]' 'pub struct AccountChanged;'
printf '%s\n' 'const a = MyAccountChanged; const b = AccountChangedLater; events.accountChangedLater.listen(cb); events.myaccountChanged.listen(cb);' > "$d/$EV/backup/probe.ts"
expect "a longer type name or accessor is another identifier" 0 "ok" "$d"
echo "attributes are read whole (a bracket in a string or a nested list does not end one early)"
fresh
event_fixture "$d" '#[derive(Event)]' '#[tauri_specta(event_name = "weird]name")]' 'pub struct AccountChanged;'
printf '%s\n' 'listen("weird]name", cb);' > "$d/$EV/backup/probe.ts"
expect "a ] inside an attribute string does not end the attribute" 1 "references the account event 'weird]name'" "$d"
fresh
event_fixture "$d" '#[cfg_attr(list = [1, [2, 3]], derive(Event))]' 'pub struct AccountChanged;'
printf '%s\n' 'listen("account-changed", cb);' > "$d/$EV/backup/probe.ts"
expect "a nested bracket list does not end the attribute run" 1 "references the account event 'account-changed'" "$d"
echo "an event_name rename is the name; one that cannot be read fails closed"
fresh
event_fixture "$d" '#[derive(Event)]' '#[tauri_specta(event_name = "custom-name")]' 'pub struct AccountChanged;'
printf '%s\n' 'listen("custom-name", cb);' > "$d/$EV/backup/probe.ts"
expect "the renamed event is fenced" 1 "references the account event 'custom-name'" "$d"
printf '%s\n' 'events.customName.listen(cb);' > "$d/$EV/backup/probe.ts"
expect "...by its accessor" 1 "references the account event 'customName'" "$d"
printf '%s\n' 'listen("account-changed", cb); events.accountChanged.listen(cb);' > "$d/$EV/backup/probe.ts"
expect "...and the unrenamed name is no longer the event" 0 "ok" "$d"
fresh
event_fixture "$d" '#[derive(Event)]' '#[tauri_specta(event_name = "snake_name")]' 'pub struct AccountChanged;'
printf '%s\n' 'events.snakeName.listen(cb); ' > "$d/$EV/backup/probe.ts"
expect "a snake_case event_name has the camelCase accessor" 1 "references the account event 'snakeName'" "$d"
fresh
event_fixture "$d" '#[cfg_attr(feature = "typed", derive(Event), tauri_specta(event_name = "cfg-name"))]' 'pub struct AccountChanged;'
printf '%s\n' 'listen("cfg-name", cb);' > "$d/$EV/backup/probe.ts"
expect "an event_name inside cfg_attr is read too" 1 "references the account event 'cfg-name'" "$d"
for attr in '#[tauri_specta(event_name = NAME)]' '#[tauri_specta(event_name = concat!("a", "b"))]' '#[tauri_specta(event_name = r"raw")]' '#[tauri_specta(event_name = "")]'; do
  fresh
  event_fixture "$d" '#[derive(Event)]' "$attr" 'pub struct AccountChanged;'
  expect "an event_name that is not a plain string literal fails closed: $attr" 1 "account/mod.rs:1: the event type AccountChanged" "$d"
done
fresh
event_fixture "$d" '#[derive(Event)]' 'pub struct r#type;'
expect "a raw identifier fails closed" 1 "account/mod.rs:1: the event type type has a name the scan cannot derive" "$d"
fresh
event_fixture "$d" '#[derive(Event)]' 'pub struct Événement;'
expect "a non-ASCII identifier fails closed" 1 "has a name the scan cannot derive" "$d"
echo "an event type defined outside the named modules, and an emit helper outside them (04c's X14, X15, X16)"
outside_event() {  # outside_event DIR BODY...: events.rs next to the desktop sources, outside the named modules
  printf '%s\n' "$@" > "$1/$DESK/events.rs"
}
EVT_DERIVE='#[derive(Clone, serde::Serialize, specta::Type, tauri_specta::Event)]'
for use in 'events.accountChanged.listen(cb);' 'listen("account-changed", cb);'; do
  fresh
  outside_event "$d" "$EVT_DERIVE" 'pub struct AccountChanged { pub x: u8 }'
  event_fixture "$d" 'use crate::events::AccountChanged;' 'fn go(app: &H) { AccountChanged { x: 1 }.emit(app).ok(); }'
  printf '%s\n' "$use" > "$d/$EV/backup/probe.ts"
  expect "X14: a typed event defined outside, sent from a named module, fails closed ($use)" 1 "account/mod.rs:1: names the event type 'AccountChanged', which is defined outside the named account modules" "$d"
done
fresh
outside_event "$d" '#[derive(Event)]' 'pub enum Shared { Account(u8), Other }'
event_fixture "$d" 'fn notify<E: Event>(app: &H, e: E) { e.emit(app).ok(); }' 'fn go(app: &H) { notify(app, crate::events::Shared::Account(1)); }'
printf '%s\n' 'events.shared.listen(cb);' > "$d/$EV/backup/probe.ts"
expect "X21: an enum variant sent through a generic helper fails closed" 1 "account/mod.rs:2: names the event type 'Shared'" "$d"
fresh
outside_event "$d" '#[derive(Event)]' 'pub struct AccountChanged;' 'pub type Alias = AccountChanged;'
event_fixture "$d" 'use crate::events::Alias;' 'fn go(app: &H) { Alias {}.emit(app).ok(); }'
expect "a type alias of an outside event type is the same type" 1 "account/mod.rs:1: names the event type 'Alias'" "$d"
fresh
outside_event "$d" '#[derive(Event)]' 'pub struct AccountChanged;' 'pub use self::AccountChanged as Renamed;' 'pub type Twice = Renamed;'
event_fixture "$d" 'use crate::events::Twice;' 'fn go(app: &H) { Twice.emit(app).ok(); }'
expect "a use-rename and an alias of it are followed to a fixed point" 1 "account/mod.rs:1: names the event type 'Twice'" "$d"
fresh
outside_event "$d" 'pub struct ByHand;' 'impl tauri_specta::Event for ByHand { const NAME: &'"'"'static str = "account-changed"; }'
event_fixture "$d" 'use crate::events::ByHand;' 'fn go(app: &H) { ByHand.emit(app).ok(); }'
expect "a hand-written Event outside is an event type too" 1 "account/mod.rs:1: names the event type 'ByHand'" "$d"
fresh
event_fixture "$d" 'fn go(app: &H, ev: crate::dep::Thing) { ev.emit(app).ok(); }'
expect "a typed emit of a type from elsewhere (a variable of unknown type) fails closed" 1 "account/mod.rs:1: a named account module sends a typed event whose receiver is not visibly" "$d"
fresh
outside_event "$d" '#[derive(Event)]' 'pub struct VaultLocked;'
event_fixture "$d" '#[derive(Event)] pub struct AccountChanged { x: u8 }' 'fn go(app: &H) { AccountChanged { x: 1 }.emit(app).ok(); let lockedish = 1; }'
printf '%s\n' 'events.vaultLocked.listen(cb);' > "$d/$EV/backup/probe.ts"
expect "control: an outside event the named modules never name stays listenable elsewhere" 0 "ok" "$d"
fresh
outside_event "$d" '#[derive(Event)]' 'pub struct Changed;' 'pub struct Account;'
event_fixture "$d" '#[derive(Event)] pub struct AccountChanged;' 'fn go(app: &H) { AccountChanged.emit(app).ok(); }'
expect "control: an outside type name inside a longer identifier is another identifier" 0 "ok" "$d"
fresh
event_fixture "$d" 'fn go(app: &H, ev: crate::dep::Thing) { app.emit("account-other", 1).ok(); ev.emit(app).ok(); }'
expect "a raw emit alongside does not excuse a typed emit of a type from elsewhere" 1 "account/mod.rs:1: a named account module sends a typed event whose receiver is not visibly" "$d"
fresh
printf '%s\n' 'pub fn notify(app: &H, name: &str, p: u8) { app.emit(name, p).ok(); }' > "$d/$DESK/ui_events.rs"
event_fixture "$d" 'fn go(app: &H) { crate::ui_events::notify(app, "account-changed", 1); }'
printf '%s\n' 'listen("account-changed", cb);' > "$d/$EV/backup/probe.ts"
expect "X15: a helper outside the named modules that emits a name it is passed fails closed" 1 "ui_events.rs:1: emits an event whose name is not a plain string literal" "$d"
for body in 'app.emit(NAME, 1).ok();' 'app.emit_to("main", &name, 1).ok();' 'AppHandle::emit(&app, name, 1).ok();' 'app.emit_filter(n, 1, f).ok();' 'app.emit("", 1).ok();' 'app.emit(r"raw", 1).ok();'; do
  fresh
  printf '%s\n' "fn helper(app: &H) { $body }" > "$d/$DESK/ui_events.rs"
  expect "a non-literal raw emit anywhere in the desktop Rust fails closed: $body" 1 "ui_events.rs:1: emits an event whose name is not a plain string literal" "$d"
done
fresh
printf '%s\n' 'fn go(app: &H) { app.emit("vault-locked", 1).ok(); app.emit_to("main", "sync-progress", 1).ok(); AppHandle::emit(&app, "x", 1).ok(); ev.emit(app).ok(); ev.emit_to(app, t).ok(); }' > "$d/$DESK/ui_events.rs"
expect "control: literal-named raw emits and typed emits outside the named modules are fine" 0 "ok" "$d"
for body in 'log.emit(a, b, c);' 'app.emit();' 'app.emit_to("main", "n", 1, 2);' 'app.emit_str(s);' 'AppHandle::emit(&app);'; do
  fresh
  printf '%s\n' "fn helper(app: &H, log: &L) { $body }" > "$d/$DESK/ui_events.rs"
  expect "the arity rule applies outside the named modules too: $body" 1 "ui_events.rs:1: calls emit" "$d"
done
fresh
mkdir -p "$d/crates/other/src"
printf '%s\n' 'pub fn helper(app: &H, n: &str) { app.emit(n, 1).ok(); }' > "$d/crates/other/src/lib.rs"
expect "control: the helper rule is the desktop's, not other crates'" 0 "ok" "$d"
for body in 'w.eval("window.dispatchEvent(new CustomEvent(\"account-changed\"))").ok();' 'Webview::eval(&w, js).ok();' 'w.eval_with_callback(js, cb).ok();'; do
  fresh
  event_fixture "$d" "fn go(w: &W) { $body }"
  expect "X16: a webview eval in a named module fails closed: $body" 1 "account/mod.rs:1: a named account module evaluates script in a webview" "$d"
done
for body in 'w.eval(js).ok();' 'w.eval(&script).ok();' 'w.eval(format!("x{}", 1)).ok();' 'Webview::eval(&w, js).ok();' 'w.eval_with_callback(js, cb).ok();' 'w.eval().ok();' 'w.eval(r"raw").ok();'; do
  fresh
  printf '%s\n' "fn go(w: &W) { $body }" > "$d/$DESK/backup_job.rs"
  expect "an eval with a non-literal script outside the named modules fails closed: $body" 1 "backup_job.rs:1: evaluates a script that is not a plain string literal" "$d"
done
fresh
printf '%s\n' 'fn go(w: &W) { w.eval("document.title = 1").ok(); Webview::eval(&w, "1").ok(); w.eval_with_callback("1", cb).ok(); }' > "$d/$DESK/backup_job.rs"
expect "control: an eval of a plain string literal outside the named modules is fine" 0 "ok" "$d"
echo "the isolation probe's exact-path eval exemption (planning's ruling on #380)"
PROBE="$DESK/isolation_probe.rs"
probe_fixture() {  # probe_fixture DIR PROBE_BODY [MOD_LINES...]: the probe file, and a lib.rs that declares it
  local d="$1" body="$2"; shift 2
  printf '%s\n' "$body" > "$d/$PROBE"
  printf '%s\n' "$@" >> "$d/$DESK/lib.rs"
}
PROBE_BODY='fn eval(w: &W, js: &str) { w.eval_with_callback(js, cb).ok(); }'
fresh
probe_fixture "$d" "$PROBE_BODY" '// Runtime isolation probe: debug builds only.' '#[cfg(debug_assertions)]' 'mod isolation_probe;'
expect "the probe at its exact path, behind cfg(debug_assertions), may eval a script it is handed" 0 "ok" "$d"
fresh
probe_fixture "$d" "$PROBE_BODY" '#[cfg(debug_assertions)]' 'pub(crate) mod isolation_probe;'
expect "...with a visibility on the mod too" 0 "ok" "$d"
fresh
printf '%s\n' "$PROBE_BODY" > "$d/$DESK/backup_job.rs"
printf '%s\n' '#[cfg(debug_assertions)]' 'mod isolation_probe;' >> "$d/$DESK/lib.rs"
expect "the same file at another path fails" 1 "backup_job.rs:1: evaluates a script that is not a plain string literal" "$d"
fresh
probe_fixture "$d" "$PROBE_BODY" 'mod isolation_probe;'
expect "the mod line without cfg(debug_assertions) lapses the exemption" 1 "past the event fence) (the isolation probe's exemption needs #[cfg(debug_assertions)] directly on" "$d"
for attr in '#[cfg(not(debug_assertions))]' '#[cfg(test)]' '#[cfg(all(debug_assertions, unix))]' '#[cfg_attr(debug_assertions, allow(dead_code))]'; do
  fresh
  probe_fixture "$d" "$PROBE_BODY" "$attr" 'mod isolation_probe;'
  expect "another attribute does not hold the exemption: $attr" 1 "isolation_probe.rs:1: evaluates a script" "$d"
done
fresh
probe_fixture "$d" "$PROBE_BODY" '#[cfg(debug_assertions)]' '#[allow(dead_code)]' 'mod isolation_probe;'
expect "cfg must sit directly on the mod: another attribute between lapses it" 1 "isolation_probe.rs:1: evaluates a script" "$d"
fresh
probe_fixture "$d" "$PROBE_BODY"
expect "a probe file nothing declares has no exemption" 1 "isolation_probe.rs:1: evaluates a script" "$d"
fresh
probe_fixture "$d" 'fn run(app: &H, n: &str) { app.emit(n, 1).ok(); w.eval(js).ok(); }' '#[cfg(debug_assertions)]' 'mod isolation_probe;'
expect "the exemption is the eval rule only: a non-literal emit in the probe still fails" 1 "isolation_probe.rs:1: emits an event whose name is not a plain string literal" "$d"
fresh
probe_fixture "$d" 'fn go(app: &H) { app.emit("account-changed", 1).ok(); }' '#[cfg(debug_assertions)]' 'mod isolation_probe;'
event_fixture "$d" 'fn go(app: &H) { app.emit("account-changed", 1).ok(); }'
expect "...and a probe naming an account event string still fails" 1 "isolation_probe.rs:1: names the account event 'account-changed'" "$d"
fresh
probe_fixture "$d" "$PROBE_BODY" '#[cfg(debug_assertions)]' 'mod isolation_probe;'
event_fixture "$d" 'use crate::isolation_probe;' 'fn go(w: &W) { isolation_probe::eval(w, "x"); }'
expect "an account module that mentions the probe fails closed" 1 "account/mod.rs:1: names isolation_probe" "$d"
fresh
event_fixture "$d" 'fn go() { let isolation_probes = 1; let my_isolation_probe_2 = 2; }'
expect "control: a longer identifier is not the probe" 0 "ok" "$d"
echo "a typed emit must visibly start from an event type the named modules define (04c's Y3)"
OWN='#[derive(Event)] pub struct Own { x: u8 }'
for body in 'crate::events::make(7).emit(app).ok();' 'ev.emit(app).ok();' 'Own { x: 1 }.into_shared().emit(app).ok();' 'Own . new ( 1 ) . emit ( app ) . ok ( ) ;' 'Own::new(1).into_shared().emit(app).ok();' \
            'make().emit(app).ok();' '(Own { x: 1 }).emit(app).ok();' 'Event::emit(&e, app).ok();' 'tauri_specta::Event::emit(&crate::events::make(), app).ok();' \
            'Shared::emit(&e, app).ok();' 'crate::events::make(7).emit_to(app, "main").ok();' 'crate::events::make(7).emit_filter(app, f).ok();' 'let e = Own { x: 1 }; e.emit(app).ok();'; do
  fresh
  event_fixture "$d" "$OWN" "fn go(app: &H) { $body }"
  expect "an event type of the modules' own is defined, and still: $body" 1 "account/mod.rs:2: a named account module sends a typed event whose receiver is not visibly" "$d"
done
fresh
outside_event "$d" '#[derive(Event)]' 'pub enum Shared { Account(u8) }'
event_fixture "$d" "$OWN" 'fn go(app: &H) { crate::events::make(7).emit(app).ok(); }'
printf '%s\n' 'events.shared.listen(cb);' > "$d/$EV/backup/probe.ts"
expect "Y3: an outside Shared returned by a factory and never named fails closed" 1 "account/mod.rs:2: a named account module sends a typed event whose receiver is not visibly" "$d"
for body in 'Own { x: 1 }.emit(app).ok();' 'Own { x: f(1) }.emit(app).ok();' 'Own { x: g(h(2)) }.emit_to(app, "main").ok();' 'crate::account::own::Own { x: 1 }.emit(app).ok();' 'Own::new(1).emit(app).ok();' \
            'Own::new(f(1), 2).emit(app).ok();' 'Own::<u8>::new(1).emit(app).ok();' 'Own::emit(&e, app).ok();' 'Event::emit(&Own { x: 1 }, app).ok();' 'tauri_specta::Event::emit(&Own::new(1), app).ok();' \
            'Own::emit_to(&e, app, t).ok();' 'return Own { x: 1 }.emit(app).ok();' 'Own { x: 1 }
        .emit(app).ok();' 'Own :: new ( 1 ) . emit ( app ) . ok ( ) ;'; do
  fresh
  event_fixture "$d" "$OWN" "fn go(app: &H) { $body }"
  expect "control: a receiver that visibly starts with an own event type passes: $body" 0 "ok" "$d"
done
fresh
event_fixture "$d" '#[derive(Event)] pub enum Own { Opened, Closed(u8) }' 'fn go(app: &H) { Own::Opened.emit(app).ok(); Own::Closed(2).emit(app).ok(); }'
expect "control: an own enum's variants, unit or tuple, are visibly own" 0 "ok" "$d"
fresh
event_fixture "$d" '#[derive(Event)] pub enum Own { Opened }' 'fn go(app: &H) { Own::make_shared().emit(app).ok(); }'
expect "a lowercase associated call that is not a constructor is still read as Own::fn(..) and passes" 0 "ok" "$d"
fresh
event_fixture "$d" "$OWN" 'fn go(app: &H) { Own::shared.emit(app).ok(); }'
expect "a lowercase bare path after the own type is not a variant, and fails closed" 1 "account/mod.rs:2: a named account module sends a typed event whose receiver is not visibly" "$d"
for body in 'Own { name: "}" }.emit(app).ok();' 'Own::new(")").emit(app).ok();' 'Own { name: "a\"}b" }.emit(app).ok();' 'Own::new("(", "[{").emit(app).ok();'; do
  fresh
  event_fixture "$d" "$OWN" "fn go(app: &H) { $body }"
  expect "control: a bracket inside a string in an own receiver is read as a string: $body" 0 "ok" "$d"
done
echo "a char literal's bracket is not a bracket (planning's Y3 follow-up on be25f664)"
for body in "events::wrap(Own { x: '(' }).emit(app).ok();" "Event::emit(&events::wrap(Own { x: '(' }), app).ok();" "events::wrap(Own { x: '[' }).emit(app).ok();" "events::wrap(Own { x: '\\'' }).emit(app).ok();"; do
  fresh
  event_fixture "$d" "$OWN" "fn go(app: &H) { $body }"
  expect "a char bracket does not hide a factory around an own event: $body" 1 "account/mod.rs:2: a named account module sends a typed event whose receiver is not visibly" "$d"
done
for body in "Own { x: '(' }.emit(app).ok();" "Event::emit(&Own { x: '(' }, app).ok();" "Own::new(')').emit(app).ok();"; do
  fresh
  event_fixture "$d" "$OWN" "fn go(app: &H) { $body }"
  expect "control: a char bracket inside an own receiver is read as a char: $body" 0 "ok" "$d"
done
for body in "events::wrap(Own { x: b'(' }).emit(app).ok();" "events::wrap(Own { x: b')' }, 1).emit(app).ok();"; do
  fresh
  event_fixture "$d" "$OWN" "fn go(app: &H) { $body }"
  expect "a byte char bracket does not hide a factory either: $body" 1 "account/mod.rs:2: a named account module sends a typed event whose receiver is not visibly" "$d"
done
for body in "Own { x: b'(' }.emit(app).ok();" "Own { x: ')' }.emit(app).ok();" "Own { x: '\"' }.emit(app).ok();" "Event::emit(&Own { x: ')' }, app).ok();" "Event::emit(&Own { x: b'(' }, app).ok();" "Own::<{ b'>' }>::emit(&e, app).ok();"; do
  fresh
  event_fixture "$d" "$OWN" "fn go(app: &H) { $body }"
  expect "control: a bracket in a char or byte literal inside an own receiver is read as a literal: $body" 0 "ok" "$d"
done
echo "an own receiver's qualifier must be this crate's (planning's R2)"
for body in 'other_dep::Own { x: 1 }.emit(app).ok();' 'other_dep::Own::new(1).emit(app).ok();' 'other_dep::Own::emit(&e, app).ok();' 'Event::emit(&other_dep::Own { x: 1 }, app).ok();' \
            '::Own { x: 1 }.emit(app).ok();' '::other_dep::Own { x: 1 }.emit(app).ok();' 'a::b::Own::Opened.emit(app).ok();' 'other_dep::Own::emit_to(&e, app, t).ok();' \
            'other_dep::crate::Own { x: 1 }.emit(app).ok();' 'other_dep::self::Own::new(1).emit(app).ok();' 'other_dep::super::Own::emit(&e, app).ok();' 'Own::helper::emit(&e, app).ok();'; do
  fresh
  event_fixture "$d" "$OWN" "fn go(app: &H) { $body }"
  expect "a qualifier that is not crate::, self:: or super:: fails closed: $body" 1 "account/mod.rs:2: a named account module sends a typed event whose receiver is not visibly" "$d"
done
for body in 'crate::account::events::Own { x: 1 }.emit(app).ok();' 'self::Own::new(1).emit(app).ok();' 'crate::account::Own::emit(&e, app).ok();' \
            'Event::emit(&crate::account::Own { x: 1 }, app).ok();' 'self::Own::<u8>::emit(&e, app).ok();' 'self::inner::Own { x: 1 }.emit(app).ok();'; do
  fresh
  event_fixture "$d" "$OWN" "fn go(app: &H) { $body }"
  expect "control: a qualifier that leads into the named account modules is this tree's own: $body" 0 "ok" "$d"
done
for body in 'crate::Own::emit(&e, app).ok();' 'Event::emit(&crate::Own { x: 1 }, app).ok();' 'super::Own { x: 1 }.emit(app).ok();' 'super::super::Own { x: 1 }.emit(app).ok();' \
            'crate::reexp::Own { x: 1 }.emit(app).ok();' 'crate::ipc::Own { x: 1 }.emit(app).ok();' 'crate::account::super::Own { x: 1 }.emit(app).ok();' 'self::super::Own { x: 1 }.emit(app).ok();' \
            'Event::emit(&super::reexp::Own { x: 1 }, app).ok();' 'events::Own { x: 1 }.emit(app).ok();' 'crate::account::crate::Own { x: 1 }.emit(app).ok();'; do
  fresh
  event_fixture "$d" "$OWN" "fn go(app: &H) { $body }"
  expect "a qualifier that leads out of the named account modules fails closed (planning's R6): $body" 1 "account/mod.rs:2: a named account module sends a typed event whose receiver is not visibly" "$d"
done
for body in 'super::Own { x: 1 }.emit(app).ok();' 'self::Own { x: 1 }.emit(app).ok();' 'crate::account::Own::emit(&e, app).ok();' 'Event::emit(&super::Own { x: 1 }, app).ok();'; do
  fresh
  event_fixture "$d" "$OWN"
  named_file "$d" account/send.rs "fn go(app: &H) { $body }"
  expect "control: super:: and self:: resolve from the file's own module path (account/send.rs): $body" 0 "ok" "$d"
done
for body in 'super::super::Own { x: 1 }.emit(app).ok();' 'super::super::reexp::Own { x: 1 }.emit(app).ok();'; do
  fresh
  event_fixture "$d" "$OWN"
  named_file "$d" account/send.rs "fn go(app: &H) { $body }"
  expect "...and super:: out of the account tree fails from account/send.rs: $body" 1 "account/send.rs:1: a named account module sends a typed event whose receiver is not visibly" "$d"
done
fresh
event_fixture "$d" "$OWN"
named_file "$d" account/x/mod.rs 'fn go(app: &H) { super::Own { x: 1 }.emit(app).ok(); }'
expect "control: account/x/mod.rs is crate::account::x, so super:: is crate::account" 0 "ok" "$d"
fresh
event_fixture "$d" "$OWN"
named_file "$d" ipc/account_commands.rs 'fn go(app: &H) { crate::account::Own { x: 1 }.emit(app).ok(); }'
expect "control: ipc/account_commands.rs may reach an own type through crate::account" 0 "ok" "$d"
for body in 'super::Own { x: 1 }.emit(app).ok();' 'self::Own { x: 1 }.emit(app).ok();' 'crate::ipc::account_commands::Own { x: 1 }.emit(app).ok();'; do
  fresh
  event_fixture "$d" "$OWN"
  named_file "$d" ipc/account_commands.rs "fn go(app: &H) { $body }"
  expect "...but nothing else from ipc/account_commands.rs does: $body" 1 "account_commands.rs:1: a named account module sends a typed event whose receiver is not visibly" "$d"
done
echo "an own event identifier has no binding but its derive (planning's R3)"
for use in 'use other_dep::Notice as Own;' 'use other_dep::Own;' 'use other_dep::{Notice as Own};' 'use other_dep::{Foo, Notice as Own};' 'pub use other_dep::Own;' 'use other_dep::{nested::{Own}};' 'use ::other_dep::Own;' 'use {other_dep::Own};' 'use other_dep::{nested::{Foo, Own}};' 'use other_dep::Own::{self};' 'use other_dep::{Own::{self}, Foo};'; do
  fresh
  event_fixture "$d" "$OWN" "$use" 'fn go(app: &H) { Own { x: 1 }.emit(app).ok(); }'
  expect "an import that binds an own name from outside this crate fails closed: $use" 1 "account/mod.rs:2: a named account module has an import of 'Own'" "$d"
done
for use in 'use other_dep::*;' 'pub use other_dep::*;' 'use other_dep::{Foo, *};' 'use ::other_dep::*;'; do
  fresh
  event_fixture "$d" "$OWN" "$use" 'fn go(app: &H) { Own { x: 1 }.emit(app).ok(); }'
  expect "a glob import from outside this crate fails closed: $use" 1 "account/mod.rs:2: a named account module has a glob import" "$d"
done
fresh
event_fixture "$d" "$OWN" 'type Own = other_dep::Notice;' 'fn go(app: &H) { Own { x: 1 }.emit(app).ok(); }'
expect "a type alias of an own name fails closed" 1 "account/mod.rs:2: a named account module declares a type alias named 'Own'" "$d"
fresh
event_fixture "$d" "$OWN" 'extern crate other_dep as Own;' 'fn go(app: &H) { Own { x: 1 }.emit(app).ok(); }'
expect "an extern crate renamed to an own name fails closed" 1 "account/mod.rs:2: a named account module renames an extern crate to 'Own'" "$d"
fresh
event_fixture "$d" "$OWN" 'mod b { use other_dep::Notice as Own; fn go(app: &H) { Own { x: 1 }.emit(app).ok(); } }'
expect "...also inside a nested module" 1 "account/mod.rs:2: a named account module has an import of 'Own'" "$d"
fresh
event_fixture "$d" "$OWN" 'use r#other_dep::Notice as Own;' 'fn go(app: &H) { Own { x: 1 }.emit(app).ok(); }'
expect "a use the scan cannot read fails closed, since it could rebind an own name" 1 "account/mod.rs:2: a named account module has a use declaration the scan cannot read" "$d"
fresh
event_fixture "$d" "$OWN" 'let a = "use other_dep::*;"; let b = "type Own = x;"; let c = "use other_dep::Own;"; // use other_dep::*;' 'fn go(app: &H) { Own { x: 1 }.emit(app).ok(); }'
expect "control: a use or type alias inside a string or a comment is not one" 0 "ok" "$d"
for use in 'use crate::{a::{B, C}, d::E};' 'use std::{self};' 'use other_dep::Foo::{self};' 'use other_dep::{Foo, };' 'use crate::account::events::Own;' 'use crate::account::*;' 'use crate::account::events::*;' \
            'use crate::account::{events::Own, Other};' 'use self::inner::Own;' 'use self::*;' 'use other_dep::Foo;' 'use other_dep::{Foo, Bar as Baz};' 'use other_dep::Notice as Alias;' 'use other_dep::Own as Renamed;' 'type Other = other_dep::Notice;'; do
  fresh
  event_fixture "$d" "$OWN" "$use" 'fn go(app: &H) { Own { x: 1 }.emit(app).ok(); }'
  expect "control: $use is not a rebinding of an own name" 0 "ok" "$d"
done
for use in 'use super::events::Own;' 'use crate::events::{Own, Other};' 'use crate::reexp::Own;' 'use crate::account::super::Own;' 'use crate::ipc::Own;'; do
  fresh
  event_fixture "$d" "$OWN" "$use" 'fn go(app: &H) { Own { x: 1 }.emit(app).ok(); }'
  expect "an own name imported by a path that does not lead into the named modules fails closed (planning's R6): $use" 1 "account/mod.rs:2: a named account module has an import of 'Own'" "$d"
done
for use in 'use super::*;' 'use crate::events::*;' 'use crate::ipc::*;' 'use crate::reexp::*;' 'use super::{events::{Foo}, helpers::*};'; do
  fresh
  event_fixture "$d" "$OWN" "$use" 'fn go(app: &H) { Own { x: 1 }.emit(app).ok(); }'
  expect "a glob that does not lead into the named modules fails closed (planning's R6): $use" 1 "account/mod.rs:2: a named account module has a glob import" "$d"
done
for use in 'use super::events::Own;' 'use super::*;' 'use super::{events::{Own, Other}, helpers::*};' 'use crate::account::events::Own;'; do
  fresh
  event_fixture "$d" "$OWN"
  named_file "$d" account/send.rs "$use" 'fn go(app: &H) { Own { x: 1 }.emit(app).ok(); }'
  expect "control: from account/send.rs, super:: is crate::account: $use" 0 "ok" "$d"
done
fresh
event_fixture "$d" "$OWN"
named_file "$d" account/send.rs 'use super::super::Own;' 'fn go(app: &H) { Own { x: 1 }.emit(app).ok(); }'
expect "...and super::super:: from account/send.rs is the crate root, which is not the named tree" 1 "account/send.rs:1: a named account module has an import of 'Own'" "$d"
echo "a b or c raw-string prefix is a raw string (planning's R4)"
for lit in 'br"\"' 'cr"\"' 'br#"\"#' 'cr##"\"##'; do
  fresh
  event_fixture "$d" "$OWN" "fn go(app: &H) { let s = $lit; let u = \"a\"; let v = \"//\"; events::make().emit(app).ok(); }"
  expect "a raw string with a prefix does not shift the lexer, so no later string reads as a comment over the emit: $lit" 1 "account/mod.rs:2: a named account module sends a typed event whose receiver is not visibly" "$d"
done
for body in 'let s = br"x"; Own { x: 1 }.emit(app).ok();' 'let s = br#"a"b"#; Own { x: 1 }.emit(app).ok();' 'let s = cr"(("; Own { x: 1 }.emit(app).ok();' 'let barr = r"x"; let fabr = 1; Own { x: 1 }.emit(app).ok();'; do
  fresh
  event_fixture "$d" "$OWN" "fn go(app: &H) { $body }"
  expect "control: a prefixed raw string is read whole: $body" 0 "ok" "$d"
done
echo "desktop Rust outside the named modules may not name an own event identifier (planning's R5)"
EMITS='fn go(app: &H) { Own { x: 1 }.emit(app).ok(); }'
for outside in 'pub use other_dep::Own;' 'pub use other_dep::Notice as Own;' 'pub use other_dep::{Foo, Notice as Own};' 'type Own = other_dep::Notice;' 'pub type Own = other_dep::Notice;' \
               'pub struct Own { x: u8 }' 'use crate::account::Own;' 'fn f(o: Own) {}'; do
  fresh
  event_fixture "$d" "$OWN" "$EMITS"
  printf '%s\n' 'mod x {}' "$outside" > "$d/$DESK/reexp.rs"
  expect "an outside file naming an own event identifier fails closed at its line: $outside" 1 "reexp.rs:2: names the event type 'Own', which is bound inside the named account modules" "$d"
done
fresh
event_fixture "$d" "$OWN" "$EMITS"
printf '%s\n' 'let a = "Own"; let b = "type Own = x;"; // pub use other_dep::Own;' 'let c = Owner; let d = MyOwn; let e = Own2;' > "$d/$DESK/reexp.rs"
expect "control: a string, a comment and a longer identifier are not the own name" 0 "ok" "$d"
fresh
event_fixture "$d" "$OWN"
printf '%s\n' 'pub use other_dep::Own;' > "$d/crates/finance-kernel/src/other.rs"
expect "...and only desktop Rust is held to it (a crate file that names it is not this rule's business)" 0 "ok" "$d"
for entry in 'Own,' 'account::events::Own,' 'ipc::account_commands::Own,'; do
  fresh
  event_fixture "$d" "$OWN"
  printf '%s\n' 'collect_events![' "    $entry" ']' >> "$d/$DESK/lib.rs"
  expect "control: a bare registration entry may name an own event in lib.rs: $entry" 0 "ok" "$d"
done
fresh
event_fixture "$d" "$OWN"
printf '%s\n' 'collect_events![' '    Own, other_dep::Own::new(),' ']' >> "$d/$DESK/lib.rs"
expect "...but a call or a second entry on the line is not a bare token" 1 "lib.rs:" "$d"
fresh
event_fixture "$d" "$OWN"
printf '%s\n' 'pub use other_dep::Own;' >> "$d/$DESK/lib.rs"
expect "...and a use in lib.rs outside the list fails too" 1 "lib.rs:" "$d"
fresh
event_fixture "$d" "$OWN"
printf '%s\n' 'collect_events![' '    Own,' ']' > "$d/$DESK/backup_job.rs"
expect "...and the same list outside lib.rs is not exempt" 1 "backup_job.rs:2: names the event type 'Own'" "$d"
echo "#[path] and include! can make a named module an outside file (planning's R7)"
for body in '#[path = "../reexp.rs"] mod x;' 'include!("../reexp.rs");' '#[cfg_attr(test, path = "../reexp.rs")] mod x;' 'include ! ("../reexp.rs");' '#[path="x.rs"]
mod y;'; do
  fresh
  event_fixture "$d" "$OWN" "$body"
  expect "a #[path] or include! in a named module fails closed: $body" 1 "a named account module uses #[path = ..] or include!(..)" "$d"
done
for body in 'const A: &str = include_str!("x.txt");' '#[cfg(test)] mod x;' 'fn f() { let path = 1; let include = 2; }' 'const B: &[u8] = include_bytes!("x.bin");'; do
  fresh
  event_fixture "$d" "$OWN" "$body"
  expect "control: include_str!, include_bytes!, a cfg attribute and the words are not it: $body" 0 "ok" "$d"
done
echo "a bare own receiver must be a unit struct, and an own name is declared only by its derive (planning's R8)"
UNIT='#[derive(Event)] pub struct Ping;'
for body in 'Ping.emit(app).ok();' 'Event::emit(&Ping, app).ok();' 'Event::emit(&mut Ping, app).ok();' 'crate::account::Ping.emit(app).ok();' 'self::Ping.emit(app).ok();' 'Ping::emit(&p, app).ok();' 'Ping.emit_to(app, "main").ok();'; do
  fresh
  event_fixture "$d" "$UNIT" "fn go(app: &H) { $body }"
  expect "control: a bare unit struct is visibly its own: $body" 0 "ok" "$d"
done
for body in 'let Own = crate::events::make(7); Own.emit(app).ok();' 'let Own = crate::events::make(7); Event::emit(&Own, app).ok();' 'let Own = crate::events::make(7); Event::emit(&mut Own, app).ok();' \
            'if let Some(Own) = t { Own.emit(app).ok(); }' 'Own.emit(app).ok();'; do
  fresh
  event_fixture "$d" "$OWN" "fn go(app: &H, t: Option<u8>) { $body }"
  expect "a bare braced own name is a binding the scan cannot see: $body" 1 "account/mod.rs:2: a named account module sends a typed event whose receiver is not visibly" "$d"
done
fresh
event_fixture "$d" "$OWN" 'fn go(Own: crate::dep::Thing, app: &H) { Own.emit(app).ok(); }'
expect "a fn parameter named after an own type, used bare" 1 "account/mod.rs:2: a named account module sends a typed event whose receiver is not visibly" "$d"
for decl in '#[derive(Event)] pub enum E2 { A }' '#[derive(Event)] pub struct T2(u8);' '#[derive(Event)] pub struct B2 {}'; do
  fresh
  name="$(sed -E 's/.*(struct|enum) ([A-Za-z0-9]+).*/\2/' <<<"$decl")"
  event_fixture "$d" "$decl" "fn go(app: &H) { $name.emit(app).ok(); }"
  expect "a bare enum, tuple struct or braced struct is not a unit struct: $decl" 1 "account/mod.rs:2: a named account module sends a typed event whose receiver is not visibly" "$d"
done
for item in 'fn go<Own: Event + Default>(app: &H) { Own::default().emit(app).ok(); }' 'impl<Own: Event> Own {}' 'struct S<Own>(Own);' "fn f<'a, const N: usize, Own>() {}" 'fn f<T, Own>() {}' 'trait Tr<Own> {}' 'enum E<Own> { A(Own) }' \
            'fn f<T: Fn(u8) -> u8, Own>() {}' 'type Al<Own> = Vec<Own>;' 'fn f<T: Into<u8>,
    Own: Event>() {}'; do
  fresh
  event_fixture "$d" "$OWN" "$item"
  expect "a generic parameter named after an own type fails closed: $item" 1 "account/mod.rs:2: a named account module has a generic parameter named 'Own'" "$d"
done
fresh
event_fixture "$d" "$OWN" "fn f<const Own: usize>() {}"
expect "a const generic parameter named after an own type fails closed too" 1 "account/mod.rs:2:" "$d"
for item in 'fn f(v: Vec<Own>) {}' 'fn f<T: Into<Own>>() {}' "fn f<'a, T>() {}" 'struct S<T>(Vec<Own>, T);' 'fn f<T: Fn(Own) -> Own>() {}' 'impl Own { fn f(v: Vec<Own>) {} }' 'impl<T: Into<Own>> Own { fn g(&self) {} }' 'fn f<T = Own>() {}' 'fn f<const N: usize>(a: [Own; N]) {}'; do
  fresh
  event_fixture "$d" "$OWN" "$item"
  expect "control: Own as a type argument or a bound is not a generic parameter: $item" 0 "ok" "$d"
done
for item in 'mod Own { pub fn new() -> impl Event { other_dep::make() } }' 'fn Own() {}' 'const Own: u8 = 1;' 'static Own: u8 = 1;' 'trait Own {}' 'enum Own { A }' 'struct Own;' 'union Own { a: u8 }' 'type Own = u8;' 'pub(crate) fn Own() {}'; do
  fresh
  event_fixture "$d" "$OWN" "$item" 'fn go(app: &H) { Own::new().emit(app).ok(); }'
  expect "an item named after an own type, other than its derive, fails closed: $item" 1 "account/mod.rs:2:" "$d"
done
for item in 'mod Owned {}' 'fn own() {}' 'const OWN: u8 = 1;' 'struct Owner;' 'fn go<T>(own: T) { let Owner = 1; }'; do
  fresh
  event_fixture "$d" "$OWN" "$item"
  expect "control: a longer or different-case name is not an own name: $item" 0 "ok" "$d"
done
fresh
event_fixture "$d" '#[derive(Event)] pub struct Own { x: u8 }' '#[derive(Event)] pub struct Other { y: u8 }' 'fn go(app: &H) { Own { x: 1 }.emit(app).ok(); Other { y: 2 }.emit(app).ok(); }'
expect "control: each derive declares its own name once" 0 "ok" "$d"
echo "path and generic edge cases (mutation survivors closed)"
for use in 'use Own;' 'use Foo as Own;' 'use Own::{self};' ; do
  fresh
  event_fixture "$d" "$OWN" "$use" 'fn go(app: &H) { Own { x: 1 }.emit(app).ok(); }'
  expect "an import with no path before the own name fails closed: $use" 1 "account/mod.rs:2: a named account module has an import of 'Own'" "$d"
done
for body in 'super::super::Own { x: 1 }.emit(app).ok();' 'super::Own { x: 1 }.emit(app).ok();' 'self::Own { x: 1 }.emit(app).ok();'; do
  fresh
  event_fixture "$d" "$OWN"
  named_file "$d" account/x/y.rs "fn go(app: &H) { $body }"
  expect "control: from account/x/y.rs, a chain of super:: stays in the account tree: $body" 0 "ok" "$d"
done
fresh
event_fixture "$d" "$OWN"
named_file "$d" account/x/y.rs 'fn go(app: &H) { super::super::super::Own { x: 1 }.emit(app).ok(); }'
expect "...and one super:: too many leaves it" 1 "account/x/y.rs:1: a named account module sends a typed event whose receiver is not visibly" "$d"
for body in 'account::Own { x: 1 }.emit(app).ok();' 'crate::account::self::Own { x: 1 }.emit(app).ok();' 'Own::Variant::Own { x: 1 }.emit(app).ok();'; do
  fresh
  event_fixture "$d" "$OWN" "fn go(app: &H) { $body }"
  expect "a relative path, or a self:: after the head, is not a path into the named modules: $body" 1 "account/mod.rs:2: a named account module sends a typed event whose receiver is not visibly" "$d"
done
for body in 'my_include!("x");' 'reinclude!("x");' 'let include = 1; let included = 2;'; do
  fresh
  event_fixture "$d" "$OWN" "fn go() { $body }"
  expect "control: a macro or word that only ends in include is not include!: $body" 0 "ok" "$d"
done
for item in 'fn f<T: Fn(u8, Own)>() {}' 'fn f<T: Into<HashMap<u8, Own>>>() {}' 'fn f<T: Fn(Own, Own) -> Own, U>() {}'; do
  fresh
  event_fixture "$d" "$OWN" "$item"
  expect "control: a comma inside a bound is not a parameter boundary: $item" 0 "ok" "$d"
done
for attr in '#[derive(Clone)]' '#[derive(Debug, Default)]' '#[allow(dead_code)]'; do
  fresh
  event_fixture "$d" "$OWN" "$attr pub struct Own;" 'fn go(app: &H) { Own::new().emit(app).ok(); }'
  expect "a second declaration of an own name with another attribute is not the derive: $attr" 1 "account/mod.rs:2: a named account module declares struct 'Own'" "$d"
done
echo "an injected initialization script is an eval too (04c's Y11)"
for body in 'b.initialization_script(&format!("window.dispatchEvent(new CustomEvent(\"{}\"))", n));' 'WebviewWindowBuilder::initialization_script(b, js);' 'b.initialization_script_for_all_frames(js);' 'b.with_initialization_script(js);' 'b.set_initialization_script_later(js);'; do
  fresh
  event_fixture "$d" "fn go(b: B) { $body }"
  expect "an initialization script from a named module fails closed: $body" 1 "account/mod.rs:1: a named account module evaluates script in a webview" "$d"
  fresh
  printf '%s\n' "fn go(b: B, js: &str) { $body }" > "$d/$DESK/backup_job.rs"
  expect "...and outside the named modules when the script is not a plain literal: $body" 1 "backup_job.rs:1: evaluates a script that is not a plain string literal" "$d"
done
fresh
printf '%s\n' 'fn go(b: B) { b.initialization_script("window.x = 1;"); WebviewWindowBuilder::initialization_script(b, "1"); b.initialization_script_for_all_frames("1"); }' > "$d/$DESK/backup_job.rs"
expect "control: an initialization script that is a plain literal outside the named modules is fine" 0 "ok" "$d"
echo "Rust outside the named modules"
fresh
event_fixture "$d" 'fn go(app: &H) { app.emit("account-changed", 1).ok(); }'
printf '%s\n' 'fn spoof(app: &H) { app.emit("account-changed", 2).ok(); }' > "$d/$DESK/backup_job.rs"
expect "emitting the account event from outside the named modules fails" 1 "backup_job.rs:1: names the account event 'account-changed'" "$d"
fresh
event_fixture "$d" 'fn go(app: &H) { app.emit("account-changed", 1).ok(); }'
printf '%s\n' 'fn other(app: &H) { app.emit("vault-locked", 1).ok(); let s = "account-changes"; }' > "$d/$DESK/backup_job.rs"
expect "other events and a longer string outside are fine" 0 "ok" "$d"
fresh
printf '%s\n' 'fn other(app: &H) { app.emit("account-changed", 1).ok(); }' > "$d/$DESK/backup_job.rs"
expect "with no account module there is no derived event to fence" 0 "ok" "$d"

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
