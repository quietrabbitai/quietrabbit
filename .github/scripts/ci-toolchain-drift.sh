#!/usr/bin/env bash
# rust-toolchain.toml's channel and every CI_RUST_TOOLCHAIN in the workflows that
# set it must be the same version (items.id=645). Nothing else notices a
# difference on a push: rustup takes rust-toolchain.toml inside the repo,
# whatever CI installed. release-guards.sh compares too, but only on a tag.
#
#   ci-toolchain-drift.sh check [repo root]   default: the current directory
#   ci-toolchain-drift.sh self-test           changes copies of this repo's files
#                                             and requires `check` to fail
set -euo pipefail

WORKFLOWS=(.github/workflows/tauri-ci.yml .github/workflows/linux-release.yml
  .github/workflows/security-advisories.yml
  .github/workflows/platform-ci.yml
  .github/workflows/coverage.yml)

check() {
  local root=${1:-.} pinned file values value failed=0
  pinned=$(sed -n 's/^channel *= *"\([^"]*\)".*$/\1/p' "$root/rust-toolchain.toml")
  if [ -z "$pinned" ]; then
    echo "::error::no channel found in rust-toolchain.toml"
    return 1
  fi
  for file in "${WORKFLOWS[@]}"; do
    # Every assignment, a job's or a step's own included.
    values=$(sed -n 's/^ *CI_RUST_TOOLCHAIN: *"\{0,1\}\([^" #]*\)"\{0,1\}.*$/\1/p' "$root/$file")
    if [ -z "$values" ]; then
      echo "::error::no CI_RUST_TOOLCHAIN found in $file"
      failed=1
      continue
    fi
    while IFS= read -r value; do
      if [ "$value" != "$pinned" ]; then
        echo "::error::$file sets CI_RUST_TOOLCHAIN '$value', rust-toolchain.toml says '$pinned'"
        failed=1
      fi
    done <<<"$values"
  done
  [ "$failed" -eq 0 ] || return 1
  echo "toolchain $pinned: rust-toolchain.toml and ${#WORKFLOWS[@]} workflows agree"
}

self_test() {
  local repo work failures=0 cases=0 workflow
  repo=$(cd "$(dirname "$0")/../.." && pwd)
  work=$(mktemp -d)
  # shellcheck disable=SC2064 # expanded now, while work is in scope
  trap "rm -rf '$work'" EXIT

  fresh() {
    rm -rf "$work/tree"
    mkdir -p "$work/tree/.github/workflows"
    local file
    for file in rust-toolchain.toml "${WORKFLOWS[@]}"; do
      cp "$repo/$file" "$work/tree/$file"
    done
  }
  # expect <label> <text wanted, or "" to pass> <file> <sed expression>
  expect() {
    local label=$1 wanted=$2 target=$3 edit=$4 said status=0
    fresh
    if [ -n "$edit" ]; then
      sed -i "$edit" "$work/tree/$target"
      if cmp -s "$repo/$target" "$work/tree/$target"; then
        echo "FAIL $label: the change did not change $target"
        failures=$((failures + 1))
        cases=$((cases + 1))
        return
      fi
    fi
    said=$(check "$work/tree" 2>&1) || status=$?
    cases=$((cases + 1))
    if { [ -z "$wanted" ] && [ "$status" -eq 0 ]; } ||
      { [ -n "$wanted" ] && [ "$status" -ne 0 ] && [[ $said == *"$wanted"* ]]; }; then
      echo "ok   $label"
    else
      echo "FAIL $label (exit $status): $said"
      failures=$((failures + 1))
    fi
  }

  local other='s/\(CI_RUST_TOOLCHAIN: *\)"[^"]*"/\1"0.0.0"/'
  local gone='/^ *CI_RUST_TOOLCHAIN:/d'
  expect "the files as they are agree" "" "" ""
  expect "another channel is caught" "rust-toolchain.toml says '0.0.0'" \
    rust-toolchain.toml 's/^channel *=.*/channel = "0.0.0"/'
  expect "a missing channel is caught" "no channel" rust-toolchain.toml '/^channel/d'
  for workflow in "${WORKFLOWS[@]}"; do
    expect "another version in $workflow is caught" "$workflow sets CI_RUST_TOOLCHAIN '0.0.0'" "$workflow" "$other"
    expect "no version in $workflow is caught" "no CI_RUST_TOOLCHAIN found in $workflow" "$workflow" "$gone"
  done
  expect "a job's own other version is caught" "sets CI_RUST_TOOLCHAIN '0.0.0'" \
    "${WORKFLOWS[0]}" '$a\      CI_RUST_TOOLCHAIN: 0.0.0'

  echo "self-test: $cases cases, $failures failure(s)"
  [ "$failures" -eq 0 ]
}

case "${1:-}" in
check) check "${2:-.}" ;;
self-test) self_test ;;
*)
  echo "usage: $0 check [repo root] | self-test" >&2
  exit 2
  ;;
esac
