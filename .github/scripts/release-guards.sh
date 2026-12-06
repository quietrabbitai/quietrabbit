#!/usr/bin/env bash
# What a tag must satisfy before the Linux release job builds anything
# (items.id=1000, decisions.id=980). Run from the repo root, on a checkout with
# full history.
#
#   release-guards.sh check       needs GITHUB_REF and CI_RUST_TOOLCHAIN; writes
#                                 kind=dryrun|release to GITHUB_OUTPUT when set
#   release-guards.sh self-test   builds throwaway repositories and runs `check`
#                                 in them with made-up tags
#
# Two kinds of tag: linux-dryrun-N, and vX.Y.Z for a release. Both must be on
# main. A release tag must also match the app's version, have an icon, and find
# RELEASE_BLOCKERS empty.
set -euo pipefail

# Each of these stops a release tag. Whoever resolves one removes its line.
# Empty now: items.id=1012, the last one, is resolved (linux-packaging rule file).
RELEASE_BLOCKERS=(
)

# None may be set on a release build: the first drops the Privacy Filter, the
# second gives a test a build-machine backend directory, and the third links
# the system's SQLCipher dynamically (items.id=1001).
MUST_BE_UNSET=(QR_ALLOW_RELEASE_WITHOUT_PRIVACY_FILTER PRIVACY_FILTER_BACKEND_DIR_DEV
  QR_ALLOW_RELEASE_WITH_SYSTEM_SQLCIPHER)

check() {
  local failed=0 kind="" tag name pinned commit
  fail() {
    echo "::error::$*"
    failed=1
  }

  case "${GITHUB_REF:-}" in
  refs/tags/*) tag=${GITHUB_REF#refs/tags/} ;;
  *)
    fail "not a tag: '${GITHUB_REF:-}'"
    return 1
    ;;
  esac
  if [[ $tag =~ ^linux-dryrun-[1-9][0-9]*$ ]]; then
    kind=dryrun
  elif [[ $tag =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
    kind=release
  else
    fail "the tag '$tag' is neither linux-dryrun-N nor vX.Y.Z"
    return 1
  fi

  if ! commit=$(git rev-parse --verify --quiet "refs/tags/$tag^{commit}"); then
    fail "no tag '$tag' in this checkout"
  elif [ "$commit" != "$(git rev-parse HEAD)" ]; then
    fail "the tag '$tag' is not the checked-out commit"
  fi
  if ! git rev-parse --verify --quiet refs/remotes/origin/main >/dev/null; then
    fail "origin/main is not in this checkout (full history is needed)"
  elif ! git merge-base --is-ancestor HEAD refs/remotes/origin/main; then
    fail "the tagged commit is not on main"
  fi

  for name in "${MUST_BE_UNSET[@]}"; do
    [ -z "${!name+set}" ] || fail "$name is set"
  done

  pinned=$(sed -n 's/^channel *= *"\(.*\)"$/\1/p' rust-toolchain.toml)
  [ -n "$pinned" ] && [ "$pinned" = "${CI_RUST_TOOLCHAIN:-}" ] ||
    fail "CI_RUST_TOOLCHAIN '${CI_RUST_TOOLCHAIN:-}' is not rust-toolchain.toml's '$pinned'"

  if [ "$kind" = release ]; then
    local version icons
    version=$(python3 -I -c 'import json; print(json.load(open("src-tauri/tauri.conf.json"))["version"])')
    [ "$tag" = "v$version" ] || fail "the tag '$tag' is not v$version (src-tauri/tauri.conf.json)"
    icons=$(python3 -I -c 'import json; print(len(json.load(open("src-tauri/tauri.conf.json"))["bundle"].get("icon") or []))')
    [ "$icons" -gt 0 ] || fail "bundle.icon is empty (items.id=654)"
    for name in "${RELEASE_BLOCKERS[@]}"; do
      fail "release blocked: $name"
    done
  fi

  [ "$failed" -eq 0 ] || return 1
  echo "tag $tag: $kind, on main"
  if [ -n "${GITHUB_OUTPUT:-}" ]; then
    echo "kind=$kind" >>"$GITHUB_OUTPUT"
  fi
}

self_test() {
  local script root failures=0 cases=0
  script=$(cd "$(dirname "$0")" && pwd)/$(basename "$0")
  root=$(mktemp -d)
  # shellcheck disable=SC2064 # expanded now, while root is in scope
  trap "rm -rf '$root'" EXIT
  # The same script with the blocker list emptied, to see a release tag pass,
  # and with a made-up blocker, to see a non-empty list stop one.
  sed '/^RELEASE_BLOCKERS=($/,/^)$/c\RELEASE_BLOCKERS=()' "$script" >"$root/unblocked.sh"
  sed '/^RELEASE_BLOCKERS=($/,/^)$/c\RELEASE_BLOCKERS=("a made-up blocker (self-test)")' "$script" >"$root/blocked.sh"

  # make_repo <dir> <icon list>: one commit, which origin/main also names.
  make_repo() {
    git init -q "$1"
    mkdir -p "$1/src-tauri"
    echo "{\"version\": \"1.2.3\", \"bundle\": {\"icon\": $2}}" >"$1/src-tauri/tauri.conf.json"
    printf '[toolchain]\nchannel = "1.0.0"\n' >"$1/rust-toolchain.toml"
    g "$1" add -A
    g "$1" commit -q -m one
    g "$1" update-ref refs/remotes/origin/main HEAD
  }
  g() {
    local dir=$1
    shift
    git -C "$dir" -c user.name=t -c user.email=t@example.invalid -c commit.gpgsign=false \
      -c tag.gpgsign=false "$@"
  }

  # expect <label> <repo> <script> <tag> <text wanted, or "" to pass> [VAR=value...]
  expect() {
    local label=$1 dir=$2 run=$3 tag=$4 wanted=$5 said status=0
    shift 5
    said=$(cd "$dir" && env -u QR_ALLOW_RELEASE_WITHOUT_PRIVACY_FILTER \
      -u PRIVACY_FILTER_BACKEND_DIR_DEV -u QR_ALLOW_RELEASE_WITH_SYSTEM_SQLCIPHER \
      -u GITHUB_OUTPUT \
      CI_RUST_TOOLCHAIN=1.0.0 GITHUB_REF="refs/tags/$tag" "$@" bash "$run" check 2>&1) || status=$?
    cases=$((cases + 1))
    if { [ -z "$wanted" ] && [ "$status" -eq 0 ]; } ||
      { [ -n "$wanted" ] && [ "$status" -ne 0 ] && [[ $said == *"$wanted"* ]]; }; then
      echo "ok   $label"
    else
      echo "FAIL $label (exit $status): $said"
      failures=$((failures + 1))
    fi
  }

  local repo="$root/repo" bare="$root/no-icon"
  make_repo "$repo" '["icons/icon.png"]'
  for t in linux-dryrun-1 linux-dryrun-12 linux-dryrun-0 linux-dryrun-1a v1.2.3 v1.2.4 v1.2.3-rc1 other; do
    g "$repo" tag "$t"
  done
  g "$repo" tag -a linux-dryrun-2 -m annotated

  expect "a dry-run tag passes" "$repo" "$script" linux-dryrun-1 ""
  expect "an annotated dry-run tag passes" "$repo" "$script" linux-dryrun-2 ""
  expect "a two-digit dry-run tag passes" "$repo" "$script" linux-dryrun-12 ""
  expect "dry-run 0 is refused" "$repo" "$script" linux-dryrun-0 "neither"
  expect "a dry-run suffix is refused" "$repo" "$script" linux-dryrun-1a "neither"
  expect "a release suffix is refused" "$repo" "$script" v1.2.3-rc1 "neither"
  expect "another tag is refused" "$repo" "$script" other "neither"
  expect "a tag that does not exist is refused" "$repo" "$script" linux-dryrun-3 "no tag"
  expect "a branch ref is refused" "$repo" "$script" x "not a tag" GITHUB_REF=refs/heads/main
  expect "the Privacy Filter opt-out is refused" "$repo" "$script" linux-dryrun-1 \
    "QR_ALLOW_RELEASE_WITHOUT_PRIVACY_FILTER is set" QR_ALLOW_RELEASE_WITHOUT_PRIVACY_FILTER=1
  expect "an empty dev backend variable is still set" "$repo" "$script" linux-dryrun-1 \
    "PRIVACY_FILTER_BACKEND_DIR_DEV is set" PRIVACY_FILTER_BACKEND_DIR_DEV=
  expect "the system SQLCipher opt-out is refused" "$repo" "$script" linux-dryrun-1 \
    "QR_ALLOW_RELEASE_WITH_SYSTEM_SQLCIPHER is set" QR_ALLOW_RELEASE_WITH_SYSTEM_SQLCIPHER=1
  expect "an empty system SQLCipher opt-out is still set" "$repo" "$script" linux-dryrun-1 \
    "QR_ALLOW_RELEASE_WITH_SYSTEM_SQLCIPHER is set" QR_ALLOW_RELEASE_WITH_SYSTEM_SQLCIPHER=
  expect "and on a release tag" "$repo" "$root/unblocked.sh" v1.2.3 \
    "QR_ALLOW_RELEASE_WITH_SYSTEM_SQLCIPHER is set" QR_ALLOW_RELEASE_WITH_SYSTEM_SQLCIPHER=1
  expect "another toolchain is refused" "$repo" "$script" linux-dryrun-1 \
    "is not rust-toolchain.toml's" CI_RUST_TOOLCHAIN=9.9.9
  expect "a non-empty blocker list stops a release tag" "$repo" "$root/blocked.sh" v1.2.3 \
    "release blocked: a made-up blocker (self-test)"
  expect "a non-empty blocker list does not stop a dry run" "$repo" "$root/blocked.sh" linux-dryrun-1 ""
  expect "the shipped script lists no blockers" "$repo" "$script" v1.2.3 ""
  expect "with no blockers it passes" "$repo" "$root/unblocked.sh" v1.2.3 ""
  expect "a release tag must match the version" "$repo" "$root/unblocked.sh" v1.2.4 "is not v1.2.3"

  make_repo "$bare" '[]'
  g "$bare" tag v1.2.3
  g "$bare" tag linux-dryrun-1
  expect "a release without an icon is refused" "$bare" "$root/unblocked.sh" v1.2.3 "bundle.icon is empty"
  expect "a dry run does not need an icon" "$bare" "$script" linux-dryrun-1 ""

  # A commit that main does not have.
  g "$repo" commit -q --allow-empty -m two
  g "$repo" tag linux-dryrun-4
  expect "a commit that is not on main is refused" "$repo" "$script" linux-dryrun-4 "not on main"
  expect "a tag on another commit is refused" "$repo" "$script" linux-dryrun-1 "not the checked-out commit"
  g "$repo" update-ref refs/remotes/origin/main HEAD
  g "$repo" checkout -q --detach HEAD~1
  expect "an older commit on main passes" "$repo" "$script" linux-dryrun-1 ""
  g "$repo" update-ref -d refs/remotes/origin/main
  expect "a checkout without origin/main is refused" "$repo" "$script" linux-dryrun-1 "origin/main is not"

  echo "self-test: $cases cases, $failures failure(s)"
  [ "$failures" -eq 0 ]
}

case "${1:-}" in
check) check ;;
self-test) self_test ;;
*)
  echo "usage: $0 check|self-test" >&2
  exit 2
  ;;
esac
