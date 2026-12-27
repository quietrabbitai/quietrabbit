#!/usr/bin/env bash
# Line coverage of the Rust tests (items.id=672). Weekly and by hand only
# (.github/workflows/coverage.yml); never on a pull request, never a required
# check. It measures; it gates nothing.
#
#   ci-coverage.sh run <out dir>     cargo llvm-cov over plain `cargo test` (every
#                                    target, as the local gate runs it), then the
#                                    summary, the 25 files with the most
#                                    uncovered lines, coverage.json and the HTML
#                                    report (html/), in <out dir>. The workflow
#                                    uploads those four, not test-output.txt
#   ci-coverage.sh check [file]      requires coverage.yml to stay what the item
#                                    allows: schedule and workflow_dispatch only,
#                                    contents: read, no secrets, every action
#                                    pinned to a full commit SHA
#   ci-coverage.sh self-test         changes copies of coverage.yml and requires
#                                    `check` to fail on each
#
# Run from src-tauri/ for `run`. cargo-llvm-cov and llvm-tools-preview must be
# installed (the workflow installs the pinned version).
set -euo pipefail

WORKFLOW=.github/workflows/coverage.yml

run() {
  local out=$1
  mkdir -p "$out"
  # Plain cargo test under coverage: lib, bins, tests/*.rs. Doc tests are left
  # out (cargo-llvm-cov needs nightly for them).
  cargo llvm-cov --no-report 2>&1 | tee "$out/test-output.txt"
  cargo llvm-cov report --summary-only 2>&1 | tee "$out/summary.txt"
  cargo llvm-cov report --json --output-path "$out/coverage.json"
  python3 - "$out/coverage.json" "$out/top25-uncovered.txt" <<'PY'
import json, os, sys
data = json.load(open(sys.argv[1]))
rows = []
root = os.getcwd() + os.sep
for f in data["data"][0]["files"]:
    lines = f["summary"]["lines"]
    name = f["filename"].removeprefix(root)
    if "/.cargo/" in name or "/rustc/" in name:
        continue
    rows.append((lines["count"] - lines["covered"], lines["count"], lines["percent"], name))
rows.sort(key=lambda r: (-r[0], r[3]))
with open(sys.argv[2], "w") as out:
    out.write("uncovered  lines  covered%  file\n")
    for unc, cnt, pct, name in rows[:25]:
        out.write(f"{unc:9d} {cnt:6d} {pct:8.1f}  {name}\n")
print(open(sys.argv[2]).read())
PY
  # The same data again as HTML, in <out>/html; no test runs.
  cargo llvm-cov report --html --output-dir "$out"
}

check() {
  local file=$1 failures=0 triggers bad code
  fail() { echo "  $1"; failures=$((failures + 1)); }
  [ -f "$file" ] || { echo "  $file is missing"; return 1; }
  # The file without comments and quotes: a comment after `write`, or a quoted
  # key or value, must not hide it from the patterns below.
  code=$(sed -E 's/(^|[[:space:]])#.*$/\1/' "$file" | tr -d "\"'")
  # The trigger block: only schedule and workflow_dispatch.
  triggers=$(awk '/^on:/{on=1; next} on && /^[^ #]/{exit} on && /^  [a-z_]+:/{sub(/:.*/,""); sub(/^ +/,""); print}' <<<"$code" | sort | tr '\n' ' ')
  [ "$triggers" = "schedule workflow_dispatch " ] || fail "triggers are '$triggers', want schedule and workflow_dispatch"
  if grep -Eq 'secrets[[:space:]]*(\.|\[|:[[:space:]]*inherit)' "$file"; then fail "it names a secret"; fi
  if grep -Eq '(write-all|:[[:space:]]*write[[:space:]]*([,}]|$))' <<<"$code"; then fail "it asks for a write permission"; fi
  grep -Eq '^permissions:' "$file" || fail "no top-level permissions block"
  grep -Eq '^[[:space:]]+contents: read' "$file" || fail "contents: read is not set"
  bad=$(grep -E '^[[:space:]]*-?[[:space:]]*uses:' "$file" | grep -Ev 'uses: [^@ ]+@[0-9a-f]{40}( |$)' || true)
  [ -z "$bad" ] || fail "an action not pinned to a full SHA: $bad"
  [ "$failures" -eq 0 ]
}

self_test() {
  local root work failures=0 cases=0
  root=$(cd "$(dirname "$0")/../.." && pwd)
  work=$(mktemp -d)
  # shellcheck disable=SC2064 # expanded now, while work is in scope
  trap "rm -rf '$work'" EXIT
  # expect <label> <pass|fail> <sed expression, or "" for the file as it is>
  expect() {
    local label=$1 want=$2 edit=$3 status=0
    cp "$root/$WORKFLOW" "$work/w.yml"
    if [ -n "$edit" ]; then
      sed -i "$edit" "$work/w.yml"
      if cmp -s "$root/$WORKFLOW" "$work/w.yml"; then
        echo "FAIL $label: the change did not change the file"
        failures=$((failures + 1)); cases=$((cases + 1)); return
      fi
    fi
    check "$work/w.yml" >"$work/said" 2>&1 || status=$?
    cases=$((cases + 1))
    if { [ "$want" = pass ] && [ "$status" -eq 0 ]; } || { [ "$want" = fail ] && [ "$status" -ne 0 ]; }; then
      echo "ok   $label"
    else
      echo "FAIL $label: $(cat "$work/said")"
      failures=$((failures + 1))
    fi
  }
  expect "the workflow as it is" pass ""
  expect "a pull_request trigger is caught" fail '/^  workflow_dispatch:/a\  pull_request:'
  expect "a push trigger is caught" fail '/^  workflow_dispatch:/a\  push:'
  expect "a secret is caught" fail '$a\# ${{ secrets.TOKEN }}'
  expect "a write permission is caught" fail 's/contents: read/contents: write/'
  expect "a quoted push trigger is caught" fail '/^  workflow_dispatch:/a\  "push":'
  expect "a secret by index is caught" fail '$a\# ${{ secrets["TOKEN"] }}'
  expect "a write permission with a comment is caught" fail 's/^permissions:$/permissions:\n  issues: write # why/'
  expect "a write permission in braces is caught" fail 's/^permissions:$/permissions:\n  x: {issues: write}/'
  expect "an action on a tag is caught" fail '0,/uses: actions\/checkout@[0-9a-f]*/s//uses: actions\/checkout@v4/'
  echo "self-test: $cases cases, $failures failure(s)"
  [ "$failures" -eq 0 ]
}

case "${1:-}" in
run) run "${2:?out dir}" ;;
check) check "${2:-$WORKFLOW}" && echo "coverage workflow: schedule and dispatch only, read-only, pinned" ;;
self-test) self_test ;;
*)
  echo "usage: $0 run <out dir> | check [file] | self-test" >&2
  exit 2
  ;;
esac
