#!/usr/bin/env python3
"""Guard that no build we make can select curve25519-dalek's affected AVX-512 backend.

RUSTSEC-2026-0620 (personal-cfo-7ie.23, GitHub issue dohflow/dohflow#368): on curve25519-dalek
4.0.0 through 4.1.3 the AVX-512 backend gives wrong scalar-multiplication output on x86_64. On
4.1.x the backend is selected only when the crate is compiled with a nightly compiler (or with the
RUSTC_BOOTSTRAP escape hatch, or an explicit `curve25519_dalek_backend` cfg); the advisory lists
compiling on stable as the workaround. The patched crate is 5.1.0 or later and needs the RustCrypto
generation move (personal-cfo-7ie.22). Until it lands, scripts/cargo-audit.py carries a dated
exception (expires 2027-01-15), and THIS guard is what makes the exception true. It fails when:

  (a) rust-toolchain.toml (any depth) has a channel that is not a plain stable version
      (`stable`, `1.99`, `1.99.0`): nightly, beta and dated nightlies all fail, and so does a
      missing pin or a missing channel;
  (b) a Cargo config file (`.cargo/config`, `.cargo/config.toml`, `config.toml` under `.cargo`),
      a workflow or composite action under `.github/`, a build script (`build.rs`), a
      package.json, or a shell script under `scripts/` (not its tests) names RUSTC_BOOTSTRAP or a
      curve25519_dalek_backend cfg;
  (c) curve25519-dalek in either lockfile is on a version this guard does not know: 4.1.x
      (covered by the exception) and 5.1.0 or later (patched) pass, and anything else fails, so a
      move inside the affected range is caught.

Usage:
  python3 -I scripts/check-dalek-backend.py            # checks the repository
  python3 -I scripts/check-dalek-backend.py --root DIR # test mode: check this tree instead

Exit 0 when clean, 1 with one line per problem, 2 when the tree cannot be read.
"""

import argparse
import os
import re
import sys

LOCKFILES = ["Cargo.lock", "apps/desktop/src-tauri/Cargo.lock"]
FORBIDDEN = re.compile(r"RUSTC_BOOTSTRAP|curve25519_dalek_backend")
PLAIN_STABLE = re.compile(r"^(stable|[0-9]+\.[0-9]+(\.[0-9]+)?)$")
SKIP_DIRS = {".git", "target", "node_modules", ".beads", ".wrangler"}
DALEK_PACKAGE = re.compile(
    r'^\[\[package\]\]\nname = "curve25519-dalek"\nversion = "([^"]+)"', re.MULTILINE
)


def walk(root):
    """Every file under root (relative, '/'-separated), skipping build output and VCS data."""
    for base, dirs, files in os.walk(root):
        dirs[:] = sorted(d for d in dirs if d not in SKIP_DIRS)
        for name in sorted(files):
            full = os.path.join(base, name)
            yield os.path.relpath(full, root).replace(os.sep, "/")


def scanned_for_forbidden(path):
    """The files (b) reads: where a build's compiler flags and environment can be set."""
    name = path.rsplit("/", 1)[-1]
    parts = path.split("/")
    if ".cargo" in parts[:-1] and name in ("config", "config.toml"):
        return True
    if path.startswith(".github/") and (name.endswith(".yml") or name.endswith(".yaml")):
        return True
    if name in ("build.rs", "package.json"):
        return True
    if path.startswith("scripts/") and not path.startswith("scripts/tests/") and name.endswith(".sh"):
        return True
    return False


def channel_of(text):
    """The [toolchain] channel of a rust-toolchain.toml, or None when there is none."""
    in_toolchain = False
    for line in text.splitlines():
        stripped = line.split("#", 1)[0].strip()
        if stripped.startswith("["):
            in_toolchain = stripped == "[toolchain]"
            continue
        if in_toolchain:
            match = re.match(r'^channel\s*=\s*"([^"]*)"\s*$', stripped)
            if match:
                return match.group(1)
    return None


def version_ok(version):
    """4.1.x is covered by the exception; 5.1.0 or later is patched. Nothing else is known."""
    match = re.match(r"^([0-9]+)\.([0-9]+)\.([0-9]+)(-.*)?$", version)
    if not match:
        return False
    major, minor, _patch = (int(match.group(i)) for i in (1, 2, 3))
    if match.group(4):  # a pre-release is never accepted
        return False
    return (major, minor) == (4, 1) or (major, minor) >= (5, 1)


def check(root):
    problems = []
    files = list(walk(root))

    toolchains = [p for p in files if p.rsplit("/", 1)[-1] in ("rust-toolchain.toml", "rust-toolchain")]
    if "rust-toolchain.toml" not in toolchains:
        problems.append("rust-toolchain.toml is missing: nothing pins the build to stable")
    for path in toolchains:
        with open(os.path.join(root, path), encoding="utf-8") as handle:
            text = handle.read()
        channel = channel_of(text) if path.endswith(".toml") else text.strip()
        if channel is None:
            problems.append(f"{path}: no [toolchain] channel is set")
        elif not PLAIN_STABLE.match(channel):
            problems.append(f"{path}: channel {channel!r} is not a plain stable version")

    for path in files:
        if not scanned_for_forbidden(path):
            continue
        with open(os.path.join(root, path), encoding="utf-8", errors="replace") as handle:
            for number, line in enumerate(handle, 1):
                found = FORBIDDEN.search(line)
                if found:
                    problems.append(f"{path}:{number}: sets or names {found.group(0)}")

    for lock in LOCKFILES:
        full = os.path.join(root, lock)
        if not os.path.exists(full):
            problems.append(f"{lock}: not found")
            continue
        with open(full, encoding="utf-8") as handle:
            versions = DALEK_PACKAGE.findall(handle.read())
        for version in versions:
            if not version_ok(version):
                problems.append(
                    f"{lock}: curve25519-dalek {version} is outside 4.1.x and 5.1.0 or later"
                )
    return problems


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--root", default=None)
    args = parser.parse_args()
    root = args.root or os.path.join(os.path.dirname(os.path.abspath(__file__)), "..")
    try:
        problems = check(root)
    except OSError as error:
        print(f"check-dalek-backend: could not read the tree: {error}")
        return 2
    if problems:
        print("check-dalek-backend: FAILED (RUSTSEC-2026-0620, personal-cfo-7ie.23)")
        for problem in problems:
            print(f"  - {problem}")
        return 1
    print("check-dalek-backend: ok (stable toolchain, no backend override, curve25519-dalek known)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
