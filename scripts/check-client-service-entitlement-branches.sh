#!/usr/bin/env bash
#
# ADR 0066-A decision 4: no subscription, plan or tier gating of client behavior outside the
# account code (personal-cfo-2bxkg.6, the slice that first makes plan state readable by the app).
#
# The local app does the same thing whether a subscription is active, lapsed or absent. This check
# keeps that true in the source: Rust and TypeScript outside the named account code may not use
# the language of gating a feature on a plan, a tier, a subscription or an entitlement. It is a
# VOCABULARY fence, the companion of scripts/check-unlock-path-independence.py (which fences the
# names of the account's own types and commands). It cannot see a gate spelled in words it does not
# know; the behavioral guard is the command-level independence test of AC5 (the app, with the
# account in every phase and the service unreachable, behaves identically).
#
# HOW IT READS. Every identifier and every run of prose is split into lower-case words (snake_case,
# kebab-case, camelCase and plain text alike), and adjacent words are matched against the phrases
# in GATING below. `isPro`, `is_pro` and "is pro" are the same phrase, and `isProduct` is not; a
# field or a path reads the same (`account.plan`, `Plan::Tier`, `account?.plan`, `account!.plan`,
# `state.subscription().status`, `account["plan"]`). A comment or a string that says it
# is a match too: the check fails closed.
#
# THE ALLOWLIST is the named account code and the client crate, nothing else (widening it is a
# planning sign-off, never an edit made to get a build through):
#   apps/desktop/src-tauri/src/account/        apps/desktop/src-tauri/src/ipc/account_commands.rs
#   apps/desktop/src/account/ (the account UI; it does not exist until its slice)
#   crates/platform-client/
# `apps/desktop/src/bindings.ts` is a generated declaration list and is skipped; the code that
# imports from it is scanned.
#
# DOMAIN-LANGUAGE FALSE POSITIVES (the ADR asks for explicit review). Words this app uses for money,
# not for plans, are NOT phrases: `grace_period_days` (a card's grace period), "Lapsed plan" (a
# scenario that has expired), a connector's provider plan, `basic_user` (HTTP basic auth),
# `is_paid` (a bill), `cash_tiers`, "the household plan" (the forecast's plan for the household),
# `subscription` alone (a bill that recurs), `entitlement` alone (a macOS keychain entitlement),
# `account tier` (the cash account tiers of the forecast) and "entitled to use" (the keychain's
# wording). The phrases below pair a plan word with a gating word. A
# new false positive is fixed by renaming in the domain code; the allowlist never grows for it.
#
# FAILS CLOSED when it could not do its job: a scanned root is missing.
#
# Usage:
#   scripts/check-client-service-entitlement-branches.sh                 # checks the repository
#   scripts/check-client-service-entitlement-branches.sh --root DIR      # test mode: check this tree
#   scripts/check-client-service-entitlement-branches.sh --list-phrases  # the vocabulary, one per line
# Exit 0 when clean, 1 with one line per problem, 2 when the tree cannot be read or on bad usage.
# The test pins the listed vocabulary, so a phrase added or dropped is a reviewed change.

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd -P)"
ROOT="$REPO_ROOT"
MODE=check
if [ "$#" -eq 1 ] && [ "$1" = "--list-phrases" ]; then
  MODE=list
elif [ "$#" -eq 2 ] && [ "$1" = "--root" ] && [ -n "$2" ]; then
  ROOT="$2"
elif [ "$#" -ne 0 ]; then
  echo "usage: $0 [--root DIR | --list-phrases]" >&2
  exit 2
fi

exec python3 -I - "$ROOT" "$MODE" <<'PY'
import os
import re
import sys

ROOT, MODE = sys.argv[1], sys.argv[2]

# Roots that must exist (a rename must not silently shrink the coverage), and roots read when present.
REQUIRED_ROOTS = ["apps/desktop/src", "apps/desktop/src-tauri/src", "crates"]
OPTIONAL_ROOTS = [
    "apps/desktop/src-tauri/tests",
    "apps/desktop/src-tauri/tools",
    "apps/desktop/src-tauri/build.rs",
]
ALLOWLIST = [
    "apps/desktop/src-tauri/src/account/",
    "apps/desktop/src-tauri/src/ipc/account_commands.rs",
    "apps/desktop/src/account/",
    "crates/platform-client/",
]
GENERATED = {"apps/desktop/src/bindings.ts"}
SKIP_DIRS = {".git", "target", "node_modules", "dist", ".beads"}
EXTENSIONS = (".rs", ".ts", ".tsx")

GATING = set()


def phrase(*parts):
    """Adds every combination of the alternatives (a string, or a tuple of strings) as one phrase."""
    combos = [()]
    for part in parts:
        options = part if isinstance(part, tuple) else (part,)
        combos = [c + (o,) for c in combos for o in options]
    GATING.update(combos)


phrase("paywall")
phrase("paywalled")
phrase("subscription", ("active", "status", "state", "phase", "tier", "plan", "required", "check", "gate", "lapsed", "expired"))
phrase(("has", "is", "needs", "require", "requires", "check", "gate", "active", "valid"), "subscription")
phrase("plan", ("tier", "status", "phase", "gate", "level", "check", "required", "active"))
phrase(("free", "pro", "premium"), ("plan", "tier", "only", "user", "feature"))
phrase(("user", "account"), "plan")
phrase("tier", ("gate", "check", "required", "limit"))
phrase(("is", "has", "needs", "requires"), ("pro", "premium"))
phrase("entitlement", ("check", "gate", "required", "active", "state", "phase", "status", "lapsed", "expired"))
phrase(("has", "is", "needs", "require", "requires", "check", "gate"), "entitlement")
phrase("comp", "grant")
phrase("grace", "ends")
phrase("retention", ("phase", "ends"))
phrase("erase", "at")
phrase("upgrade", ("required", "prompt"))
phrase("upgrade", "to", "pro")
# Added after 04c's review of the first version (#381): what a client would call a paid state.
phrase(("plan", "tier", "subscription"), ("pro", "premium", "free", "paid", "plus"))
phrase(("is", "has", "needs", "requires"), ("subscribed", "subscriber", "trial", "licensed", "license"))
phrase("entitlements", ("active", "check", "state", "status"))
phrase("trial", ("expired", "ends", "active", "user", "mode"))
phrase("license", ("check", "key", "valid", "required"))
phrase("paid", ("plan", "tier", "feature", "user", "only"))
phrase("user", "tier")

# What may sit between two adjacent words: nothing, `_`, `-`, one space, a path or field access
# (`.`, `::`, `?.`, `!.`), a call before a field (`().`, `()?.`) and a quoted key (`["`, `['`, and the
# bracket between two keys).
GAPS = ("", "_", "-", " ", ".", "::", "?.", "!.", "().", "()?.", '["', "['", '"]["', "']['", '"].', "'].")

CHUNK = re.compile(r"[A-Za-z0-9]+")
CAMEL = re.compile(r"[A-Z]+(?![a-z])|[A-Z]?[a-z]+|[0-9]+")
LONGEST = max(len(p) for p in GATING)


def words(line):
    """(word, start, end) for each lower-cased word of the line: `isPro_x` is is, pro, x."""
    found = []
    for chunk in CHUNK.finditer(line):
        for part in CAMEL.finditer(chunk.group()):
            found.append((part.group().lower(), chunk.start() + part.start(), chunk.start() + part.end()))
    return found


def gating_in(line):
    """The gating phrases the line contains: adjacent words (separated by nothing or one of GAPS)."""
    found = []
    ws = words(line)
    for i in range(len(ws)):
        run = [ws[i][0]]
        for j in range(i + 1, min(i + LONGEST, len(ws))):
            gap = line[ws[j - 1][2] : ws[j][1]]
            if gap not in GAPS:
                break
            run.append(ws[j][0])
        for n in range(1, len(run) + 1):
            if tuple(run[:n]) in GATING:
                found.append(" ".join(run[:n]))
    return sorted(set(found))


def allowed(path):
    return any(path == a or (a.endswith("/") and path.startswith(a)) for a in ALLOWLIST)


def source_files(scope):
    full = os.path.join(ROOT, scope)
    if os.path.isfile(full):
        yield scope
        return
    for base, dirs, names in os.walk(full):
        dirs[:] = sorted(d for d in dirs if d not in SKIP_DIRS)
        for name in sorted(names):
            if name.endswith(EXTENSIONS):
                yield os.path.relpath(os.path.join(base, name), ROOT).replace(os.sep, "/")


def main():
    if MODE == "list":
        for found in sorted(" ".join(p) for p in GATING):
            print(found)
        return 0
    problems = []
    missing = [r for r in REQUIRED_ROOTS if not os.path.exists(os.path.join(ROOT, r))]
    if missing:
        for r in missing:
            print(f"cannot read the tree: {r} is missing (the check would cover nothing there)", file=sys.stderr)
        return 2
    scopes = REQUIRED_ROOTS + [r for r in OPTIONAL_ROOTS if os.path.exists(os.path.join(ROOT, r))]
    seen = set()
    for scope in scopes:
        for path in source_files(scope):
            if path in seen or path in GENERATED or allowed(path):
                continue
            seen.add(path)
            try:
                with open(os.path.join(ROOT, path), encoding="utf-8", errors="replace") as handle:
                    lines = handle.read().splitlines()
            except OSError:
                print(f"cannot read {path}", file=sys.stderr)
                return 2
            for number, line in enumerate(lines, 1):
                for found in gating_in(line):
                    problems.append(
                        f"{path}:{number}: plan, tier, subscription or entitlement gating language ({found!r}) outside the account code (ADR 0066-A decision 4: the local app does the same thing on any plan)"
                    )
    for problem in problems:
        print(problem)
    return 1 if problems else 0


sys.exit(main())
PY
