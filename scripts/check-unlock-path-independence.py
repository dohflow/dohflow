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

THE BROAD TIER (planning's ruling of 2026-12-03 on 04c's review of #375, option A: fail closed). A
name-scoped scan misses an unlock path that reaches account code through a helper, an alias, a
re-export or another file, so the real guard is default-deny: EVERY Rust source of the desktop app
(`src`, `tests`, `tools`, `build.rs`), EVERY crate except `platform-client` itself, and every
TypeScript source of the desktop app is scanned, and a reference to the platform client, the
account-state or session types, the plan phase, the waitlist, an account-service address or the
desktop's `account` module path fails wherever it is, EXCEPT:

  - inside the NAMED ACCOUNT MODULES below (the only places account code may live; adding one is a
    planning sign-off, never a casual edit), or
  - a bare entry in the IPC command registration list (`collect_commands![ ... ]` in `lib.rs`: a
    path and a comma, no call and no field access), or
  - the one-line `mod account;` declaration in `lib.rs`.

Names that bank-account code also uses (`sign_in` for a connector's re-auth, `account::` inside the
ledger) are only held to the rule in the strict tier above and in the desktop's own sources, where
the account module is the only thing called `account`. `AppState` may not grow an `account...`
field: the account's state is managed beside it, inside a named module.

Comments are ignored; string literals are NOT (an address in an error message is still a smell).
The scan also fails when it could not do its job: a listed path is missing, or an anchor function
(`unlock_vault_impl`, `create_vault_impl`, `restore_backup_impl`) is not found in `commands.rs`, so
a rename cannot silently shrink the coverage. The platform-client crate itself is the thing being
fenced off and is not scanned. This scan covers Rust; the frontend's account reads are fenced by
the command-level independence test of AC5 and by the account UI's own tests.

This is a REFERENCE fence, not a data-flow analysis: it fails any code that names account state
where it must not, but it cannot see account data handed to an outside helper that then emits a fixed
event or calls a fixed command. AC5's runtime test (an unlock with no account command ever called)
is the behavioral guard for that, and no emitter allowlist is kept (planning's ruling on #380).

Usage:
  python3 -I scripts/check-unlock-path-independence.py            # checks the repository
  python3 -I scripts/check-unlock-path-independence.py --root DIR # test mode: check this tree

Exit 0 when clean, 1 with one line per problem, 2 when the tree cannot be read.
"""

import argparse
import os
import posixpath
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
SKIP_DIRS = {".git", "target", "node_modules", ".beads", "dist"}

# --- the broad tier -------------------------------------------------------------------------
DESKTOP_RUST_ROOTS = [f"{DESKTOP}", "apps/desktop/src-tauri/tests", "apps/desktop/src-tauri/tools", "apps/desktop/src-tauri/build.rs"]
CRATES_DIR = "crates"
FENCED_CRATE = "crates/platform-client"  # the thing being fenced off; it is not scanned
DESKTOP_TS = "apps/desktop/src"
GENERATED_TS = {"apps/desktop/src/bindings.ts"}  # a generated declaration list; its consumers are scanned
REGISTRATION_FILE = f"{DESKTOP}/lib.rs"
STATE_FILE = f"{DESKTOP}/state.rs"
# The named account modules: the only places account code may live. EMPTY of files today (slice d
# creates them); a new entry is a planning sign-off. A directory covers everything beneath it.
ACCOUNT_MODULES = [
    f"{DESKTOP}/account",
    f"{DESKTOP}/ipc/account_commands.rs",
    "apps/desktop/src/account",
]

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

# Broad tier, every Rust file and manifest: names no other code uses.
BROAD_FORBIDDEN = re.compile(
    r"platform[_-]client|PlatformClient"
    r"|account_state|AccountState|account_store|AccountStore"
    r"|session_token|SessionToken"
    r"|[Ww]aitlist"
    r"|entitlement_(?:phase|state)|EntitlementPhase|plan_phase|PlanPhase"
    r"|subscription_(?:state|phase|status)"
    r"|account\.dohflow\.app|/v1/(?:auth|account|households|waitlist)"
)
# Broad tier, the desktop's own Rust only: the `account` module path, however it is imported, and
# the account field of the managed state.
DESKTOP_FORBIDDEN = re.compile(
    r"\baccount_commands\b"
    r"|#\s*\[\s*macro_use\b"
    r"|#\s*\[\s*path\s*=\s*\"[^\"]*\baccount\b"
    r"|\binclude(?:_str|_bytes)?!\s*\([^)]*\baccount\b"
    r"|\bmod\s+account\b(?!_)"
    r"|\baccount\s*::"
    r"|\b(?:crate|super|self)\s*::\s*(?:\{[^}]*)?\baccount\b(?!_)"
    r"|\.account\s*(?:\(\s*\))?\s*\.\s*(?:lock|read|write|try_lock|load|plan_phase|phase|session)\b"
)
# The desktop's TypeScript: the same names in their JavaScript spellings.
TS_FORBIDDEN = re.compile(
    r"platform[_-]client|PlatformClient"
    r"|[Aa]ccountState|account_state|[Aa]ccountStore"
    r"|session_token|[Ss]essionToken"
    r"|[Ww]aitlist"
    r"|[Ee]ntitlementPhase|entitlement_phase|[Pp]lanPhase|plan_phase"
    r"|account\.dohflow\.app|/v1/(?:auth|account|households|waitlist)"
)
# A bare registration entry: a path and a comma on a line of its own.
REGISTRATION_TOKEN = re.compile(r"^\s*(?:[A-Za-z_]\w*::)*[A-Za-z_]\w*\s*,?\s*$")
TYPE_NAMES = re.compile(r"platform[_-]client|PlatformClient|AccountState|account_state|AccountStore|account_store")
# The one place each named module may be declared, as a bare one-line `mod NAME;`.
MOD_DECLS = {REGISTRATION_FILE: "account", f"{DESKTOP}/ipc/mod.rs": "account_commands"}
MOD_DECL = re.compile(r"^\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+(\w+)\s*;\s*$")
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
        elif c in "rbc" and re.match(r'[bc]?r#*"', text[i : i + 80]) and (i == 0 or not (text[i - 1].isalnum() or text[i - 1] == "_")):
            opener = re.match(r'[bc]?r(#*)"', text[i : i + 80])  # `r"`, `br"` and `cr"`, any number of `#`
            hashes = len(opener.group(1))
            close = '"' + "#" * hashes
            start = i + opener.end()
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


def blank_ts(text):
    """`text` with `//` and `/* */` comments replaced by spaces and strings kept, offsets unchanged.
    Single-quoted, double-quoted and template strings are skipped over, so a `//` inside a URL string
    is not mistaken for a comment."""
    out = list(text)
    n, i = len(text), 0
    while i < n:
        two = text[i : i + 2]
        c = text[i]
        if two == "//":
            j = text.find("\n", i)
            j = n if j < 0 else j
            for k in range(i, j):
                out[k] = " "
            i = j
        elif two == "/*":
            j = text.find("*/", i + 2)
            j = n if j < 0 else j + 2
            for k in range(i, j):
                if out[k] != "\n":
                    out[k] = " "
            i = j
        elif c in "\"'`":
            j = i + 1
            while j < n and text[j] != c:
                if text[j] == "\n" and c != "`":
                    break
                j += 2 if text[j] == "\\" else 1
            i = j + 1
        else:
            i += 1
    return "".join(out)


def under(path, scopes):
    return any(path == s or path.startswith(s.rstrip("/") + "/") for s in scopes)


def registration_spans(code):
    """(start, end) of each `collect_commands![ ... ]` or `collect_events![ ... ]` list in `code`."""
    spans = []
    for m in re.finditer(r"collect_(?:commands|events)!\s*\[", code):
        depth, j = 1, m.end()
        while j < len(code) and depth:
            depth += {"[": 1, "]": -1}.get(code[j], 0)
            j += 1
        spans.append((m.end(), j))
    return spans


def line_text(code, offset):
    a = code.rfind("\n", 0, offset) + 1
    b = code.find("\n", offset)
    return code[a : len(code) if b < 0 else b]


def struct_fields(code, struct):
    """(field_name, offset) for each field in the body of `struct NAME { ... }`, nested braces skipped."""
    found = []
    for m in re.finditer(r"\bstruct\s+" + struct + r"\b[^;{]*\{", code):
        depth, j, start = 1, m.end(), m.end()
        while j < len(code) and depth:
            depth += {"{": 1, "}": -1}.get(code[j], 0)
            j += 1
        for f in re.finditer(r"(?m)^\s*(?:pub(?:\([^)]*\))?\s+)?(\w+)\s*:(?!:)", code[start : j - 1]):
            found.append((f.group(1), start + f.start(1)))
    return found


def broad_files(root):
    """(path, kind) for every file the broad tier reads: kind is rust, manifest or ts."""
    seen = set()
    scopes = [(r, "desktop") for r in DESKTOP_RUST_ROOTS]
    crates = os.path.join(root, CRATES_DIR)
    if os.path.isdir(crates):
        scopes += [(f"{CRATES_DIR}/{d}", "crate") for d in sorted(os.listdir(crates)) if f"{CRATES_DIR}/{d}" != FENCED_CRATE]
    for scope, kind in scopes:
        if not os.path.exists(os.path.join(root, scope)):
            continue
        for path in rust_and_manifest_files(root, scope):
            if path not in seen:
                seen.add(path)
                yield path, ("manifest" if path.endswith("Cargo.toml") else "rust"), kind
    ts_root = os.path.join(root, DESKTOP_TS)
    if os.path.isdir(ts_root):
        for base, dirs, files in os.walk(ts_root):
            dirs[:] = sorted(d for d in dirs if d not in SKIP_DIRS)
            for name in sorted(files):
                if name.endswith((".ts", ".tsx")):
                    path = os.path.relpath(os.path.join(base, name), root).replace(os.sep, "/")
                    if path not in GENERATED_TS:
                        yield path, "ts", "desktop"


# What a named module DEFINES. A `type` alias is deliberately not here: `type Shared = AppState;` then
# `impl Shared { ... }` would add a method to AppState under another name.
TYPE_DEF = re.compile(r"\b(?:struct|enum|union|trait)\s+([A-Za-z_]\w*)")
# Macros are how a named module could hand unlock code a call with no name to scan for.
MACRO_IN_NAMED = re.compile(r"\bmacro_rules\b|#\s*\[\s*macro_(?:export|use)\b|\bmacro\s+\w+\s*[({]")
TS_SPECIFIER = re.compile(r"""(['"])(\.\.?(?:/[^'"\n]*)?|@/[^'"\n]*|src/[^'"\n]*)\1""")
TS_NAMED_DIRS = [m for m in ACCOUNT_MODULES if m.startswith(DESKTOP_TS + "/")]
# Files outside the named TypeScript directories that may import from them. EMPTY today: the account
# UI slice adds Settings here, with planning's sign-off.
TS_ACCOUNT_IMPORTERS = []


def strip_generics(text):
    """`text` without any `<...>` argument lists (nested ones included)."""
    out, depth = [], 0
    for c in text:
        if c == "<":
            depth += 1
        elif c == ">":
            depth = max(0, depth - 1)
        elif depth == 0:
            out.append(c)
    return "".join(out)


def impl_blocks(code):
    """(target_path, body_start, body_end) for each item-level `impl` in `code` (strings blanked or
    kept, comments blanked). `impl Trait` in an argument or return position is not an item and is
    skipped by looking at what precedes the keyword."""
    blocks = []
    for m in re.finditer(r"\bimpl\b", code):
        before = code[: m.start()].rstrip()
        if before and before[-1] not in ";{}]" and not re.search(r"\b(?:unsafe|default)$", before):
            continue
        i, n = m.end(), len(code)
        depth = 0
        while i < n and not (code[i] == "{" and depth == 0) and code[i] != ";":
            depth += {"<": 1, ">": -1}.get(code[i], 0) if code[i - 1] != "-" else 0
            i += 1
        if i >= n or code[i] == ";":
            continue
        head = re.split(r"\bwhere\b", code[m.end() : i])[0]
        target = re.split(r"\bfor\b", head)[-1]
        target = strip_generics(target).strip()
        target = re.sub(r"^(?:&\s*(?:'\w+\s*)?(?:mut\s+)?|dyn\s+|\*\s*(?:const|mut)\s+)+", "", target)
        d, j = 0, i
        while j < n:
            d += {"{": 1, "}": -1}.get(code[j], 0)
            if d == 0:
                break
            j += 1
        blocks.append((re.sub(r"\s+", "", target), i, j + 1))
    return blocks


def check_named_rust(files, report):
    """A named module may not add methods to a type it does not define: no `impl` of a shared type
    (AppState, the controller, the kernel) and no extension trait on one, because that is how
    `state.account()` would reach account state from an unlock path with no name to scan for."""
    codes = {path: blank(text, keep_strings=True) for path, text in files}
    local = {m.group(1) for code in codes.values() for m in TYPE_DEF.finditer(code)}
    for path, code in codes.items():
        for m in MACRO_IN_NAMED.finditer(code):
            report(path, line_of(code, m.start()), "a named account module may not define or export a macro (a macro reaches account code with no name to scan for)")
        for target, start, _ in impl_blocks(code):
            segments = [x for x in target.split("::") if x]
            pathed = len(segments) > 1 and segments[0] != "self"
            if pathed or not segments or segments[-1] not in local:
                report(path, line_of(code, start), f"impl on {target!r}, a type no named account module defines (a named module may not add methods to a shared type)")


def check_appstate_methods(path, code, report):
    """Outside the named modules, AppState has no method whose name starts with `account`."""
    for target, start, end in impl_blocks(code):
        if target.split("::")[-1] == "AppState":
            for m in re.finditer(r"\bfn\s+(account\w*)", code[start:end]):
                report(path, line_of(code, start + m.start()), f"AppState method {m.group(1)!r} (account state is managed inside a named account module)")


def check_ts_imports(path, code, report):
    """An import (or mock, or glob) that resolves into a named TypeScript directory fails from outside
    it; the bank-account `accounts/` folder is a different name and stays clean."""
    if path in TS_ACCOUNT_IMPORTERS:
        return
    for m in TS_SPECIFIER.finditer(code):
        spec = m.group(2)
        if spec.startswith("@/"):
            resolved = f"{DESKTOP_TS}/{spec[2:]}"
        elif spec.startswith("src/"):
            resolved = f"apps/desktop/{spec}"
        else:
            resolved = posixpath.join(posixpath.dirname(path), spec)
        resolved = posixpath.normpath(resolved)
        if any(resolved == d or resolved.startswith(d + "/") for d in TS_NAMED_DIRS):
            report(path, line_of(code, m.start()), f"imports {spec!r} from the named account directory (only a listed importer may)")


COMMAND_FN = re.compile(
    r"#\s*\[\s*(?:tauri\s*::\s*)?command\b[^\]]*\]"
    r"(?:\s*#\s*\[[^\]]*\])*"
    r"\s*(?:pub(?:\s*\([^)]*\))?\s+)?(?:async\s+)?fn\s+(\w+)"
)


def camel(name):
    """tauri-specta's generated spelling of a command: `account_card_get` -> `accountCardGet`."""
    first, *rest = name.split("_")
    return first + "".join(part[:1].upper() + part[1:] for part in rest)


def account_command_names(named_rust):
    """The snake_case names of the `#[tauri::command]` functions the named Rust modules define,
    derived from the source so a new account command is fenced the moment it is written."""
    names = set()
    for _path, text in named_rust:
        names.update(m.group(1) for m in COMMAND_FN.finditer(blank(text, keep_strings=True)))
    return sorted(names)


def check_ts_commands(path, code, names, report):
    """A TypeScript reference to an account command, by its generated name or its invoke name, fails
    outside the named directories and the importer list (a screen that gates on the account would
    otherwise make a local feature change with account state)."""
    if not names or path in TS_ACCOUNT_IMPORTERS:
        return
    pattern = re.compile(r"\b(?:" + "|".join(re.escape(x) for n in names for x in {camel(n), n}) + r")\b")
    for m in pattern.finditer(code):
        report(path, line_of(code, m.start()), f"references the account command {m.group(0)!r} outside the named account directories (only a listed importer may)")


# --- Tauri events emitted by the named modules ---------------------------------------------------
# A raw emit is `.emit("name", payload)`; the name is the first argument, or the second for `emit_to`
# (target first). A typed (tauri-specta) event is a type that derives `Event` and is emitted with the
# handle alone, so a call with one argument fewer than the raw form is a typed emit. Any other count
# cannot be read, so it fails closed. A path-form call (`Emitter::emit(&app, ..)`,
# `AppHandle::emit(&app, ..)`, `<AppHandle as Emitter>::emit(..)`, `Manager::emit(..)`) takes the
# receiver as its first argument, so every count and index shifts by one.
EMIT_CALL = re.compile(r"(?:(::)|\.)\s*(emit(?:_str)?(?:_to|_filter)?)\s*(?:::\s*<[^>]*>\s*)?\(")
EMIT_REFERENCE = re.compile(r"(?:::|\.)\s*emit(?:_str)?(?:_to|_filter)?\b(?!\s*(?:::\s*<[^>]*>\s*)?\()")
RAW_EMIT = {  # method -> (raw argument count, index of the event name, has a typed form)
    "emit": (2, 0, True),
    "emit_str": (2, 0, False),
    "emit_to": (3, 1, True),
    "emit_str_to": (3, 1, False),
    "emit_filter": (3, 0, True),
    "emit_str_filter": (3, 0, False),
}
ITEM = re.compile(r"(?:pub(?:\s*\([^)]*\))?\s+)?(struct|enum|union)\s+(r#)?(\w+)")
DERIVES_EVENT = re.compile(r"\bderive\s*\([^)]*\bEvent\b")
MANUAL_EVENT_IMPL = re.compile(r"\bimpl\b[^{;]*\bEvent\s+for\b")
RENAMED_EVENT_IMPORT = re.compile(r"\bEvent\s+as\s+\w+")
MANUAL_EVENT_TARGET = re.compile(r"\bimpl\b[^{;]*?\bEvent\s+for\s+&?\s*(?:\w+::)*(\w+)")
TYPE_ALIAS = re.compile(r"\btype\s+(\w+)\s*(?:<[^=;]*>)?\s*=\s*([^;]*);")
USE_STATEMENT = re.compile(r"\buse\b[^;]*;")
USE_RENAME = re.compile(r"\b(\w+)\s+as\s+(\w+)")
EXTERN_CRATE_RENAME = re.compile(r"\bextern\s+crate\b[^;]*\bas\s+(\w+)")
# The one file outside the named modules allowed to evaluate a script it is handed: 0hp6's WebView
# isolation probe, whose `eval_with_callback(js, ..)` takes the script from its own literal call sites.
# It exempts the eval rule only (every other rule still applies to the file), and only while lib.rs puts
# `#[cfg(debug_assertions)]` directly on `mod isolation_probe;`, so it is compiled out of release
# builds. A named account module may not name it (planning's ruling on #380, recorded on 2bxkg.6).
EVAL_EXEMPT = f"{DESKTOP}/isolation_probe.rs"
PROBE_MODULE = re.compile(r"\bisolation_probe\b")
PROBE_DEBUG_ONLY = re.compile(r"#\s*\[\s*cfg\s*\(\s*debug_assertions\s*\)\s*\]\s*(?:pub(?:\s*\([^)]*\))?\s+)?mod\s+isolation_probe\s*;")
EVAL_CALL = re.compile(r"(?:\.|::)\s*(?:eval\w*|\w*initialization_script\w*)\s*(?:::\s*<[^>]*>\s*)?\(")
EVENT_NAME_ATTR = re.compile(r'\bevent_name\s*=\s*"((?:[^"\\]|\\.)*)"')
STRING_LITERAL = re.compile(r'^"((?:[^"\\]|\\.)*)"$')


def split_arg_spans(code, start):
    """(begin, end) offsets of the top-level arguments of the call whose `(` is just before `start`,
    stripped and non-empty; strings are skipped so a comma inside one does not split."""
    spans, depth, begin, i, n = [], 1, start, start, len(code)

    def close(end):
        a, b = begin, end
        while a < b and code[a].isspace():
            a += 1
        while b > a and code[b - 1].isspace():
            b -= 1
        if a < b:
            spans.append((a, b))

    while i < n:
        c = code[i]
        if c == '"':
            j = i + 1
            while j < n and code[j] != '"':
                j += 2 if code[j] == "\\" else 1
            i = j + 1
            continue
        if c in "([{":
            depth += 1
        elif c in ")]}":
            depth -= 1
            if depth == 0:
                break
        if c == "," and depth == 1:
            close(i)
            begin = i + 1
        i += 1
    close(min(i, n))
    return spans


def split_args(code, start):
    """The top-level arguments of the call whose `(` is just before `start`, stripped."""
    return [code[a:b] for a, b in split_arg_spans(code, start)]


def heck_words(name):
    """The words heck 0.5.0 (the version tauri-specta-macros 2.0.0-rc.25 depends on) splits `name`
    into: heck-0.5.0/src/lib.rs, `transform`. ASCII only; the caller fails closed on anything else."""
    words = []
    for word in re.split(r"[^0-9A-Za-z]", name):
        init, mode = 0, "boundary"
        for i, c in enumerate(word):
            if i + 1 >= len(word):
                words.append(word[init:])
                break
            nxt = word[i + 1]
            next_mode = "lower" if c.islower() else "upper" if c.isupper() else mode
            if next_mode == "lower" and nxt.isupper():
                words.append(word[init : i + 1])
                init, mode = i + 1, "boundary"
            elif mode == "upper" and c.isupper() and nxt.islower():
                words.append(word[init:i])
                init, mode = i, "boundary"
            else:
                mode = next_mode
    return [w.lower() for w in words]


def kebab(name):
    """`Event`'s default name: `ident.to_string().to_kebab_case()` (tauri-specta-macros 2.0.0-rc.25
    src/lib.rs), so `HTTPDone` is `http-done`, not `h-t-t-p-done`."""
    return "-".join(heck_words(name))


def lower_camel(name):
    """The key of the generated `events` object: `name.to_lower_camel_case()` (tauri-specta
    2.0.0-rc.25 src/lang/js_ts.rs, the events section), where `name` is the event's name."""
    words = heck_words(name)
    return "".join(w if i == 0 else w[:1].upper() + w[1:] for i, w in enumerate(words))


def matching_bracket(code, start):
    """The index just past the `]` closing the `[` at `start`; strings are skipped."""
    depth, i, n = 0, start, len(code)
    while i < n:
        c = code[i]
        if c == '"':
            i += 1
            while i < n and code[i] != '"':
                i += 2 if code[i] == "\\" else 1
        elif c == "[":
            depth += 1
        elif c == "]":
            depth -= 1
            if depth == 0:
                return i + 1
        i += 1
    return n


def attributed_items(code):
    """(attribute text, kind, raw prefix, name, offset, name offset) for each struct, enum or union
    that has attributes."""
    found, pos = [], 0
    for m in re.finditer(r"#\s*\[", code):
        if m.start() < pos:
            continue
        attrs, end = [], m.start()
        while True:
            lead = re.compile(r"\s*#\s*\[").match(code, end)
            if not lead:
                break
            close = matching_bracket(code, lead.end() - 1)
            attrs.append(code[lead.start() : close])
            end = close
        item = ITEM.match(code, re.compile(r"\s*").match(code, end).end())
        pos = end
        if item:
            found.append(("".join(attrs), item.group(1), item.group(2), item.group(3), m.start(), item.start(3)))
    return found


def skip_group(text, i):
    """The index just past the bracket group opened at `text[i]` (`(`, `[` or `{`), or -1 when it is
    never closed; `text` is read from the string- and char-blanked copy, so no literal has a bracket."""
    depth, n = 0, len(text)
    while i < n:
        c = text[i]
        if c == '"':
            i += 1
            while i < n and text[i] != '"':
                i += 2 if text[i] == "\\" else 1
        elif c in "([{":
            depth += 1
        elif c in ")]}":
            depth -= 1
            if depth == 0:
                return i + 1
        i += 1
    return -1


def path_start(code, i):
    """Where the `::`-separated identifier path ending at `i` begins (`i` itself when none ends there)."""
    while True:
        if i > 0 and code[i - 1] == ">":  # a turbofish `::<..>` just before belongs to the path
            j, depth = i - 1, 0
            while j >= 0:
                if code[j] == ">":
                    depth += 1
                elif code[j] == "<":
                    depth -= 1
                    if depth == 0:
                        break
                j -= 1
            if j < 0:
                return i
            i = j
            while i > 0 and code[i - 1].isspace():
                i -= 1
            if i >= 2 and code[i - 2 : i] == "::":
                i -= 2
                while i > 0 and code[i - 1].isspace():
                    i -= 1
        j = i
        while j > 0 and (code[j - 1].isalnum() or code[j - 1] == "_"):
            j -= 1
        if j == i:
            return i
        i = j
        k = i
        while k > 0 and code[k - 1].isspace():
            k -= 1
        if k >= 2 and code[k - 2 : k] == "::":
            i = k - 2
            while i > 0 and code[i - 1].isspace():
                i -= 1
            continue
        return i


def receiver_start(code, end):
    """Where the receiver expression of the method call whose `.` is at `end` begins: a chain of
    paths, calls and struct literals joined by `.`."""
    i = end
    while True:
        while i > 0 and code[i - 1].isspace():
            i -= 1
        if i == 0:
            return 0
        c = code[i - 1]
        if c in ")]}":
            depth, j = 0, i - 1
            while j >= 0:
                if code[j] == '"':  # a string: back to its opening quote, brackets inside do not count
                    j -= 1
                    while j >= 0 and not (code[j] == '"' and (j == 0 or code[j - 1] != "\\")):
                        j -= 1
                elif code[j] in ")]}":
                    depth += 1
                elif code[j] in "([{":
                    depth -= 1
                    if depth == 0:
                        break
                j -= 1
            if j < 0:
                return i
            k = j
            while k > 0 and code[k - 1].isspace():
                k -= 1
            ps = path_start(code, k)  # the callee, or the struct literal's type
            i = ps if ps < k else j
        elif c.isalnum() or c == "_":
            i = path_start(code, i)
        else:
            return i
        k = i
        while k > 0 and code[k - 1].isspace():
            k -= 1
        if k > 0 and code[k - 1] == ".":
            i = k - 1
            continue
        return i


# The module tree the named Rust modules live in: `crate::account` (and, as a file in the ipc tree,
# `crate::ipc::account_commands`, which only ever names its own types bare or through `crate::account`).
ACCOUNT_TREE = ("account",)


def module_path(path):
    """The crate module path of a desktop source file, read from its file path: `account/mod.rs` is
    ("account",), `account/x.rs` and `account/x/mod.rs` are ("account", "x"), `ipc/account_commands.rs`
    is ("ipc", "account_commands"). None for a file that is not desktop source. Inline `mod` blocks
    are ignored, which only resolves a path higher than the real module, so what the scan accepts is
    a prefix of the real target."""
    prefix = DESKTOP + "/"
    if not path.startswith(prefix) or not path.endswith(".rs"):
        return None
    parts = path[len(prefix) : -3].split("/")
    if parts[-1] == "mod":
        parts.pop()
    return tuple(parts)


def leads_into_account(segments, mp):
    """Whether the path `segments` (identifiers; a leading `::` is the segment "::"), written in a file
    whose module path is `mp`, resolves lexically to somewhere inside `crate::account`. A path that is
    not rooted at `crate`, `self` or `super` (a dependency, or a relative name) does not; a `self`,
    `super` or `crate` after the head never does."""
    if not segments or mp is None:
        return False
    head, rest = segments[0], list(segments[1:])
    if head == "crate":
        absolute = rest
    elif head in ("self", "super"):
        absolute = list(mp)
        if head == "super":
            if not absolute:
                return False
            absolute.pop()
            while rest and rest[0] == "super":
                if not absolute:
                    return False
                absolute.pop()
                rest.pop(0)
        absolute += rest
    else:
        return False
    if any(seg in ("self", "super", "crate", "::") for seg in absolute):
        return False
    return tuple(absolute[: len(ACCOUNT_TREE)]) == ACCOUNT_TREE


def qualifier_ok(qualifier, mp):
    """A path qualifier before an own event type: none, or one that leads into the named account
    modules (so a re-export outside them, or a dependency's same-named type, is not taken for the
    module's own)."""
    qualifier = qualifier.strip()
    return qualifier == "" or leads_into_account(tuple(re.findall(r"\w+", qualifier)), mp)


def own_receiver(text, idents, mp, units):
    """Whether `text` is, to the eye, one of the named modules' own event types: `Own`, `Own { .. }`,
    `Own::new(..)` or `Own::Variant` (optionally qualified by a path into the named modules), and
    nothing chained after. A bare `Own` must be a unit struct: Rust resolves an identifier pattern that
    names a unit struct as that struct, so no `let`, parameter or `if let` binding can shadow it."""
    names = sorted(idents)
    if not names:
        return False
    head = re.match(r"((?:\w+\s*::\s*)*?)(" + "|".join(re.escape(n) for n in names) + r")\b", text.strip())
    if not head or not qualifier_ok(head.group(1), mp):
        return False
    rest = text.strip()[head.end() :].strip()
    if not rest:
        return head.group(2) in units
    if rest[0] == "{":
        return skip_group(rest, 0) == len(rest)
    call = re.match(r"::\s*(?:<[^>]*>\s*::\s*)?\w+\s*(?:::\s*<[^>]*>\s*)?", rest)
    if not call:
        return False
    after = rest[call.end() :]
    if not after:
        return rest[2:].strip()[:1].isupper()  # `Own::Variant`, not a call
    return after[0] == "(" and skip_group(after, 0) == len(after)


def emit_calls(code):
    """(offset, method, kind, detail) for every emit call in `code`: kind is `raw` (detail is the
    literal event name, or None when it is not a plain non-empty string literal), `typed` (a typed
    event's own `emit(&handle)`; detail is how its receiver reads: ("method", receiver text) or
    ("path", the path before `::emit`, the first argument)), or `unreadable` (detail is the argument
    count). The literal event name is read from `code`; how a receiver reads comes from `shape` (the
    same text with string and char literal contents blanked, so a `(` inside one is not a bracket)."""
    calls = []
    shape = blank(code, keep_strings=False)
    for m in EMIT_CALL.finditer(code):
        method = m.group(2)
        raw, index, typed_ok = RAW_EMIT[method]
        shift = 1 if m.group(1) else 0  # a path-form call carries the receiver as an argument
        spans = split_arg_spans(shape, m.end())  # counted on `shape`, so a `(` in a char literal is not a bracket
        args = [code[x:y] for x, y in spans]
        if len(args) == raw + shift:
            literal = STRING_LITERAL.match(args[index + shift])
            calls.append((m.start(), method, "raw", literal.group(1) if literal and literal.group(1) else None))
        elif typed_ok and len(args) == raw - 1 + shift:
            if shift:
                prefix = shape[path_start(shape, m.start()) : m.start()].strip()
                detail = ("path", prefix, shape[spans[0][0] : spans[0][1]])
            else:
                detail = ("method", shape[receiver_start(shape, m.start()) : m.start()].strip())
            calls.append((m.start(), method, "typed", detail))
        else:
            calls.append((m.start(), method, "unreadable", len(args)))
    return calls


def typed_receiver_is_own(detail, idents, mp, units):
    """Whether a typed emit's receiver visibly starts with one of the named modules' event types."""
    if detail[0] == "method":
        return own_receiver(detail[1], idents, mp, units)
    _kind, prefix, first = detail
    if idents:  # `Own::emit(&e, ..)` names the type in the path
        named = re.fullmatch(r"((?:\w+\s*::\s*)*?)(?:" + "|".join(re.escape(n) for n in sorted(idents)) + r")\s*(?:::\s*<[^>]*>\s*)?", prefix)
        if named and qualifier_ok(named.group(1), mp):
            return True
    return own_receiver(re.sub(r"^&\s*(?:mut\s+)?", "", first.strip()), idents, mp, units)  # `Event::emit(&Own { .. }, ..)`


def use_leaves(text, prefix=()):
    """(path segments, bound name) for every name a `use` tree brings in: groups are expanded, `as`
    renames give the bound name, a glob binds `*`, and a leading `::` is the segment `::`. A tree it
    cannot read is yielded as (prefix, None)."""
    text = text.strip()
    if text.startswith("::"):
        prefix, text = prefix + ("::",), text[2:].strip()
    group = re.match(r"((?:\w+\s*::\s*)*)\{", text)
    if group:
        segs = prefix + tuple(re.findall(r"\w+", group.group(1)))
        end = skip_group(text, group.end() - 1)
        inner = text[group.end() : end - 1] if end > 0 else ""
        parts, depth, begin = [], 0, 0
        for k, c in enumerate(inner):
            depth += c in "{(["
            depth -= c in "})]"
            if c == "," and depth == 0:
                parts.append(inner[begin:k])
                begin = k + 1
        parts.append(inner[begin:])
        for part in parts:
            if part.strip():
                yield from use_leaves(part, segs)
        return
    leaf = re.fullmatch(r"((?:\w+\s*::\s*)*)(\w+|\*)(?:\s+as\s+(\w+))?", text)
    if not leaf:
        yield prefix, None
        return
    segs = prefix + tuple(re.findall(r"\w+", leaf.group(1)))
    last = leaf.group(2)
    if last == "self" and segs:  # `a::{self}` brings in `a`
        yield segs, segs[-1]
        return
    yield segs + (last,), leaf.group(3) or last


def check_event_rebinding(shapes, idents, report):
    """In a named module the only binding of an own event identifier is its derive. A `use` that
    brings the name in from outside this crate (plain, renamed or inside a group), a `type` alias of
    that name, an `extern crate .. as` of it, or any glob from outside this crate (it could bring a
    dependency's same-named type into a file that does not define it) all fail closed, because each
    makes `Own { .. }.emit(..)` mean something the scan cannot see. `crate`, `self` and `super` roots
    are fine."""
    for path, code in shapes:
        for m in TYPE_ALIAS.finditer(code):
            if m.group(1) in idents:
                report(path, line_of(code, m.start()), f"a named account module declares a type alias named {m.group(1)!r}, which is an event type of its own (the name must stay bound to its derive)")
        for m in EXTERN_CRATE_RENAME.finditer(code):
            if m.group(1) in idents:
                report(path, line_of(code, m.start()), f"a named account module renames an extern crate to {m.group(1)!r}, which is an event type of its own (the name must stay bound to its derive)")
        for m in USE_STATEMENT.finditer(code):
            body = re.sub(r"^use\b", "", m.group(0)).rstrip(";")
            for segs, name in use_leaves(body):
                line = line_of(code, m.start())
                if name is None:
                    report(path, line, "a named account module has a use declaration the scan cannot read (it could rebind an event type of its own)")
                elif (name == "*" or name in idents) and not leads_into_account(segs[:-1], module_path(path)):
                    what = "a glob import" if name == "*" else f"an import of {name!r}, an event type of its own,"
                    report(path, line, f"a named account module has {what} from outside the named account modules (the name must stay bound to its derive; import it by a crate::account path, or self:: or super:: staying inside it)")


def angle_close(text, lt):
    """The index of the `>` closing the generic list opened by the `<` at `text[lt]`, or -1; `->`
    inside a bound is not a close."""
    depth = 0
    for k in range(lt, len(text)):
        c = text[k]
        if c in "<([{":
            depth += 1
        elif c == ">" and text[k - 1 : k] == "-":
            continue
        elif c in ">)]}":
            depth -= 1
            if depth == 0:
                return k if c == ">" else -1
    return -1


GENERIC_LIST = re.compile(r"\b(?:fn|struct|enum|union|trait|type)\s+(?:r#)?\w+\s*<|\bimpl\s*<")
SHADOW_ITEM = r"\b(mod|fn|const|static|trait|struct|enum|union|type)\s+(?:r#)?("
INCLUDE_PATH = re.compile(r"#\s*\[[^\]]*\bpath\s*=|\binclude\s*!")


def check_event_shadowing(shapes, idents, report):
    """In a named module an own event identifier is declared only by its derive. It may not be a generic
    parameter name (`fn go<Own: Event + Default>`, in the `<..>` list after `fn NAME`, `impl` or
    `struct|enum|union|trait|type NAME`), and no other item may carry it (a `mod`, `fn`, `const`,
    `static`, `trait`, another `struct|enum|union`, or a `type`): either would make `Own::new(..)` or
    `Own::default()` mean something the scan cannot see."""
    if not idents:
        return
    alt = "|".join(re.escape(n) for n in sorted(idents))
    for path, code in shapes:
        derive_at = {at for attrs, _k, _r, _i, _o, at in attributed_items(code) if DERIVES_EVENT.search(attrs)}
        for m in re.finditer(SHADOW_ITEM + alt + r")\b", code):
            if m.start(2) not in derive_at:
                report(path, line_of(code, m.start()), f"a named account module declares {m.group(1)} {m.group(2)!r}, an event type of its own (the name is declared only by its derive)")
        for m in GENERIC_LIST.finditer(code):
            lt = m.end() - 1
            gt = angle_close(code, lt)
            if gt < 0:
                continue
            parts, depth, begin = [], 0, lt + 1
            for k in range(lt + 1, gt):
                c = code[k]
                depth += c in "<([{"
                if c == ">" and code[k - 1 : k] == "-":
                    continue
                depth -= c in ">)]}"
                if c == "," and depth == 0:
                    parts.append(code[begin:k])
                    begin = k + 1
            parts.append(code[begin:gt])
            for part in parts:
                name = re.match(r"\s*(?:const\s+)?(?:r#)?(\w+)", part)
                if name and name.group(1) in idents:
                    report(path, line_of(code, lt), f"a named account module has a generic parameter named {name.group(1)!r}, an event type of its own (the name is declared only by its derive)")


def check_named_source_includes(shapes, report):
    """`#[path = ..]` and `include!(..)` can make a module of the named tree an outside file."""
    for path, code in shapes:
        for m in INCLUDE_PATH.finditer(code):
            report(path, line_of(code, m.start()), "a named account module uses #[path = ..] or include!(..) (it could make a named module an outside file)")


def account_event_names(named_rust, report):
    """(event names, typed type names, generated accessor keys) for what the named Rust modules emit.
    A name that cannot be read as a plain string literal, an emit call whose argument count is neither
    the raw nor the typed form, a typed event whose name cannot be derived, a typed emit with no event
    type of the modules' own to derive it from, a script evaluated in a webview, and an `emit` that is
    passed around instead of called all fail closed, since each could carry account state past the
    fence."""
    names, idents, accessors, typed_sites, shapes, units = set(), set(), set(), [], [], set()
    for path, text in named_rust:
        code = blank(text, keep_strings=True)
        shapes.append((path, blank(code, keep_strings=False)))

        def fail(offset, why):
            report(path, line_of(code, offset), why)

        for offset, method, kind, detail in emit_calls(code):
            if kind == "raw":
                if detail:
                    names.add(detail)
                else:
                    fail(offset, "a named account module emits an event whose name is not a plain string literal (it cannot be fenced)")
            elif kind == "typed":
                typed_sites.append((path, line_of(code, offset), detail))  # its type is checked once all are read
            else:
                fail(offset, f"a named account module calls {method} with {detail} arguments, which is neither the raw nor the typed form (it cannot be fenced)")
        for m in EMIT_REFERENCE.finditer(code):
            fail(m.start(), "a named account module refers to an emit method without calling it (the event it emits cannot be fenced)")
        for m in EVAL_CALL.finditer(code):
            fail(m.start(), "a named account module evaluates script in a webview (an event dispatched that way cannot be fenced)")
        for m in MANUAL_EVENT_IMPL.finditer(code):
            fail(m.start(), "a named account module implements Event by hand (derive it so the event name can be fenced)")
        for m in RENAMED_EVENT_IMPORT.finditer(code):
            fail(m.start(), "a named account module renames Event on import (use its own name so a derive of it can be fenced)")
        for attrs, item_kind, raw_prefix, ident, offset, _at in attributed_items(code):
            if not DERIVES_EVENT.search(attrs):
                continue
            renamed = EVENT_NAME_ATTR.search(attrs)
            if raw_prefix or not ident.isascii() or ("event_name" in attrs and not renamed):
                fail(offset, f"the event type {ident} has a name the scan cannot derive (a raw or non-ASCII identifier, or an event_name that is not a plain string literal)")
                continue
            name = renamed.group(1) if renamed else kebab(ident)
            if not name:
                fail(offset, f"the event type {ident} has an empty event name (it cannot be fenced)")
                continue
            names.add(name)
            idents.add(ident)
            accessors.add(lower_camel(name))
            if item_kind == "struct" and re.search(r"\bstruct\s+" + re.escape(ident) + r"\s*;", code):
                units.add(ident)
    for path, line, detail in typed_sites:
        if not typed_receiver_is_own(detail, idents, module_path(path), units):
            report(path, line, "a named account module sends a typed event whose receiver is not visibly one of the modules' own event types (write `Own { .. }`, a unit `Own` or `Own::new(..)` at the call, qualified only by a path into the named modules; a variable or a call result cannot be fenced)")
    check_event_rebinding(shapes, idents, report)
    check_event_shadowing(shapes, idents, report)
    check_named_source_includes(shapes, report)
    return sorted(names), sorted(idents), sorted(accessors)


def mention_pattern(words):
    return re.compile(r"\b(?:" + "|".join(re.escape(w) for w in sorted(words)) + r")\b")


def event_types_outside(outside):
    """The names of the event types defined outside the named modules, `outside` being (path, code)
    pairs: every item that derives or hand-implements `Event`, and every alias of one (a `type`
    alias, or a `use .. as ..` rename), to a fixed point."""
    members = set()
    for _path, code in outside:
        for attrs, _kind, _raw, ident, _offset, _at in attributed_items(code):
            if DERIVES_EVENT.search(attrs):
                members.add(ident)
        members.update(m.group(1) for m in MANUAL_EVENT_TARGET.finditer(code))
    grown = bool(members)
    while grown:
        grown = False
        pattern = mention_pattern(members)
        for _path, code in outside:
            for m in TYPE_ALIAS.finditer(code):
                if m.group(1) not in members and pattern.search(m.group(2)):
                    members.add(m.group(1))
                    grown = True
            for use in USE_STATEMENT.finditer(code):
                for rename in USE_RENAME.finditer(use.group(0)):
                    if rename.group(1) in members and rename.group(2) not in members:
                        members.add(rename.group(2))
                        grown = True
    return members


def check_named_event_mentions(named_rust, members, report):
    """A named module may not name an event type defined elsewhere: the scan derives an event's name
    from the type, so an event it cannot read the type of cannot be fenced."""
    if not members:
        return
    pattern = mention_pattern(members)
    for path, text in named_rust:
        code = blank(text, keep_strings=True)
        for m in pattern.finditer(code):
            report(path, line_of(code, m.start()), f"names the event type {m.group(0)!r}, which is defined outside the named account modules (define an account event inside them so it can be fenced)")


def check_desktop_emits(path, code, report):
    """Every emit in desktop Rust outside the named modules must be one the fence can read: a raw emit
    with a non-plain-literal name, or a call whose argument count is neither the raw nor the typed
    form, could send an account event from a helper, past the name fence. The desktop has none
    today. A literal-named raw emit is fine (the account names are fenced as strings), and so is a
    typed emit (its type is fenced by name where it is defined or named)."""
    for offset, method, kind, detail in emit_calls(code):
        if kind == "raw" and not detail:
            report(path, line_of(code, offset), "emits an event whose name is not a plain string literal (an account event could be sent through it, past the event fence)")
        elif kind == "unreadable":
            report(path, line_of(code, offset), f"calls {method} with {detail} arguments, which is neither the raw nor the typed form (an account event could be sent through it, past the event fence)")


def check_desktop_evals(path, code, report, hint=""):
    """A script evaluated in a webview can dispatch a DOM event, which no emit fence sees. Outside the
    named modules (where any eval fails) the script must be a plain string literal."""
    for m in EVAL_CALL.finditer(code):
        shift = 1 if m.group(0).startswith("::") else 0  # `Webview::eval(&w, js)` carries the receiver
        args = split_args(code, m.end())
        if len(args) <= shift or not STRING_LITERAL.match(args[shift]):
            report(path, line_of(code, m.start()), "evaluates a script that is not a plain string literal (an account event could be dispatched through it, past the event fence)" + hint)


def check_named_probe_mentions(named_rust, report):
    """A named account module may not name the isolation probe, whose eval is exempt."""
    for path, text in named_rust:
        code = blank(text, keep_strings=True)
        for m in PROBE_MODULE.finditer(code):
            report(path, line_of(code, m.start()), "names isolation_probe, whose eval is exempt from the event fence (an account module has no business with the probe)")


def check_ts_events(path, code, names, idents, accessors, report):
    """A TypeScript `listen`, `once` or typed `events.x` of an account event fails outside the named
    directories and the importer list, whether it names the event as a string, as the generated
    accessor key or as the generated type."""
    if path in TS_ACCOUNT_IMPORTERS or not (names or idents):
        return
    parts = [r"(?:'" + re.escape(name) + r"'|\"" + re.escape(name) + r"\"|`" + re.escape(name) + r"`)" for name in names]
    parts += [r"\b" + re.escape(word) + r"\b" for word in [*idents, *accessors]]
    for m in re.finditer("|".join(parts), code):
        report(path, line_of(code, m.start()), f"references the account event {m.group(0).strip(chr(39) + chr(34) + chr(96))!r} outside the named account directories (only a listed importer may)")


def check_rust_event_strings(path, code, literals, report):
    """Rust outside the named modules does not name an account event either."""
    for name in literals:
        for m in re.finditer(r'"' + re.escape(name) + r'"', code):
            report(path, line_of(code, m.start()), f"names the account event {name!r} outside the named account modules")


def check_outside_event_idents(path, shape, idents, exempt, report):
    """Desktop Rust outside the named modules may not name an own event identifier (read from the
    string-blanked copy `shape`). An own name is bound only by its derive inside the named modules, and
    a `pub use other_dep::X as Own`, a `type Own = ..` or a plain `pub use` outside them would let
    `crate::reexp::Own { .. }.emit(..)` mean a dependency's type through a `crate::` qualifier the
    receiver rule accepts. The one exception is a bare entry in `collect_events![ ]` / `collect_commands![ ]`."""
    if not idents:
        return
    for m in mention_pattern(idents).finditer(shape):
        line = line_text(shape, m.start())
        if any(a <= m.start() < b for a, b in exempt) and REGISTRATION_TOKEN.match(line) and not TYPE_NAMES.search(line):
            continue
        report(path, line_of(shape, m.start()), f"names the event type {m.group(0)!r}, which is bound inside the named account modules (a re-export, alias or rename of it outside them could rebind it; register it as a bare path in collect_events![ ])")


def check_broad(root, report):
    """Default-deny: account code only in the named account modules."""
    named_rust = []
    files = list(broad_files(root))
    for path, kind, _where in files:
        if kind == "rust" and under(path, ACCOUNT_MODULES):
            named_rust.append((path, read(root, path)))
    command_names = account_command_names(named_rust)
    event_names, event_types, event_accessors = account_event_names(named_rust, report)
    outside_rust = [(p, blank(read(root, p), keep_strings=True)) for p, k, _w in files if k == "rust" and not under(p, ACCOUNT_MODULES)]
    check_named_event_mentions(named_rust, event_types_outside(outside_rust), report)
    check_named_probe_mentions(named_rust, report)
    lib_code = next((code for p, code in outside_rust if p == REGISTRATION_FILE), "")
    probe_exempt = EVAL_EXEMPT if PROBE_DEBUG_ONLY.search(lib_code) else None
    for path, kind, where in files:
        if under(path, ACCOUNT_MODULES):
            continue
        text = read(root, path)
        if kind == "ts":
            code, patterns = blank_ts(text), [TS_FORBIDDEN]
        elif kind == "manifest":
            code, patterns = text, [BROAD_FORBIDDEN]
        else:
            code, patterns = blank(text, keep_strings=True), [BROAD_FORBIDDEN]
            if where == "desktop":
                patterns.append(DESKTOP_FORBIDDEN)
        if kind == "ts":
            check_ts_imports(path, code, report)
            check_ts_commands(path, code, command_names, report)
            check_ts_events(path, code, event_names, event_types, event_accessors, report)
        elif kind == "rust" and where == "desktop":
            check_outside_event_idents(path, blank(code, keep_strings=False), event_types, registration_spans(code) if path == REGISTRATION_FILE else [], report)
            check_appstate_methods(path, code, report)
            check_rust_event_strings(path, code, event_names, report)
            check_desktop_emits(path, code, report)
            if path != probe_exempt:
                hint = " (the isolation probe's exemption needs #[cfg(debug_assertions)] directly on `mod isolation_probe;` in lib.rs)" if path == EVAL_EXEMPT else ""
                check_desktop_evals(path, code, report, hint)
        exempt = registration_spans(code) if path == REGISTRATION_FILE else []
        for pattern in patterns:
            for m in pattern.finditer(code):
                line = line_text(code, m.start())
                if any(a <= m.start() < b for a, b in exempt) and REGISTRATION_TOKEN.match(line) and not TYPE_NAMES.search(line):
                    continue  # a bare command in the registration list
                decl = MOD_DECL.match(line)
                if decl and MOD_DECLS.get(path) == decl.group(1):
                    continue  # the one-line declaration of a named module, in its one place
                report(path, line_of(code, m.start()), f"names {m.group(0)!r} outside the named account modules")
        if path == STATE_FILE:
            if not re.search(r"\bstruct\s+AppState\b", code):
                report(path, 1, "struct AppState not found (a rename must update this scan)")
            for name, offset in struct_fields(code, "AppState"):
                if name.startswith("account"):
                    report(path, line_of(code, offset), f"AppState has an {name!r} field (account state is managed inside a named account module)")
    check_named_rust(named_rust, report)
    return None


def check(root):
    problems = []
    reported = set()

    def report(path, line, what):
        if (path, line) not in reported:  # the strict tier already named it
            reported.add((path, line))
            problems.append(f"{path}:{line}: {what}")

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
                report(path, line_of(code, m.start()), f"names {m.group(0)!r} on an unlock path")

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
                report(path, line_of(code, m.start()), f"names {m.group(0)!r} inside unlock-path function {name}")
        if path == ANCHOR_FILE:
            for anchor in ANCHORS:
                if anchor not in names:
                    problems.append(f"{path}: anchor function {anchor} not found (a rename must update this scan)")
    for path in [STATE_FILE, CRATES_DIR, DESKTOP_TS, *DESKTOP_RUST_ROOTS[:1]]:
        if not os.path.exists(os.path.join(root, path)):
            problems.append(f"{path}: the broad scan reads it but it was not found (a rename must update this scan)")
    check_broad(root, report)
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
    print("check-unlock-path-independence: ok (account code stays inside the named account modules)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
