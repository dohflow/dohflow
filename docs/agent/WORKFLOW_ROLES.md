# Development roles and the review gate

Referenced by `AGENTS.md` §16. Procedures live in the `plan-bead`,
`implement-bead`, `escalate-bead` and `review-pr` skills; this file is the
durable policy those skills implement.

Status: **pilot, under calibration.** Nothing here is settled. Revise it from
observation rather than defending the initial design.

## The four roles

| Session | Model | Effort | Owns | Built-in file editing |
|---|---|---|---|---|
| `01-planning` | Fable | high | Plan + bead formulation | **None** |
| `02-implementation` | Sonnet 5 | high | Implementation while the bead is active | Yes |
| `03-escalation` | Opus 5 | xhigh | Diagnosis; implementation only after authorized takeover | None by default |
| `04-review` | Fable | high | The review verdict | **None** |

Each runs in its own worktree.

**Scheduling by capacity** (owner decision `personal-cfo-0rein.17`, 2026-12-18,
replacing the parallel-lane model of `personal-cfo-915.9`). Work is not organized
in standing lanes. Each piece of work is a task on the task board, assigned to one
role at a time, and it starts when the machine has room for it (see "Usage and
hardware constraints"), not when a lane of its own is free. The roles in the table
above keep their names and their separation. No change needs a lane letter, and no
lane, set of sessions or disk budget is held in advance for a track of work.

**Historical names.** From 2026-10-18 to 2026-12-18 the same roles ran as durable
**lanes**. Each lane had its own implementation, escalation and review sessions,
suffixed with the lane's letter: `02a`/`03a`/`04a` for lane a (the Sync engine),
`02b`/`03b`/`04b` for lane b (the iPhone app), `02c`/`03c`/`04c` for lane c (the
Sync substrate), and the next letter for a further lane. Those names remain in
older beads, pull-request comments, checkout names and scratch paths. They say who
did past work, and they assign nothing now. Three things in this file still use
the old names and are read as follows:

- `00-overseer` (routing, notifications, build-machine hygiene), `01-planning`
  (plans, beads, and the docket) and `05-decisions` (owner decisions) are the
  single roles they always were.
- In the scratch layout `<lane>/<purpose>/<worktree>` ("Build-machine hygiene"),
  the first folder is any short name for the role or task. The tool does not
  interpret it.
- Where the hygiene rules say "lane worktree", they mean a standing implementation
  checkout, as they did when they were written. A per-change worktree under the
  scratch root is scratch, under the two tiers. Neither permission changes here.

The rules that held across lanes hold across tasks:

- **One owner per bead at a time** (`AGENTS.md` section 16, rule 1) still holds.
  Each active change has one named owner and its own isolated worktree. Two tasks
  never edit the same bead or the same file at once.
- **Each change records its file scope** on its bead or its plan: which crates,
  directories and docs it may edit. The per-lane splits on older milestone beads
  are history.
- **Shared hotspots are coordinated by `01-planning`.** Ask before editing a
  migration number, a shared frontend file, `Cargo.lock`, `pnpm-lock.yaml`, a
  shared CI workflow (`ci.yml`), or a shared policy document such as this one.
  Whichever change merges second rebases.
- **The engine pin is a hotspot** (`personal-cfo-32fmp.4`, vault-format.md C.13).
  `ENGINE_VERSION` (`crates/db-worker/src/lib.rs`) and `crates/db-worker/tests/engine_pins.txt`
  (checked by `tests/engine_pin.rs`) are edited in two cases only. (1) A change that alters what
  `apply` writes for an unchanged payload and base, or what a receiver accepts, **a new command
  variant included**, bumps `dohflow-engine-N` AND appends its `engine` section to
  `engine_pins.txt` (`ENGINE_PIN_UPDATE=1 cargo test -p db-worker --test engine_pin` does the
  append once `ENGINE_VERSION` is bumped) in the same pull request; an older section is never
  edited. (2) A change that only moves a test sample or its setup re-pins the current section in
  place, with no bump. The test says which case applies. Ask `01-planning` before touching either
  file, and whichever pull request merges second re-runs the pin after rebasing (two bumps in
  flight take consecutive numbers in merge order).
- **One heavy local build at a time, across all DohFlow work** (see "Usage and
  hardware constraints").
- **A review session other than the change's implementer reviews its pull
  request.** The review gate, the SHA binding and the no-self-merge rule are
  unchanged.
- **Sync engine work keeps its priority.** It wins contention for a review or for
  the owner's time, as it did as the priority lane.

Role permissions come from `.claude/role-settings/*.json`, merged by hand into
each worktree's `.claude/settings.local.json`. They are **tool-level guardrails,
not a security boundary** — see "What the guardrails do not do".

## Three process levels

**Full workflow — expected for substantive or risky work.** New features or
material behavior changes; multi-file changes; anything touching auth,
authorization, crypto, vault, privacy, billing, financial logic, persistence,
migrations, deletion, or external integrations; architecture changes;
multi-state user-facing flows; releases.

**Lightweight — allowed for low-risk work.** Small isolated fixes with an
obvious expected outcome; tests that do not alter behavior; refactors covered by
tests; docs and copy; small design corrections. Planning may write a concise
bead and implementation may proceed with proportionate review. The review is
shorter — it is not skipped, and the implementation agent still does not merge.

**Direct / exceptional — user-authorized.** The user may explicitly authorize a
trivial change, experiment, spike, or emergency repair. Record the exception and
its scope in the bead, or in a `bd remember` entry if no bead exists. The
four-role process must never obstruct an explicit instruction from the user.

## Definition of ready

Beyond `AGENTS.md` §9.1 (structured `acceptance_criteria`, epic parentage,
priority discipline), a bead ready for implementation carries, where applicable:
outcome; context; scope; **out of scope**; verifiable acceptance criteria;
design states (normal, loading, empty, error, success, disabled, offline,
permission-denied, responsive, accessibility); constraints; dependencies;
verification commands; relevant code area (guidance, not a fence); risks;
escalation conditions; deliverables.

Split a bead when it holds independent outcomes that can be implemented and
reviewed separately. Do not split so finely that a bead loses acceptance value.

## Planning artifacts across worktrees

Each role works in a separate worktree, so **a file edited in one worktree is
invisible to another until it is committed and reachable there.** The bead
ledger is shared (one `bd` database); tracked files are not.

Planning is also read-only with respect to tracked files by design. So when an
ADR, architecture document, product specification, or other tracked planning
artifact must change:

1. Planning creates or identifies a **documentation bead**, and drafts the
   proposed content in conversation for the user.
2. The **implementation** session performs the tracked-file change.
3. That documentation change is reviewed and merged like any other work.
4. Dependent implementation beads reference the **merged document**, or an
   exact commit SHA named in the bead.

An implementation bead must never depend silently on an uncommitted file in
another worktree. If planning finds itself saying "see the doc I just wrote",
that doc is not yet available and the dependent bead is not yet ready.

## Escalation triggers

Stop and escalate when any of these is true. Escalation is a controlled state
transition, not a failure.

- The same failure survives two materially different, evidence-based repairs.
- Acceptance criteria are contradictory, absent, or need a new product decision.
- The work unexpectedly crosses an architecture boundary (`PROJECT_PROFILE.md`).
- Auth, crypto, credential, privacy, migration, deletion, corruption, or
  data-loss risk appears outside the approved plan.
- Scope expands materially beyond the bead.
- Required tests cannot be made reliable or reproducible.
- The agent cannot explain why continuing is safer than stopping.
- Remaining context or plan allowance is insufficient for a responsible
  completion **and** review handoff.

## Concurrent PASSes: the merge queue, and the cross-check where there is none

Two pull requests can each pass review against their own base and still break
`main` together: on 2026-10-19 the PRs #100 and #109 did, and `cargo test -p
db-worker --test column_kinds` failed on `main` once both had merged
(`personal-cfo-md8h2.11`, decision `personal-cfo-915.13`).

**`dohflow/dohflow`: the merge queue is live** (`personal-cfo-md8h2.11`; ruleset
`23361528`; squash merges, the queue waits for all required checks, groups of 1 to
5). The queue builds and tests each pull request on the temporary merge commit with
the pull requests ahead of it, so the combination is gated by CI before it reaches
`main`. The reviewer's two-PR cross-check described below is **retired for `dohflow/dohflow`**.
Every push to `main` still runs the full gates, never cancelled and never
path-filtered, and a failure opens an issue labeled `ci-main-red`.

**The private repositories (`dohflow/iOS`, `dohflow/internal`, `dohflow/platform`)
have no merge queue, so the cross-check still applies there:**

- When two or more pull requests in such a repository have each PASSed and are
  waiting for the owner's merge at the same time, the reviewer **re-checks them
  against each other** before saying they are merge-ready together: merge them onto
  current `main` in a scratch worktree (in the order the owner is likely to merge
  them, and the reverse order if both are plausible) and run that repository's
  gates (for a Rust repository: `cargo fmt --check`, `cargo clippy --workspace
  --all-targets -- -D warnings`, `cargo test --workspace`; for `dohflow/platform`:
  `pnpm check`). Report the combined result in the verdict comments of both pull
  requests, and **state the safe merge order in both verdicts, or "either order"**.
- If the combination fails, neither is "merge-ready together": say which one must
  rebase on the other, and remove the `merge-ready` label from the one that must
  change.
- This is the reviewer's job, not the implementer's, and it costs one extra build
  per concurrent pair, each of them a heavy local build ("Usage and hardware
  constraints").

This rule ends for a repository when a merge queue is enabled in its `main` ruleset;
delete the repository from the list above then.

## Review and merge policy

- A verdict binds to one commit SHA. A review of a PR title, branch name, or
  working tree is not a review.
- Exactly one verdict: `PASS`, `CHANGES_REQUIRED`, `HUMAN_DECISION_REQUIRED`.
- The reviewer posts its findings as a **structured comment on the PR**, via
  `gh pr comment <N> --body-file -` with a heredoc. It does not edit the PR
  body — that belongs to the implementation agent — and it does not write a
  file to do it.
- Any new commit invalidates the prior verdict. Re-review the new SHA.
- **Automatic reviewer merging is disabled for the calibration period.** A pass
  returns `APPROVED_TO_MERGE`; the user authorizes or performs the merge.
- The bead closes only after the merge is verified — never on a passing review,
  and never on locally passing tests.
- Because all sessions share one GitHub account, this is *procedural*
  independence, not an independent identity — and in this pilot not
  cross-provider independence either, since the reviewer is also a Claude model.
  Both are accepted, recorded limitations.
- Do not configure a required second-party GitHub approval; no second account
  exists to satisfy it.

### Merge-ready pull requests

A pull request that has a `PASS` (`APPROVED_TO_MERGE`) verdict at an exact SHA and
now needs the owner's merge must be unmistakable. The procedure
(`personal-cfo-0rein.5`):

1. **The review session that gives the verdict applies the `merge-ready` label**
   when it posts the
   verdict, after re-checking that the head still equals the reviewed SHA. **It applies
   the label only to the exact head it reviewed**, because the Review gate (item 6) turns
   the label into a merge condition. On any other verdict it makes sure the label is
   absent.
2. **A workflow removes the label on every new commit.**
   `.github/workflows/merge-ready-label.yml` removes `merge-ready` on every
   `pull_request` `synchronize` event, so a label cannot outlive the SHA it
   approved. It cannot do so for a pull request from a fork (read-only token); for
   those, check the head against the verdict before merging.
3. **`00-overseer` sends the owner a push notification** naming the pull request
   and its SHA, when a pull request becomes merge-ready.
4. **`05-decisions` lists the merge-ready pull requests first** in every ledger
   presentation to the owner:
   ```bash
   for r in dohflow/dohflow dohflow/internal dohflow/dohflow-site; do
     gh pr list --repo "$r" --label merge-ready
   done
   ```
5. A merge never closes a bead by itself (rule 4 of `AGENTS.md` section 16).
6. **The `Review gate` check makes the label load-bearing** (`personal-cfo-md8h2.23`, owner
   decision `personal-cfo-915.20`; `.github/workflows/review-gate.yml`,
   `scripts/review-gate.sh`). On a pull request it passes only while the label is on, and
   never on a `synchronize` (a new commit): a reviewer must re-apply the label to the
   exact head they reviewed, and then it passes. In the merge queue each entry is gated on
   its own and gates only the pull request named in its
   `gh-readonly-queue/<base>/pr-<N>-<sha>` ref (the `<sha>` there is the entry's base): that
   pull request must carry the label **and** its current head must **equal the SHA in the
   newest `<!-- review-verdict: PASS <full-sha> -->` marker** in the reviewer's comments, with
   no later marker for another verdict (the queue squash-merges, so ancestry cannot bind the
   head). **Every verdict comment ends with that hidden marker.** The gate fails closed (an
   unreadable ref, a lookup error, no marker, a malformed marker, a SHA mismatch, a missing
   label) and uses only the read-only token. **It is a guardrail against mistakes, not
   malice**: labels are not permission-restricted on GitHub, any commenter can write a marker,
   and a pull request can edit the workflow (ADR 0071). **Limitations:** the head binding
   relies on GitHub dequeuing an entry when the pull request gets a new commit plus the label
   removal, and removing the label after a queue entry's run has passed does not eject the
   entry; only a new commit does. The check is added to the `main` ruleset by
   `00-overseer` once it has run green on a real pull request and a merge-group run (it is
   not required before that, or every open pull request would stall); its job name,
   `Review gate`, must stay stable.

### Red-main fast path (owner decision `personal-cfo-915.15`, option D)

When `main` itself is red, a pull request can fail a required check through no
fault of its own, and waiting for `main` to be fixed blocks unrelated work. The
standing rule:

- A pull request whose **only** failing required checks are `main`'s current,
  already-tracked failures (a bead exists for each), and which has a reviewer
  `PASS` that states, in the verdict, **"fails only on main's known red `<check>`
  (bead `<id>`)"**, **may be admin-merged by the owner without a fresh decision**.
  The Admin bypass of the `main` ruleset (ADR 0071) is the mechanism, and the
  `PASS` comment is the artifact the merge cites.
  On `dohflow/dohflow`, where the merge queue is live, "admin-merged" means the owner
  **admin-bypasses the queue** (merges the pull request directly with the Admin role,
  ADR 0071) instead of queueing it, since a queued run would fail on `main`'s red
  check; the verdict line, the three things the reviewer establishes below, and the
  exclusions are unchanged. In a repository without a queue it is an ordinary admin
  merge.
- `05-decisions` still lists such a pull request at the top of the ledger as
  merge-ready, with the named check and bead beside it.
- The reviewer names the check **and the bead** every time, and establishes
  three things before writing the line:
  1. **The failure is `main`'s own.** A pull request's CI tests
     `refs/pull/N/merge`, a merge commit that sits on `main`'s tip *at the time of
     that run*, not on the pull request's base. Compare against the **first parent
     of the failing run's merge commit** (the `main` commit the run actually
     merged onto), and confirm `main` is **still red there** in the same check,
     the same way. A failure the reviewer cannot match to a tracked red on `main`
     is a `CHANGES_REQUIRED`, not a fast-path `PASS`.
  2. **Nothing was masked.** A step that fails early skips the later steps of the
     same job, so a known-red step can hide a real problem in the pull request
     (for example, a failing `cargo audit` step skips `cargo deny`, `pnpm audit`
     and the frontend license scan that follow it). The reviewer accounts for
     **every later step** of each failing job: it ran and passed, or the reviewer
     ran it locally and says so, or it provably cannot differ from `main` (for
     example the lockfiles are identical to `main`'s). The verdict **names any step
     that could not be run**.
  3. **No exclusion applies** (below).

**Two exclusions, with no exceptions:**

1. **Never for a pull request that touches the failing area itself.** If the
   change is in the crate, test, workflow or file that is red on `main`, its
   failure is not provably `main`'s, so it waits for a green run. For an audit
   or other CI failure the failing area includes the **workflow step and the
   scripts it runs, the lockfiles, and the audit configuration** (`deny.toml`,
   audit allowances).
2. **Never when `main`'s red is a security advisory and the pull request changes
   manifests or lockfiles** (owner decision 2026-10-21). A pull request that adds,
   changes or bumps a dependency (any `Cargo.toml`, `Cargo.lock`, `package.json`
   or lockfile change) does not ride on a red audit. **A code-only pull request**
   (including one in a crate that depends on the flagged crate) **may** use the
   fast path, **but only if the reviewer's `PASS` explicitly confirms that the
   pull request does not start using the advisory's affected API.** If the
   reviewer cannot confirm that, the verdict is `CHANGES_REQUIRED`. To make the
   guard checkable:
   - **The affected API** is the advisory's listed affected functions; if the
     advisory lists none, it is **any use of the affected crate**.
   - **"Starts using"** includes newly reaching it **through a wrapper crate**: for
     example a new TLS client or connection for a TLS advisory counts, even though
     the pull request never names the flagged crate.
   - **The verdict records which advisory and which API were checked** (the
     advisory ID and the functions or crate), so the owner can see what was
     confirmed.

The rule does not relax anything else: every other required check must be green,
a new commit voids the `PASS`, and the owner still merges (rule 2 of `AGENTS.md`
section 16).

## What the guardrails do not do

Stated plainly so nobody mistakes the pilot for containment:

- `Edit` deny rules cover Claude's built-in file tools, the file commands Claude
  Code recognizes in Bash (`cat`, `head`, `tail`, `sed`), and shell redirection
  targets. **They do not cover arbitrary subprocesses** — a Python or Node
  script that opens a file itself is unaffected.
- The reviewer and escalation roles run the project's own test suites
  (`cargo test`, `pnpm test`). Those execute arbitrary project code with full
  write access. A "read-only" role is read-only with respect to *the agent's own
  edits*, not with respect to everything that happens in its worktree.
- The pre-push guard is local to this machine, and `--no-verify` bypasses it.
  GitHub-side branch protection is unavailable on this plan.
- OS-level sandboxing would be needed for a real filesystem boundary. That is
  deliberately **out of scope** for this pilot.

Agents must not use Python, Node, shell redirection, or any other indirect
mechanism to do something their role's permission profile denies. The profile
expresses the intent; routing around it is a process violation even where it is
technically possible.

## Usage and hardware constraints

Since 2026-10-11, the working and build machine is a Mac Mini (Apple M5 Pro,
15 cores: 5 performance + 10 efficiency, 64 GB). It replaced an 8 GB M3 MacBook,
whose one-build-at-a-time limit came from its memory. A clean aarch64 release
build of the desktop app takes about a minute on the Mac Mini.

**One heavy local build at a time, across all DohFlow work** (owner decision
`personal-cfo-0rein.17`, 2026-12-18; from 2026-10-11 until then the limit was two
cargo-heavy jobs). Heavy means `cargo test --workspace`, the desktop `cargo test`,
`cargo clippy` over a full graph, a Tauri or release build (an iOS or Simulator
build included), or any other job that compiles a full Rust graph, together with
every process it starts. Each one already uses every core and writes gigabytes of
build output, and a full disk blocks builds and releases ("Build-machine
hygiene"). Frontend builds and tests are not heavy. Hosted CI is not local and
does not count. Planning, design, reading for a review and other read-only or
light work run alongside a heavy build, as long as each change has its own
worktree and no two edit the same files.

**Admission.** Before a heavy build starts, the session that owns the change
records on its task:

1. the volume the build writes to;
2. the free space on that volume, measured then with `df -k`: what is free, not
   the size of the disk;
3. the measured peak of a comparable build: the most space the same kind of
   build was observed to take on that volume while it ran on this machine, with
   the date and where it was recorded. An estimate is not a measurement, and
   neither is a reading taken only after a build has ended;
4. the reserve that must stay free beyond that peak, as a number with its reason;
5. that no other heavy build is admitted or running: no other task carries an
   admission that has not reported its end, and no cargo, rustc or xcodebuild
   process is running that this session did not start;
6. the owning session (one, named) and the worktree.

The build is admitted only when the free space is at least the peak plus the
reserve and item 5 holds. If the volume has less than 15% free, or the peak would
take it below 15% (the line the hygiene report flags), the record also needs the
owner's approval before the build starts. The session repeats items 2 and 5
immediately before starting, because free space on this machine moves by
gigabytes with no build running. If any input is unknown, out of date or not
enough, the build does not start: the task is held and says which input failed. A
kind of build with no measured comparison is held until the owner approves a
first measured run.

A build that writes to more than one volume records items 1 to 4 for each of
them, and the test above applies to each. The reserve covers what the readings
behind the peak could have missed, as well as the machine's drift, so its
reason says how that peak was observed. A comparison whose peak was not
observed while the build ran, or was read too seldom to support a reserve, is
not a measured comparison: a build that relies on it is held like one that has
none.

Nothing reserves the slot mechanically. The record and the check at the start
are the whole protection, so the routing role (`00-overseer`) admits heavy builds
one at a time and does not release a second task that needs one while the first
has not reported its end. When the build ends, its session says so on the task
and records the peak it observed on each volume the build wrote to: the free
space at the start, the lowest free space it read while the build ran (`df -k`
on that volume), and how often it read. That observed peak is the measured
comparison for the next build of that kind. The free space after the build and
the size of its build output are recorded too, as context only: a build can
take more space while it runs than it leaves behind, so they are not evidence
of a peak. A record with no observed peak, or with too few readings to support
a reserve, leaves that kind of build without a measured comparison. If a
session stops without reporting, the routing role records the end once it has
checked that the task's run is over and no such process remains.

The desktop suite has one known parallel-test race
(`connector_spans_carry_the_adapter_and_never_the_token`, `personal-cfo-56w.5`),
which the 15-core machine loses every time. Until that lands, confirm a lone
failure with `--test connector_ipc -- --test-threads=1` before treating it as
real.

Planning and review draw Fable from the shared Max allowance, deliberately, so
the pilot can measure it. **If Claude Code indicates a request needs separate
usage credits rather than the included allowance, stop and tell the user.** Do
not enable credits, API billing, top-ups, or another paid inference route.

## Build-machine hygiene

On 2026-10-19 the Mac Mini (460 GiB) reached 98% full. The causes were a Rust
`target/` directory in every worktree (the largest were around 50, 36 and 32 GiB),
about 54 GiB of session scratch builds under `/private/tmp/claude-<uid>`, and
Time Machine local snapshots that kept deleted build output alive, so that
`cargo clean` freed roughly 139 GiB while free space barely moved until the
snapshots thinned. A full disk blocks builds and releases. The rules below keep
that from building up again (`personal-cfo-0rein.6`, owner request 2026-10-19).

**Decisions.**

- **Each worktree keeps its own `target/`.** Cargo fingerprints include absolute
  source paths, so a shared `CARGO_TARGET_DIR` across worktrees would share
  little and add lock contention.
- **`sccache` is not adopted.** It is a new dependency, and a possible later owner
  decision, not part of this change.
- **Nothing here deletes a branch, an unregistered copy or a scratch directory
  on its own, and `--clean` without `--scratch` removes no worktree.** Those stay
  explicit actions (`AGENTS.md` section 1). The two scratch tiers below are the
  only addition (`personal-cfo-0rein.12`).

**Where a worktree lives: the nightly `/private/tmp` cleaner
(`personal-cfo-0rein.16`, owner decision 2026-11-15).** macOS runs
`/usr/libexec/tmp_cleaner` (`com.apple.tmp_cleaner`) every night at 00:00. On
2026-11-15 it removed the `.git` link and older files from long-lived scratch
worktrees under `/private/tmp` and left the directories behind: eight
registrations became prunable across three lanes. A partly emptied tree is more
dangerous than a missing one, because a gate can run over it with test files
gone and still pass. So:

- **`/private/tmp` is good for the day.** A scratch worktree there is valid only
  for the day it was created. Anything that must outlive the day (a per-bead or
  probe worktree a lane keeps across days, a review worktree held for a re-review)
  goes in the **named scratch root `$HOME/dohflow-scratch/`**, laid out `<lane>/<purpose>/<worktree>`
  (for example `~/dohflow-scratch/02c/m3d-runbook/platform`). Create it with
  `git worktree add`, and name it with `--scratch-root` if it lives elsewhere.
  macOS does not clear it. Nothing in it is a standing role worktree: it is
  scratch, under the same two tiers below. **Why this path:** the cleaner only
  empties `/private/tmp`, so a directory under the home folder survives it; it is
  outside every repository, so a scratch worktree is never nested in another
  checkout (which would confuse git's own worktree lookup and the report's
  checkout detection); and it is outside `Documents/.../06 Programs`, where the
  standing role checkouts live, so nothing there is mistaken for one.
- **A gate counts only in a tree known to be whole.** A gate, build, mutant or
  test run counts only in a checkout created that day or verified whole that day.
  Before running gates in a scratch worktree older than today, run
  `scripts/dev-hygiene.sh --verify-tree <path>` (below). If it exits non-zero,
  recreate the worktree from the PR head and run the gates there. A run that
  crossed midnight in a `/private/tmp` tree is not evidence: rerun it in a
  tree that passes the check.
- **Reviewers recreate a `/private/tmp` review worktree per review**, and again
  for any re-review that crosses midnight. **Standing role worktrees outside
  `/tmp` are reused** (planning clarification, 2026-11-15): before each review,
  `git status --short` must be empty, then the exact PR head is checked out and
  `HEAD` is confirmed against it. A dirty tree stops the review and is reported.
- **Nothing is pruned or deleted on account of this.** `git worktree prune` and
  `git worktree remove` of a gutted tree stay the owner's call; the report only
  flags them.

**The tool.** `scripts/dev-hygiene.sh` is read-only by default.

- `scripts/dev-hygiene.sh` (or `--report`, with `--json` for machine output) lists,
  for every registered worktree: the size of **each** cargo target directory
  (the root workspace and `apps/desktop/src-tauri`, and any other) and their
  total, last activity, branch,
  whether the branch is merged into `origin/main` or its remote branch is gone,
  uncommitted changes, commits that exist on no remote, and whether a
  cargo/rustc process is running in it. It marks every registration git calls
  **prunable** (as "PRUNABLE and GUTTED" when the directory remains but its `.git`
  link is gone, and as "directory is gone" when the directory is gone) and every
  checkout with tracked files deleted as **GUTTED**, with the count. It flags every worktree whose targets
  together pass the **cap** (`--target-cap-gib N`, default 16 GiB; see the cap
  paragraph below). It also reports the free disk space and flags free space under
  15%; on macOS, the number of Time Machine local snapshots, with a warning when
  snapshots exist and free space is under 15% that freed space may not return
  until the owner thins them (it only lists them, read-only); and the session
  scratch directory per session folder (below).
- The scratch report. Two roots are reported. Scratch under `/tmp` lives at
  `/private/tmp/claude-<uid>/<project slug>/<session uuid>/`, one slug per lane
  checkout; the **named root outside `/tmp`** (`--scratch-root`, default
  `$HOME/dohflow-scratch`) lives at `<lane>/<purpose>/` and is all DohFlow, so
  every folder in it is a session. Both are scanned, listed and cleaned under the
  same conditions, and each has its own line and section in the report (`--json`
  adds `scratch.named_root` and a `root` on every session). For every session folder under a DohFlow slug the report shows the
  slug, the session uuid, its size, its last activity, and whether a
  cargo/rustc process is running in it. Inside each it lists the git checkouts
  (registered with `git worktree list`, or unregistered: a clone, a copy, a
  stale `.git` file) with branch or HEAD, uncommitted changes and unpushed
  commits, and the cargo `target/` directories with their sizes and owning
  checkout. Each checkout and target is tied to its pull request through `gh`
  (by branch, or by commit SHA for a detached HEAD) and shown as merged, closed,
  open or unknown. A squash merge counts as merged through the PR, never through
  ancestry; with no `gh`, no network or no PR the state is **unknown, and
  unknown is never treated as merged**. The report flags a session folder over
  20 GiB, flags the scratch total when free space is under 15%, and names the
  candidates `--clean --scratch` would act on. Other projects' folders under the
  scratch root appear as a size and are never opened. It is read-only, and costs
  one `du` walk per session folder plus the `git` and `gh` calls per checkout
  (`--no-pr` skips `gh`).
- The project checkouts report (`personal-cfo-0rein.15`, report only). The report
  also lists the DohFlow checkouts that sit beside the repository: each directory
  directly inside the projects root (`--projects-root DIR`; the default is the
  parent directory of the repository's main worktree, the folder that holds the
  standing role checkouts) that is named `dohflow` or `dohflow-<something>`, is the
  top of a git checkout, and has an `origin` at `github.com/dohflow/`. All three
  must hold. A directory with that name that fails a check is listed by name with
  the reason, and every other directory is only counted; neither is opened or
  measured. For each verified checkout the report shows the origin repository,
  the branch or HEAD, uncommitted changes, commits that exist on no remote,
  whether a cargo/rustc process is running in it, and each cargo-shaped `target/`
  directory with its size: those with `CACHEDIR.TAG`, and those without it that
  hold `.rustc_info.json`, marked as untagged. A checkout nested inside one (a
  submodule, a worktree) is counted and not opened, as far down as this section
  walks (four levels): the section reads nothing inside it, and its `git status`
  call leaves out that directory and every submodule entry of the checkout. The
  uncommitted changes shown are therefore those of the checkout's own files.
  Where something left out could hide a change and the own files show none, the
  row does not say `clean`; it says
  `no own changes; nested checkouts not compared` (`dirty` is `null` in `--json`).
  A nested checkout that its parent ignores and tracks nothing in hides nothing,
  because `git status` never looks at it. The worktree and scratch reports above
  keep their plain `git status`; this rule does not cover them. The section ends
  with one total in which each physical target directory is counted once across
  the registered worktrees, both scratch roots and the project checkouts
  (`--json`: `projects` and `cargo_targets_unique`). **It is a size list and
  nothing more.** A size there is not space a clean would return, and nothing
  there is marked eligible, safe or over a cap. `--clean`, `--clean --scratch`
  and `--cap-check` never use the projects root or this list, and never treat an
  untagged directory as a cargo target, so what they and the role rules below
  allow is exactly what they allowed before. It costs one `du` per target
  directory not already measured and a few `git` calls per checkout, and makes
  no `gh` call.
- `scripts/dev-hygiene.sh --clean [--idle-days N] [--yes]` shows its plan and asks
  for confirmation (`--yes` skips the question). It does exactly two things:
  `cargo clean` in worktrees idle for at least N days (default 3) that have no
  uncommitted changes, no unpushed commits and no running cargo process; and
  `git worktree prune` for registrations whose directory is already gone, and
  only when **every** prunable registration's directory is gone: if any prunable
  registration still has a directory (a gutted tree), the prune is skipped
  entirely, the plan prints "prune skipped: N gutted registration(s) still have a
  directory; pruning them is the owner's call" with the list, and the check is
  repeated after the prompt. It never removes a worktree directory, a branch or a scratch directory, never runs
  `rm`, never touches a dirty or unpushed worktree, and never touches the
  worktree it is run from. `scripts/tests/dev-hygiene.test.sh` covers those
  refusals.
- `scripts/dev-hygiene.sh --clean --scratch [--idle-days N] [--yes]` (**Tier 2**)
  adds, for the scratch session folders (under `/tmp` and under the named root
  alike): `cargo clean` on a scratch cargo target
  directory, and a plain `git worktree remove` (never `--force`) of a clean
  *registered* scratch worktree whose only ignored entries are `target/` and
  `node_modules/`. It acts only when the worktree's pull request is **merged or
  closed** (never unknown, and never open), the whole session folder has been idle
  for at least N days (default 3), no cargo/rustc process runs in it, and nothing
  is uncommitted or on no remote. It never runs `rm`, never removes a branch,
  never touches an unregistered copy, another project's folder, or the folder (or
  repository) it is run from, and a target that belongs to no checkout is never
  cleaned, because no pull request ties it to finished work. The plan,
  confirmation, `--yes` and re-inspection after the prompt work as for `--clean`;
  the re-inspection also re-asks `gh`.
- `scripts/dev-hygiene.sh --verify-tree <path>` is read-only and looks only at the
  directory it is given. Run it before a quality gate in any scratch worktree older
  than today. It exits **0** when the path is the top of a checkout whose
  `git status` works and shows no tracked file deleted (a staged deletion is a
  deliberate change, not damage), and **1**, with a plain message and the first
  deleted files, when the directory is gone, has no working `.git` (missing, or a
  link to an entry that no longer exists), is not the top of a checkout, or has
  tracked files deleted. It changes nothing, runs no cargo, and needs no
  repository or network. Usage errors exit 64.
- `scripts/dev-hygiene.sh --cap-check [--target-cap-gib N]` is read-only and
  looks only at the worktree it is run from: each cargo target directory with its
  size, the total against the cap, and whether a cargo/rustc process works in it.
  Exit status **0** under the cap, **1** over the cap and quiet, **2** over the cap
  with a build running (or one that could not be ruled out); usage errors exit
  64. It never cleans anything, and `--clean` still never touches the worktree it
  is run from.
- "Last activity" is an approximation (git index and reflog, and the newest
  entries in the cargo target directory). The worst result of a wrong guess is a
  rebuild, never lost work.

**The cap.** Nothing bounded an active lane's `target/`: `--clean` acts only on
worktrees idle for three days or more. On 2026-11-05 the build machine fell to
12.6 GiB free (2.7%), the third disk incident after `personal-cfo-0rein.6` and
`personal-cfo-0rein.12`, with lane caches of 73.8 GiB, 65.6 GiB (two workspaces)
and 22.6 GiB. The cap is **16 GiB per worktree, every workspace counted
together**. It comes from a measured clean quality-gate build of both workspaces
(`personal-cfo-0rein.13`, 2026-11-05, on the build machine, `du -sk` of each
target): root `cargo clippy --workspace --all-targets -- -D warnings` and
`cargo test --workspace` left 4.98 GiB, and the desktop crate's `cargo clippy
--all-targets -- -D warnings` and `cargo test` left 5.96 GiB, 10.94 GiB in all;
10.94 GiB times 1.5 is 16.4 GiB, rounded to 16. It leaves room for one gate build
plus the incremental and feature builds a lane does in a day; a lane over it has
accumulated stale build output, which a rebuild brings back in minutes. The
measurement did not include the CI-only MSRV, iOS and wasm builds. It is a
default, not a fact of the machine: pass `--target-cap-gib N` to change it, and
change the default in the script and here together.

**Clean up as you go** (owner ruling, 2026-12-30: "we need to setup a system in
place when working on DohFlow to always clean up after ourselves as we move from
one thing to another so we don't end up with stray rust builds, cargos, etc. that
clog up our space"). These two rules apply to every role, in addition to the
rules per role below.

- **The card that builds cleans up.** A task (card) that builds runs `cargo clean`
  on the Rust target folders it built, and deletes a Simulator device it created
  once the evidence from it is saved. It does both before completing, and only once
  review no longer needs them. An output that is needed later is first copied to a
  durable folder, outside any target folder, task workspace and `/private/tmp`.
- **An operations run sweeps what is left.** It cleans Rust target output only: in
  the workspace of a finished card at once, and in any other DohFlow target folder
  after 24 hours idle. It never cleans while a build is running.

On the Rust side the ruling allows `cargo clean` and nothing else: no `rm`, and
nothing that touches source, branches, demo folders, backups or snapshots, or
removes a worktree. It widens none of the other permissions in this section or in
`AGENTS.md` section 1, and it changes nothing in what `scripts/dev-hygiene.sh`
does.

**Rules per role.**

- **Everyone, before a gate.** In any scratch worktree older than today (all of
  `/private/tmp`, and the named root once a day has passed), run
  `scripts/dev-hygiene.sh --verify-tree <path>` first, and run the gates only if
  it exits 0. A tree it refuses is recreated from the PR head, never
  repaired in place and never pruned by an agent.

- **Everyone, at closeout** (owner requirement, 2026-12-18,
  `personal-cfo-0rein.17`). Retiring a worktree is a required step of finishing
  the work that used it, not a periodic sweep. Before a session reports its work
  finished, it lists every worktree it used, the cargo target directories it
  generated there and its local branch. For each one it either retires it under
  the rules below, or records why it cannot yet and the next point at which it
  is checked again (for example "pull request open: check again when it merges
  or closes"); an item left open stays open on the task for the routing role to
  bring back then. **This step adds no permission.** Build output follows "Clean
  up as you go" above, which does not wait for a merge. Otherwise, what may be
  cleaned is only what the rules below and the two tiers already allow: your own,
  clean and pushed, with its pull request in the state that rule requires (merged for a
  per-bead worktree and its local branch; merged or closed for scratch), shown
  by the live pull request and remote ref at that moment and never by memory or
  a branch name; ignored files checked first (`git status --short --ignored`);
  no cargo/rustc process running in it; and nobody else's. After a merge, an
  eligible per-bead worktree and its local branch are retired, not kept by
  default. A long-lived shared checkout, the worktree of a pull request that is
  open or whose state is unknown, uncommitted or unpushed work, a branch on
  `origin`, a backup and a snapshot are never retired by this step. Cleanup that
  the rules give to another session or to the owner is reported to the routing
  role, not done. When free space is under 15%, the overseer still asks the
  owner before any `--clean`. The session records the free space before and
  after (`df -k` on the same volume); a difference within the machine's normal
  drift is not evidence that space returned.

- **Implementation.** Any probe worktree you made in session scratch gets the
  Tier 1 treatment below once its PR is merged or closed. After a PR merges,
  remove your own per-bead worktree and local branch once you have verified they
  are clean and pushed. First run
  `git status --short --ignored` in the worktree: `git worktree remove` deletes
  ignored files too, so confirm the only ignored entries are rebuildable output
  (`target/`, `node_modules/`) and nothing you still need. Then `git worktree
  remove <path>` (never `rm -rf`, never `--force`), then `git branch -d <branch>`.
  If `-d` refuses only because the PR was squash-merged, confirm the PR is
  merged and the branch tip is on `origin` (`git branch -r --contains <branch>`),
  and only then use `git branch -D`; otherwise stop and ask. This is the standing
  owner authorization for this one case, for the **local** branch only, and for
  nothing else in `AGENTS.md` section 1. Deleting the branch on `origin` is
  outside it and stays the owner's call. A long-lived lane worktree is not removed: after the merge, return it
  to a detached `origin/main` (`git switch --detach origin/main`).
  **Cap check (owner decision 2026-11-05, `personal-cfo-0rein.13`: "File with A").**
  At a quiet point (after a quality-gate run has finished, or after you push a
  checkpoint, and **never while cargo runs in your worktree**) run
  `scripts/dev-hygiene.sh --cap-check` from your lane worktree. On exit 1 (over the
  cap and quiet), run `cargo clean --manifest-path <dir>/Cargo.toml --target-dir
  <dir>/target` in **your own lane worktree's** target directories, the commands
  the check prints, and nothing else: never another worktree, never scratch beyond
  Tier 1, never `rm`. On exit 2 (busy), do not clean; check again after the build.
  Exit 0 needs nothing. This is the standing owner authorization for this one
  case and nothing else in `AGENTS.md` section 1.
- **Review and escalation.** Both run the project's test suites, so they fill
  `target/` too. Run `cargo clean` after each verdict on a large PR, or whenever
  your `target/` exceeds about 15 GiB. (The 2026-11-05 measurement above puts one
  full gate build of both workspaces at 10.94 GiB, below that line, so the number
  stands; the report's 16 GiB cap flags a worktree only past it.) **Tier 1:** once a PR you gave a verdict on
  is merged or closed, clean your own scratch for that PR: `cargo clean` in its
  target directories, and `git worktree remove <path>` (never `--force`)
  for a clean registered worktree. Check `git status --short --ignored` first, as
  above. Never remove a worktree of an open PR, and never another session's.
- **Overseer.** Run `scripts/dev-hygiene.sh --report` at session start and once a
  week. When free space is under 15%, **ask the owner before any `--clean`**.
- **Everyone.** Session scratch under `/private/tmp/claude-<uid>` and under the
  named root `$HOME/dohflow-scratch` is cleaned,
  apart from `cargo clean` under "Clean up as you go" above,
  only as the two tiers say: your own, per the role rules above (Tier 1), or by
  `--clean --scratch` under its conditions (Tier 2). **Removing an unregistered
  copy (`rm -r`) stays an explicit act, approved by the owner** (`AGENTS.md`
  section 1); nothing here covers it, and `--clean --scratch` never does it.
  Deleting a scratch directory as such, a branch, or anything in another project's
  folder is likewise the owner's call.

**Owner authorization for the scratch tiers.** On 2026-11-04 (`personal-cfo-0rein.12`),
asked whether to file scratch hygiene with a cleanup policy at one tier or both,
the owner answered: "File with both tiers". That is the standing authorization
for exactly these two things and nothing else in `AGENTS.md` section 1: Tier 1
(a session cleaning its own scratch after the verdict on a merged or closed PR, as
the role rules above say) and Tier 2 (`--clean --scratch` under the conditions
above). It is not an authorization to remove an unregistered copy, delete a branch,
or touch anything outside the scratch root. On 2026-11-15 the owner approved
`personal-cfo-0rein.16` ("Yes, file it", in planning's session), whose third
acceptance criterion extends Tier 2 to the named root `$HOME/dohflow-scratch`
under the same conditions: that root and nothing else. The earlier 2026-10-19 authorization
(a session's own clean, pushed per-bead worktree and local branch after its PR
merges) is unchanged. When free space is under 15% the overseer still asks the
owner before any `--clean`, `--clean --scratch` included; the report says so.

**Owner authorization for the cap rule.** On 2026-11-05 (`personal-cfo-0rein.13`),
asked whether to file the cap work with an implementation self-clean rule (A) or
report only (B), the owner answered: "File with A". That is the standing
authorization for exactly this: an implementation session runs
`scripts/dev-hygiene.sh --cap-check` at a quiet point and, on exit 1, runs
`cargo clean` in its own lane worktree's target directories (the Implementation
rule above), and nothing else in `AGENTS.md` section 1.

**Owner-side note: Time Machine local snapshots.** Deleting build output does not
return space at once if local Time Machine snapshots still hold it. These are
owner-run commands, never run by an agent:

```bash
tmutil listlocalsnapshots /
sudo tmutil thinlocalsnapshots / 50000000000 4
```

After the deletes of 2026-11-05, local snapshots held about 88 GiB until the
owner thinned them, which is why the report now counts them. The first lists the
snapshots. The second asks macOS to reclaim about 50 GB
(the second number is the byte target; the last is urgency, 1 to 4) and needs
administrator rights. Free space can take a few minutes to catch up.

## Bead access across worktrees

All worktrees share one embedded-Dolt bead database. Under this pilot's
one-owner-per-bead ownership — no simultaneous writes to the
same bead — that is the intended configuration, not a hazard. Observe how lock
contention is reported if it occurs, and record it here. Do not manufacture
concurrent writes against real bead data to test it.

## Git hooks across worktrees

`git config core.hooksPath scripts/git-hooks` is a **repository-level**
setting, not a per-worktree one (`extensions.worktreeConfig` is not enabled
here) — set it once, from any worktree, and every worktree of this repository
picks it up immediately from the shared `.git/config`. Because
`scripts/git-hooks/` is a tracked directory, it is present in every worktree's
checkout without any extra step, including a brand-new one created with
`git worktree add`. Set it once per **clone** (not per worktree) as part of
initial setup (`CONTRIBUTING.md`); `personal-cfo-r36ck` runs it for a fresh
clone's bootstrap.

The tracked pre-push hook (`scripts/git-hooks/pre-push`) invokes
`bd hooks run pre-push` **directly** — since `personal-cfo-bb96v`, it no
longer chains to a file under `.beads/hooks/` at all (the original
`personal-cfo-apesm` design did; that file-reference was the root cause of
`bb96v`, see below). If `bd` is not on PATH at all (the public clone, or a
machine without it installed), the direct invocation is a silent no-op —
the branch-protection guard above it still runs regardless. See
`scripts/git-hooks/pre-push` for the full rationale.

**The mirror-backup call is different**: `scripts/backup-beads.sh` resolves
`.beads/` next to *its own* file path, i.e. relative to whichever worktree is
running it — not via `--git-common-dir`. A linked worktree with no `.beads/`
of its own (this repository's `../personal-cfo-review`, for example) has
always had the backup effectively unavailable there; the only change from
this bead is that it is now a **silent** no-op in that case rather than a
warning, matching the mirror-backup call's "silent when the script or
database is absent" contract. The backup only ever actually runs from a
worktree that has `.beads/` — normally the main one.

**There is no need to ever run `bd hooks install --beads` on this repo** —
the tracked hooks above already invoke `bd hooks run <name>` directly, so
its generated `.beads/hooks/*` files would be redundant. If it's run
anyway, it resets `core.hooksPath` to the **absolute** `.beads/hooks`
(verified against bd 1.2.2, no warning); just re-run
`git config core.hooksPath scripts/git-hooks` and nothing else needs
fixing or deleting.

**Historical note (`personal-cfo-bb96v`, fixed 2026-09-09):** before the
direct-invocation fix above, the tracked hooks chained to a file at
`.beads/hooks/`, resolved via `git rev-parse --git-common-dir`. Running
`bd hooks install --beads` copied that file's content into its own
generated output ahead of its own managed section, making the chain
resolve to *itself* — the next push recursed infinitely, forking a new
process each level, **even after re-running `git config core.hooksPath
scripts/git-hooks`** (the corruption lived in the file's content, not the
config). Confirmed via reproduction: 5+ duplicate commits landed on the
production JSONL mirror in ~10 seconds before a watchdog killed the
process tree. That file-reference no longer exists anywhere in the tracked
hooks, so this failure mode cannot recur.

## Calibration log

Record per PR: planning revisions before ready; first-pass completion; repair
cycles; escalations and cause; reviewer findings by severity; defects found
after review; usage pressure; human interventions; steps that added overhead
without improving quality. Use these to simplify or strengthen the workflow.

### Entries

- **2026-10-18/19 — parallel lanes adopted** (`personal-cfo-915.9`, owner option
  b; recorded by `personal-cfo-0rein.5`). The one-implementation-agent pilot rule
  is replaced by durable lanes, each with its own implementation, escalation and
  review sessions. Watch: hotspot collisions between lanes; reviewer contention
  (the Sync engine lane wins ties); whether per-lane review keeps findings per
  PR where they were; whether the `merge-ready` label is ever stale or missing;
  and the cargo-heavy limit across lanes.
- **2026-12-18 — scheduling by capacity adopted** (`personal-cfo-0rein.17`, owner
  decision). It supersedes the lane model in the entry above
  (`personal-cfo-915.9`) and the disk gate for opening a fourth lane
  (`personal-cfo-0rein.14`); both stay as history. Standing lanes and disk
  budgets held for them are replaced by tasks admitted against measured free
  space, one heavy local build at a time, and worktree retirement becomes a
  required closeout step. Watch: whether the admission record is written before
  every heavy build; holds caused by a missing measured comparison; two heavy
  builds found running together (nothing prevents it mechanically); worktrees
  left unretired at closeout; and the free space at each admission.
