#!/usr/bin/env bash
# items.id=844, items.id=1014: run the quietrabbit_lib unit-test binary as five
# test lists on four parallel single-thread lanes in CI, plus every other target
# plain `cargo test` would run, exactly once.
#
#   ci-test-shards.sh check    build, then only verify the partition
#   ci-test-shards.sh lib      build, run the lanes, verify the partition beside them
#   ci-test-shards.sh others   build, run the other targets, verify the target list
#   ci-test-shards.sh all      lib, then others; every failure is reported
#
# Plain `cargo test` stays the local verification standard (decisions.id=776);
# only CI shards. No retry of any kind: a red or crashed lane fails the job.
#
# WHY THESE LISTS: the suite is serialized inside one process by
# test_support::ENV_MUTEX (QR_DATA_ROOT is process-global), so more threads in
# one process buy nothing; separate processes each have their own mutex. Every
# lane is one process on one test thread; the 4-vCPU runner runs four at once.
#   lane 1   A  ollama_ownership:: ollama_sidecar::                        then
#            B  auth::key_rotation:: commands::key_rotation:: auth::writer_gate::
#   lane 2   C1 commands:: auth::            (minus A and B)
#   lane 3   C2 moving_day:: persistence:: providers::   (minus A and B)
#   lane 4   C3 everything else (skips every filter of A, B, C1 and C2)
# Measured locally, one thread each (items.id=1014): lane 1 35 s + 46 s, C1
# 42 s, C2 59 s, C3 64 s; all four at once on 4 CPUs 85 s. The CI shard times
# before this layout were A 28 s, B 120 s, C 396 s (2 threads, run 47680292799).
# The trailing :: on each filter is mandatory: "auth::key_rotation" also matches
# 20 tests of other modules. Filters are libtest SUBSTRING matches, so a filter
# also selects tests of other modules that contain it: `auth::` matches
# `commands::auth::...` (48 tests), which is why `commands::` and `auth::` sit in
# the SAME list. A and B select by their own filters only; C1 and C2 add a skip
# of every A and B filter; C3 skips every filter of all four. The partition is
# therefore consistent by construction, and the COUNT CHECK below proves it.
#
# COUNT CHECK (fails the job): the sorted test-name lists of A, B, C1, C2 and C3
# must be pairwise disjoint and their union must equal the sorted full `--list`;
# each list must be non-empty; and every explicit filter of A, B, C1 and C2 must
# select at least one test of the full list (a filter that no longer matches
# anything is refused). A new test module lands in C3 automatically because C3 is
# "everything not matched by another list". After the run, each lane's
# passed+failed+ignored must equal its listed count. The check runs BESIDE the
# lanes, not before them (items.id=1014, Chat-PM): a failed check still fails the
# job even when every lane is green, and the lane results are always printed and
# summarised, so a bad partition never hides test results.
#
# OTHER TARGETS: bins and every [[test]] / tests/*.rs target (taken from
# `cargo metadata`, so a new integration file is picked up) run with one
# `cargo test --no-fail-fast --bins --test ...`, then doc tests with
# `cargo test --doc` (cargo refuses to mix --doc with other selectors). TARGET
# CHECK, fail closed: ONE `cargo test --no-run --message-format=json` gives the
# executables plain `cargo test` builds; the executables that actually RAN (the
# "Running" lines of the lanes, which are the --lib binary, plus those of the
# explicit selection) must equal that set in both directions, parse to at least
# one each, and the --doc run must report Doc-tests, or the job fails: nothing
# dropped, nothing extra.
#
# PHASES: phase() stamps every cargo call of this script (the build, each list,
# the --no-run json, metadata, each lane, the other targets, the doc tests) with
# its start offset and seconds into the log and into the step summary.
#
# ISOLATION: each lane process gets its own TMPDIR and XDG_{DATA,CONFIG,CACHE,STATE}_HOME
# so lanes cannot collide on files. /dev/shm is shared but only
# auth::key_rotation_io's tmpfs test (list B, alone in its lane) touches it.
# Ollama sidecar tests bind ephemeral ports, never 21434-21443.
#
# The four lanes share the runner's 4 vCPUs, so a lib test must not assert a
# pool size or a tight wall-clock bound that a starved CPU can break (the
# idle_timeout pool-size test did: items.id=844). Real-time bounds that exist
# today and are watched under items.id=1011: providers::hosted_stream_tests
# (4 s, 5 s, 3 s, 1.4 s upper bounds) and webkit_children (500 ms). A red on one
# goes to items.id=876 or 847, never a retry and never a loosened bound here.
#
# Run from anywhere; it cd's to src-tauri. Output lines are prefixed [A] [B] [C1] ...

set -u
set -o pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "$ROOT/src-tauri" || exit 2

# --- list and lane definitions (the single place; see the header) ------------
SHARD_NAMES=(A B C1 C2 C3)
SHARD_A_FILTERS=(ollama_ownership:: ollama_sidecar::)
SHARD_B_FILTERS=(auth::key_rotation:: commands::key_rotation:: auth::writer_gate::)
SHARD_C1_FILTERS=(commands:: auth::)
SHARD_C2_FILTERS=(moving_day:: persistence:: providers::)
# Lanes run in parallel; the lists of one lane run one after the other.
LANES=("A B" "C1" "C2" "C3")
LANE_THREADS=1
# -----------------------------------------------------------------------------

WORK="$(mktemp -d "${RUNNER_TEMP:-${TMPDIR:-/tmp}}/ci-test-shards.XXXXXX")" || exit 2
trap 'rm -rf "$WORK"' EXIT

START_EPOCH=$EPOCHSECONDS
fail=0
err() { echo "::error::$*"; fail=1; }

# --- phase stamps -------------------------------------------------------------
# phase_note LABEL START_EPOCH SECONDS: one log line and one summary row. Safe from
# background subshells (appends one short line).
phase_note() {
  local off=$(($2 - START_EPOCH))
  echo "phase: $1: start +${off}s, ${3}s" >&2
  printf '| %s | +%s | %s |\n' "$1" "$off" "$3" >>"$WORK/phases.md"
}
# phase LABEL CMD...: run CMD, stamp it, keep its exit status.
phase() {
  local label=$1 t0=$EPOCHSECONDS rc
  shift
  "$@"
  rc=$?
  phase_note "$label" "$t0" $((EPOCHSECONDS - t0))
  return "$rc"
}

# Filters of a list, one per line.
shard_own_filters() {
  case "$1" in
    A) printf '%s\n' "${SHARD_A_FILTERS[@]}" ;;
    B) printf '%s\n' "${SHARD_B_FILTERS[@]}" ;;
    C1) printf '%s\n' "${SHARD_C1_FILTERS[@]}" ;;
    C2) printf '%s\n' "${SHARD_C2_FILTERS[@]}" ;;
    C3) ;;
  esac
}

# --skip arguments for the given filters, one per line.
skip_of() {
  local f
  for f in "$@"; do printf '%s\n' --skip "$f"; done
}

# libtest arguments selecting one list, one per line.
shard_filters() {
  case "$1" in
    A | B) shard_own_filters "$1" ;;
    C1 | C2)
      shard_own_filters "$1"
      skip_of "${SHARD_A_FILTERS[@]}" "${SHARD_B_FILTERS[@]}"
      ;;
    C3)
      skip_of "${SHARD_A_FILTERS[@]}" "${SHARD_B_FILTERS[@]}" \
        "${SHARD_C1_FILTERS[@]}" "${SHARD_C2_FILTERS[@]}"
      ;;
  esac
}

# The redirects live here, not on the phase call, so the phase stamp still shows.
lib_list_cmd() {
  local tag=$1
  shift
  cargo test --lib -- --list "$@" >"$WORK/list.$tag.out" 2>"$WORK/list.$tag.err"
}

# Names of the lib tests selected by the given extra libtest args, sorted.
# $1 is a tag for the phase stamp; the rest are libtest args.
list_lib() {
  local tag=$1 out
  shift
  if ! phase "list $tag" lib_list_cmd "$tag" "$@"; then
    cat "$WORK/list.$tag.err"
    return 1
  fi
  out=$(cat "$WORK/list.$tag.out")
  grep ': test$' <<<"$out" | sed 's/: test$//' | LC_ALL=C sort
}

# Only the build: plain `cargo test --no-run` is what compiles the examples too
# (model-blocks rule file), so it stays exactly this.
build() {
  echo "::group::cargo test --no-run (build every test target once)"
  if ! phase "build (cargo test --no-run)" cargo test --no-run; then
    echo "::endgroup::"
    err "build failed"
    return 1
  fi
  echo "::endgroup::"
}

verify_partition() {
  local s mapfile_args
  list_lib full >"$WORK/full.txt" || { err "could not list the lib tests"; return 1; }
  local total sum=0 f n
  total=$(wc -l <"$WORK/full.txt")
  for s in "${SHARD_NAMES[@]}"; do
    mapfile -t mapfile_args < <(shard_filters "$s")
    list_lib "$s" "${mapfile_args[@]}" >"$WORK/$s.list" || { err "could not list $s"; return 1; }
    n=$(wc -l <"$WORK/$s.list")
    echo "list $s: $n tests"
    [ "$n" -gt 0 ] || err "list $s selects no tests (a filter no longer matches anything)"
    sum=$((sum + n))
    # Every explicit filter must select something of the full list (libtest
    # filters are substring matches of the full test name).
    while IFS= read -r f; do
      [ -n "$f" ] || continue
      grep -qF -- "$f" "$WORK/full.txt" || err "filter '$f' of list $s selects no test of the full list"
    done < <(shard_own_filters "$s")
  done
  echo "list sum: $sum, full lib list: $total"
  local dups lists=()
  for s in "${SHARD_NAMES[@]}"; do lists+=("$WORK/$s.list"); done
  dups=$(cat "${lists[@]}" | LC_ALL=C sort | uniq -d)
  [ -z "$dups" ] || err "tests selected by more than one list:"$'\n'"$dups"
  cat "${lists[@]}" | LC_ALL=C sort >"$WORK/union.txt"
  if ! diff "$WORK/full.txt" "$WORK/union.txt" >"$WORK/partition.diff"; then
    err "list union differs from the full list ('<' dropped, '>' extra):"$'\n'"$(cat "$WORK/partition.diff")"
  fi
  [ "$sum" -eq "$total" ] || err "list counts sum to $sum, full list has $total"
  [ "$fail" -eq 0 ] && echo "count check OK: $sum = $total, disjoint, union equals the full list"
  return "$fail"
}

run_shard() { # name; runs inside a lane's background subshell, writes $WORK/<name>.status
  local name=$1 dir
  dir="$WORK/env-$name"
  mkdir -p "$dir"/{tmp,data,config,cache,state}
  local args
  mapfile -t args < <(shard_filters "$name")
  local t0=$EPOCHSECONDS rc
  (
    export TMPDIR="$dir/tmp" XDG_DATA_HOME="$dir/data" XDG_CONFIG_HOME="$dir/config" \
      XDG_CACHE_HOME="$dir/cache" XDG_STATE_HOME="$dir/state"
    echo "lane list $name: --test-threads=$LANE_THREADS, args: ${args[*]}"
    cargo test --lib -- --test-threads="$LANE_THREADS" "${args[@]}" 2>&1 | tee "$WORK/$name.log" | sed -u "s/^/[$name] /"
    exit "${PIPESTATUS[0]}"
  )
  rc=$?
  echo "$rc $((EPOCHSECONDS - t0))" >"$WORK/$name.status"
  phase_note "lane run $name" "$t0" $((EPOCHSECONDS - t0))
}

# Start every lane in the background; collect_lanes waits for them.
start_lanes() {
  local lane
  for lane in "${LANES[@]}"; do
    (
      local s
      for s in $lane; do run_shard "$s"; done
    ) &
  done
}

collect_lanes() {
  local s
  wait
  for s in "${SHARD_NAMES[@]}"; do
    local rc secs
    read -r rc secs <"$WORK/$s.status" 2>/dev/null || { rc=missing; secs=0; }
    local want got
    if [ -f "$WORK/$s.list" ]; then
      want=$(wc -l <"$WORK/$s.list")
    else
      want="unknown"
    fi
    got=$(sed -n 's/^test result: [A-Za-z]*\. \([0-9]*\) passed; \([0-9]*\) failed; \([0-9]*\) ignored.*/\1 \2 \3/p' "$WORK/$s.log" 2>/dev/null |
      awk '{t += $1 + $2 + $3} END {print t + 0}')
    echo "lane list $s: exit $rc, ${secs}s, ran passed+failed+ignored=$got of $want listed"
    if [ -n "${GITHUB_STEP_SUMMARY:-}" ]; then
      [ -s "$WORK/summary.md" ] || printf '| list | exit | seconds | ran / listed |\n|---|---|---|---|\n' >"$WORK/summary.md"
      printf '| %s | %s | %s | %s / %s |\n' "$s" "$rc" "$secs" "$got" "$want" >>"$WORK/summary.md"
    fi
    [ "$rc" = 0 ] || err "lib lane list $s FAILED (exit $rc)"
    grep -q 'signal: [0-9]' "$WORK/$s.log" 2>/dev/null && err "lib lane list $s: a test process died on a signal (see the Core-dump backtrace step); do not retry, investigate"
    if [ "$want" = "unknown" ]; then
      err "lib lane list $s: its listed count is unknown (the partition could not be listed)"
    else
      [ "$got" -eq "$want" ] || err "lib lane list $s accounted for $got tests but $want were listed"
    fi
  done
}

# Basenames of what a `cargo test --no-run --message-format=json` built, one
# executable per line, stdin from that output.
json_executables() {
  jq -r 'select(.reason=="compiler-artifact" and .profile.test==true and .executable != null) | .executable' |
    xargs -r -n1 basename | LC_ALL=C sort -u
}
# The library target (kinds staticlib, cdylib, rlib here): not a bin, test, example or bench.
json_lib_executables() {
  jq -r 'select(.reason=="compiler-artifact" and .profile.test==true and .executable != null and ((.target.kind | map(select(. == "bin" or . == "test" or . == "example" or . == "bench")) | length) == 0)) | .executable' |
    xargs -r -n1 basename | LC_ALL=C sort -u
}
all_json() { cargo test --no-run --message-format=json 2>/dev/null; }

# basenames of the executables on the "Running" lines of the given logs.
running_executables() {
  [ "$#" -gt 0 ] || return 0
  cat "$@" 2>/dev/null | sed 's/\x1b\[[0-9;]*m//g' |
    sed -n 's/^\(\[[A-Za-z0-9]*\] \)\{0,1\} *Running .*(\(target\/[^)]*\))$/\2/p' |
    xargs -r -n1 basename | LC_ALL=C sort -u
}

run_others() {
  local -a sel=(--bins)
  local t
  phase "cargo metadata" cargo metadata --no-deps --format-version 1 >"$WORK/metadata.json" || { err "cargo metadata failed"; return 1; }
  while IFS= read -r t; do sel+=(--test "$t"); done < <(
    jq -r '.packages[].targets[] | select(.kind | index("test")) | .name' "$WORK/metadata.json" | LC_ALL=C sort)

  # The one --no-run json: everything plain `cargo test` builds.
  phase "cargo test --no-run (json)" all_json >"$WORK/all.json" || { err "cargo test --no-run --message-format=json failed"; return 1; }
  json_executables <"$WORK/all.json" >"$WORK/all.exes"
  json_lib_executables <"$WORK/all.json" >"$WORK/lib.exes"
  [ -s "$WORK/all.exes" ] || { err "target check: the --no-run json lists no test executables"; return 1; }

  echo "::group::other targets: cargo test --no-fail-fast ${sel[*]}"
  phase "other targets" cargo test --no-fail-fast "${sel[@]}" 2>&1 | tee "$WORK/others.log" || err "other test targets FAILED"
  echo "::endgroup::"
  echo "::group::doc tests: cargo test --doc"
  phase "doc tests" cargo test --doc 2>&1 | tee "$WORK/doc.log" || err "doc tests FAILED"
  echo "::endgroup::"

  # TARGET CHECK, fail closed: what ran must equal what plain cargo test builds.
  local lanes_logs=() s lib_note="lanes' lib executable"
  for s in "${SHARD_NAMES[@]}"; do [ -f "$WORK/$s.log" ] && lanes_logs+=("$WORK/$s.log"); done
  running_executables "$WORK/others.log" >"$WORK/ran.others"
  if [ "${#lanes_logs[@]}" -gt 0 ]; then
    running_executables "${lanes_logs[@]}" >"$WORK/ran.lib"
  else
    # `others` alone ran no lanes: take the lib executable from the json.
    cp "$WORK/lib.exes" "$WORK/ran.lib"
    lib_note="lib executable from the json (no lanes in this mode)"
  fi
  if [ ! -s "$WORK/ran.others" ]; then
    err "target check: parsed no Running executables from the other targets' run"
  elif [ ! -s "$WORK/ran.lib" ]; then
    err "target check: parsed no Running executable of the --lib binary"
  else
    LC_ALL=C sort -u "$WORK/ran.others" "$WORK/ran.lib" >"$WORK/ran.exes"
    if ! diff "$WORK/all.exes" "$WORK/ran.exes" >"$WORK/exes.diff"; then
      err "executables of plain cargo test differ from what ran ('<' built but not run, '>' ran but not built):"$'\n'"$(cat "$WORK/exes.diff")"
    else
      echo "target check OK: lib ($lib_note) + [${sel[*]}] + --doc = plain cargo test ($(wc -l <"$WORK/all.exes") executables)"
    fi
  fi
  grep -q 'Doc-tests' "$WORK/doc.log" || err "target check: the --doc run reported no Doc-tests section"
}

write_summary() {
  [ -n "${GITHUB_STEP_SUMMARY:-}" ] || return 0
  if [ -s "$WORK/summary.md" ]; then
    { printf '### Lib test lanes\n\n'; cat "$WORK/summary.md"; printf '\n'; } >>"$GITHUB_STEP_SUMMARY"
  fi
  if [ -s "$WORK/phases.md" ]; then
    { printf '### Test step phases\n\n| phase | start | seconds |\n|---|---|---|\n'; sort -t'+' -k2 -n "$WORK/phases.md"; printf '\n'; } >>"$GITHUB_STEP_SUMMARY"
  fi
}

cmd=${1:-all}
case "$cmd" in
  check) build && verify_partition ;;
  lib)
    if build; then
      start_lanes
      verify_partition
      collect_lanes
    fi
    ;;
  others) build && run_others ;;
  all)
    if build; then
      start_lanes
      verify_partition
      collect_lanes
      run_others
    fi
    ;;
  *) echo "usage: $0 check|lib|others|all" >&2; exit 2 ;;
esac
write_summary
if [ "$fail" -ne 0 ]; then
  echo "::error::sharded test run FAILED (see the errors above)"
  exit 1
fi
echo "sharded test run OK"
