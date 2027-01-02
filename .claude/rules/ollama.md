---
paths:
  - "src-tauri/src/ollama_*.rs"
  - "src-tauri/examples/ollama_probe.rs"
  - "src-tauri/src/providers/ollama_client.rs"
  - "src-tauri/src/main.rs"
  - "scripts/ollama/**"
  - "licenses/ollama/**"
  - "src-tauri/build.rs"
  - "src-tauri/build_gate.rs"
  - "src-tauri/src/hardware_probe/support_table.rs"
  - "src-tauri/deny.toml"
---

## Dev Environment

Services:
  Ollama: QR starts its own sidecar on 127.0.0.1:21434 (see "Ollama" below).
  Never point QR at another Ollama. Use localhost, never a LAN address
  (DHCP-assigned, changes). Manual experiments against some other Ollama are
  run by hand and are never configured into QR.

## Ollama (decisions.id=840, 863, 977)
QR always runs its own bundled Ollama sidecar and never uses a user-installed
Ollama (decisions.id=840). No detect-and-reuse: a user's own Ollama is invisible
to QR's model registry, Focus eligibility and Cloud Chat, and the sidecar uses
its own models directory (QR_DATA_ROOT/ollama_models). Port 11434 is probed
only to log a GPU/RAM contention warning; it never gates or redirects the
sidecar.

Built today (ollama_sidecar.rs, ollama_ownership.rs; items.id=668; Windows differs
where "Windows ownership" below says so):
- Port: the sidecar prefers 127.0.0.1:21434 and falls back through 21435-21443
  in order (PORT_CANDIDATES), no manual port setting. Each attempt spawns with
  OLLAMA_HOST=127.0.0.1:{port} and polls /api/tags only while its own child is
  alive; a child that exits means the port is not ours, so the next is tried,
  and a 2xx that arrives after the child died is rejected. A 2xx also counts
  only when the child's own process holds every listener on the port
  (/proc/net/tcp and /proc/<pid>/fd, Linux; PROC-6; macOS differs, below); a
  listener that is someone else's means the next port. A child still alive
  after the 5 s window without answering (a slow start, e.g. GPU discovery) is stopped (provable members only), tried once
  more on the same port with a 30 s window, and no other port is tried.
  A child that is alive but not provably QR's is never waited on indefinitely:
  it is left alone and its record is kept. All ten ports failing gives
  Unavailable and an error in the log naming the ports tried; nothing is killed
  and no notice is shown (a user-facing notice is a Chat-BRAND design item).
  The winning port and the trust flag are one atomic (SIDECAR_STATE, NET-7),
  read through ollama_sidecar::port() and trusted_port(), so a read never
  pairs trust with another port. The port list is a field on
  OllamaSidecar so tests inject their own; no test binds 21434-21443.
- Binary (items.id=984): exactly one location,
  <resource_dir>/ollama/bin/qr-ollama, with libraries and the runner in
  <resource_dir>/ollama/lib/ollama. No other candidate and no PATH lookup, in
  any build. In a dev build the resource directory is target/debug. Ollama finds
  its libraries only relative to its executable (no environment override at
  0.40.19; OLLAMA_LIBRARY_PATH and OLLAMA_RUNNERS_DIR were tried and ignored).
  Never move it to a bin/ whose ../lib/ollama is /usr/lib/ollama.
- Runner check: `serve` answers /api/tags with no libraries at all, so
  start_sidecar requires lib/ollama/llama-server to be present and executable
  BEFORE spawning (StartFailure::MissingRunner). Presence is checked, not that
  it runs.
- Own HOME: every launch sets HOME=<QR_DATA_ROOT>/ollama_home (0700, created
  first; USERPROFILE too on Windows). `serve` creates .ollama/id_ed25519 there
  even with cloud off, and the GPU shader caches land in it. HOME,
  XDG_DATA_HOME, XDG_CACHE_HOME and XDG_CONFIG_HOME are not inherited, so a
  user's ~/.ollama/server.json and per-user Vulkan layers or ICD files are not
  seen. Tested with Vulkan on Linux (RX 6600) only.
- Ownership proof: QR signals a process only if it is a live, non-zombie member
  of a process group QR recorded itself AND its exe file name is qr-ollama or
  llama-server (never a plain `ollama`); an unreadable exe() is not
  provable and is never signalled. Nothing matched by command-line argument or
  environment alone is ever signalled, and the broad sweep over all processes is
  gone. The group is recorded at spawn, before readiness, in
  QR_DATA_ROOT/ollama_sidecar.pid, a JSON array of {pid, start_time, pgid,
  owner_pid, owner_start_time} (the old single-object format is ignored). Reclaim
  skips a group whose owner QR is alive, drops a record whose leader pid was
  reused (start_time differs), and for a live leader also requires the exe name,
  OLLAMA_MODELS equal to models_dir (env is an extra check, never sufficient) and
  is_orphaned; a headless group (leader gone, runner left by an abrupt stop) is
  reclaimed by member name. stop() and liveness_tick() use the same
  kill_process_group and keep the record if a provable member survives. The
  residual pid-reuse risk is documented in ollama_ownership.rs.
- Startup reclaim (items.id=586) therefore touches only recorded groups.
- Restart (PROC-7): run_sidecar owns the sidecar for the session. When it dies
  it is started again, up to MAX_RESTARTS (3) with waits of 2, 4 and 8 s; a
  stopped flag keeps a sidecar stopped at exit from coming back.
- A dead QR (PROC-4): the parent-death signal is SIGTERM, so `serve` stops its
  runner (on 0.40.19, Linux, Vulkan: with SIGKILL llama-server was left running;
  with SIGTERM nothing was, idle or mid-generation). The forced exit
  (exit_deadline forced_cleanup) also stops the live sidecar group.
- No cloud (items.id=848): every launch sets OLLAMA_NO_CLOUD=1 (sidecar_env() in
  ollama_sidecar.rs, with OLLAMA_HOST and OLLAMA_MODELS). Without it Ollama 0.40.13
  fetches its model-recommendations list from ollama.com at startup and every 4 h,
  which left a TCP connection to ollama.com open (about 90 s per refresh in the
  captures; items.id=848 first saw it last a whole 13 min run), with no user
  action, and read the user's ~/.ollama/id_ed25519 while doing so. With it:
  no non-loopback connection and no key read in idle, model load or chat. The
  variable is not on the inherited allowlist, so a user's own value cannot reach or
  override it. The capture was run on 0.40.13; on the pinned 0.40.19 the log line
  "Ollama cloud disabled: true" (in serve.log since items.id=1091) is verified in a dev build and in the release
  packages (items.id=985, 2026-12-05): idle captures on the Ubuntu 24.04 .deb,
  Fedora 45 .rpm and Ubuntu 24.04 AppImage showed no non-loopback connection by
  the sidecar.
- Allowed web origins (items.id=1035, M-6): every launch sets OLLAMA_ORIGINS to the sidecar's own
  address. Ollama can only ADD to its built-in list (localhost, 127.0.0.1 and 0.0.0.0 on any port,
  app://, file://, tauri://, vscode-webview://, vscode-file://), so a page on localhost can still call
  the unauthenticated API. This stops an inherited value widening it; it is not a lock.
  ACCEPTED FOR RELEASE 1 (Jason, 2026-12-24, decisions.id=1013): other local programs, and pages served
  from this computer, can use the model server without a password. No per-run password is built. A
  swapped model is caught by the digest pin (below).
- Log (items.id=1091, ollama_log.rs): the sidecar's stdout and stderr go to
  <QR_DATA_ROOT>/ollama_home/serve.log (0600), never to QR's own output and so not the journal. Each
  start moves it to serve.log.1; the liveness poll copies a file past 4 MiB to serve.log.1 and empties
  it (growth between two polls can pass the cap, and the slow-start window is not polled). The sidecar
  holds the file itself in append mode: a pipe through QR would SIGPIPE `serve` before it stops its
  runner. No prompt or reply text at the default level (0.40.19, checked with generate, chat and an
  over-long prompt); OLLAMA_DEBUG* is never inherited. Re-check on a pin bump.
OllamaClient::base_url() is always http://127.0.0.1:{ollama_sidecar::port()}
and never reads OLLAMA_HOST or OLLAMA_PORT (items.id=616); take the port from
ollama_sidecar::port(), never a literal. The sidecar does not inherit QR's
environment: ollama_spawn_thread.rs clears it and passes only the INHERITED_ENV
allowlist (PATH, locale, XDG_RUNTIME_DIR, XDG_DATA_DIRS, LD_LIBRARY_PATH, the
CUDA/ROCm/HIP/HSA/Vulkan device-selection variables,
HTTPS_PROXY/NO_PROXY/SSL_CERT_*) plus QR's own OLLAMA_HOST, OLLAMA_MODELS,
OLLAMA_NO_CLOUD and HOME. No user OLLAMA_* variable reaches the sidecar in
R1, so a user's OLLAMA_VULKAN or OLLAMA_IGPU_ENABLE has no effect on it until
QR has its own setting. wait_for_ready counts a 2xx only if the sidecar child
is still running when it arrives. Tests aim OllamaClient at a mock listener with
ollama_sidecar::force_port_for_test / ForcedPortGuard, not the environment.

Single instance (decisions.id=863, items.id=667), built in main.rs: a second
launch raises the first window and exits. tauri-plugin-single-instance is pinned
=2.4.5 (2.5.x needs tauri 2.12) and registered first in the Tauri builder,
release builds only (cfg(not(debug_assertions)), no override in a shipped
build), after doc_parse::dispatch_parse_mode and dispatch_cef_subprocess; a
test in main.rs pins that order. It initialises inside `.build()`, so the
second process starts no CEF, data-directory work, sidecar, reclaim or pidfile
record. Callback: raise_main_window shows the main window, unminimizes it only if
minimized, focuses it, and logs and returns if the window does not exist yet.
Limits, accepted: the lock is a name on the D-Bus session bus (Linux), derived
from the identifier, so it is per login session, ignores HOME/XDG, and does
not cover two OS users or a separate bus; with no usable session bus it fails
open and a second instance starts, silently; a malformed
DBUS_SESSION_BUS_ADDRESS panics plugin 2.4.5 at launch. Wayland may only flag
the window as demanding attention. A relaunch while the old process is still
cleaning up starts normally: tauri runs the plugin's Exit hook, which releases
the bus name, before the app's own exit handler (items.id=1020; checked on a
release build on one data directory, close and SIGTERM). Both instances then
rewrite ollama_sidecar.pid without a cross-process lock; a lost record is
possible in principle and was not seen. Windows and macOS are unverified
(items.id=700, 701). deny.toml ignores RUSTSEC-2026-0370/0371/0372 (zbus 5 pin).

## Windows ownership (items.id=1045, decisions.id=999)
Type-checked and linted from Linux (build-and-ci rule file). Linked and run on a
Windows 11 machine on 2026-12-13 (QUIET_RABBIT_ARCHITECTURE.md). The connection
check below (items.id=1075) has not been run there.
- ollama_job.rs takes ollama_ownership.rs's place: lib.rs gives it that name on
  Windows, so callers are the same. Both hand out a SidecarGroup (unix: the pgid;
  Windows: the job) with kill_process_group, record_spawn, remove_record,
  reclaim_orphans and stop_live_group_before_exit. The names a member may have are
  in ollama_members.rs for both.
- One Job Object per start, KILL_ON_JOB_CLOSE and no other limit, handle not
  inheritable. `serve` is created suspended with no console window, assigned,
  then resumed (threads found by a ToolHelp snapshot: std's thread handle is
  unstable). A child that cannot be assigned is killed before it runs.
- Membership is the ownership proof: no name match, no pidfile, no reclaim. A
  member not named qr-ollama or llama-server is logged and ended with the rest.
  The kernel ends the job when QR ends for any reason. No graceful stop.
- Ollama puts each runner into its own job (llm/runner_job_windows.go at 0.40.19)
  and kills the runner if that fails, so ours must stay nestable: no UI limits.
  Its GPU discovery runners are only in ours.
- Port (PROC-6): every listener on the port (GetExtendedTcpTable, IPv4 and IPv6)
  must be the sidecar's own pid.
- Environment: WINDOWS_INHERITED_ENV, compared ignoring case. USERPROFILE,
  APPDATA, LOCALAPPDATA, TEMP and TMP point into ollama_home (created first), and
  `serve` starts with ollama_home as its current directory.
- Bundle layout: the staged bin/qr-ollama.exe + lib/ollama needs no change. At
  0.40.19 Ollama on Windows searches <exe dir>\lib\ollama, then
  <exe dir>\..\lib\ollama (ml/path.go, llm/llama_binary.go; read, not run).
- examples/ollama_probe.rs starts the sidecar with no window or account, for a
  check on a real machine.

## macOS port ownership (items.id=1074, PROC-6)
ollama_mac_ports.rs, through libproc (libc calls; the socket structs are copied from XNU
sys/proc_info.h, sizes asserted at compile time). Without root another user's descriptors cannot be
read, so the proof is positive: the child holds a LISTEN socket on exactly IPv4 127.0.0.1:port, which
takes connections over any wildcard, and a second exact bind needs SO_REUSEPORT on both. A visible
listener on the port that is not one of the child's sockets (matched by soi_so) is Foreign. Anything
not read in full is Unknown: a list that never fits, a socket record of another length, an unreadable
child. Another process that cannot be read is skipped. A descriptor closed mid-scan makes the scan
not whole, so it is made again, up to SCAN_ATTEMPTS (3); only a whole scan is judged. The verdict is a pure function tested on every
system; the libproc calls and XNU rules run only in the macOS job (platform-ci.yml, sidecar lib tests
only). Real hardware and the signed app: items.id=701. Listener ownership is checked at readiness;
each later connection is checked on its own (below).

## Connection check (items.id=1075)
A port the sidecar lets go of (it died, or closed its listener) can be taken before the liveness tick
withdraws trust, so trust alone never lets a byte out. All three OllamaClient reqwest clients come from
ollama_client::sidecar_client_builder(): a connector_layer (ollama_sidecar/conn_proof.rs) that, on each
new connection and before anything is written, requires the server end with local
127.0.0.1:<trusted port> and peer = this connection's local address to be held by the sidecar's pid.
- Linux: the row in /proc/net/tcp and its inode among /proc/<pid>/fd. Windows: the owning pid in
  GetExtendedTcpTable's connection table. macOS: the child's socket records (ollama_mac_ports).
- No addresses, another holder, or not seen after 50 tries 10 ms apart (an unaccepted connection has
  no holder yet): the connection is refused. Trust is not withdrawn by a refusal.
- Another holder is final at once on Windows, but on Linux only after 10 looks in a row (about 90 ms).
  inet_accept gives the socket its inode (sock_graft) inside do_accept, and the descriptor is installed
  only after that returns (net/socket.c), so the sidecar's own connection can show an inode its fd list
  does not have. Reproduced on 7.4 by stalling accept4 on the peer-address copy. macOS never answers
  "another holder" here: only the child is read.
- pool_max_idle_per_host(0): no connection is reused, so none outlives the sidecar it was proven for.
- A refusal shows as the existing unavailable errors: OllamaUnavailable from generate and chat,
  SidecarUntrusted from pull and delete.
- SIDECAR_STATE holds port, trust flag and pid in one AtomicU64.
- Not covered: the readiness probe (wait_for_ready) sends no user data and runs before trust exists.
  What `serve` and its runner say to each other is Ollama's.
- Never give a client that reaches a trusted sidecar loopback_client_builder() directly. A source test
  holds OllamaClient to the helper. Tests with a mock listener use force_trust_for_test, which names
  the test process as the sidecar.
- Run on Linux (with the pinned Ollama) and the macOS job's `ollama_sidecar::` filter once pushed; no
  CI job runs it on Windows.

## The pinned bundle (items.id=984, decisions.id=977)
- Pin: scripts/ollama/pin.json (version, and per platform the asset, size and
  SHA-256). scripts/ollama/stage_ollama.py (Python 3.11+, `zstd` for Linux)
  accepts an archive only if it matches BOTH that hash and upstream's
  sha256sum.txt, and stages the gitignored src-tauri/resources/ollama/
  (bin/, lib/ollama/, licenses/, THIRD_PARTY_NOTICES.md, qr-stage.json).
- Left out: CUDA and ROCm (no GPU pack in R1; decisions.id=988), macOS mlx_metal_*, and
  Linux libgomp (at 0.40.19 no retained ELF needs it; CPU-only and Vulkan runs
  passed without it; the script fails if a retained file names it). Baseline GPU
  access on Linux and Windows is Vulkan only. An unknown directory under
  lib/ollama stops the script, so a new backend is looked at.
- Build: tauri.conf.json bundles resources/ollama/ as ollama/ (there is no
  externalBin). build.rs checks the stamp against the pin: a release build fails
  without a match, with no opt-out; a debug build warns and drops the resource
  (the test jobs never stage, so they build this way). Both absent-resource
  overrides go into ONE TAURI_CONFIG merged with any value already set. build.rs also removes
  target/<profile>/ollama and qr-ollama before tauri-build copies. A copy that cannot be removed
  fails the build, except in a Windows debug build (a running program cannot be deleted there):
  that warns and copies no new Ollama over it (items.id=798).
- tauri-build copies with fs::copy, so the SONAME symlinks become full copies.
  The packages do the same. ACCEPTED for R1 (items.id=985): the 10 symlinks
  ship as identical copies, +27,907,280 B unpacked per package;
  de-duplication is not planned.
  scripts/release/check_ollama_files.py holds each package to the staged tree
  (the build-and-ci rule file, "Linux releases"). Signing is unverified.
- Notices: licenses/ollama/ (copied into the bundle). Ollama's own MIT text is a
  section of lib/ollama/GO_LICENSE; the script asserts it. The Microsoft VC++
  DLLs' redistribution terms are unchecked (before the Windows release,
  items.id=951).
- Bumping the pin: new hashes from upstream's list, re-check the libgomp and
  directory rules, THIRD_PARTY_NOTICES.md, MEMBER_EXE_NAMES against the running
  process names, on Windows llm/runner_job_windows.go and ml/path.go (above),
  OLLAMA_SUPPORT_TABLE_VERSION (a test keeps it equal to the pin),
  and the "Ollama cloud disabled: true" line in serve.log and idle capture
  (decisions.id=931).
- In a dev build the sidecar inherits cargo's LD_LIBRARY_PATH, so llama-server
  loads CEF's libvulkan.so.1 from the build directory instead of the system
  loader (observed, works). Packaged (items.id=985): the .deb and .rpm sidecar
  has no LD_LIBRARY_PATH when the user has none. The AppImage's sidecar inherits
  AppRun's LD_LIBRARY_PATH, PATH and XDG_DATA_DIRS; on Ubuntu 24.04 its CPU
  runner still mapped only package and system libraries.

Packaged layout (items.id=985, release job .deb, .rpm, AppImage): the sidecar
runs <resource_dir>/ollama/bin/qr-ollama serve on 127.0.0.1:21434, nothing is
under /usr/lib/ollama, and generation used the package's runner (CPU in VMs; on
an RX 6600, from the extracted .deb, 29 of 29 layers on Vulkan through the
system libvulkan.so.1, the integrated GPU dropped).

Related: where the guard does not apply
(debug builds, no session bus, another OS user or bus) a second QR instance on
the same data directory starts a second sidecar on the next free port and its
record is kept apart from the first's (neither is signalled).

## Model digest pins (items.id=1035, M-6)
providers/curated_models.rs PINNED_MODEL_DIGESTS holds the manifest digest (sha256 of the manifest,
what /api/tags reports) for each curated model, the OCR model and the search model (items.id=1098:
SEARCH_MODEL_TAG, embeddinggemma; not a curated chat model; /api/embed with truncate=false; see
chat-search.md). Changing a model means changing its
line, reviewed like code. The digest is checked after a pull and before every generate and chat call,
and any difference or unreadable list refuses the call. The checks ask providers/pin_set, which adds the
signed-in account's pins for models it added (library-models.md); the compiled ones win. A pulled copy is deleted only on a real
mismatch (ollama_client verify_pulled_model); if the list cannot be read the install fails, the copy
stays and the model is not marked installed. The OCR model is not curated and has no providers row; it is
pulled only by download_image_reader_model (items.id=1090; see image-text.md).

MAC BUILDS AND RENAMES (items.id=1105). One library name can hold a second build that only Apple chip
Macs pick (MLX, another digest): check each name for one BEFORE pinning it, and again at a pin bump of
Ollama. The rule and the state of each name stand at the pins. A name that changes for this goes into
RENAMED_MODELS: providers/local_model_reconcile.rs carry_renamed then gives a copy on disk its new name
at the next start (/api/copy, check of the digest, /api/delete of the old name), with no download. Run
against a real 0.40.19 server with made-up files on Linux, 2027-01-02: both names show one digest, the
files stay when the old name goes, and go with the last name.

## Cut-off answers (items.id=1028, NET-9)
An answer with done_reason "length" (stopped at num_predict or the context window) is
CompletionStatus::Truncated on /api/generate and /api/chat, never Complete. The Writing Assistant
draft guard reads it (writing-assistant rules).

## Loopback clients (items.id=1029, audit M-4)
Every reqwest client aimed at the sidecar is built by ollama_client::loopback_client_builder()
(no_proxy, no redirects): reqwest applies HTTP_PROXY and the system proxy to 127.0.0.1 too. A scan
test allows no other Client::builder() in ollama_client.rs or ollama_sidecar.rs. OllamaClient's own
clients add the connection check (above).

## Inference calls (items.id=1034, NET-3, decisions.id=997)
generate() and chat() ask for a streamed reply and return it whole. There is no
total time limit: FIRST_OUTPUT_WAIT (900 s) for the first line, which covers
loading the model and reading the prompt, and STALL_WAIT (60 s) between lines.
A timeout is never retried, and once a reply has started no failure is retried.
One NDJSON line is capped at 2 MiB and the reply text at 8 MiB (review R34-3); past either the call
ends as OllamaInvalidRequest, which keeps its message and is neither retried nor offered to an external
service. chat() sends num_predict like generate().
Before the first line, an error other than a timeout keeps its retryable class. A load failure there
(LOAD_FAILURE_WORDS, read from 0.40.19's source, not seen from a running Ollama; re-read at a pin
bump) is OllamaLoadFailed, with the same sentence as a generation failure; the server's text is
read from a failed status's body (64 KiB at most) and never logged, stored or shown (items.id=1105).
A plain local chat reply is passed on as it arrives (`generate_streamed`, items.id=1080, see the
local-reply-stream rule); every other local call is shown when it is whole. A
run waiting for the one inference slot gives up after 60 s ("busy"), and ingest
and extract calls do not take the slot: Ollama queues them behind a reply in
progress (seen: 16.7 s), so their own first-output wait includes that queue.

## Speed and keep_alive (items.id=1064)
- The final line's eval_count, eval_duration, prompt_eval_count, prompt_eval_duration and
  load_duration are kept on LocalTiming.figures (generate_timed, generate_streamed); the
  executor turns them into the user's model speed (providers/model_speed.rs). LIVE NOT
  CHECKED: the values a real 0.40.19 sends.
- The executor's client sends keep_alive RUN_KEEP_ALIVE ("10m") with every generate call of a
  run, so one model's next step does not load it again after a gap. Other clients send none
  (Ollama's 5 minutes). The resolver stays pure: nothing reads which model is loaded.

## Thinking off (items.id=1100)
The /api/generate and /api/chat bodies carry `"think": false`, with no /api/show lookup: on 0.40.19
only `true` is refused for a model without thinking. A new body that writes text sends it too (a source
test counts the `"stream": true` bodies); embed and the unload request send none. The `thinking` field of
an answer is never read, so it reaches no reply, row or log. At the plain chat's 512 tokens, hidden
thinking emptied or cut replies of qwen3.5:4b and gemma4:e4b without the field (measured 2026-12-25).
Re-read GenerateHandler and ChatHandler (server/routes.go) at an Ollama bump.

## Unload when the key leaves (items.id=1029)
- A key-leave observer (main.rs) runs unload_when_key_left on a task: keep_alive 0 for each model in
  /api/ps, then, if the account still has writer leases (an idle lock lets runs finish), again once
  they are gone, unless the same account has signed in again.
- On the pinned 0.40.19 (checked live, Linux, Vulkan): keep_alive 0 during a generation returns at
  once, the generation completes, then the model unloads. A later request with no keep_alive loads it
  again for the default 5 minutes. Re-check on a pin bump.
