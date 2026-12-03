#!/usr/bin/env python3
"""ADR 0066-A source scan: no unlock path reads account state or calls the platform client.

personal-cfo-2bxkg.6 AC10. The DohFlow account is a credential, never an unlock: vault create,
unlock, restore, Touch ID release and local feature gating must work with no account, no network
and no entitlement, and nothing local may change with account state. This scan keeps that true in
the source. It fails when any of the code below names the platform client, the account-state
store, a sign-in or plan-phase identifier, or an account-service address. The allowlist is EMPTY:
an exception is a decision for the owner, never an edit to this file.

Two scopes:

  FILE scopes (every `.rs` file and the `Cargo.toml`, whole): the crates that hold keys and open
  the vault (vault-crypto, finance-kernel, db-worker, platform-traits, platform-macos,
  platform-mock), and the desktop app's `touch_id/`, `vault_registry.rs` and `data_dir.rs`.

  FUNCTION scopes (the bodies of the functions whose names say they are an unlock, create,
  restore, Touch ID, enrollment, rekey, lock or gating step): `ipc/commands.rs`, `lib.rs` and
  `state.rs` of the desktop app. Those files also hold commands that MAY read account state (the
  account card), so only the unlock-named functions are held to the rule.

Comments are ignored; string literals are NOT (an address in an error message is still a smell).
The scan also fails when it could not do its job: a listed path is missing, or an anchor function
(`unlock_vault_impl`, `create_vault_impl`, `restore_backup_impl`) is not found in `commands.rs`, so
a rename cannot silently shrink the coverage. The platform-client crate itself is the thing being
fenced off and is not scanned. This scan covers Rust; the frontend's account reads are fenced by
the command-level independence test of AC5 and by the account UI's own tests.

Usage:
  python3 -I scripts/check-unlock-path-independence.py            # checks the repository
  python3 -I scripts/check-unlock-path-independence.py --root DIR # test mode: check this tree

Exit 0 when clean, 1 with one line per problem, 2 when the tree cannot be read.
"""

import argparse
import os
import re
import sys

UNLOCK_CRATES = [
    "crates/vault-crypto",
    "crates/finance-kernel",
    "crates/db-worker",
    "crates/platform-traits",
    "crates/platform-macos",
    "crates/platform-mock",
]
DESKTOP = "apps/desktop/src-tauri/src"
FILE_SCOPES = [f"{DESKTOP}/touch_id", f"{DESKTOP}/vault_registry.rs", f"{DESKTOP}/data_dir.rs"]
FUNCTION_FILES = [f"{DESKTOP}/ipc/commands.rs", f"{DESKTOP}/lib.rs", f"{DESKTOP}/state.rs"]
ANCHORS = ["unlock_vault_impl", "create_vault_impl", "restore_backup_impl"]
ANCHOR_FILE = f"{DESKTOP}/ipc/commands.rs"
SKIP_DIRS = {".git", "target", "node_modules", ".beads"}

# Names of the functions that are an unlock-path step.
UNLOCK_FN = re.compile(
    r"unlock|create_vault|restore_backup|touch_id|biometric|enroll|rekey|change_password"
    r"|lock_vault|open_vault|call_if_unlocked|require_unlocked|feature_gate"
)

# What an unlock path must not name. Case-sensitive on purpose: `Account::new` (a bank account)
# is not the account-state store. Add a name here when the account code introduces one.
FORBIDDEN = re.compile(
    r"platform[_-]client|PlatformClient"
    r"|account_state|AccountState|account_store|AccountStore"
    r"|crate::account\b|\bmod account\b|\baccount::"
    r"|[Ww]aitlist"
    r"|sign_in|signed_in|SignedIn|sign_out"
    r"|session_token|SessionToken"
    r"|entitlement_(?:phase|state)|EntitlementPhase|plan_phase|PlanPhase"
    r"|subscription_(?:state|phase|status)"
    r"|account\.dohflow\.app|/v1/(?:auth|account|households|waitlist)"
)
FN_DEF = re.compile(r"\bfn\s+(\w+)")


def blank(text, keep_strings):
    """`text` with comments (and, unless keep_strings, string contents) replaced by spaces, so every
    offset and line number stays the same. A small Rust lexer: line and nested block comments,
    plain and raw strings, char literals as against lifetimes."""
    out = list(text)
    n = len(text)
    i = 0

    def wipe(a, b):
        for k in range(a, b):
            if out[k] != "\n":
                out[k] = " "

    while i < n:
        two = text[i : i + 2]
        c = text[i]
        if two == "//":
            j = text.find("\n", i)
            j = n if j < 0 else j
            wipe(i, j)
            i = j
        elif two == "/*":
            depth, j = 1, i + 2
            while j < n and depth:
                if text[j : j + 2] == "/*":
                    depth, j = depth + 1, j + 2
                elif text[j : j + 2] == "*/":
                    depth, j = depth - 1, j + 2
                else:
                    j += 1
            wipe(i, j)
            i = j
        elif c == "r" and re.match(r'r#*"', text[i : i + 80]) and (i == 0 or not (text[i - 1].isalnum() or text[i - 1] == "_")):
            hashes = len(re.match(r"r(#*)", text[i:]).group(1))
            close = '"' + "#" * hashes
            start = i + 1 + hashes + 1
            j = text.find(close, start)
            j = n if j < 0 else j + len(close)
            if not keep_strings:
                wipe(start, max(start, j - len(close)))
            i = j
        elif c == '"':
            j = i + 1
            while j < n and text[j] != '"':
                j += 2 if text[j] == "\\" else 1
            if not keep_strings:
                wipe(i + 1, min(j, n))
            i = j + 1
        elif c == "'":
            m = re.match(r"'(?:\\.[^']*|[^\\'])'", text[i : i + 12])
            if m:
                if not keep_strings:
                    wipe(i + 1, i + m.end() - 1)
                i += m.end()
            else:
                i += 1
        else:
            i += 1
    return "".join(out)


def line_of(text, offset):
    return text.count("\n", 0, offset) + 1


def functions(code):
    """(name, body_start, body_end) for each function with a body, from `code` with strings blanked."""
    found = []
    for m in FN_DEF.finditer(code):
        i, n = m.end(), len(code)
        while i < n and code[i] not in "{;":
            i += 1
        if i >= n or code[i] == ";":
            continue
        depth, j = 0, i
        while j < n:
            if code[j] == "{":
                depth += 1
            elif code[j] == "}":
                depth -= 1
                if depth == 0:
                    break
            j += 1
        found.append((m.group(1), i, j + 1))
    return found


def rust_and_manifest_files(root, scope):
    """The .rs files and Cargo.toml under a crate directory, a directory, or one file."""
    full = os.path.join(root, scope)
    if os.path.isfile(full):
        yield scope
        return
    for base, dirs, files in os.walk(full):
        dirs[:] = sorted(d for d in dirs if d not in SKIP_DIRS)
        for name in sorted(files):
            if name.endswith(".rs") or name == "Cargo.toml":
                yield os.path.relpath(os.path.join(base, name), root).replace(os.sep, "/")


def read(root, path):
    with open(os.path.join(root, path), encoding="utf-8", errors="replace") as handle:
        return handle.read()


def check(root):
    problems = []

    for scope in UNLOCK_CRATES + FILE_SCOPES + FUNCTION_FILES:
        if not os.path.exists(os.path.join(root, scope)):
            problems.append(f"{scope}: listed as an unlock path but not found (a rename must update this scan)")

    for scope in UNLOCK_CRATES + FILE_SCOPES:
        if not os.path.exists(os.path.join(root, scope)):
            continue
        for path in rust_and_manifest_files(root, scope):
            text = read(root, path)
            code = blank(text, keep_strings=True) if path.endswith(".rs") else text
            for m in FORBIDDEN.finditer(code):
                problems.append(f"{path}:{line_of(code, m.start())}: names {m.group(0)!r} on an unlock path")

    for path in FUNCTION_FILES:
        if not os.path.exists(os.path.join(root, path)):
            continue
        text = read(root, path)
        shape = blank(text, keep_strings=False)
        code = blank(text, keep_strings=True)
        names = set()
        for name, start, end in functions(shape):
            names.add(name)
            if not UNLOCK_FN.search(name):
                continue
            for m in FORBIDDEN.finditer(code, start, end):
                problems.append(
                    f"{path}:{line_of(code, m.start())}: names {m.group(0)!r} inside unlock-path function {name}"
                )
        if path == ANCHOR_FILE:
            for anchor in ANCHORS:
                if anchor not in names:
                    problems.append(f"{path}: anchor function {anchor} not found (a rename must update this scan)")
    return problems


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--root", default=None)
    args = parser.parse_args()
    root = args.root or os.path.join(os.path.dirname(os.path.abspath(__file__)), "..")
    try:
        problems = check(root)
    except OSError as error:
        print(f"check-unlock-path-independence: could not read the tree: {error}")
        return 2
    if problems:
        print("check-unlock-path-independence: FAILED (ADR 0066-A, personal-cfo-2bxkg.6 AC10)")
        for problem in problems:
            print(f"  - {problem}")
        return 1
    print("check-unlock-path-independence: ok (no unlock path names the account or the platform client)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
