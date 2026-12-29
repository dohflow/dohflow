#!/usr/bin/env bash
#
# personal-cfo-wtylc: the root workspace's tests run in two jobs, and Cargo unifies features over
# the packages a command selects, so a selection can quietly build a dependency with fewer features
# than `--workspace` does. This compares the resolved graph of one test selection with the
# workspace's: every package in the selection must appear with exactly the same feature rows.
# It checks resolved features, not compiled targets.
#
# Usage: scripts/ci-rust-feature-parity.sh <the selection's cargo arguments...>
# Exit:  0 identical; 1 a difference, an empty graph or a failed cargo; 64 no selection.

set -euo pipefail
export LC_ALL=C

[ "$#" -gt 0 ] || { echo "usage: ci-rust-feature-parity.sh <cargo package selection...>" >&2; exit 64; }

# rows <selection...>: one "<package> <version> ... <features>" line per resolved package.
rows() {
  cargo tree --locked --target x86_64-unknown-linux-gnu --prefix none --format '{p} {f}' "$@" \
    | sed -e 's/ (\*)$//' -e 's/[[:space:]]*$//' -e '/^$/d' \
    | sort -u
}

workspace="$(rows --workspace)"
selection="$(rows "$@")"
if [ -z "$workspace" ] || [ -z "$selection" ]; then
  echo "::error::feature parity: cargo tree resolved no packages" >&2
  exit 1
fi

# The workspace's rows for the packages (name and version) the selection builds.
expected="$(awk 'NR == FNR { wanted[$1 " " $2] = 1; next } ($1 " " $2) in wanted' \
  <(printf '%s\n' "$selection") <(printf '%s\n' "$workspace"))"

if [ "$expected" != "$selection" ]; then
  echo "::error::feature parity: '$*' does not resolve the workspace's features (< workspace, > selection)" >&2
  diff <(printf '%s\n' "$expected") <(printf '%s\n' "$selection") >&2 || true
  exit 1
fi
echo "Feature parity: $(wc -l <<<"$selection" | tr -d ' ') package rows of '$*' match the workspace."
