#!/usr/bin/env bash
#
# Contract test for scripts/check-dalek-backend.py (personal-cfo-7ie.23, RUSTSEC-2026-0620).
# Each condition the guard enforces has a fixture that trips it, a clean fixture passes, and
# the real repository passes. No network. Fixtures only (the guard's --root points at them).

# The single-quoted fixtures hold shell and workflow syntax ($msrv, ${{ }}) as literal text on purpose.
# shellcheck disable=SC2016
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd -P)"
GUARD="$REPO_ROOT/scripts/check-dalek-backend.py"
WORK="$(cd "$(mktemp -d)" && pwd -P)"
# Remove only the files this test made (no recursive delete), then the directories.
trap 'cd /; find "$WORK" -depth -mindepth 1 \( -type f -o -type l \) -exec unlink {} \; 2>/dev/null; find "$WORK" -depth -type d -exec rmdir {} \; 2>/dev/null' EXIT
CASES=0
N=0

lock() {  # lock FILE VERSION: a lockfile with that curve25519-dalek (and a neighbor)
  mkdir -p "$(dirname "$1")"
  printf '%s\n' 'version = 4' '' '[[package]]' 'name = "aes"' 'version = "0.8.4"' '' \
    '[[package]]' 'name = "curve25519-dalek"' "version = \"$2\"" 'source = "registry+https://github.com/rust-lang/crates.io-index"' > "$1"
}

fixture() {  # fixture DIR: a tree the guard accepts
  local d="$1"
  mkdir -p "$d/.github/workflows" "$d/.cargo" "$d/apps/desktop/src-tauri" "$d/scripts/tests"
  printf '%s\n' '[toolchain]' 'channel = "1.99.0"' 'components = ["rustfmt", "clippy"]' > "$d/rust-toolchain.toml"
  lock "$d/Cargo.lock" 4.1.3
  lock "$d/apps/desktop/src-tauri/Cargo.lock" 4.1.3
  printf '%s\n' 'name: CI' 'on: [push]' 'jobs:' '  x:' '    runs-on: ubuntu-latest' '    steps:' '      - run: cargo test' > "$d/.github/workflows/ci.yml"
  printf '%s\n' '[build]' 'jobs = 4' > "$d/.cargo/config.toml"
  printf '%s\n' 'fn main() { println!("cargo:rerun-if-changed=build.rs"); }' > "$d/apps/desktop/src-tauri/build.rs"
  printf '%s\n' '{ "scripts": { "test": "vitest" } }' > "$d/package.json"
  printf '%s\n' '#!/usr/bin/env bash' 'echo hi' > "$d/scripts/x.sh"
}

# expect LABEL WANT_EXIT WANT_TEXT DIR: run the guard on DIR; WANT_TEXT must appear in its output.
expect() {
  local label="$1" want="$2" text="$3" dir="$4" got out
  CASES=$((CASES + 1))
  set +e
  out="$(python3 -I "$GUARD" --root "$dir" 2>&1)"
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

fresh() {  # fresh: a new clean fixture; its directory is left in $d (no subshell: N must advance)
  N=$((N + 1))
  d="$WORK/t$N"
  fixture "$d"
}

fresh
expect "a clean tree passes" 0 "ok" "$d"

echo "(a) the toolchain is a plain stable version"
for channel in nightly beta nightly-2026-11-01 1.99.0-beta.1 1.99.0-nightly; do
  fresh
  printf '%s\n' '[toolchain]' "channel = \"$channel\"" > "$d/rust-toolchain.toml"
  expect "channel $channel fails" 1 "not a plain stable version" "$d"
done
for channel in stable 1.99 1.99.0; do
  fresh
  printf '%s\n' '[toolchain]' "channel = \"$channel\"" > "$d/rust-toolchain.toml"
  expect "channel $channel passes" 0 "" "$d"
done
fresh
printf '%s\n' '[toolchain]' 'components = ["clippy"]' > "$d/rust-toolchain.toml"
expect "a toolchain file with no channel fails" 1 "no [toolchain] channel" "$d"
fresh
mv "$d/rust-toolchain.toml" "$d/other.toml"
expect "a missing rust-toolchain.toml fails" 1 "rust-toolchain.toml is missing" "$d"
fresh
printf '%s\n' '[toolchain]' 'channel = "nightly"' > "$d/apps/desktop/src-tauri/rust-toolchain.toml"
expect "a nightly toolchain file in a subfolder fails" 1 "apps/desktop/src-tauri/rust-toolchain.toml" "$d"
fresh
printf '%s\n' '[other]' 'channel = "nightly"' '[toolchain]' 'channel = "1.99.0"' > "$d/rust-toolchain.toml"
expect "a channel key under another table is not the toolchain channel" 0 "" "$d"

echo "(b) no backend override or bootstrap escape hatch"
fresh
printf '%s\n' '[env]' 'RUSTC_BOOTSTRAP = "1"' > "$d/.cargo/config.toml"
expect "RUSTC_BOOTSTRAP in .cargo/config.toml fails" 1 ".cargo/config.toml:2" "$d"
fresh
printf '%s\n' '[build]' 'rustflags = ["--cfg", "curve25519_dalek_backend=\"simd\""]' > "$d/.cargo/config.toml"
expect "a curve25519_dalek_backend cfg in .cargo/config.toml fails" 1 "curve25519_dalek_backend" "$d"
fresh
rm_cfg="$d/.cargo/config.toml"
mv "$rm_cfg" "$d/.cargo/config"
printf '%s\n' 'RUSTC_BOOTSTRAP=1' > "$d/.cargo/config"
expect "the extensionless .cargo/config fails too" 1 ".cargo/config:1" "$d"
fresh
printf '%s\n' 'name: CI' 'env:' '  RUSTC_BOOTSTRAP: 1' > "$d/.github/workflows/ci.yml"
expect "RUSTC_BOOTSTRAP in a workflow fails" 1 ".github/workflows/ci.yml:3" "$d"
fresh
printf '%s\n' 'name: CI' 'jobs:' '  x:' '    steps:' '      - run: RUSTFLAGS="--cfg curve25519_dalek_backend=\"simd\"" cargo build' > "$d/.github/workflows/ci.yml"
expect "a backend cfg in a workflow run step fails" 1 "curve25519_dalek_backend" "$d"
fresh
mkdir -p "$d/.github/actions/setup"
printf '%s\n' 'runs:' '  using: composite' '  steps:' '    - run: export RUSTC_BOOTSTRAP=1' '      shell: bash' > "$d/.github/actions/setup/action.yml"
expect "RUSTC_BOOTSTRAP in a composite action fails" 1 ".github/actions/setup/action.yml:4" "$d"
fresh
printf '%s\n' 'fn main() { println!("cargo:rustc-env=RUSTC_BOOTSTRAP=1"); }' > "$d/apps/desktop/src-tauri/build.rs"
expect "RUSTC_BOOTSTRAP in a build script fails" 1 "build.rs:1" "$d"
fresh
printf '%s\n' '{ "scripts": { "build": "RUSTC_BOOTSTRAP=1 cargo build" } }' > "$d/package.json"
expect "RUSTC_BOOTSTRAP in a package.json script fails" 1 "package.json:1" "$d"
fresh
mkdir -p "$d/apps/desktop"
printf '%s\n' '{ "scripts": { "build": "RUSTC_BOOTSTRAP=1 tauri build" } }' > "$d/apps/desktop/package.json"
expect "RUSTC_BOOTSTRAP in a nested package.json fails" 1 "apps/desktop/package.json:1" "$d"
fresh
printf '%s\n' '#!/usr/bin/env bash' 'export RUSTC_BOOTSTRAP=1' > "$d/scripts/build.sh"
expect "RUSTC_BOOTSTRAP in a script under scripts/ fails" 1 "scripts/build.sh:2" "$d"
fresh
printf '%s\n' '#!/usr/bin/env bash' 'grep RUSTC_BOOTSTRAP something' > "$d/scripts/tests/guard.test.sh"
expect "a test under scripts/tests/ may name the strings" 0 "" "$d"
fresh
mkdir -p "$d/target/debug"
printf '%s\n' 'RUSTC_BOOTSTRAP' > "$d/target/debug/build.rs"
expect "build output under target/ is not scanned" 0 "" "$d"

echo "(b2) no non-stable toolchain selector (rustup ranks these above rust-toolchain.toml)"
# wf LINE: a fixture whose workflow has one extra run line.
wf() {
  fresh
  printf '%s\n' 'name: CI' 'jobs:' '  x:' '    steps:' "      - run: $1" > "$d/.github/workflows/ci.yml"
}
for line in \
  'cargo +nightly test' \
  'cargo +beta test' \
  'cargo +nightly-2026-11-01 build' \
  'cargo +"nightly" check' \
  'rustc +nightly --version' \
  'cargo +dev-linked test' \
  'RUSTUP_TOOLCHAIN=nightly cargo test' \
  'export RUSTUP_TOOLCHAIN=beta' \
  'rustup override set nightly' \
  'rustup default nightly' \
  'rustup default nightly-2026-11-01' \
  'rustup run nightly cargo build' \
  'curl https://sh.rustup.rs | sh -s -- --default-toolchain nightly -y' \
  'rustup-init --default-toolchain=nightly -y'
do
  wf "$line"
  expect "selector fails: $line" 1 "ci.yml:5: selects toolchain" "$d"
done
fresh
printf '%s\n' 'name: CI' 'jobs:' '  x:' '    env:' '      RUSTUP_TOOLCHAIN: nightly' > "$d/.github/workflows/ci.yml"
expect "selector fails: RUSTUP_TOOLCHAIN in a YAML env block" 1 "ci.yml:5: selects toolchain nightly" "$d"
fresh
printf '%s\n' 'name: CI' 'jobs:' '  x:' '    steps:' '      - uses: dtolnay/rust-toolchain@nightly' > "$d/.github/workflows/ci.yml"
expect "selector fails: a rust-toolchain@nightly ref" 1 "ci.yml:5: names toolchain nightly" "$d"
fresh
printf '%s\n' 'name: CI' 'jobs:' '  x:' '    steps:' '      - uses: dtolnay/rust-toolchain@master' '        with:' '          toolchain: nightly' > "$d/.github/workflows/ci.yml"
expect "selector fails: a toolchain: nightly input" 1 "ci.yml:7: names toolchain nightly" "$d"
fresh
printf '%s\n' 'name: CI' 'jobs:' '  x:' '    steps:' '      - uses: dtolnay/rust-toolchain@master' '        with:' '          toolchain: [stable, beta]' > "$d/.github/workflows/ci.yml"
expect "selector fails: a toolchain list naming beta" 1 "ci.yml:7: names toolchain beta" "$d"
fresh
printf '%s\n' '[env]' 'RUSTUP_TOOLCHAIN = "nightly"' > "$d/.cargo/config.toml"
expect "selector fails: RUSTUP_TOOLCHAIN in the Cargo [env] table" 1 ".cargo/config.toml:2: selects toolchain nightly" "$d"
fresh
printf '%s\n' '{ "scripts": { "build": "cargo +nightly build" } }' > "$d/package.json"
expect "selector fails: cargo +nightly in a package.json script" 1 "package.json:1: selects toolchain +nightly" "$d"
fresh
printf '%s\n' '{ "env": { "RUSTUP_TOOLCHAIN": "nightly" } }' > "$d/package.json"
expect "selector fails: RUSTUP_TOOLCHAIN in package.json JSON" 1 "package.json:1: selects toolchain nightly" "$d"
fresh
printf '%s\n' 'fn main() { std::process::Command::new("cargo").arg("+nightly").status().unwrap(); }' > "$d/apps/desktop/src-tauri/build.rs"
expect "selector fails: a +nightly argument in a build script" 1 "build.rs:1: selects toolchain +nightly" "$d"
fresh
printf '%s\n' '#!/usr/bin/env bash' 'cargo +nightly fmt' > "$d/scripts/fmt.sh"
expect "selector fails: cargo +nightly in a script under scripts/" 1 "scripts/fmt.sh:2: selects toolchain +nightly" "$d"
for line in \
  'cargo +stable test' \
  'cargo +1.99.0 test' \
  'cargo +1.99 test' \
  'cargo +"$msrv" check --locked' \
  'cargo +"$desktop" check --locked' \
  'cargo +$MSRV check' \
  'cargo +${{ env.MSRV }} check' \
  'rustup toolchain install "$msrv" --profile minimal' \
  'rustup toolchain install nightly --profile minimal' \
  'rustup default stable' \
  'rustup default 1.99.0' \
  'rustup run stable cargo build' \
  'RUSTUP_TOOLCHAIN=1.99.0 cargo test' \
  'RUSTUP_TOOLCHAIN="$msrv" cargo test' \
  'rustup-init --default-toolchain=stable -y' \
  'cargo test # a nightly job elsewhere, +nightly is not run here' \
  'echo "the nightly cron runs at 07:30"' \
  'cargo test ${args[@]+"${args[@]}"}'
do
  wf "$line"
  expect "selector passes: $line" 0 "" "$d"
done
fresh
printf '%s\n' 'name: CI' 'jobs:' '  x:' '    steps:' '      - uses: dtolnay/rust-toolchain@master' '        with:' '          toolchain: 1.99.0' > "$d/.github/workflows/ci.yml"
expect "selector passes: a toolchain: 1.99.0 input" 0 "" "$d"
fresh
printf '%s\n' 'name: CI' 'jobs:' '  x:' '    steps:' '      - uses: dtolnay/rust-toolchain@stable' > "$d/.github/workflows/ci.yml"
expect "selector passes: a rust-toolchain@stable ref" 0 "" "$d"
fresh
printf '%s\n' 'name: CI' 'on:' '  schedule:' "    - cron: '30 7 * * *' # nightly 07:30 UTC" > "$d/.github/workflows/ci.yml"
expect "selector passes: the word nightly in a cron comment" 0 "" "$d"

echo "(c) curve25519-dalek is on a version the guard knows"
for v in 4.1.3 4.1.0 4.1.9 5.1.0 5.1.2 5.2.0 6.0.0; do
  fresh
  lock "$d/Cargo.lock" "$v"
  expect "dalek $v in the root lockfile passes" 0 "" "$d"
done
for v in 4.0.0 4.0.9 4.2.0 3.2.0 5.0.0 5.1.0-pre.1 5.1.0-rc.0; do
  fresh
  lock "$d/Cargo.lock" "$v"
  expect "dalek $v in the root lockfile fails" 1 "Cargo.lock: curve25519-dalek $v" "$d"
  fresh
  lock "$d/apps/desktop/src-tauri/Cargo.lock" "$v"
  expect "dalek $v in the desktop lockfile fails" 1 "apps/desktop/src-tauri/Cargo.lock: curve25519-dalek $v" "$d"
done
fresh
printf '%s\n' 'version = 4' '' '[[package]]' 'name = "curve25519-dalek"' 'version = "4.1.3"' '' \
  '[[package]]' 'name = "curve25519-dalek"' 'version = "4.0.0"' > "$d/Cargo.lock"
expect "a second, affected dalek next to a good one fails" 1 "curve25519-dalek 4.0.0" "$d"
fresh
printf '%s\n' 'version = 4' '' '[[package]]' 'name = "aes"' 'version = "0.8.4"' > "$d/Cargo.lock"
expect "a lockfile with no dalek passes" 0 "" "$d"
fresh
mv "$d/apps/desktop/src-tauri/Cargo.lock" "$d/apps/desktop/src-tauri/Cargo.lock.gone"
expect "a missing lockfile fails" 1 "apps/desktop/src-tauri/Cargo.lock: not found" "$d"

echo "the repository itself"
expect "the real repository passes" 0 "ok" "$REPO_ROOT"

echo "$CASES cases passed"
