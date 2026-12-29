#!/usr/bin/env bash
#
# personal-cfo-wtylc: the root workspace's tests run in two jobs (ci.yml: `rust-rest`, `rust-db`)
# and the job named `Rust (workspace)` gives the one verdict. Both subcommands fail closed: an
# unknown, missing or contradictory input is never green.
#
#   ci-rust-verdict.sh mode      a worker's last step. Reads EVENT, CODE_CHANGED (the path filter,
#                                pull requests only) and TESTS_OUTCOME (the test step's outcome);
#                                writes `mode=full` or `mode=filtered` to GITHUB_OUTPUT.
#   ci-rust-verdict.sh verdict   reads EVENT and each worker's REST_RESULT, DB_RESULT, REST_MODE,
#                                DB_MODE. Green only for two successes with the same mode, which
#                                is `filtered` only on a pull request.

set -euo pipefail

fail() { echo "::error::Rust (workspace) fails closed: $1" >&2; exit 1; }

case "${1:-}" in
  mode)
    case "${EVENT:-}" in
      push | merge_group | workflow_dispatch) wanted=full ;;
      pull_request)
        case "${CODE_CHANGED:-}" in
          true) wanted=full ;;
          false) wanted=filtered ;;
          *) fail "the path filter's answer is '${CODE_CHANGED:-}'" ;;
        esac
        ;;
      *) fail "unrecognized event '${EVENT:-}'" ;;
    esac
    case "$wanted:${TESTS_OUTCOME:-}" in
      full:success | filtered:skipped) ;;
      *) fail "mode is $wanted but the test step's outcome is '${TESTS_OUTCOME:-}'" ;;
    esac
    echo "mode=$wanted" >>"$GITHUB_OUTPUT"
    echo "mode=$wanted"
    ;;
  verdict)
    echo "event=${EVENT:-} rest=${REST_RESULT:-}/${REST_MODE:-} db=${DB_RESULT:-}/${DB_MODE:-}"
    [ "${REST_RESULT:-}" = success ] || fail "the rest-of-workspace job's result is '${REST_RESULT:-}'"
    [ "${DB_RESULT:-}" = success ] || fail "the db-worker and csv-importer job's result is '${DB_RESULT:-}'"
    [ "${REST_MODE:-}" = "${DB_MODE:-}" ] || fail "the jobs disagree on the mode: '${REST_MODE:-}' and '${DB_MODE:-}'"
    case "${EVENT:-}:${REST_MODE:-}" in
      push:full | merge_group:full | workflow_dispatch:full | pull_request:full | pull_request:filtered) ;;
      *) fail "mode '${REST_MODE:-}' is not allowed on event '${EVENT:-}'" ;;
    esac
    echo "Rust (workspace): both jobs succeeded ($REST_MODE)."
    ;;
  *)
    echo "usage: ci-rust-verdict.sh mode | verdict" >&2
    exit 64
    ;;
esac
