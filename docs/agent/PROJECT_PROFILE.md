# Project Profile — DohFlow

This file is the project-specific contract that extends the repository-level `AGENTS.md`. Keep `AGENTS.md` universal and reusable; keep project facts, stack decisions, quality gates, and current phase constraints here.

## Project identity

- Working project name: DohFlow (pronounced "doe-flow"; ADR 0067, `docs/product/brand-direction.md`)
- Public name: DohFlow, decided 2026-09-01 (`docs/product/brand-direction.md`); the trademark, domain, and namespace checks are recorded in `docs/research/trademark-clearance-dossier.md` and `TRADEMARK.md`. The bundle identifier and machine names stay `personal-cfo` / `ai.personalcfo.desktop` (ADR 0067).
- Repository visibility: **this repository (`dohflow/dohflow`) is public**, flipped 2026-09-14 (`personal-cfo-fkt5.9`) after the security-hardening/review bar below was met. Development moved here fully as of `personal-cfo-r36ck` (2026-09-16/17); the original private repository (`chrisbustos/personal-cfo`) will be archived read-only as this bead's final step (after seven days of normal operation and explicit owner approval), never rewritten or deleted in the meantime. A *new* repository this policy would apply to is still private by default until the same bar is met.
- Product description: local-first personal CFO for households.
- Product thesis: build a secure, auditable, forecast-oriented household finance desktop app that answers: “How much cash will this household probably have in the future, what assumptions drive that forecast, and what risks are emerging before they become painful?”
- Product wedge: Future Cash, a forward-looking daily household liquidity forecast.
- Primary platform: macOS desktop first.
- Future platform intent: structure the codebase for later Linux and Windows support without weakening the macOS security model.
- Current phase (as of 2026-07-09): **shipping + continuous dogfooding**. The Week-8 first-playable target below was met long ago; the app is built, installed as an unsigned `/Applications/DohFlow.app` dogfooding build (`scripts/update-app.sh`), and run on real data (the real-data safety gate has passed). Work now flows from the maintainer's dogfooding review: each finding becomes a bead, then ships as one focused, adversarially-reviewed PR per turn (AGENTS.md §15). For the freshest cross-session state — what just shipped, the working rhythm, and gotchas — read the `bd` memory `handoff-2026-07-09-dogfooding-feedback-phase` (`\bd memories handoff`). The Week-8/phase framing further down is retained as historical roadmap context and still informs bead priorities.
- Execution horizon: originally a phase-gated roadmap with a hard Week 8 first-playable target and a longer private-beta/open-source path; now past first-playable and iterating via dogfooding toward MVP/beta.

## Source of truth documents

- Universal agent contract: `AGENTS.md`
- Claude wrapper: `CLAUDE.md`
- Project profile: `docs/agent/PROJECT_PROFILE.md`
- Main planning document: `docs/planning/personal-finance-app-project-plan.md`
- Tauri/Rust/React finance appendix: `docs/agent/TAURI_RUST_REACT_FINANCE_APPENDIX.md`
- Product docs directory: `docs/product/`
- Architecture docs directory: `docs/architecture/`
- Security docs directory: `docs/security/`
- ADR directory: `docs/adr/`
- Demo vault for screenshots and walkthroughs: `docs/agent/demo-vault.md`
- Beads task graph: `.beads/`, once initialized.

Do not load the full planning document into every routine coding session. Use Beads as executable task memory after plan-to-beads conversion. Reopen the full plan for architecture review, bead coverage checks, major scope decisions, or when a bead lacks required context.

Internal strategy drafts (monetization, pricing, legal-posture analysis) live outside the repo in `~/Downloads/` (owner's working copies) and never enter the tree; `.gitignore` blocks `docs/planning/*.DRAFT.md` as a backstop (`personal-cfo-o7xlf`).

## Product principles

Rank these in order when making tradeoffs:

1. Security: encrypted local-first data, minimal cloud dependency, no plaintext financial secrets, no accidental telemetry, and explicit consent before anything leaves the device.
   Future managed-service egress follows [ADR 0066-A](../adr/0066-A-dohflow-endpoints-pinned-credential-not-unlock.md).
   No unlock path (vault create, unlock, restore, Touch ID release, local gating) may read account state or call the platform client: `scripts/check-unlock-path-independence.py`, run by `scripts/tests/adr-0066a-unlock-path.test.sh` in the Shell scripts job, fails the build if one does. It fails closed: every desktop and crate source (and the desktop's TypeScript) is held to it, and account code may live only in the named account modules listed in the script (adding one is a planning sign-off) or appear as a bare entry in the command registration list. The named modules are fenced too: nothing outside them may path into `account` or `ipc::account_commands`, import from `apps/desktop/src/account/`, or add an `account*` method to `AppState`, and a named module may not `impl` a type it does not define or define a macro. A TypeScript reference to an account command (its names are derived from the `#[tauri::command]` functions in the named modules) fails outside `apps/desktop/src/account/`. The same holds for a Tauri event a named module emits (its string-literal name, including through a path-form call such as `AppHandle::emit(&app, ..)`; or a typed event's type name, event name and `events.x` accessor, where the name is what the pinned tauri-specta derive computes: heck 0.5 kebab-case of the identifier, or its `event_name`): a `listen`, `once` or accessor of it fails outside that directory, Rust outside the named modules may not name it, and anything the scan cannot read fails closed: an emit whose name is not a plain string literal or whose argument count is neither the raw nor the typed form, an `emit` that is not called, a hand-written `impl Event`, `Event` renamed on import, and an event type whose name cannot be derived, a typed emit whose receiver does not visibly start with one of the named modules' own event types (`Own`, `Own { .. }`, `Own::new(..)`, `Own::Variant`, or `Event::emit(&Own { .. }, ..)`; a variable, call result or factory fails closed; a qualifier must be empty or lead into `crate::account`, resolving `self::` and `super::` lexically from the file's own module path, so a dependency, `crate::` elsewhere or `super::` out of the account tree fails; a bare `Own` must be a unit struct, since Rust lets no binding shadow one), a typed emit with no event type of the named modules' own, a named module that names an event type defined outside them (aliases, `use .. as ..` renames and hand-written impls included), and a script evaluated in a webview (`eval*` or `*initialization_script*`). In a named module an event type's own name is bound only by its derive: a `use` of it or a glob import whose path does not lead into `crate::account`, a `type` alias or `extern crate .. as` of it, a generic parameter named after it, or any other item (`mod`, `fn`, `const`, `static`, `trait`, `struct`, `enum`, `union`) named after it fails closed, a named module may not use `#[path = ..]` or `include!(..)`, and desktop Rust outside the named modules may not name an own event type at all (a `pub use`, `type` alias or `as` rename there could rebind it behind a `crate::` path), except as a bare entry in `collect_events![ ]`. This is a reference fence, not data flow: AC5's runtime test is the behavioral guard, and there is no emitter allowlist. Outside the named modules the same rule is wider than the names: a raw emit with a non-literal name or an unreadable argument count, and an `eval` whose script is not a plain string literal, fail anywhere in the desktop Rust. The one exception is `apps/desktop/src-tauri/src/isolation_probe.rs` (0hp6's debug-only probe), for the eval rule only and only while `lib.rs` puts `#[cfg(debug_assertions)]` directly on `mod isolation_probe;`; a named module may not name it.
   No client behavior may be gated on a plan, tier, subscription or entitlement (ADR 0066-A decision 4): `scripts/check-client-service-entitlement-branches.sh`, run by `scripts/tests/entitlement-branches.test.sh` in the Shell scripts job, fails the build when Rust or TypeScript outside the named account code (the same modules as the unlock-path scan, plus `crates/platform-client`) uses gating language such as `is_pro`, `plan_tier`, `has_subscription` or `entitlement_check`. It reads identifiers and prose as words, so every spelling counts, and it fails closed when a source root is missing. Money words this app uses for other things (a card's grace period, a recurring bill, the cash tiers, a keychain entitlement) are not phrases. A new false positive is fixed by renaming in the domain code, never by widening the allowlist (a planning sign-off).
2. Reliability: forecasts must be explainable and backtested; manual entry and import must continue working even if connectors fail.
3. Usability: simple daily check-in experience with progressive disclosure for advanced features.
4. Flexibility: support manual accounts, imports, overrides, categories, household profiles, scenarios, documents, and optional connectors over time.
5. Transparency: forecasts, categorizations, and agent reports must show assumptions and evidence.

Non-negotiables:

- The app must be useful in manual-only mode.
- Financial data must be encrypted at rest before the first useful feature ships.
- A connected account is an enhancement, not a dependency.
- Forecast rows must be inspectable and editable through explicit assumption records.
- Users must be able to override categories, recurring events, assumptions, and forecast items.
- AI must not make transactions, payments, transfers, trades, or destructive edits.
- Open-source release must not happen until the security model is documented, tested, and reviewed.

## Stack

- Desktop shell: Tauri v2.
- Trusted backend/core: Rust Finance Kernel.
- Frontend: React + TypeScript strict mode.
- Frontend build tooling: Vite.
- Frontend routing: TanStack Router or equivalent typed router.
- Frontend server/cache state: TanStack Query or equivalent.
- Frontend validation: Zod plus authoritative Rust-side validation.
- UI state: small, explicit Zustand/Jotai-style state only where needed.
- Styling: Tailwind CSS plus accessible component primitives, after license review.
- Tables: AG Grid Community or TanStack Table after license/performance review.
- Charts: prototype Recharts, Nivo, or ECharts against realistic forecast/ledger data before committing.
- Rust async: Tokio where needed; keep database writes controlled.
- Database: SQLCipher-encrypted SQLite.
- SQLite access: start with `rusqlite` plus SQLCipher bindings unless a spike proves another layer is safer.
- Persistence model: normalized relational ledger/domain tables as canonical financial state, plus immutable operation/audit log for command history, idempotency, provenance, read-model rebuilds, and future sync readiness.
- Attachments: encrypted attachment store outside the database, with encrypted metadata in the vault.
- KDF: Argon2id with per-vault salt, calibrated/versioned parameters, and rekey support.
- Platform secrets: macOS Keychain for small secrets such as wrapped vault unlock material, connector tokens where allowed, and BYOK API keys only when explicitly saved by the user.
- Biometric unlock: optional Touch ID after password unlock; password remains the primary unlock path.
- AI: none required for core app. Later AI features must be scoped report generators brokered by Rust, read-only, schema-validated, evidence-citing, and cost-capped.
- Connectors: no connector dependency for MVP. Later connector work must keep provider secrets out of the desktop app and route through user-token flows, self-hosted relay, or managed relay as explicitly designed. How a second or later provider enters the free app (user-pay providers only, the registry gate, the picker, the affiliate disclosure, the currency and `source_type` rules) is ADR 0076 (`docs/adr/0076-multi-provider-connector-strategy.md`).

## Package manager policy

- Package manager: TBD until the Tauri app is scaffolded.
- Recommendation: use `pnpm` for the frontend/workspace unless there is a specific reason to use npm, Bun, or Yarn.
- Once the package manager is chosen, commit exactly one frontend lockfile and never introduce competing lockfiles.
- Rust uses Cargo and the repository should use a Rust workspace for shared crates.
- **Tauri is pinned (ADR 0001, `personal-cfo-io42`).** The whole Tauri family (Rust `tauri*`/`wry`/`tao`, npm `@tauri-apps/*`) is recorded exactly in `apps/desktop/src-tauri/tauri-pins.toml`, and `tests/tauri_pins.rs` fails CI on any drift. Never bump a Tauri package as a side effect of other work; an upgrade is its own PR, following `docs/agent/TAURI_UPGRADES.md`.
- Agents must detect the package manager from the committed lockfile or this profile before running install/build/test commands.

## Architecture boundaries

- Rust Finance Kernel is the authoritative domain layer.
- React/TypeScript is presentation and interaction only.
- Frontend must never directly access the database, vault keys, API keys, connector tokens, raw provider credentials, unrestricted filesystem paths, or financial write primitives.
- All frontend-to-backend calls go through explicit typed Tauri commands.
- Every mutating command validates permissions, vault state, schema version, idempotency key, and domain invariants in Rust.
- Importers, connector adapters, document extractors, and AI agents submit staged candidates, typed commands, or report proposals. They do not write committed financial records directly.
- Financial history is append-friendly. Use reversals, amendments, superseding records, and audit history instead of invisible destructive mutation.
- Read models are rebuildable from canonical tables plus operation/provenance records.
- Replicated tables (class 1, 1b, 4 in `crates/db-worker/table_classes.toml`) are written through the command bus in `crates/db-worker/src/apply/`. The write lint (`crates/db-worker/tests/write_lint.rs`, manifest `write_sites.toml`, personal-cfo-5ymg8.1) fails on a new raw write to one outside `apply/`; a pending site names the child bead that will route it.
- Materialized read models should power dashboard, ledger, search, forecast, and reports.
- Tauri capabilities are deny-by-default and should be window/webview-specific.
- The main app window is local-only and cannot navigate to arbitrary remote URLs in production.
- Untrusted documents, imported text, SVG/HTML-like content, transaction descriptions, merchant names, connector payloads, and LLM output are hostile input.
- Untrusted document preview and agent report surfaces must not share broad write-capable IPC with the main app.

## MVP strategy

The first product is a thin vertical slice, not the full finance operating system.

MVP loop:

```text
vault -> accounts -> balances/imports -> ledger -> income/bills -> deterministic forecast
      -> forecast explanation -> reconciliation/backtest -> daily check-in
```

A feature is MVP-eligible only if it improves one of these outcomes:

- time to first useful cash forecast,
- correctness of starting balances or scheduled obligations,
- forecast explainability,
- forecast calibration/backtesting,
- safe backup/restore/dogfooding.

Explicitly defer until after the manual app is useful:

- automated bank connectors,
- cloud AI,
- full document extraction,
- investments and advanced net-worth tooling,
- advanced debt tooling,
- hosted services,
- multi-account household permissions,
- public release.

## Week 8 first-playable target

By Week 8, the developer should be using the app daily for personal cash forecasting. The app may be ugly, but it must be correct, useful, and safe enough to dogfood after the real-data safety gate passes.

Week 8 minimum scope:

- Tauri app opens.
- Encrypted vault can be created.
- Password unlock works.
- Manual accounts with balances exist.
- Manual transaction entry exists.
- Manual recurring income schedule supports one salary-style type.
- Manual recurring bills support a flat list.
- Deterministic Future Cash ledger computes daily balances from starting cash plus income minus bills.
- Minimal dashboard shows liquid cash, upcoming bills, upcoming income, and a 30-day forecast line.
- Encrypted backup to file works.

Do not add these before Week 8 unless they are needed to satisfy the safety gate or unblock the first playable:

- CSV/OFX/QFX/QIF import,
- Touch ID,
- broad category taxonomy,
- user rules,
- reconciliation,
- attachments,
- split transactions,
- merchant normalization,
- confidence bands,
- risk flags.

If Week 8 cannot be met, cut scope further rather than extending the deadline.

## Real-data safety gate

Do not use a real personal-finance vault until all of these pass on synthetic fixture vaults:

- encrypted backup export,
- restore into a fresh app instance,
- wrong-password failure test,
- log redaction test,
- normal SQLite tools cannot open the encrypted database as plaintext,
- no plaintext attachment preview artifacts outside the vault,
- basic migration rollback/repair test,
- manual recovery instructions written and tested.

Never commit real financial data, bank exports, account numbers, screenshots with private values, local vault files, database files, logs with sensitive values, `.env` files, provider tokens, API keys, secrets, or crash dumps.

## Initial schema boundary

The full data model in the plan is the target model, not the first migration set. Do not create production tables before the owning feature passes its phase gate.

MVP 0.5 / Week 8 schema profile:

- `vault_metadata`
- `households`
- `profiles`
- `accounts`
- `ledger_accounts`
- `ledger_transactions`
- `ledger_postings`
- `categories`
- `recurring_events`
- `income_sources`
- `forecast_runs`
- `forecast_rows`
- `operation_log`
- `command_idempotency_keys`
- `projection_cursors`
- `account_balance_read_model`
- `dashboard_summary_read_model`
- `cash_projection_read_model`

MVP 1 adds:

- `source_batches`
- `source_records`
- `staged_transactions`
- `dedupe_decisions`
- `provenance_links`
- `split_groups`
- `split_lines`
- `reconciliation_sessions`
- `balance_observations`

## Repository structure target

Start small, but grow toward this structure:

```text
apps/
  desktop/
    src/                  # React frontend
    src-tauri/            # Tauri/Rust app shell
crates/
  core-money/
  core-ledger/
  forecast-engine/
  categorization/
  importers/
  vault-crypto/
  sync-core/              # pure Sync format code: canonical JSON, later the envelope; no database
  platform-traits/        # SecretStore + BiometricAuth traits, typed errors, capability matrix, conformance suite; no platform code, no unsafe
  platform-macos/         # macOS impls: data-protection keychain only (typed failure when unentitled), LocalAuthentication; the only unsafe
  platform-mock/          # in-memory impls for tests; never linked into the app
  platform-client/        # the one place the app builds requests to the account service (ADR 0066-A): pinned host, no override, Transport seam, secrets that print as nothing; no vault, kernel or Tauri dependency, and no unlock path may import it
  agent-runtime/
  connector-core/
services/
  connector-relay/        # optional later, not MVP
docs/
  agent/
  planning/
  product/
  architecture/
  security/
  adr/
  user-guide/
tests/
  fixtures/
  synthetic-data/
  forecast-backtests/
scripts/
  generate-sample-data/
  security-checks/
  release/
.github/
  workflows/
```

Do not create empty crates/directories just to match the target layout. Create them when a bead requires them.

## Required early docs

Create these early, preferably through Beads and ADRs:

- `docs/product/vision.md`
- `docs/product/personas.md`
- `docs/product/mvp-scope.md`
- `docs/product/non-goals.md`
- `docs/architecture/system-overview.md`
- `docs/architecture/trust-boundaries.md`
- `docs/architecture/data-model.md`
- `docs/architecture/forecast-engine.md`
- `docs/architecture/operation-log-and-projections.md`
- `docs/architecture/performance-budgets.md`
- `docs/architecture/headless-cli.md`
- `docs/security/threat-model.md`
- `docs/security/encryption-design.md`
- `docs/security/ai-agent-safety.md`
- `docs/security/logging-policy.md`
- `docs/security/release-gates.md`
- `docs/adr/0001-tauri-rust-react.md`
- `docs/adr/0002-local-encrypted-vault.md`
- `docs/adr/0003-finance-kernel-boundary.md`
- `docs/adr/0011-hybrid-ledger-operation-log.md`
- `docs/adr/0004-connector-relay-boundary.md`

## Quality gates

Before meaningful code commits, run the relevant subset of these checks. If a command does not exist yet, create a bead to add it.

Rust:

```bash
cargo fmt --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

Frontend, after package manager selection:

```bash
<pm> run typecheck
<pm> run lint
<pm> test
<pm> run build
```

Tauri, once scaffolded:

```bash
<pm> run tauri build
```

Security and release hardening, added progressively:

- dependency scanning for Rust and frontend,
- secret scanning with gitleaks or trufflehog,
- Semgrep or CodeQL,
- license scanning,
- SBOM generation,
- Tauri capability audit,
- CSP audit,
- production config audit for devtools, remote assets, global Tauri exposure, and IPC allowlist drift,
- golden-vault tests,
- migration tests,
- backup/restore tests,
- log-redaction tests,
- parser fuzz tests.

## Git and GitHub policy

- GitHub repositories are private by default unless the user explicitly says otherwise.
- Default branch is `main`.
- An initial bootstrap commit on `main` is acceptable when creating a brand-new empty repository.
- After bootstrap, all agent work happens on branches.
- Branch naming: `agent/<bead-id>-<short-slug>` when tied to Beads; otherwise `agent/<short-task-slug>`.
- PRs target `main`.
- Substantial work requires a PR before shipping.
- Agents must not merge PRs without explicit user approval.
- Agents must not force-push, reset, clean, delete branches, or discard changes without explicit approval under the destructive-action policy.
- Include the Bead ID in commit messages and PR descriptions when applicable.
- Push checkpoints before ending a session when safe.

### Review evidence

This repository is public and this is where development happens
(`personal-cfo-r36ck`, 2026-09-16/17, following the visibility flip
`personal-cfo-fkt5.9` on 2026-09-14). `ci.yml`'s `pull_request`/`push`
triggers run for real now — a genuine status check exists on every PR, not
just a manual dispatch. `personal-cfo-fkt5.9`'s branch-protection ruleset
makes the `Rust (workspace)` / `Frontend (apps/desktop)` / `IPC codegen
(apps/desktop/src-tauri)` / `Security scanning (secrets + dependencies)` /
`Shell scripts` job names required checks.

`.github/workflows/ios-kernel.yml` (`personal-cfo-md8h2.7`) adds a separate check that the
kernel crates (the root Cargo workspace) cross-compile for `aarch64-apple-ios` and
`aarch64-apple-ios-sim` with `IPHONEOS_DEPLOYMENT_TARGET` pinned explicitly, and a
nightly or on-demand run of the vault tests on an iOS simulator
(`scripts/ios-kernel-sim-tests.sh`, which runs the same way locally on a Mac with Xcode).
Its `iOS cross-compile (kernel crates)` job is a small verdict job that always reports and
fails closed (it passes only when the path gate succeeded and the macOS build either
succeeded on at least one of its two runner pools, arm64 and Intel, with neither pool failing,
or was not needed; a runner shortage in one pool costs nothing, `personal-cfo-md8h2.24`), so
it is safe to require; adding that name to the branch
ruleset is a repository-settings step for the owner, not something a PR does.

The other required check that needs macOS gets the same treatment (`personal-cfo-md8h2.25`):
`Desktop crate (non-desktop target check)` in `ci.yml` is a Linux verdict job in front of a Linux
gate and two macOS pool jobs (arm64 and Intel), and runs the same `scripts/macos-pools-verdict.sh`
that the iOS check does. Every other required check runs on Linux, so a macOS runner shortage
cannot drop a pull request from the merge queue; `scripts/tests/desktop-nondesktop-ci.test.sh`
audits that.

Neither verdict job waits for its pool jobs (`personal-cfo-md8h2.26`). A pool stuck in "Set up
job" is not bounded by its `timeout-minutes` (run 41920261907 sat there for 55 minutes against a
45-minute timeout), and the merge queue drops a pull request whose required check has not reported
in 60 minutes. So each verdict job needs only its gate and runs `scripts/macos-pools-wait.sh`,
which polls the run's jobs (this run attempt, exact job names) until both pools have a conclusion,
a pool fails, or 20 minutes pass, and then hands what it saw to `scripts/macos-pools-verdict.sh`.
At the deadline one pool's success passes the check with a notice naming the pool left unfinished,
and a pool still queued or running is the only neutral state. No success fails it, and so does a pool
whose state cannot be determined (a missing, renamed or duplicated job, or an unreadable jobs API
at the last poll) even beside the other pool's success, and any completed conclusion but success,
cancelled or skipped (startup_failure, action_required, neutral, stale) is a failure. A pool
that fails after the check passed is seen by `main-red-alert` in `ci.yml`, which waits for the two
desktop pool jobs as well. The check reports about 21 minutes after the gate at the latest, plus
its own Linux runner's acquisition; `scripts/tests/macos-pools-wait.test.sh` runs every case
against fixture snapshots, with no live API call.

That automatic check is the primary evidence, but agents still record their
own gate runs, because CI proves the candidate SHA passes — it does not
prove the implementation agent understood what it ran or the reviewer
independently verified the result:

- The implementation agent runs the applicable gates above locally and
  records the exact commands and results **in the PR body**.
- The reviewer independently **reruns** the relevant gates against the
  candidate SHA whenever practical and records its own results in a
  **separate structured review comment**, not by editing the PR body.
  Results pasted by the implementation agent are a claim, not evidence, and
  neither is a green CI tick on its own.
- Any gate that could not be run is named, with the reason, by whichever
  agent could not run it.
- A direct push to the default branch is refused by a local pre-push guard
  (AGENTS.md §16). It is a safety bumper, not a security boundary — this
  repository's branch ruleset also admits an explicit owner bypass for the
  rare foundational commit that has to land outside the normal PR flow (see
  `docs/operations/public-launch-snapshot.md`'s catch-up procedure for the
  pattern).

## Beads policy

Use Beads as the task source of truth after initialization.

Initial plan-to-beads strategy:

1. Initialize Beads in the repo.
2. Convert the plan into actual Beads with `\bd`, not pseudo-beads in Markdown.
3. Preserve reasoning, constraints, dependencies, test obligations, and acceptance criteria in the beads.
4. Start with a complete phase map, but prioritize detailed execution beads for Phase 0, Week 8 first-playable, and MVP 1.
5. Keep later phases as lower-priority epics/backlog beads until closer to execution.
6. Run at least one bead review/polishing pass before implementation.
7. Use `\bd ready` (or `bv --robot-insights` for a graph-level view) to choose work.

Bead conventions:

- P0: safety-critical/blocking work.
- P1: Week 8 first-playable foundation and hard gates.
- P2: MVP 1 manual/import functionality.
- P3: later MVP 2/3 features.
- P4: public release, polish, future bets.
- Types: `epic`, `feature`, `task`, `bug`, `docs`, `question`.
- Labels should include domain areas such as `security`, `vault`, `architecture`, `tauri`, `rust`, `frontend`, `ledger`, `forecast`, `testing`, `docs`, `import`, `connector`, `agent-ai`, `release`.

After Beads changes:

```bash
\bd dolt commit
\bd export --include-memories -o .beads/issues.jsonl
```

There is no `bd sync` command. `dolt.auto-commit` is `on`, so `\bd dolt commit` is
usually a no-op; the export refreshes the LOCAL `.beads/issues.jsonl` file that
`scripts/backup-beads.sh` mirrors off-machine on the next push. Since ADR 0064's
2026-09-08 addendum, `.beads/` (the whole directory) is gitignored and untracked
in this repository — there is no `git add` step, and none is needed; the Dolt
database is the source of truth, backed up by the JSONL mirror and the Dolt
remote, not by a git commit in this repo.

`--include-memories` is **required**. On bd 1.2.2, and still on 1.3.1, a plain
`bd export` omits the `bd remember` memories, which would silently shrink the
export from 1695 records to 1531 (2026-10-12 counts). See `AGENTS.md` §9.0.

## Multi-agent coordination policy

Single-agent work is the default, and there is **no agent mail system installed**.
MCP Agent Mail was removed on 2026-09-06 after five months of zero use; do not
reinstall it (its installer also drags in `beads_rust` and aliases `bd` to it).

Coordination, if a second agent ever runs here, is the bead graph plus git
branches: claim with `\bd update <id> --claim`, record findings with
`\bd note <id>`, one branch per bead. See `AGENTS.md` §10 — including the caveat
that the bead graph has no cross-machine sync today.

## Initial implementation priorities

Recommended first branch after bootstrap: `agent/bootstrap-beads`.

Recommended first implementation branch after bead polishing: `agent/<first-ready-bead>-foundation-scaffold`.

Do this order:

1. Add scaffold files: `AGENTS.md`, `CLAUDE.md`, this profile, `.gitignore`, `.env.example`, basic docs directories.
2. Commit and push private repo.
3. Initialize Beads.
4. Convert plan to beads.
5. Review/polish beads.
6. Create ADRs for architecture, vault, trust boundary, Finance Kernel, and hybrid persistence.
7. Scaffold Tauri v2 + React/TypeScript + Rust app.
8. Add CI baseline.
9. Build vault creation/unlock spike on synthetic data only.
10. Build deterministic Future Cash vertical slice.

## Current command placeholders

These must be filled after scaffolding.

```bash
# install frontend deps
TBD

# run desktop dev app
TBD

# format all
TBD

# lint all
TBD

# typecheck frontend
TBD

# test Rust
cargo test --workspace

# test frontend
TBD

# build desktop app
TBD
```

## Human explanation policy for this project

Because this is a security-sensitive personal finance app and the user is not a software engineer by trade, agents must explain major structural changes in plain language before implementing them. For deletions, migrations, vault/encryption changes, schema changes, build-system changes, dependency changes, Git history changes, or security boundary changes, explain:

- what is changing,
- why it is needed,
- what could go wrong,
- how it will be tested,
- how to revert or recover if needed.
