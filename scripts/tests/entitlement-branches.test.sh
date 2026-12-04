#!/usr/bin/env bash
#
# Contract test for scripts/check-client-service-entitlement-branches.sh (personal-cfo-2bxkg.6,
# ADR 0066-A decision 4). Every family of gating language has a fixture that trips the check in
# Rust and in TypeScript, the money words this app really uses (a card's grace period, a bill that
# recurs, the cash tiers, a macOS entitlement) have fixtures that pass, the named account code is
# the only place gating language may live, the check fails closed when it cannot see what it
# fences, and the real repository passes. No network. Fixtures only (--root points at them).

# The fixtures are source text with quotes and braces as literal text on purpose.
# shellcheck disable=SC2016
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd -P)"
CHECK="$REPO_ROOT/scripts/check-client-service-entitlement-branches.sh"
WORK="$(cd "$(mktemp -d)" && pwd -P)"
# Remove only the files this test made (no recursive delete), then the directories.
trap 'cd /; find "$WORK" -depth -mindepth 1 \( -type f -o -type l \) -exec unlink {} \; 2>/dev/null; find "$WORK" -depth -type d -exec rmdir {} \; 2>/dev/null' EXIT
CASES=0
N=0
d=""
DESK=apps/desktop/src-tauri/src

fixture() {  # fixture DIR: a tree the check accepts
  local dir="$1"
  mkdir -p "$dir/apps/desktop/src/billing" "$dir/$DESK/ipc" "$dir/apps/desktop/src-tauri/tests" \
    "$dir/apps/desktop/src-tauri/tools" "$dir/crates/forecast-engine/src" "$dir/crates/platform-client/src"
  printf '%s\n' 'export const x = 1;' > "$dir/apps/desktop/src/main.ts"
  printf '%s\n' 'export const bills = [];' > "$dir/apps/desktop/src/billing/list.tsx"
  printf '%s\n' 'pub fn run() {}' > "$dir/$DESK/lib.rs"
  printf '%s\n' 'pub fn status() {}' > "$dir/$DESK/ipc/commands.rs"
  printf '%s\n' '#[test] fn t() {}' > "$dir/apps/desktop/src-tauri/tests/smoke.rs"
  printf '%s\n' 'fn main() {}' > "$dir/apps/desktop/src-tauri/tools/export.rs"
  printf '%s\n' 'fn main() {}' > "$dir/apps/desktop/src-tauri/build.rs"
  printf '%s\n' 'pub fn project() {}' > "$dir/crates/forecast-engine/src/lib.rs"
  printf '%s\n' 'pub struct PlatformClient;' > "$dir/crates/platform-client/src/lib.rs"
}

fresh() {  # fresh: a new clean fixture; its directory is left in $d (no subshell: N must advance)
  N=$((N + 1))
  d="$WORK/t$N"
  fixture "$d"
}

# expect LABEL WANT_EXIT WANT_TEXT DIR: run the check on DIR; WANT_TEXT must appear in its output.
expect() {
  local label="$1" want="$2" text="$3" dir="$4" got out
  CASES=$((CASES + 1))
  set +e
  out="$("$CHECK" --root "$dir" 2>&1)"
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

# put FILE LINE: append LINE to FILE (relative to $d).
put() { printf '%s\n' "$2" >> "$d/$1"; }

echo "a clean tree passes"
fresh
expect "a clean tree" 0 "" "$d"

echo "each family of gating language is caught, in Rust and in TypeScript"
while IFS='|' read -r phrase_name rust_line ts_line; do
  fresh
  put "$DESK/ipc/commands.rs" "$rust_line"
  expect "rust: $phrase_name" 1 "$DESK/ipc/commands.rs:2:" "$d"
  fresh
  put apps/desktop/src/main.ts "$ts_line"
  expect "ts: $phrase_name" 1 "apps/desktop/src/main.ts:2:" "$d"
done <<'CASES_TABLE'
paywall|let paywall = true;|const paywall = true;
paywalled|fn paywalled() {}|const paywalled = true;
subscription state|if subscription_state == Active {}|if (subscriptionState === "active") {}
subscription status|let subscription_status = 1;|let subscriptionStatus = 1;
has subscription|if user.has_subscription() {}|if (user.hasSubscription) {}
requires subscription|fn requires_subscription() {}|const requiresSubscription = true;
plan tier|let plan_tier = 1;|let planTier = 1;
plan status|let plan_status = 1;|let planStatus = 1;
plan gate|fn plan_gate() {}|function planGate() {}
free plan|let free_plan = 1;|let freePlan = 1;
pro plan|let pro_plan = 1;|let proPlan = 1;
premium only|fn premium_only() {}|const premiumOnly = true;
pro only|let pro_only = true;|const proOnly = true;
pro feature|let pro_feature = 1;|const proFeature = 1;
user plan|let user_plan = 1;|const userPlan = 1;
account plan|let account_plan = 1;|const accountPlan = 1;
tier check|fn tier_check() {}|function tierCheck() {}
tier limit|let tier_limit = 3;|const tierLimit = 3;
is pro|let is_pro = true;|const isPro = true;
is premium|let is_premium = true;|const isPremium = true;
needs pro|fn needs_pro() {}|const needsPro = true;
entitlement check|fn entitlement_check() {}|function entitlementCheck() {}
entitlement active|let entitlement_active = true;|const entitlementActive = true;
entitlement phase|let entitlement_phase = 1;|const entitlementPhase = 1;
has entitlement|if user.has_entitlement() {}|if (user.hasEntitlement) {}
comp grant|let comp_grant = 1;|const compGrant = 1;
grace ends|let grace_ends_at = 1;|const graceEndsAt = 1;
retention phase|let retention_phase = 1;|const retentionPhase = 1;
retention ends|let retention_ends = 1;|const retentionEnds = 1;
erase at|let erase_at = 1;|const eraseAt = 1;
upgrade required|fn upgrade_required() {}|const upgradeRequired = true;
upgrade prompt|fn upgrade_prompt() {}|const upgradePrompt = true;
upgrade to pro|fn upgrade_to_pro() {}|const upgradeToPro = true;
plan pro|let t = Plan::Pro;|const t = Plan.Pro;
tier premium|let tier_premium = 1;|const tierPremium = 1;
subscription paid|let subscription_paid = 1;|const subscriptionPaid = 1;
is subscribed|fn is_subscribed() {}|const isSubscribed = true;
is subscriber|let is_subscriber = 1;|const isSubscriber = true;
is trial|let is_trial = true;|const isTrial = true;
has license|fn has_license() {}|const hasLicense = true;
is licensed|let is_licensed = true;|const isLicensed = true;
entitlements active|let entitlements_active = 1;|const entitlementsActive = 1;
entitlements status|let entitlements_status = 1;|const entitlementsStatus = 1;
trial expired|let trial_expired = true;|const trialExpired = true;
trial mode|let trial_mode = true;|const trialMode = true;
license check|fn license_check() {}|function licenseCheck() {}
license key|let license_key = 1;|const licenseKey = 1;
paid plan|let paid_plan = 1;|const paidPlan = 1;
paid feature|let paid_feature = 1;|const paidFeature = 1;
paid only|fn paid_only() {}|const paidOnly = true;
paid user|let is_paid_user = true;|const isPaidUser = true;
user tier|let user_tier = 1;|const userTier = 1;
CASES_TABLE

echo "the vocabulary is pinned (a phrase added or dropped is a reviewed change to this list)"
EXPECTED_PHRASES="$WORK/expected-phrases.txt"
cat > "$EXPECTED_PHRASES" <<'PHRASES'
account plan
active subscription
check entitlement
check subscription
comp grant
entitlement active
entitlement check
entitlement expired
entitlement gate
entitlement lapsed
entitlement phase
entitlement required
entitlement state
entitlement status
entitlements active
entitlements check
entitlements state
entitlements status
erase at
free feature
free only
free plan
free tier
free user
gate entitlement
gate subscription
grace ends
has entitlement
has license
has licensed
has premium
has pro
has subscribed
has subscriber
has subscription
has trial
is entitlement
is license
is licensed
is premium
is pro
is subscribed
is subscriber
is subscription
is trial
license check
license key
license required
license valid
needs entitlement
needs license
needs licensed
needs premium
needs pro
needs subscribed
needs subscriber
needs subscription
needs trial
paid feature
paid only
paid plan
paid tier
paid user
paywall
paywalled
plan active
plan check
plan free
plan gate
plan level
plan paid
plan phase
plan plus
plan premium
plan pro
plan required
plan status
plan tier
premium feature
premium only
premium plan
premium tier
premium user
pro feature
pro only
pro plan
pro tier
pro user
require entitlement
require subscription
requires entitlement
requires license
requires licensed
requires premium
requires pro
requires subscribed
requires subscriber
requires subscription
requires trial
retention ends
retention phase
subscription active
subscription check
subscription expired
subscription free
subscription gate
subscription lapsed
subscription paid
subscription phase
subscription plan
subscription plus
subscription premium
subscription pro
subscription required
subscription state
subscription status
subscription tier
tier check
tier free
tier gate
tier limit
tier paid
tier plus
tier premium
tier pro
tier required
trial active
trial ends
trial expired
trial mode
trial user
upgrade prompt
upgrade required
upgrade to pro
user plan
user tier
valid subscription
PHRASES
CASES=$((CASES + 1))
if ! diff <("$CHECK" --list-phrases) "$EXPECTED_PHRASES" >/dev/null; then
  echo "    FAIL — the listed vocabulary differs from the pinned one" >&2
  diff <("$CHECK" --list-phrases) "$EXPECTED_PHRASES" >&2 || true
  exit 1
fi
echo "    ok   — the listed vocabulary is the pinned one"

echo "every phrase of the vocabulary is caught in snake_case, camelCase, kebab-case and prose"
python3 -I - "$EXPECTED_PHRASES" "$WORK" <<'PY'
import sys
phrases = [p.split() for p in open(sys.argv[1]).read().split("\n") if p]
work = sys.argv[2]
camel = lambda w: w[0] + "".join(x.capitalize() for x in w[1:])
forms = {
    "snake": lambda w: "let " + "_".join(w) + "_x = 1;",
    "camel": lambda w: "let " + camel(w) + "X = 1;",
    "kebab": lambda w: "let a = b-" + "-".join(w) + "-c;",
    "prose": lambda w: "// " + " ".join(w) + " here",
}
for name, make in forms.items():
    with open(f"{work}/phrases-{name}.txt", "w") as out:
        out.write("pub fn start() {}\n")
        for w in phrases:
            out.write(make(w) + "\n")
PY
for form in snake camel kebab prose; do
  fresh
  cp "$WORK/phrases-$form.txt" "$d/$DESK/lib.rs"
  out="$("$CHECK" --root "$d" 2>&1 || true)"
  CASES=$((CASES + 1))
  want="$(wc -l < "$EXPECTED_PHRASES" | tr -d ' ')"
  got="$(grep -c "lib.rs:" <<<"$out" || true)"
  if [ "$got" -ne "$want" ]; then
    echo "    FAIL — $form: $got of $want phrases were caught" >&2
    printf '%s\n' "$out" | head -5 >&2
    exit 1
  fi
  line=2
  while IFS= read -r p; do
    if ! grep -qF "lib.rs:$line: plan, tier, subscription or entitlement gating language ('$p')" <<<"$out"; then
      echo "    FAIL — $form: line $line should name '$p'" >&2
      exit 1
    fi
    line=$((line + 1))
  done < "$EXPECTED_PHRASES"
  echo "    ok   — all $want phrases, $form"
done

echo "every spelling of one phrase is the same phrase"
for line in 'let isPro = 1;' 'let is_pro = 1;' 'let IS_PRO = 1;' 'let isPRO = 1;' 'let is-pro = 1;' '// the app is pro here' 'let s = "is pro";' 'let PlanTier = 1;' 'let PLAN_TIER = 1;' 'let planTIER = 1;' '/* plan tier */'; do
  fresh
  put "$DESK/lib.rs" "$line"
  expect "spelling: $line" 1 "$DESK/lib.rs:2:" "$d"
done

echo "the report names the file, the line and the phrase"
fresh
put "$DESK/lib.rs" 'let plan_tier = 1; let is_pro = 2; let paywall = 3;'
out="$("$CHECK" --root "$d" 2>&1 || true)"
for p in "'is pro'" "'paywall'" "'plan tier'"; do
  CASES=$((CASES + 1))
  grep -qF "($p)" <<<"$out" || { echo "    FAIL — a line with three phrases should report $p" >&2; printf '%s\n' "$out" >&2; exit 1; }
done
echo "    ok   — every phrase on one line is reported"
fresh
put "$DESK/lib.rs" 'let plan_tier = 1; let plan_tier = 2;'
CASES=$((CASES + 1))
if [ "$("$CHECK" --root "$d" 2>&1 | grep -c "lib.rs:2:")" -ne 1 ]; then
  echo "    FAIL — one phrase twice on a line should be one report" >&2
  exit 1
fi
echo "    ok   — a phrase repeated on a line is reported once"
fresh
printf '%s\n' 'pub fn a() {}' '' 'let x = 1; let plan_tier = 2;' >> "$d/$DESK/ipc/commands.rs"
expect "line and phrase are reported" 1 "$DESK/ipc/commands.rs:4: plan, tier, subscription or entitlement gating language ('plan tier')" "$d"
fresh
put "$DESK/lib.rs" 'let a = 1;'
put "$DESK/ipc/commands.rs" 'let is_pro = 1;'
put apps/desktop/src/main.ts 'const paywall = 1;'
expect "every offending file is reported" 1 "apps/desktop/src/main.ts:2:" "$d"
out="$("$CHECK" --root "$d" 2>&1 || true)"
if [ "$(grep -c ': plan, tier' <<<"$out")" -ne 2 ]; then
  echo "    FAIL — two offending files should give two lines" >&2
  printf '%s\n' "$out" >&2
  exit 1
fi
CASES=$((CASES + 1))
echo "    ok   — two offending files give two lines"

echo "every scanned root is covered"
for p in apps/desktop/src/billing/list.tsx apps/desktop/src-tauri/tests/smoke.rs apps/desktop/src-tauri/tools/export.rs \
         apps/desktop/src-tauri/build.rs crates/forecast-engine/src/lib.rs; do
  fresh
  put "$p" 'let plan_tier = 1;'
  expect "gating language in $p" 1 "$p:" "$d"
done
fresh
mkdir -p "$d/crates/db-worker/tests"
printf '%s\n' 'fn t() { let is_pro = 1; }' > "$d/crates/db-worker/tests/x.rs"
expect "a crate's tests directory is scanned" 1 "crates/db-worker/tests/x.rs:1:" "$d"
fresh
mkdir -p "$d/crates/a/b/c/src"
printf '%s\n' 'fn t() { let is_pro = 1; }' > "$d/crates/a/b/c/src/deep.rs"
expect "a deeply nested crate file is scanned" 1 "crates/a/b/c/src/deep.rs:1:" "$d"
fresh
printf '%s\n' 'let plan_tier = 1;' > "$d/apps/desktop/src/billing/notes.md"
printf '%s\n' 'let plan_tier = 1;' > "$d/$DESK/data.json"
expect "only Rust and TypeScript are read" 0 "" "$d"

echo "the money words this app really uses are not gating language"
for line in \
  'let grace_period_days = 21;' \
  'const gracePeriodDays = 21;' \
  'let label = "Lapsed plan";' \
  'let basic_user = None;' \
  'let is_paid = true;' \
  'let cash_tiers = vec![];' \
  '// the loan has a series in the household plan' \
  'let subscription = Bill::recurring();' \
  'const subscriptions = bills.filter(isRecurring);' \
  'let entitlement = keychain_access_group();' \
  'let isProduct = true; let isProcessed = false; let isPromoted = 1;' \
  'let improvement = 1; let planet = 2; let plans = 3; let tiers = 4;' \
  'let pro = 1; let premium = 2; let upgrade = 3; let comp = 4; let grant = 5;' \
  'let compare_grants = 1; let grace = 1; let retention = 1; let erase = 1;' \
  'let plan = Plan::default(); let tier = Tier::One;' \
  'fn erase_attachment() {} fn erase_all_at_once() {}' \
  'let account_tier = 1; let tier = AccountTier::Cash;' \
  'let msg = "the app is entitled to use the keychain"; let entitled = 1;' \
  'let plus = 1; let paid = 2; let trial = 3; let license = 4; let licensed = 5; let subscribed = 6;' \
  'let entitlements = 1; let user = 2;'; do
  fresh
  put "$DESK/ipc/commands.rs" "$line"
  expect "not gating: $line" 0 "" "$d"
done

echo "a field or a path reads like an identifier"
for line in 'if account.plan == Pro {}' 'if (account.plan === "pro") {}' 'if user.plan.is_some() {}' 'let t = Plan::Tier;' 'let t = plan::tier;' 'if (plan.tier > 1) {}' 'if (user.paywall) {}' \
  'if (account?.plan) {}' 'if (account!.plan) {}' 'if (subscription?.status) {}' 'if (plan?.tier) {}' \
  'if (account["plan"]) {}' "if (account['plan']) {}" 'if (state.subscription().status) {}' 'if (state.subscription()?.status) {}' \
  'let t = self.plan?.tier;' 'let t = a["plan"]["tier"];' "let t = a['plan']['tier'];" 'let t = a["plan"].tier;' "let t = a['plan'].tier;" \
  'let t = Plan::Pro;' 'if is_subscribed {}' 'if (isSubscriber) {}' 'if trial_expired {}' 'if has_license {}' \
  'let t = paid_plan; let u = paid_feature;' 'if is_paid_user {}' 'let t = user_tier;' 'if entitlements.active {}'; do
  fresh
  put "$DESK/ipc/commands.rs" "$line"
  expect "path or field: $line" 1 "$DESK/ipc/commands.rs:2:" "$d"
done

echo "words only count when they are adjacent"
for line in 'let plan = 1; let tier = 2;' 'let plan?tier = x;' 'let plan?..tier = x;' 'let plan(x).tier = 1;' 'let plan().. tier = 1;' 'let plan[0].tier = 1;' 'let plan[x]tier = 1;' 'let plan"].x.tier = 1;' 'let plan[""].tier = 1;' 'let plan?. .tier = 1;' 'let plan!tier = 1;' 'let plan()tier = 1;' 'let plan[tier = 1;' 'let plan"tier = 1;' 'let plan?tier = 1;' 'let plan,tier = x;' 'let plan, tier = x;' 'let plan_x_tier = 1;' 'let plan__tier = 1;' 'let plan:tier = 1;' 'let plan..tier = 1;' 'let plan:::tier = 1;'; do
  fresh
  put "$DESK/ipc/commands.rs" "$line"
  expect "not adjacent: $line" 0 "" "$d"
done
fresh
put "$DESK/ipc/commands.rs" 'let plan   tier = 1;'
expect "a run of spaces is not one space" 0 "" "$d"

echo "the named account code is the only place gating language may live"
for p in "$DESK/account/mod.rs" "$DESK/account/nested/deep.rs" "$DESK/ipc/account_commands.rs" \
         apps/desktop/src/account/AccountCard.tsx apps/desktop/src/account/deep/x.ts crates/platform-client/src/lib.rs \
         crates/platform-client/tests/x.rs; do
  fresh
  mkdir -p "$d/$(dirname "$p")"
  printf '%s\n' 'let plan_tier = 1; const isPro = 1;' >> "$d/$p"
  expect "allowed in $p" 0 "" "$d"
done
for p in "$DESK/accounts/mod.rs" "$DESK/x/$DESK/account/mod.rs" apps/desktop/src/z/apps/desktop/src/account/q.ts \
         crates/x/crates/platform-client/src/y.rs "$DESK/account.rs" "$DESK/account_commands.rs" "$DESK/ipc/account_commands2.rs" \
         "$DESK/ipc/account_commands/mod.rs" "$DESK/ipc/sub/account_commands.rs" apps/desktop/src/accounts/AccountCard.tsx \
         apps/desktop/src/account.tsx apps/desktop/src/billing/account/x.ts "$DESK/x/account/mod.rs" \
         crates/platform-client-extra/src/lib.rs crates/platform-clients/src/lib.rs crates/platform/src/lib.rs \
         crates/other/platform-client/src/lib.rs apps/desktop/src/other/bindings.ts; do
  fresh
  mkdir -p "$d/$(dirname "$p")"
  printf '%s\n' 'let plan_tier = 1;' >> "$d/$p"
  expect "not allowed in $p" 1 "$p:" "$d"
done

echo "build output and dependencies are not source"
for p in crates/a/target/debug/x.rs crates/a/node_modules/pkg/x.ts crates/a/dist/x.ts apps/desktop/src/node_modules/pkg/y.ts \
         apps/desktop/src/dist/z.ts "$DESK/target/w.rs"; do
  fresh
  mkdir -p "$d/$(dirname "$p")"
  printf '%s\n' 'let plan_tier = 1;' > "$d/$p"
  expect "skipped: $p" 0 "" "$d"
done

echo "a file that is not valid UTF-8 is still read"
fresh
printf 'let a = "\xff\xfe";\nlet plan_tier = 1;\n' > "$d/$DESK/binary.rs"
expect "gating language after invalid bytes is caught" 1 "$DESK/binary.rs:2:" "$d"
fresh
printf 'let a = "\xff\xfe";\n' > "$d/$DESK/binary.rs"
expect "invalid bytes alone are clean" 0 "" "$d"

echo "the generated bindings are skipped, and nothing else"
fresh
printf '%s\n' 'export type AccountDto = { plan_tier: string; isPro: boolean };' > "$d/apps/desktop/src/bindings.ts"
expect "apps/desktop/src/bindings.ts is generated and skipped" 0 "" "$d"
fresh
printf '%s\n' 'import { isPro } from "./bindings";' 'if (isPro) {}' >> "$d/apps/desktop/src/main.ts"
expect "code that uses a binding is scanned" 1 "apps/desktop/src/main.ts:" "$d"

echo "the check fails closed when it cannot see what it fences"
for p in apps/desktop/src "$DESK" crates; do
  fresh
  mv "$d/$p" "$d/$p.gone"
  expect "a missing $p fails" 2 "$p is missing" "$d"
done
fresh
mv "$d/apps/desktop/src-tauri/tests" "$d/apps/desktop/src-tauri/tests.gone"
expect "a missing optional root is only skipped" 0 "" "$d"
fresh
expect "a root that is not a directory fails" 2 "is missing" "$d/not-a-tree"
for args in "--root" "--bogus" "--list-phrases extra" "--root x extra"; do
  CASES=$((CASES + 1))
  set +e
  # shellcheck disable=SC2086
  out="$("$CHECK" $args 2>&1)"
  got=$?
  set -e
  if [ "$got" -ne 2 ] || ! grep -qF "usage:" <<<"$out"; then
    echo "    FAIL — '$args' should print usage and exit 2 (exit $got)" >&2
    printf '%s\n' "$out" >&2
    exit 1
  fi
  echo "    ok   — '$args' is a usage error"
done

CASES=$((CASES + 1))
set +e
out="$("$CHECK" --root "" 2>&1)"
got=$?
set -e
if [ "$got" -ne 2 ] || ! grep -qF "usage:" <<<"$out"; then
  echo "    FAIL — an empty --root should print usage and exit 2 (exit $got)" >&2
  exit 1
fi
echo "    ok   — an empty --root is a usage error"

echo "the repository itself"
expect "the real repository passes" 0 "" "$REPO_ROOT"

echo "$CASES cases passed"
