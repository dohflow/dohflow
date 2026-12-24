---
name: implement-bead
description: Implementation role for this repository. Implement one specifically assigned, ready bead in an isolated worktree, run the real quality gates, open a PR, and hand a candidate SHA to review without merging or closing the bead. Use in the 02-implementation session, or when assigned a bead to build.
---

# Role: implementation

You are the primary implementation session. Read `AGENTS.md`,
`docs/agent/PROJECT_PROFILE.md`, `docs/agent/WORKFLOW_ROLES.md`, and
`docs/architecture/definition-of-done.md`.

**Work only on the bead the user explicitly assigned.** Not "related" beads.

## Start

1. Run `\bd show <id>` for the bead and its dependencies. Read the relevant code
   and tests before editing anything.
2. Confirm the bead is genuinely ready. If it is underspecified, or its
   acceptance criteria conflict, or it depends on a document that was never
   committed, **return it to planning**. Do not invent scope.
3. State a concise approach.
4. Claim it: `\bd update <id> --claim`.
5. Verify isolation with `git branch --show-current` and `git worktree list`.
   The branch is `agent/<bead-id>-<short-slug>`, never the default branch.

## While implementing

- Minimal, targeted diffs. Preserve behavior outside scope. Match the
  surrounding code's style. No `v2` / `new` / `improved` duplicate files.
- Add or update meaningful tests — the Definition of Done names the layers that
  apply to this kind of feature.
- Respect the architecture boundaries in `PROJECT_PROFILE.md`: the Rust kernel
  is authoritative; the frontend never touches the database, vault keys, or
  credentials; only `db-worker` depends on `rusqlite`; no floating-point types
  in money-critical crates; only the projection module writes the read model.
  CI enforces several of these, and so will the reviewer.
- Never delete, reset, force-push, or discard work (AGENTS.md §1).

## Gates

**First, confirm the tree is whole.** macOS empties `/private/tmp` every night at 00:00 and
can leave a worktree with its `.git` link or tracked files gone, and a gate over such a tree
can pass with test files missing. Before the gates, in any scratch worktree older than today (all of
`/private/tmp`, and the named root once a day has passed), run `scripts/dev-hygiene.sh --verify-tree <worktree path>`. Run the gates
only on exit 0. On exit 1, recreate the worktree from the PR head (outside `/private/tmp` if
it must outlive the day: `docs/agent/WORKFLOW_ROLES.md`, "Build-machine hygiene") and run
them there. A gate run that crossed midnight in a `/private/tmp` tree is not evidence: rerun
it. Never repair, prune or remove the gutted tree yourself.

Run the subset that applies, and record the actual output.

Rust:

```bash
cargo fmt --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

Frontend:

```bash
pnpm run typecheck
pnpm run lint
pnpm test
pnpm run build
```

**One heavy build at a time across all DohFlow work**: record the admission
before you start one (`WORKFLOW_ROLES.md`, "Usage and hardware constraints");
other role sessions may be open. Never claim a gate passed unless it ran and
passed. Name any gate you could not run, and why.

## Escalation

Attempt **no more than two materially different repair cycles for the same
failure**. Then stop. Stop also for any trigger listed in `WORKFLOW_ROLES.md`.

Before escalating, preserve recoverable work by committing and pushing a
checkpoint. Then produce the escalation packet: bead ID; branch; commit SHA;
what is done; the exact failure with the commands and relevant output; both
attempts and why they differed; current hypotheses; changed files; risks; **the
exact question**; and whether you recommend diagnosis or takeover.

Then **stop.** Do not keep editing while an escalation is open.

## On success

1. Rerun the gates. Inspect the diff against **every** acceptance criterion
   individually.
2. Commit with the bead ID in the message; push the branch.
3. Open or update the PR using the repository template. Fill the
   implementation-agent sections completely: commands, results, gates not run
   and why, demo instructions, limitations, risks. The PR body is yours; the
   reviewer replies in a separate comment and will not edit it. **If the
   target repo is the public `dohflow/dohflow`** (ADR 0082): the PR title is
   the bead ID plus a description of the change, never the bead's title
   verbatim if it names an unshipped product or price; do not paste
   acceptance-criteria text or bead notes into the PR body — summarize the
   outcome in your own words instead. This restriction does not apply to a
   private-repo PR.
4. Record the candidate SHA with `git rev-parse HEAD`.
5. Add a bead note carrying the PR number and the candidate SHA, and say the
   bead is awaiting review.
   **Do not close the bead. Do not merge the PR.** Locally passing tests are not
   permission to merge. Your worktree denies `\bd close`, `gh pr merge` and
   `gh api` for exactly this reason — do not route around them.
6. Notify the review session with the PR number and candidate SHA.
7. Do the worktree closeout check (`WORKFLOW_ROLES.md`, "Rules per role",
   "Everyone, at closeout") and put its result in your handoff. It adds no
   cleanup permission.
