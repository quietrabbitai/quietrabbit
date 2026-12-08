#!/usr/bin/env bash
# Closes the app's window (or sends SIGTERM) on a scratch run and checks that the exit was clean
# (items.id=1021). Local only: needs a KDE session (KWin scripting over qdbus6), a debug build for
# the pane cases, and systemd-coredump. CI does not run it.
#
#   close-check.sh [--sigterm] [--hang] [--runs N] CASE OUT_DIR
#
#   CASE     none      no pane
#            visible   one pane on screen
#            away      one pane shown, then navigated away from
#            hidden2   two panes, both shown in turn: one left on screen, one hidden
#            never     one pane that is never put on screen
#   OUT_DIR  parent of the scratch dirs (CASE-1, CASE-2, ...), which must not exist yet. Nothing is
#            deleted: remove them yourself afterwards.
#
# --hang (debug build) hangs the exit cleanup on purpose: the run then passes only if the app forced
# its own exit with status 1, between HANG_MIN_S and HANG_MAX_S after the close, with all of the
# above otherwise holding.
#
# The pane cases load duck.ai (and Gemini), logged out. Core dumps are off for the runs.
#
# A run passes only if all hold: the window left the screen within WINDOW_LIMIT_MS of the close (as
# KWin sees it, items.id=1020), the process is gone with status 0, no process it had started is left,
# systemd-coredump has no record for its pid, the app logged RunEvent::Exit, and the run's CEF
# profile directory (seen before the close) is gone.
# Exit 0: every run passed. 1: a run failed. 2: a run could not be set up, so it proves nothing.
set -u

die() { echo "close-check: $*" >&2; exit "${2:-2}"; }

how=window
runs=3
hang=""
HANG_MIN_S=14
HANG_MAX_S=22
# A clean exit takes about 1.8 s, so a window that only goes with the process fails.
WINDOW_LIMIT_MS=500
while [ $# -gt 0 ]; do
  case $1 in
    --sigterm) how=sigterm; shift ;;
    --hang) hang=1; shift ;;
    --runs) runs=${2:-}; shift 2 ;;
    -*) die "unknown option $1" 64 ;;
    *) break ;;
  esac
done
case $runs in '' | *[!0-9]*) die "--runs needs a number" 64 ;; esac
[ $# -eq 2 ] || { awk 'NR > 1 { if (/^#/) { sub(/^# ?/, ""); print } else exit }' "$0" >&2; exit 64; }
case_name=$1
out=$(realpath -m -- "$2")

ready=""
app_args=()
case $case_name in
  none) ;;
  visible)
    app_args=(--qr-rig-open-pane=duckai --qr-rig-show-pane=duckai)
    ready="showing the pane" ;;
  away)
    app_args=(--qr-rig-open-pane=duckai --qr-rig-show-pane=duckai --qr-rig-hide-after-ms=6000)
    ready="no pane on screen" ;;
  hidden2)
    app_args=(--qr-rig-open-pane=duckai --qr-rig-open-pane=gemini
      --qr-rig-show-pane=gemini --qr-rig-show-pane=duckai)
    ready="showing the pane of provider=duckai" ;;
  never)
    app_args=(--qr-rig-open-pane=duckai)
    ready="pane open for" ;;
  *) die "unknown case $case_name" 64 ;;
esac
want_status=0
if [ -n "$hang" ]; then
  app_args+=(--qr-rig-hang-exit)
  want_status=1
fi

for tool in qdbus6 journalctl; do
  command -v "$tool" >/dev/null || die "$tool not found" 69
done
[ -n "${XDG_RUNTIME_DIR:-}" ] || die "XDG_RUNTIME_DIR is not set"
here=$(dirname -- "$(realpath -- "$0")")
mkdir -p -- "$out" || die "cannot create $out"
ulimit -c 0

# Loads a KWin script that prints when a window of one process is removed and, for mode `window`,
# closes its windows as the title bar's button does. It stays loaded until unwatch_window.
watch_window() {
  local pid=$1 mode=$2 js=$out/close-$1.js name=qr-close-check-$1 id
  {
    printf 'workspace.windowRemoved.connect(function(w) { if (w.pid === %s) print("QRCC removed %s " + Date.now()); });\n' "$pid" "$pid"
    [ "$mode" != window ] ||
      printf 'for (const w of workspace.windowList()) if (w.pid === %s) { print("QRCC close %s " + Date.now()); w.closeWindow(); }\n' "$pid" "$pid"
  } >"$js"
  id=$(qdbus6 org.kde.KWin /Scripting org.kde.kwin.Scripting.loadScript "$js" "$name") || return 1
  qdbus6 org.kde.KWin "/Scripting/Script$id" org.kde.kwin.Script.run >/dev/null
}

unwatch_window() {
  qdbus6 org.kde.KWin /Scripting org.kde.kwin.Scripting.unloadScript "qr-close-check-$1" >/dev/null
}

# The time KWin printed for an event (close or removed) of one process, in ms since the epoch.
kwin_time() {
  journalctl -q --since "@$3" -o cat 2>/dev/null | sed -n "s/.*QRCC $1 $2 \([0-9]*\).*/\1/p" | head -1
}

# "pid:name" of every process below one pid.
descendants() {
  ps -e -o pid=,ppid=,comm= | awk -v root="$1" '
    { ppid[$1] = $2; name = $3; for (i = 4; i <= NF; i++) name = name "_" $i; comm[$1] = name }
    END { for (p in ppid) { q = p; while (q in ppid && q != root && q > 1) q = ppid[q];
          if (q == root && p != root) print p ":" comm[p] } }'
}

# Those of a "pid:name" list that still run under that name (a zombie counts as gone).
still_alive() {
  local entry p now
  for entry in "$@"; do
    p=${entry%%:*}
    now=$(ps -o stat=,comm= -p "$p" 2>/dev/null | awk '$1 !~ /^Z/ { name = $2; for (i = 3; i <= NF; i++) name = name "_" $i; print name }')
    [ "$now" != "${entry#*:}" ] || printf '%s ' "$entry"
  done
}

failed=0
for n in $(seq 1 "$runs"); do
  dir=$out/$case_name-$n
  [ ! -e "$dir" ] || die "$dir already exists"
  since=$(date +%s)
  RIG_RUST_LOG=info "$here/scratch-run.sh" "$dir" -- "${app_args[@]}" >"$out/$case_name-$n.run" 2>&1 &
  runner=$!

  pid=""
  profile=""
  for _ in $(seq 1 60); do
    sleep 1
    kill -0 "$runner" 2>/dev/null || break
    [ -s "$dir/app.pid" ] && pid=$(cat -- "$dir/app.pid")
    [ -n "$pid" ] || continue
    profile=$(compgen -G "$XDG_RUNTIME_DIR/ai.quietrabbit.app/cef-$pid-*" | head -1)
    [ -n "$profile" ] || continue
    if [ -z "$ready" ]; then
      grep -q "post-show_all state" "$dir/app.log" && break
    else
      grep -q "rig_hooks: $ready" "$dir/app.log" && break
    fi
  done
  # Time for the panes to load, paint and be composited.
  sleep 8
  { [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null; } || die "$case_name run $n: the app is not running (see $dir/app.log)"
  [ -n "$profile" ] && [ -d "$profile" ] || die "$case_name run $n: no CEF profile directory for pid $pid"
  [ -z "$ready" ] || grep -q "rig_hooks: $ready" "$dir/app.log" ||
    die "$case_name run $n: the panes never reached the asked state (see $dir/app.log); stop pid $pid"

  mapfile -t children < <(descendants "$pid")
  [ ${#children[@]} -gt 0 ] || die "$case_name run $n: pid $pid has no child processes; stop it"

  t0=""
  watch_window "$pid" "$how" || die "$case_name run $n: KWin scripting failed; stop pid $pid"
  if [ "$how" = sigterm ]; then
    sleep 1
    t0=$(date +%s%3N)
    kill -TERM "$pid"
  fi

  why=""
  closed_at=$(date +%s)
  for _ in $(seq 1 60); do
    kill -0 "$pid" 2>/dev/null || break
    sleep 1
  done
  if kill -0 "$pid" 2>/dev/null; then
    why="$why still-running"
    kill -KILL "$pid" 2>/dev/null
  fi
  took=$(($(date +%s) - closed_at))
  if [ -n "$hang" ]; then
    { [ "$took" -ge "$HANG_MIN_S" ] && [ "$took" -le "$HANG_MAX_S" ]; } || why="$why forced-after-${took}s"
    grep -q "exit_deadline: the exit cleanup did not finish" "$dir/app.log" || why="$why not-forced"
  fi
  wait "$runner" 2>/dev/null
  # systemd-coredump writes its record after the process is gone.
  sleep 3
  unwatch_window "$pid"
  [ "$how" = sigterm ] || t0=$(kwin_time close "$pid" "$since")
  removed=$(kwin_time removed "$pid" "$since")
  window_ms=""
  if [ -z "$t0" ] || [ -z "$removed" ]; then
    why="$why no-window-timing"
  else
    window_ms=$((removed - t0))
    [ "$window_ms" -le "$WINDOW_LIMIT_MS" ] || why="$why window-stayed-${window_ms}ms"
  fi
  grep -q "app exit status $want_status\$" "$out/$case_name-$n.run" || why="$why exit-status"
  left=$(still_alive "${children[@]}")
  [ -z "$left" ] || why="$why processes-left"
  record=$(journalctl -q --since "@$since" -o short 2>/dev/null |
    grep -E "Process $pid \(quietrabbit\)|quietrabbit\[$pid\]: segfault")
  [ -z "$record" ] || why="$why crash-record"
  grep -q "RunEvent::Exit" "$dir/app.log" || why="$why no-RunEvent::Exit"
  [ ! -e "$profile" ] || why="$why profile-left"

  if [ -z "$why" ]; then
    echo "PASS $case_name run $n ($how): pid $pid gone, window gone in ${window_ms} ms, process after ~${took} s, ${#children[@]} child processes gone, no crash record, profile removed"
  else
    echo "FAIL $case_name run $n ($how): pid $pid:$why"
    [ -z "$record" ] || printf '%s\n' "$record" | head -3 | cut -c1-200
    [ -z "$left" ] || echo "  still running: $left"
    coredumpctl list "$pid" --no-pager 2>/dev/null | tail -1 | cut -c1-120
    [ ! -e "$profile" ] || echo "  left behind: $profile"
    failed=1
  fi
done
exit "$failed"
