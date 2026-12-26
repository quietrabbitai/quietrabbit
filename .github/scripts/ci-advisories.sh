#!/usr/bin/env bash
# items.id=1092: cargo deny's advisory check against a RustSec database that this
# run fetched itself, for the scheduled workflow (security-advisories.yml) and the
# release workflow (linux-release.yml), which runs it again because GitHub pauses
# a schedule after 60 days without repository activity.
#
#   ci-advisories.sh install <dir>    download the pinned cargo-deny, check its size
#                                     and SHA-256, unpack it into <dir>; in CI also
#                                     put <dir> on the PATH of later steps
#   ci-advisories.sh check [binary]   remove any cached advisory database, then run
#                                     the advisory check with yanked crates denied;
#                                     default binary: cargo-deny on the PATH, which
#                                     must be the pinned version
#   ci-advisories.sh self-test        shows that a wrong size, a wrong checksum, a
#                                     wrong version, a failed check and a run that
#                                     fetched no database each fail (no network)
#
# A FAILED FETCH IS A FAILURE, NEVER A PASS. cargo-deny 0.22.2 exits 1 when it
# cannot fetch the database, also when an older copy is on disk (tried
# 2026-12-26). On top of that, `check` deletes the cached copy first and then
# requires a database that this run wrote, so a stale copy can never pass for a
# fresh one, whatever a later cargo-deny does.
#
# YANKED CRATES (items.id=1092 (c)): denied here, warned on pull requests
# (deny.toml keeps cargo-deny's default, warn). A yank happens upstream, not in a
# pull request (cargo never picks a yanked version for a new lock entry), so
# denying it on every pull request would turn all of them red for something none
# of them did. This run reports it within a day and a release cannot build past it.
#
# The pinned version is the one EmbarkStudios/cargo-deny-action v2.1.5 runs in
# tauri-ci.yml (its Dockerfile sets 0.22.2): bump both together. SHA-256 and size
# read on 2026-12-26 from the release's own .sha256 file and the download.
set -euo pipefail

DENY_VERSION=0.22.2
DENY_ASSET="cargo-deny-$DENY_VERSION-x86_64-unknown-linux-musl.tar.gz"
DENY_URL="https://github.com/EmbarkStudios/cargo-deny/releases/download/$DENY_VERSION/$DENY_ASSET"
DENY_SIZE=5045939
DENY_SHA256=9f831cfb5d03a5093c0810091a7bd3b5e4724a1288cbe5718d8ce8cef2590adf

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"

# verify <file> <size> <sha256>
verify() {
  local file=$1 size=$2 sha=$3 got
  got=$(stat -c %s "$file")
  if [ "$got" != "$size" ]; then
    echo "::error::$file is $got bytes, the pin says $size"
    return 1
  fi
  got=$(sha256sum "$file" | cut -d' ' -f1)
  if [ "$got" != "$sha" ]; then
    echo "::error::$file has SHA-256 $got, the pin says $sha"
    return 1
  fi
}

install() {
  local dir=${1:?usage: ci-advisories.sh install <dir>} tmp
  mkdir -p "$dir"
  tmp=$(mktemp -d)
  curl --fail --silent --show-error --location --retry 3 -o "$tmp/$DENY_ASSET" "$DENY_URL"
  verify "$tmp/$DENY_ASSET" "$DENY_SIZE" "$DENY_SHA256"
  tar -xzf "$tmp/$DENY_ASSET" -C "$dir" --strip-components=1
  rm -rf "$tmp"
  version_is_pinned "$dir/cargo-deny"
  if [ -n "${GITHUB_PATH:-}" ]; then
    echo "$dir" >>"$GITHUB_PATH"
  fi
  echo "cargo-deny $DENY_VERSION installed in $dir (size and SHA-256 checked)"
}

version_is_pinned() {
  local said
  said=$("$1" --version)
  if [ "$said" != "cargo-deny $DENY_VERSION" ]; then
    echo "::error::$1 says '$said', the pin is cargo-deny $DENY_VERSION"
    return 1
  fi
}

check() {
  local deny=${1:-cargo-deny} db status=0
  db="${CARGO_HOME:-$HOME/.cargo}/advisory-dbs"
  version_is_pinned "$deny"
  rm -rf "$db"
  # --all-features as cargo-deny-action runs it on pull requests (its default).
  (cd "$ROOT/src-tauri" && "$deny" --locked --all-features check --deny yanked advisories) || status=$?
  if [ "$status" -ne 0 ]; then
    echo "::error::the advisory check failed (exit $status): an advisory, a yanked crate or a failed fetch, see above"
    return 1
  fi
  if ! find "$db" -mindepth 2 -maxdepth 2 -type d -name crates 2>/dev/null | grep -q .; then
    echo "::error::the check passed but no advisory database was fetched into $db"
    return 1
  fi
  local repo
  for repo in "$db"/*/; do
    if [ -d "$repo/.git" ] && command -v git >/dev/null; then
      echo "advisory database $(basename "$repo"): $(git -C "$repo" log -1 --format='commit %h of %cI')"
    fi
  done
}

self_test() {
  local work failures=0 cases=0
  work=$(mktemp -d)
  # shellcheck disable=SC2064 # expanded now, while work is in scope
  trap "rm -rf '$work'" EXIT
  # expect <label> <text wanted, or "" to pass> <command...>
  expect() {
    local label=$1 wanted=$2 said status=0
    shift 2
    said=$("$@" 2>&1) || status=$?
    cases=$((cases + 1))
    if { [ -z "$wanted" ] && [ "$status" -eq 0 ]; } ||
      { [ -n "$wanted" ] && [ "$status" -ne 0 ] && [[ $said == *"$wanted"* ]]; }; then
      echo "ok   $label"
    else
      echo "FAIL $label (exit $status): $said"
      failures=$((failures + 1))
    fi
  }
  printf 'a pinned file\n' >"$work/file"
  local size sha
  size=$(stat -c %s "$work/file")
  sha=$(sha256sum "$work/file" | cut -d' ' -f1)
  expect "the right size and SHA-256 pass" "" verify "$work/file" "$size" "$sha"
  expect "another size is refused" "the pin says 1" verify "$work/file" 1 "$sha"
  expect "another SHA-256 is refused" "the pin says 00" verify "$work/file" "$size" 00

  # Stand-ins for cargo-deny: each prints the pinned version and then does what
  # its name says when asked to check.
  stub() {
    local name=$1 body=$2
    # shellcheck disable=SC2016 # the stub's $1 is for the stub, not for us
    printf '#!/usr/bin/env bash\nif [ "$1" = --version ]; then echo "%s"; exit 0; fi\n%s\n' \
      "${3:-cargo-deny $DENY_VERSION}" "$body" >"$work/$name"
    chmod +x "$work/$name"
  }
  local db_root="$work/cargo-home/advisory-dbs"
  stub fetches "mkdir -p '$db_root/advisory-db-x/crates/a'"
  stub fetches-nothing "exit 0"
  stub fails "exit 1"
  stub old "mkdir -p '$db_root/advisory-db-x/crates/a'" "cargo-deny 0.0.1"
  expect "a run that fetched a database passes" "" env CARGO_HOME="$work/cargo-home" "$0" check "$work/fetches"
  mkdir -p "$db_root/advisory-db-old/crates/a"
  expect "a database left from before is removed, so it cannot pass" \
    "no advisory database was fetched" env CARGO_HOME="$work/cargo-home" "$0" check "$work/fetches-nothing"
  expect "a failed check (or fetch) fails" "the advisory check failed (exit 1)" \
    env CARGO_HOME="$work/cargo-home" "$0" check "$work/fails"
  expect "another cargo-deny version is refused" "the pin is cargo-deny $DENY_VERSION" \
    env CARGO_HOME="$work/cargo-home" "$0" check "$work/old"

  echo "self-test: $cases cases, $failures failure(s)"
  [ "$failures" -eq 0 ]
}

case "${1:-}" in
install) install "${2:-}" ;;
check) check "${2:-}" ;;
self-test) self_test ;;
*)
  echo "usage: $0 install <dir> | check [binary] | self-test" >&2
  exit 2
  ;;
esac
