#!/usr/bin/env bash
#
# Contract regression test for ADR 0073 (personal-cfo-vlfd).
#
# The ADR is the protocol contract consumed by the SYNC-2b, SYNC-2c, and S3-2
# beads.  These assertions guard the safety rules and the exhaustive appendix;
# the Rust test is the source-of-truth check that the appendix covers the live
# WriteCommand enum.

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd -P)"
ADR="$REPO_ROOT/docs/adr/0073-sync-disposition-rules.md"
ADR074="$REPO_ROOT/docs/adr/0074-dohflow-sync-architecture.md"
TEST="$REPO_ROOT/crates/db-worker/tests/adr_0073_disposition.rs"

for file in "$ADR" "$ADR074" "$TEST"; do
  if [ ! -f "$file" ]; then
    echo "FAIL — missing document or test: $file" >&2
    exit 1
  fi
done

CASES=0
require_text() {
  local label="$1" file="$2" needle="$3"
  CASES=$((CASES + 1))
  if grep -Fq -- "$needle" "$file"; then
    echo "    ok   — $label"
  else
    echo "    FAIL — $label (missing: $needle)" >&2
    exit 1
  fi
}

require_text "ADR is accepted" "$ADR" "- **Status:** Accepted"
require_text "ADR is public" "$ADR" "- **Tier:** Public"
require_text "ADR names the bead" "$ADR" "- **Bead:** \`personal-cfo-vlfd\`"
require_text "ADR identifies the owner decision" "$ADR" "program plan v0.8.1 §9.4"
require_text "ADR builds on CAS and replay" "$ADR" "ADR 0074](0074-dohflow-sync-architecture.md)"
require_text "ADR builds on balance assertions" "$ADR" "ADR 0027 (additive balance assertions)"
require_text "ADR builds on scenario handles" "$ADR" "ADR 0055 (scenario reversal handles)"
require_text "CommandMeta carries command id" "$ADR" "\`command_id\`"
require_text "CommandMeta carries correlation id" "$ADR" "\`correlation_id\`"
require_text "CommandMeta carries causation id" "$ADR" "\`causation_id\`"
require_text "source points at CommandMeta" "$ADR" "crates/db-worker/src/lib.rs:174-188"
require_text "plan pointer is reconciled" "$ADR" "finance-kernel/lib.rs:176"
require_text "kernel propagation is cited" "$ADR" "finance-kernel/src/lib.rs:2503-2505"
require_text "source points at WriteCommand" "$ADR" "crates/db-worker/src/lib.rs:223-698"
require_text "hard delete sites are named" "$ADR" "recurring_transfers\` at \`:93-108\`"
require_text "income delete site is named" "$ADR" "income_sources\` at \`:264-278\`"
require_text "bill delete site is named" "$ADR" "bill_contracts\` plus \`recurring_events\` at \`:633-654\`"

require_text "three outcomes are explicit" "$ADR" "There are exactly three user-visible dispositions"
require_text "auto outcome is defined" "$ADR" "**Auto.** Reapply the envelope"
require_text "queue-choose outcome is defined" "$ADR" "**Queue-choose.** Preserve both"
require_text "queue-edit outcome is defined" "$ADR" "**Queue-edit.** Open the existing editor"
require_text "auto iff rule is explicit" "$ADR" "The rule is **auto iff** both predicates hold"
require_text "whole correlation group queues" "$ADR" "the whole \`correlation_id\` group queues"
require_text "causal descendants queue" "$ADR" "causal descendant (\`causation_id\`)"
require_text "no data is dropped" "$ADR" "No financial data is"

require_text "Create shape is counted" "$ADR" "#### Create (10)"
require_text "Set shape is counted" "$ADR" "#### Set (18)"
require_text "Toggle shape is counted" "$ADR" "#### Toggle (12)"
require_text "base-dependent shape is counted" "$ADR" "#### Base-dependent (4)"
require_text "create invalid references edit" "$ADR" "reference opens **queue-edit**"
require_text "set structural exceptions edit" "$ADR" "structural Sets are **queue-edit**"
require_text "tags are replacement-style" "$ADR" "\`SetTags\` is replacement-style, not a semantic set-union merge"
require_text "tags touched rows choose" "$ADR" "if its write set was touched, it is"
require_text "tags never union-rewrite" "$ADR" "Rebase never rewrites a"
require_text "balance assertions never LWW" "$ADR" "it is never LWW"
require_text "toggle equal state is strict" "$ADR" "Equal end states auto-apply only when the strict predicate holds"
require_text "toggle touched equal state queues" "$ADR" "any touched write set—including one with an equal end state—produces"
require_text "confirm is idempotent" "$ADR" "idempotent re-evaluation of"
require_text "convert rechecks residual" "$ADR" "after re-reading the latest"
require_text "scenario uses reversal handle" "$ADR" "\`command_id\` is ADR 0055's reversal handle"

require_text "tombstone exception is counted" "$ADR" "**Tombstone first (3).**"
require_text "reshape exception is counted" "$ADR" "**Reshape first (4).**"
require_text "exception item 1 is marked resolved" "$ADR" "**Resolved 2026-10-19 (\`personal-cfo-egn67\`): tombstones, now Toggle; see"
require_text "tombstones landed (addendum)" "$ADR" "## Addendum A — Tombstones landed (2026-10-19, \`personal-cfo-egn67\`)"
require_text "tombstone uses issued_at" "$ADR" "to the command's \`issued_at\`, never the wall clock"
require_text "bill tombstone covers the contract" "$ADR" "tombstone covers its \`recurring_events\` row and its \`bill_contracts\` row"
require_text "repeat delete and reinstate are no-ops" "$ADR" "is an accepted, logged no-op, so the end"
require_text "tombstone is distinct from archive" "$ADR" "Tombstoning is distinct from archiving"
require_text "no purge path" "$ADR" "No purge or compaction path exists."
require_text "toggle count after tombstones" "$ADR" "**Toggle 18**"
require_text "tombstone-first is empty after tombstones" "$ADR" "**Tombstone first 0**"
require_text "link addendum is present" "$ADR" "## Addendum B — The bill-to-loan link (2026-10-25, \`personal-cfo-6wk.22\`)"
require_text "connector addendum is present" "$ADR" "## Addendum D — The connector identity and mapping are commands"
require_text "connector counts" "$ADR" "**Create 9**, **Set 23**, **Toggle 19** and 60 appendix rows"
require_text "balance addendum is present" "$ADR" "## Addendum F — Balance observations are commands"
require_text "balance counts" "$ADR" "makes **Create 11**, **Set 27**, **Toggle 21**, **Base-dependent 5** and 69 appendix rows"
require_text "link commands are Sets" "$ADR" "That makes **Set 21** and 56 appendix rows"
require_text "household addendum is present" "$ADR" "## Addendum E — The household record"
require_text "household counts" "$ADR" "**Create 10**, **Set 26**,"
require_text "assumption event addendum is present" "$ADR" "## Addendum G — Assumption events are commands"
require_text "assumption event counts" "$ADR" "**Create 12**, **Set 27**, **Toggle 23**,"
require_text "scenario addendum is present" "$ADR" "## Addendum H — Scenarios are commands"
require_text "scenario counts" "$ADR" "**Create 14**,"
require_text "dangling link applies as no link" "$ADR" "the command **applies as no link**"
require_text "loan archive clears links in the same command" "$ADR" "\`ArchiveAccount\` clears every link to the archived loan"
require_text "bill archive and delete clear the link" "$ADR" "\`ArchiveRecurringBill\` and \`DeleteRecurringBill\` clear the bill's own link"
require_text "replica apply rule is a contract for the receiver" "$ADR" "is a **contract
for the Sync receiver**"
require_text "archive account now writes bills" "$ADR" "\`ArchiveAccount\` now **also writes \`recurring_events\`**"
require_text "one bill per loan is queue-choose" "$ADR" "is a **queue-choose** (the user picks which bill carries the link)"
require_text "never-ships exception is counted" "$ADR" "**Never ships (1).**"
require_text "staging bypass is forbidden" "$ADR" "a replica never looks up an origin"
require_text "rough tally is strict" "$ADR" "23 strict-auto candidate rows (only when the predicate holds)"
require_text "tally forbids touched auto" "$ADR" "must not be read as permission to auto-merge a touched row"

require_text "audit base sequence is retained" "$ADR" "\`applied_base_seq\` and \`rebased_from\`"
require_text "command is not applied twice" "$ADR" "never applies a command twice"
require_text "queue age is visible" "$ADR" "shows a nag at 24 hours"
require_text "simulator case one is required" "$ADR" "pull-first with an untouched valid envelope"
require_text "simulator seed-twin case is required" "$ADR" "seed-twin bootstrap"
require_text "simulator queue visibility case is required" "$ADR" "a queued correlation group visible"
require_text "simulator audit case is required" "$ADR" "audit row records \`applied_base_seq\` / \`rebased_from\`"
require_text "simulator is property-based" "$ADR" "The exit test is property-based"
require_text "simulator randomizes streams" "$ADR" "random command"
require_text "simulator randomizes push order" "$ADR" "random push interleavings"
require_text "class one and two converge" "$ADR" "class-1 and class-2"
require_text "simulator forbids duplicate application" "$ADR" "no envelope is lost or applied twice"
require_text "staging cannot bypass the outbox" "$ADR" "device-local staging without the outbox"

require_text "appendix is generated" "$ADR" "The following table is generated by the \`#[test]\` named above"
require_text "appendix is compared cell by cell" "$ADR" "cell-for-cell against its checked-in output"
require_text "appendix says touched rows queue" "$ADR" "A touched row never"
require_text "Rust appendix test is named" "$ADR" "crates/db-worker/tests/adr_0073_disposition.rs"
require_text "new variants fail closed" "$ADR" "A new variant without a row fails the test"
require_text "rejected alternatives are present" "$ADR" "## Rejected alternatives"
require_text "revisit conditions are present" "$ADR" "## Revisit if"
require_text "downstream bead paths are present" "$ADR" "personal-cfo-egn67\` (SYNC-2b)"
require_text "S3 consumer path is present" "$ADR" "personal-cfo-mpep3\` (S3-2)"

variants=(
  CreateAccount UpdateAccount ArchiveAccount ReinstateAccount SetAccountSubtype
  SetAccountNote SetAccountLink SetDebtTerms SetCardStatementBalance RecordTransaction
  ConfirmObligationEarly UnconfirmObligation ConvertUnexplainedToTransaction Transfer
  CreateRecurringTransfer DeleteRecurringTransfer CreateIncomeSource UpdateIncomeSource
  DeleteIncomeSource ArchiveIncomeSource RestoreIncomeSource CreateRecurringBill
  SetBillAutopay UpdateRecurringBill DeleteRecurringBill ArchiveRecurringBill
  RestoreRecurringBill CreateSourceBatch AttachSourceRecord UpdateBatchState CommitStaged
  SkipStaged SnoozeInboxItem DismissInboxItem DismissRecurringSuggestion CreateCategory
  UpdateCategory MoveCategory ArchiveCategory ReinstateCategory RecategorizeTransaction
  VoidTransaction MarkReviewed ApplyScenario RevertScenarioApply CreateTag SetTags SetNote
  SetSplits ReinstateRecurringTransfer ReinstateIncomeSource ReinstateRecurringBill
  LinkBillToLoan UnlinkBillFromLoan SetBillNotLoanPayment
  CreateConnectorConnection UpsertConnectorLink SetConnectorLinkAccount DeleteConnectorConnection
  RecordBalanceAssertion RecordConnectorBalance CommitImportedTransaction
  RaiseRestoreQuestion ConfirmRestore DismissRestore ClaimImportAnyway RepointImportIdentities
  SetHouseholdName AddHouseholdMember RenameHouseholdMember SetMemberProfile
  TransferPrimary RemoveHouseholdMember RestoreHouseholdMember
)
for variant in "${variants[@]}"; do
  require_text "appendix maps $variant" "$ADR" "| \`$variant\` |"
done

require_text "test defines the table" "$TEST" "const DISPOSITIONS: &[Disposition]"
require_text "test parses the ADR table" "$TEST" "fn parse_adr_appendix"
require_text "test compares every ADR cell" "$TEST" "fn compare_adr_appendix"
require_text "test proves one-cell drift fails" "$TEST" "adr_appendix_comparison_rejects_one_cell_outcome_drift"
require_text "test asserts live enum count" "$TEST" "variants.len(),"
require_text "test pins the current enum count" "$TEST" "        92,"
require_text "test asserts shape counts" "$TEST" "assert_eq!(shape_count(Shape::Create), 16"
require_text "test rejects unmapped variants" "$TEST" "exactly one disposition row"
require_text "two-vault toggle strict test" "$TEST" "two_vault_strict_rebase_queues_equal_end_state_toggle_when_touched"
require_text "two-vault tags strict test" "$TEST" "two_vault_strict_rebase_queues_set_tags_without_union_rewrite"
require_text "two-vault untouched auto test" "$TEST" "two_vault_strict_rebase_auto_applies_only_an_untouched_valid_row"
require_text "0074 links accepted ADR 0073" "$ADR074" "ADR 0073 (sync disposition rules, accepted"

# AlreadyPresent (personal-cfo-g3m.12).
require_text "AlreadyPresent exception is recorded" "$ADR" "6. **\`AlreadyPresent\` (provider transactions).**"
require_text "AlreadyPresent points at ADR 0074 Addendum B" "$ADR" "ADR 0074 Addendum B, item 4"
require_text "differing fields queue-choose" "$ADR" "are one **queue-choose** item"
require_text "AlreadyPresent adds no WriteCommand variant" "$ADR" "not a new \`WriteCommand\` variant"

echo "PASS — $CASES ADR 0073 contract assertions, 0 failures"
