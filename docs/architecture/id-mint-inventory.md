# Id mint inventory (personal-cfo-32fmp.2; ADR 0013 Addendum A, section 10)

Every place `crates/db-worker/src` mints an identifier, and what kind of mint it is. The rule is
by SITE and by reachability from `apply_command`, not by count:

* **Inside `apply` (and every helper it reaches): DERIVE.** The id is a pure function of the
  command (`core_ids::DerivedIds`, one per command, created by `apply_command`). A mint that
  happens unconditionally once per payload element takes the next **ordinal**
  (`DerivedIds::next(tag)`); a mint under a **base-dependent branch** (it may or may not run,
  depending on rows that already exist) takes a **keyed** id (`DerivedIds::keyed(tag, natural_key)`,
  HMAC over the command id, the tag and the length-prefixed natural key) and consumes no ordinal, so
  the number of ordinals a command consumes depends only on its payload (section 10(a)).
* **A caller-minted payload id** (`RecordTransaction`, `CreateCategory`, `AddHouseholdMember` ...)
  is not minted in apply.
* **A genesis seeder, a device-local (class 3) row, a rebuilt (class 2) row, or a test:** KEEP the
  random or time-ordered id; none is replicated state decided by apply.

`tests/id_mint_inventory.rs` scans the source for the mint tokens (`Uuid::now_v7`, `Uuid::new_v4`,
`new_v7`, `ContextV7`, `next_id()`, and `<Entity>Id::new()`) and fails unless this table lists
every remaining site, with its count, and unless no site under `apply/` is listed. What `apply`
REACHES outside `apply/` is not a hand-kept module list: `tests/mint_reachability.rs` walks the call
graph from `apply_command` (see "Mints reachable from apply" below) and fails on any reachable mint.
A new mint is therefore a deliberate row here, in the same change.

## Remaining random mints (KEEP)

| File | Function | Mints | Class | Why it is not a derived id |
| --- | --- | --- | --- | --- |
| `connectors.rs` | `scrub_tombstoned_in` | 2 | keep-class-3 | The device-local cleanup (after a rebase swap, and on the scratch vault before it) writes a class-3 audit row for a system event; not reached from `apply_command`. |
| `connectors.rs` | `local_meta` | 2 | keep-caller | The producer's command metadata (a command id and a correlation id) for the connector writes, built at the `DbWorker` method; not a row `apply` writes and not reached from `apply_command`. |
| `forecast_persist.rs` | `capture_snapshot` | 1 | keep-class-2 | A rebuilt forecast input snapshot (class 2). |
| `forecast_persist.rs` | `persist_run_and_rows` | 1 | keep-class-2 | A rebuilt forecast run (class 2). |
| `forecast_persist.rs` | `insert_row` | 1 | keep-class-2 | A rebuilt forecast row (class 2). |
| `ingestion.rs` | `record_parser_run` | 1 | keep-class-3 | Device-local import staging. |
| `ingestion.rs` | `stage_transaction` | 1 | keep-class-3 | Device-local import staging. |
| `ingestion.rs` | `stage_account` | 1 | keep-class-3 | Device-local import staging. |
| `ingestion.rs` | `stage_balance` | 1 | keep-class-3 | Device-local import staging. |
| `lib.rs` | `new_idempotency_key` | 1 | keep-device | The producer's idempotency key; a command's metadata, not a row apply writes. |
| `lib.rs` | `import_attachment_as` | 1 | keep-caller | An attachment id minted by the import call and carried in `CreateAttachment`'s payload; apply never mints it (personal-cfo-5ymg8.6). |
| `lib.rs` | `record_audit_event` | 1 | keep-class-3 | A device-local security audit row. |
| `lib.rs` | `stage_file_batch` | 1 | keep-class-3 | Device-local import staging. |
| `lib.rs` | `stage_sync_batch` | 1 | keep-class-3 | Device-local import staging. |
| `lib.rs` | `ensure_node_id` | 1 | keep-class-3 | The device's own node id. |
| `lib.rs` | `snooze_inbox_item` | 1 | keep-class-3 | The id of a device-local `change_journal_entries` row (class 3); the soft action is a worker method, not a command (personal-cfo-5ymg8.6). A retired command's replay derives its own id in apply. |
| `lib.rs` | `dismiss_inbox_item` | 1 | keep-class-3 | The same, for a dismiss. |
| `lib.rs` | `ensure_vault_metadata` | 1 | keep-seeder | The vault id, minted once at creation (genesis). |
| `lib.rs` | `bootstrap_with` | 1 | keep-device | An in-memory session id lets the worker reject an epoch map from an earlier open. It is never persisted or replayed, and `apply_command` does not reach `bootstrap_with`. |

## Mints reachable from apply (exceptions)

`tests/mint_reachability.rs` walks the call graph from `apply_command` and every function in `apply/`
(by name, over every function in `crates/db-worker/src`; it can over-report, never under-report) and
fails on any random or time-based mint, or SQLite random or clock function, in a reachable function. A
reachable mint that cannot be derived is a row here: the function, the token, the call edge the row
excuses (`root -> ... -> function`) and the bead that removes it. A row whose finding is gone fails as
stale. There are none today. The linked workspace crates are scanned by token in the same test.
`job-runtime` is a named exception (`personal-cfo-32fmp.4`: durable jobs run outside apply). `core-ids`
has no wholesale exemption: only its `lib.rs` may name
the tokens that define `monotonic_v7` (`new_v7`, `ContextV7`, `monotonic_v7`; `personal-cfo-0g528.3`),
and a token beyond those, or an exception row whose token is gone, fails, so `derived.rs` and every
derivation added there are scanned like any other crate.

| Function | Token | Call edge | Bead |
| --- | --- | --- | --- |

## Derived mints (inside `apply` and its helpers)

| Site | Kind | Tag | Natural key (keyed only) |
| --- | --- | --- | --- |
| `apply/accounts.rs` opening-balance transaction | ordinal | `txn.opening-balance` | |
| `apply/transactions.rs` `apply_transfer` | ordinal | `txn.transfer` | |
| `apply/transactions.rs` `apply_convert_unexplained_to_transaction` | ordinal | `txn.convert-unexplained` | |
| `apply/transactions.rs` `apply_set_splits`, one per payload line | ordinal | `split-line` | |
| `apply/inbox.rs` snooze and dismiss journal rows | ordinal | `change-journal` | |
| `apply/transactions.rs` `apply_confirm_obligation_early` (under "not already confirmed") | keyed | `txn.confirm-obligation` | recurring event id, scheduled date |
| `lib.rs` `reverse_and_hide_transaction` (void and unconfirm; the original may already be voided) | keyed | `txn.reversal` | the original transaction id |
| `apply/scenario_apply.rs` one promoted event per active scenario event (the count is base state) | keyed | `scenario-event` | scenario id, source event id |
| `apply/scenario_cmds.rs` `apply_clone_scenario`, one per event id in the payload (the copied set is the payload's, not the base's) | ordinal | `scenario.clone-event` | |
| `debt.rs` `apply_set_card_statement_balance` (upsert; the id is used only on insert) | keyed | `card-statement` | account id, cycle close |
| `apply/ingestion_cmds.rs` `apply_commit_staged` transaction (RETIRED, never produced; kept so an old operation log applies as it did) | keyed | `txn.commit-staged` | staged transaction id |
| `apply/ingestion_cmds.rs` retired `apply_commit_staged` and `apply_skip_staged` dedupe decisions | keyed | `dedupe-decision` | staged transaction id, decision |
| `apply/ingestion_cmds.rs` `apply_commit_imported_transaction` transaction | none | | carried in the payload: a content id `txn.import` of (source batch id, row ordinal), derived by the issuing device in `staged_import.rs` and never in apply |
| `apply/ingestion_cmds.rs` `apply_commit_imported_transaction` committed dedupe decision | content | `import.dedupe-decision` | the transaction id, `committed` (independent of the command, so a re-delivery converges on one row) |
| `apply/balance_cmds.rs` connector balance observation (insert branch of the upsert) | content | `balance-obs.connector` | account id, day (independent of the command: later commands update the row in place) |
| `ensure_system_ledger_account` (`lib.rs`; from `apply` and the vault-creating transaction), only on a miss in the class-1 map | content | `system-ledger-account` | role, currency code (independent of the command; looked up first, so a legacy vault keeps its random ids; `personal-cfo-32fmp.3`) |
| `seed_default_categories` (`lib.rs`), in the vault-creating transaction only, never reached from `apply` | content | `category.seed` | group name, or group name and leaf name (never recomputed to find a row: users rename and move seeded categories) |
| `apply/ingestion_cmds.rs` retired `apply_commit_staged` provenance link | keyed | `provenance-link` | staged transaction id, relationship |
| `apply/ingestion_cmds.rs` `apply_commit_imported_transaction` provenance link | content | `import.provenance-link` | the transaction id, relationship |
| `apply/restore_question.rs` the question id (in `RaiseRestoreQuestion`, `ConfirmRestore`'s and `ClaimImportAnyway`'s checks, and the row gate) | content | `import.restore-question` | the decoded 32-byte file fingerprint (a function of the file alone, so every device names one question) |
| `apply/restore_question.rs` the question's `import_dispositions` row | content | `import.disposition` | the question id, `restore_question` |
| `apply/restore_question.rs` `ConfirmRestore`'s copy of a voided transaction | content | `import.restore-copy` | the decoded fingerprint, the ordinal, the generation (independent of the command; a generation is a new set of copies) |
| `apply/restore_question.rs` a copy's split line | content | `import.restore-split` | the copy id, the original split line id |
| `apply/restore_question.rs` a copy's provenance link and committed decision | content | `import.provenance-link`, `import.dedupe-decision` | the copy id and relationship, the copy id and `committed` |
| `apply/household.rs` `SetHouseholdTimezone` audit row (class 3, written once per command: `INSERT OR IGNORE`) | keyed | `audit.household-timezone` | none (the command id is in every keyed id) |
| `apply/recurring.rs` `apply_dismiss_recurring_suggestion` | none | | the suppression row has a natural key; the affected entity recorded with the command is the command id |

## The nine base-dependent upsert and ignore statements in `apply/` (and the helpers they call)

Each is a statement whose outcome depends on rows that may already exist. None mints an id: every
one is keyed by the row's natural key, so a replay or a rebase onto another base converges on the
same row. Disposition: **idempotent on a natural key, fine**; the one that does carry a minted id is
listed as keyed above.

| Statement | Table | Natural key | Disposition |
| --- | --- | --- | --- |
| `apply/recurring.rs` `INSERT OR IGNORE` | `recurring_event_tags` | (recurring event, tag) | idempotent on the composite key |
| `apply/recurring.rs` `ON CONFLICT ... DO UPDATE` | `recurring_suggestion_suppressions` | (merchant key, currency) | idempotent on the key; no id |
| `apply/household.rs` `INSERT OR IGNORE` | `audit_events` (class 3) | the keyed audit id | idempotent on the keyed id: one row per command |
| `apply/ingestion_cmds.rs` `INSERT OR IGNORE` | `transaction_categorizations` | transaction (1:1) | idempotent on the key; no id minted |
| `apply/transactions.rs` `INSERT OR REPLACE` | `transaction_reviews` | transaction | idempotent on the key |
| `apply/transactions.rs` `INSERT OR IGNORE` | `transaction_tags` | (transaction, tag) | idempotent on the composite key |
| `apply/transactions.rs` `ON CONFLICT ... DO UPDATE` | `transaction_notes` | transaction | idempotent on the key |
| `apply/transactions.rs` `INSERT OR IGNORE` | `split_line_tags` | (split line, tag) | idempotent; the split line id is an ordinal id |
| `apply/categorization_cmds.rs` `INSERT OR REPLACE` | `transaction_categorizations` | transaction (1:1) | latest wins on the key; no id |

Helpers reached from apply with the same shape: `debt.rs` `INSERT OR REPLACE` (`debt_terms`, keyed by
account: idempotent), `debt.rs` `ON CONFLICT` (`credit_card_statements`: the id is keyed, above) and
`lib.rs` `INSERT OR REPLACE` (`transaction_details`, keyed by transaction: idempotent).

## The `ORDER BY id` sites that sort by `id` alone

An id sort carries a meaning only where the ids were minted in an order that matters. Ordinal ids
sort in creation order (the ordinal sits in `rand_a`, right after the millisecond timestamp); keyed
ids and singleton ids sort in an arbitrary but replica-independent order. The ten sites that order by
`id` with no other key, and the verdict on each:

| Site | What it orders | Verdict |
| --- | --- | --- |
| `lib.rs` split-line and provenance read (`ORDER BY spl.id LIMIT 1`) | the one `created_from` provenance link of a transaction | at most one such link exists per transaction (its commit); the order is moot |
| `lib.rs` `dependency_edges_for_row` | class-2 forecast edges | stable output only; rebuilt locally |
| `forecast_persist.rs` (three: recurring events, income sources, assumption inputs) | the inputs hashed into a forecast snapshot | stable hashing; ids come from payloads or are derived, so equal across replicas |
| `money_inbox.rs` `low_confidence_category_transaction_ids` | class-2 inbox candidates | stable output only |
| `forecast/events.rs` (two: recurring transfers) | projected events | stable output; ids are payload ids |
| `forecast/loan_link.rs` `read_linked_bills` | linked bills | stable output; ids are payload ids |
| `apply/recurring.rs` "other bill linked to this loan" `ORDER BY id LIMIT 1` | which existing bill to name in the "already linked" error | the choice of which bill to name; the same bill on every replica, and the refusal does not depend on it |

The split-line read orders by `(sort_order, id)`, so the line order never depends on id order at all;
`tests/derived_ids_in_apply.rs` also checks that `ORDER BY id` is creation order for ordinal ids.

## Known gaps

* **SQLite's own clock and random values** are the only other nondeterminism source in SQL:
  `tests/id_mint_inventory.rs` also fails on `'now'`, `randomblob`, `CURRENT_TIMESTAMP` or
  `datetime(` in any SQL the engine runs, except migration 44's two `strftime('now')` stamps. They
  touch only a pre-44 vault, which predates any genesis; a restored pre-44 backup re-bootstraps (its
  nonce state is lost) rather than rejoining.

## Measured

The largest per-command mint count is a `SetSplits` or a `CloneScenario`, one ordinal id per payload line or event; every other
command mints at most a handful of ordinal ids and a handful of keyed ids (a commit of one staged
transaction mints its transaction, up to one decision row and one provenance row; a scenario apply
mints one keyed id per active scenario event). The cap is 4,096 ordinals per command (`DerivedIds`),
and a command that would exceed it is refused before any row is kept
(`tests/derived_ids_in_apply.rs`).
