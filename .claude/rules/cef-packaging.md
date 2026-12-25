---
paths:
  - "src-tauri/cef_stage.rs"
  - "src-tauri/tests/cef_stage.rs"
  - "src-tauri/build.rs"
  - "src-tauri/build_gate.rs"
  - "src-tauri/Cargo.toml"
  - "src-tauri/tauri.linux.conf.json"
  - "src-tauri/src/cloud_chat_gpu_pane/sandbox.rs"
  - "src-tauri/src/cloud_chat_gpu_pane/bootstrap.rs"
  - "src-tauri/src/cloud_chat_gpu_pane/command_line.rs"
  - "src-tauri/src/cef_helper.rs"
  - "scripts/release/repack_appimage.py"
  - "src-tauri/tests/sandbox_probe.rs"
  - "scripts/cef/**"
---

## CEF in the Linux packages (items.id=996, decisions.id=981)

The binary NEEDs libcef.so. CEF reads icudtl.dat, the V8 snapshot, the paks and
locales/ from the directory of the libcef.so that was loaded, so they always
travel together. A package can pass `ldd` and still be unable to start CEF.
The checks read file layout and `ldd` only; packaged runs are recorded in the
linux-packaging rule file (items.id=985).

### The subprocess helper and WebKitGTK (items.id=985 found it, items.id=1010 fixed it)
CEF requires its zygote to have one thread. Debian 12's WebKitGTK
2.50.6-1~deb12u2 starts one from a load-time constructor (libwebkit2gtk
call_init, then JavaScriptCore pas_scavenger, pthread_create; the same frames on
Debian 12 with the .deb and with the AppImage, which bundled that library), so
when the app binary was the zygote both zygotes trapped and the app exited at
start. A refused sandbox hid it, because no zygote starts.

- **CEF children run `qr-cef-helper`, not the app** (src/cef_helper.rs, a second
  `[[bin]]`). It links CEF only. NEVER let it use quietrabbit_lib or anything
  that brings in GTK or WebKit; the package check fails if its library closure
  holds either.
- It sits beside the app binary (tauri-cli packages every `[[bin]]`; usr/bin in
  all three formats) with the app's RUNPATH. bootstrap.rs sets
  `Settings.browser_subprocess_path` to it. A release build without the file
  leaves CEF unavailable; a debug build falls back to the app binary with a
  warning (`cargo tauri dev` builds the app binary alone: `cargo build` makes
  the helper).
- Command-line handling is cloud_chat_gpu_pane/command_line.rs, compiled into
  both binaries (the helper includes it by path). Keep it free of `crate::` and
  `super::` and of dependencies other than `cef`.
- `--browser-subprocess-path` on the app's command line is on sandbox.rs's
  refused list.
- A RELEASE build also leaves CEF unstarted, on every platform, for `--remote-debugging-port`,
  `--remote-debugging-pipe`, `--disable-web-security`, `--ignore-certificate-errors` and
  `--ignore-certificate-errors-spki-list` (items.id=1091, sandbox::refused_release_switch). Debug builds
  accept them, so every CDP step needs a debug build. Other switches still pass (decisions.id=935).
- main() still calls dispatch_cef_subprocess(): it serves a debug build without
  the helper.
- Seen on the development machine (headless KWin, debug build and a local
  AppImage): every CEF child ran the helper, zygotes had one thread, renderers
  seccomp 2 in their own user, PID and network namespaces, hardware WebGL2.
  Renderers keep `--type=zygote` in /proc/<pid>/cmdline, as before; their
  EXECUTABLE is now qr-cef-helper, so a check that selects CEF processes by the
  app's name misses them.
- A run in which DevTools (`Target.createTarget`) opened an extra window exits
  133 on SIGTERM, with or without the helper; without one it exits 0. A test
  artifact: do not use that call before judging a clean exit.

### wry's click handlers on QR's webview (items.id=227, 1010)
The pane host moves QR's webview, after which tauri-runtime-wry's own
button-press and touch handlers panic on a click. They are removed first
(signal_removal.rs): `g_signal_handler_find` by signal id, then disconnect by
handler id. NOT `g_signal_handlers_disconnect_matched` with
`G_SIGNAL_MATCH_ID` alone: it matches nothing before GLib 2.78 (Debian 12 has
2.74), which crashed linux-dryrun-9's .deb there. If a handler remains, the pane
host is not installed, the webview is not moved and the pane commands answer
"Cloud Chat is unavailable" (bootstrap.rs `PANE_HOST_SKIPPED`). The `release_`
tests there run against GLib 2.74 only in the debian:12 `tests` leg.

### libwayland in the AppImage (items.id=1010)
A bundled libwayland-* stopped the CEF GPU process from getting an EGL display
on Garuda, and WebGL was off; removing it restored hardware WebGL2 (removing
libffi, libelf or libzstd instead did not). linuxdeploy ignores
LINUXDEPLOY_EXCLUDED_LIBRARIES (tried again for items.id=1010), so
scripts/release/repack_appimage.py removes the files after bundling and packs
again with the pinned plugin and runtime, failing unless nothing else changed
(it also makes .DirIcon relative, items.id=654).
The package check fails on any libwayland-* in an AppImage. The AppImage
therefore needs the host's libwayland.

### NSS and NSPR in the AppImage (items.id=1010)
The AppImage needs the host's NSS and NSPR. NSS loads libsoftokn3 and its other
modules from the host by name; linux-dryrun-10 bundled libnssutil3 but no
softokn, so on Garuda the host's softokn3 asked for NSSUTIL_3.108, which the
bundled file lacks, and the app aborted when Cloud Chat opened
(crypto/nss_util.cc, nss_error=-5925). repack_appimage.py removes the whole
family (libnss3, libnssutil3, libsmime3, libnspr4, libplc4, libplds4) at any
depth, and the package check fails if one reappears. In dry run 10's AppImage
only libcef.so needed them from outside the family (at most NSS_3.30 and
NSSUTIL_3.12.3).
- A host without libnss3 or libnspr4 (libsmime3, libnssutil3, libplc4 and
  libplds4 likewise are NEEDED): the app does not start at all. The binary needs
  libcef.so, so the dynamic loader exits 127 before main, naming the library on
  stderr; a desktop launch shows nothing. The CEF-unavailable path
  (items.id=646) cannot catch it. Measured on Garuda with libnss3 and libnspr4
  each masked.
- libsoftokn3 missing alone (a separate package on Fedora, nss-softokn): the
  loader is satisfied. NSS_NoDB_Init failed with it masked on Garuda; that Cloud
  Chat would then abort the app, not report unavailable, is inference.

### Staging (release builds)
- build.rs calls cef_stage::stage() in a Linux release build. It fills the
  gitignored src-tauri/resources/cef/: the files in cef_stage.rs (STRIPPED,
  COPIED) plus every locales/*.pak. Only the three libraries are stripped
  (`strip --strip-unneeded -o`, so binutils is a release build need); cargo's
  CEF directory is never written.
- No opt-out. The build panics on a missing listed file, a missing
  locales/en-US.pak, fewer than 220 locale .pak files (MIN_LOCALES), a failed
  or empty strip, or any file on neither the shipped nor the NOT_SHIPPED list.
  Locales other than en-US are not listed by name: the floor is what notices a
  bump that drops languages (decide, then change MIN_LOCALES). A larger set is
  fine, and a set that swaps names while keeping the count passes.
- resources/cef-stage.json (beside the stage, so never packaged) records the
  source sizes and times, the strip version and the staged sizes; a match skips
  the work.
- Debug builds drop the bundle entry and ship no CEF. `cargo tauri dev` loads
  cargo's own copy through LD_LIBRARY_PATH. A `--debug` package is not
  supported.
- Not shipped: chrome-sandbox and build inputs. QR never ships or uses that
  setuid helper (decisions.id=984, "The Linux sandbox" below).
- CREDITS.html from the same CEF download ships in the stage. It does not hold
  CEF's own licence text; that and the combined notices are items.id=600.

### Version bumps (decisions.id=935)
`cef` and the direct `cef-dll-sys` dependency are bumped together; no path is
edited by hand. cef-dll-sys is direct only so that build.rs receives
DEP_CEF_DLL_WRAPPER_CEF_DIR, the directory the binary links against. A version
`cef` does not accept fails resolution on the crate's `links` key. If a bump
adds or drops a runtime file, the release build says which: decide, then change
the lists in cef_stage.rs, the spelled-out list in tests/cef_stage.rs and the
one in scripts/cef/check_package.py.

**The archive pins move with every bump** (items.id=1037). There is one per
platform (items.id=700): cef-archive-pin.txt is Linux x86_64, and
cef-archive-pin-windows64.txt, -macosarm64.txt and -macosx64.txt are the others;
src-tauri/cef_pin.rs PINS maps each target to its file, a target without one is
refused, and tests/cef_pin.rs fails unless all name one cef-dll-sys, CEF and
Chromium version. Each holds the archive's SHA-256, its Chromium version
and the date CEF built it. After the crates are bumped,
`python3 scripts/cef/record_pin.py --pin <file> --work-dir <dir> --write`, once
per pin file, rewrites those lines (two downloads of each archive: about 1.6 GB
for the four at 158.0.7; ask first). Matching downloads do not show the file is
authentic: CEF publishes no signature. fetch_cef.py and tests/cef_pin.rs fail
while the pin names another cef-dll-sys than Cargo.lock. CI and release builds
fetch through fetch_cef.py and set QR_REQUIRE_PINNED_CEF=1, so build.rs refuses
any other CEF folder; a developer build does not set it. The gate reads the
marker file, not the unpacked bytes.

Off Linux (items.id=700), read in the 158.0.7 archives, nothing of them run: the
Windows one has Release/ and Resources/ like Linux's; the macOS ones have no
Resources/ at the top, and Release/ holds "Chromium Embedded Framework.framework"
(no symlinks), which fetch_cef.py leaves as download-cef does. The framework's
Info.plist has no LSMinimumSystemVersion; its Mach-O header says minos 13.0 on
both architectures, below QR's 14.0 (decisions.id=1004).

**Bumping, in order** (decisions.id=935): the check's output names the newest
CEF build and crate; take the newest CEF that has a crate. Using a newer CEF
patch under an older crate is untested. Then Cargo.toml (`cef`, `cef-dll-sys`)
and Cargo.lock, the pin, the file lists above, and the re-checks below. Nothing
opens the bump by itself.

### The currency check (items.id=1037)
scripts/cef/check_chromium_currency.py runs daily (cef-currency.yml, with
--scheduled: an exploited flaw fails at once) and before every release build
(linux-release.yml, with the 7 days); its module doc states the two
rules. It reads Google's VersionHistory API, CISA's KEV catalogue and each
flaw's CVE record, never release-note prose, and exits 2 when it cannot check.
- **Which line.** CEF builds even milestones only. An ordinary branch gets fixes
  for about two weeks in Chrome stable, an Extended Stable one (152, 156, 160)
  for about eight (chromiumembedded.github.io/cef/branches_and_building). Bump
  to Extended Stable milestones only. The pin's 158 is an ordinary one, kept
  until CEF 160 (items.id=1037 decision 1).
- **Extended Stable is Windows and macOS only** at Google (`linux` answers HTTP
  400), so a Linux pin is judged by the `win64` extended releases.
- **A release counts at a rollout fraction of 0.2.** Early stable entries go up
  to 0.1 and split rollouts start at 0.2475 (seen for Chrome 159, December 2026).
- **KEV product names are not enough**: Chrome flaws are filed as "Skia", "Dawn"
  and, under vendor "WebRTC", "WebRTC".
- **kev-fixed-versions.txt**: `CVE | version | source URL | date added`, for a
  Chromium flaw whose CVE record names no version. Chat-PM reviews every line.
  Remove a line when the check says the record now names one.
- **kev-waivers.txt**: `CVE | decisions.id=N | added | expires`, at most 14 days,
  refused once any stable CEF build for the platform has the fix. That includes
  a build on an OLDER Extended Stable milestone with the backport, and one with
  no crate yet.
- **Fixtures** in scripts/cef/fixtures/ are trimmed real responses; `--self-test`
  builds its cases from them.
- Each pin is judged (PIN_FILES); a new platform's pin is added there.

**Re-compare the sandbox probe and switch list with the new Chromium tag on
every bump** (decisions.id=984): cloud_chat_gpu_pane/sandbox.rs copies
`CanCreateProcessInNewUserNS` (sandbox/linux/services/credentials.cc), the id
map writes (namespace_utils.cc), the selection order
(zygote_host_impl_linux.cc) and the sandbox switch names (the two switches.cc
files its module doc names). Last compared: 158.0.8127.108. Drift should end in
an abort or a needless refusal, not in an unsandboxed browser; a NEW
sandbox-disabling switch is the exception, which only the comparison finds.

**Re-check the GPU process on every bump** (decisions.id=986): whether
`FilePermissionsForGpu` (content/common/gpu_pre_sandbox_hook_linux.cc) or the
allow-threads policy changed (`ShouldAllowThreadsDuringSandboxInit` in
sandbox/policy/linux/sandbox_linux.cc, and whether `StartSandboxLinux` in
content/gpu/gpu_main.cc now sets `allow_threads_during_sandbox_init`), and, on
a hardware run, whether the GPU process now shows seccomp 2 with WebGL working
("The GPU process" below). Also whether `features::kGpuInitOptimization`
(gpu/config/gpu_finch_features.cc) is still off by default: it swaps
`GpuInitLegacy` for `GpuInit2`. Last compared: 158.0.8127.108.

**Re-check the pane scale behaviour on every bump** (items.id=1006): whether
GetScreenInfo's device scale factor still has no effect, and Chromium's page
zoom limits (the cloud-chat-pane-scale rule file, "Re-checking").

**Also on every bump:** the name lists in command_line.rs (its module doc has
the method), the no-Google-host capture, a soft navigation in a pane,
`scripts/rig/close-check.sh` in all five cases, and by hand typing, Ctrl+W and
one real sign-in. Compare the runtime file names, the locale count and
`libcef.so`'s NEEDED and glibc versions with the old download. To run the old
CEF beside the new one for a comparison, see scripts/rig/README.md
(scratch-run.sh puts the binary's own folder first on the library path).

### The Linux sandbox (items.id=647, decisions.id=860 and 984)
- CEF runs with no_sandbox 0 and Chromium's user-namespace sandbox only.
  Windows and macOS keep 1 until items.id=648.
- Chromium aborts the app when it has no usable sandbox, so initialize_cef
  first refuses sandbox-disabling command-line switches, then runs this binary
  as a probe (`--qr-probe-userns`, dispatched in main() before any thread).
  Either failure leaves CEF unavailable (items.id=646); nothing turns the
  sandbox off. The reason is logged (a release build logs only with RUST_LOG).
- Any binary that calls initialize_cef must call dispatch_probe_mode() first;
  without it the probe fails and CEF stays unavailable.
- tests/sandbox_probe.rs: where the host restricts user namespaces the pass
  case is not asserted, and without a usable bwrap the real refusal case does
  not run; both say so on stderr. It runs both on the development machine.
- `target/<profile>/` holds cargo's chrome-sandbox copy, not root-owned setuid.
  If Chromium ever picked it, it would abort; the probe does not look at it.
- A passing probe does not prove the zygote's later namespaces and seccomp
  start ("WebKitGTK and the zygote" below). On Ubuntu 24.04 the installed .deb's
  renderers ran at seccomp 2 under the profile (items.id=985). The .deb install script and AppArmor profile are in the
  linux-packaging rule file (items.id=1002).
- Measured on the development machine, before items.id=1010 (debug build, AMD, AppArmor off,
  156.0.8078.80): renderer processes run with seccomp 2 on every thread in
  their own user, PID and network namespaces, and no process has
  --no-sandbox. The GPU process does not run sandboxed ("The GPU process"
  below, with what items.id=619 asserts). The renderer result held again on
  158.0.8127.108 (items.id=1049, debug build).
- A script that stops the app signals the browser process only. SIGTERM to
  every `quietrabbit` process kills the zygotes, and the browser then aborts
  with "GPU process isn't usable".

### The GPU process (items.id=1007, decisions.id=986)
**On Linux the GPU process runs unsandboxed for R1, by decision
(decisions.id=986).** It has no seccomp filter and shares the browser's user,
PID and network namespaces. Stock Chromium (158.0.8127.88, the distribution's
build) on the development machine shows the same. That is context, not
protection: do not describe the GPU process as sandboxed or as safe. Public and
product wording may claim no more than that the page-rendering processes are
sandboxed.

Measurements here are from one development machine (KDE Wayland, AMD RX 6600,
Mesa 26.3.1, debug build, CEF at 156.0.8078.80), one run per configuration,
unless said otherwise. Source citations are at Chromium tag 156.0.8078.80.
On 158.0.8127.108 (items.id=1049) only the default configuration was run again:
GPU process seccomp 0, WebGL2 naming the RX 6600. The other configurations
below were not repeated. The cause and hook sources were compared and give no
reason to expect a change; the method named below is `GpuInitLegacy`'s there.

**Cause.** Mesa's radeonsi driver starts threads during GL initialization,
which Chromium runs before it starts the GPU sandbox
(gpu/ipc/service/gpu_init.cc, `GpuInit::InitializeAndStartSandbox`).
`StartSandboxLinux` (content/gpu/gpu_main.cc) stops Chromium's own watchdog and
trace threads, then calls `InitializeSandbox`
(sandbox/policy/linux/sandbox_linux.cc) without setting
`allow_threads_during_sandbox_init`. With more than one thread, for the GPU
process it logs "InitializeSandbox() called with multiple threads in process
gpu-process" as a warning and skips the sandbox, unless
--gpu-sandbox-failures-fatal makes that fatal.
- At that check there were the main thread and 15 Mesa threads: cs0, disk$0,
  sh0, sh_opt0, traceq0, gdrv0, gl0 and sh1 to sh8.
- Setting mesa_glthread=false, GALLIUM_THREAD=0, MESA_SHADER_CACHE_DISABLE=true,
  RADEON_THREAD=false and an empty MESA_GPU_TRACES together took the whole
  process from 25 threads to 22, still unsandboxed. In the Mesa 26.3.1 source
  read, the "cs", "sh" and "sh_opt" queues are created with no option around
  them.
- X11 and ANGLE on Vulkan also ran unsandboxed, with WebGL working.
- --gpu-sandbox-failures-fatal=yes: the GPU process crashed three times, then
  ran with GL disabled and WebGL off.

**--gpu-sandbox-start-early is no fix.** It gave seccomp 2, then ANGLE failed
to get the EGL display and Chromium went on with GL disabled and WebGL off, the
app still running; also with X11, with ANGLE on Vulkan (a Vulkan "incompatible
driver" error) and with libEGL_mesa preloaded. WebGL is needed
(items.id=327).
- In source (content/common/gpu_pre_sandbox_hook_linux.cc),
  `FilePermissionsForGpu` adds the AMD, Mesa and EGL paths only inside its
  `IsChromeOS()` branch, and radeonsi is preloaded only there. Desktop Linux
  gets /etc/drirc, fixed Vulkan ICD file names, /dev/shm, /dev/dri/card0 to 9,
  NVIDIA device files and the SwiftShader library: no /dev/dri/renderD* and no
  glvnd directory.
- **Inference:** those denials cause the failure. Measured: under the switch,
  strace shows the seccomp filter trapping opens of /dev/dri/renderD128,
  /etc/glvnd/egl_vendor.d and /usr/share/glvnd/egl_vendor.d, and stock
  Chromium logs "Could not dlopen native EGL: libEGL.so.1: cannot open shared
  object file: Permission denied". The results returned for the trapped opens
  were not captured.
- Also inference, for the Vulkan error: the list names
  radeon_icd.x86_64.json and this system has radeon_icd.json.

**Finding it in CEF.** The GPU process's cmdline has --no-zygote-sandbox and
its parent's does too. It keeps --type=zygote; --type=gpu-process never appears
(stock Chromium does use it).

**What items.id=619 asserts:**
- Select CEF children by executable `qr-cef-helper` (items.id=1010).
- a. Renderers: /proc status Seccomp 2 on every thread, and ns/user and ns/pid
  differ from the browser's. Renderers keep --type=zygote in
  /proc/<pid>/cmdline, so do not select them by --type=renderer.
- b. No process carries --no-sandbox, --disable-gpu-sandbox or another switch
  that sandbox.rs refuses, except the two that Chromium itself puts on child
  processes: --service-sandbox-type=none on utility processes (seen on the
  network service), and --no-zygote-sandbox on the unsandboxed zygote and on
  the GPU process forked from it. decisions.id=986 names only the first; the
  second is also on the refused list, so without it this check always fails.
  Both were the only hits in a scan of the app's child processes with no pane
  open.
- c. On a run with a hardware GPU: in the pane page, over CDP, create a webgl2
  context and read its renderer (WEBGL_debug_renderer_info,
  UNMASKED_RENDERER_WEBGL). The context must exist and the string must name the
  real GPU, never empty, Disabled, SwiftShader or llvmpipe (on the development
  machine it contains "ANGLE (AMD" and "AMD Radeon RX 6600"). This catches a GPU
  process that is sandboxed only because GL was dropped. CEF 156's
  SystemInfo.getInfo featureStatus has no webgl2 key (items.id=1010), so it is
  not the test. The Fedora guest has no GPU: "not assertable" there, and a VM
  without a GPU must say so.
- d. The GPU process's seccomp value: recorded and printed on each run, with no
  pass or fail. 2 with c passing means the process is sandboxed on that setup:
  report it, because decisions.id=986 is then to be revisited.
- **Never assert GPU namespaces, and never assert that the GPU process's
  seccomp is 0 or 2.** Even with seccomp 2 under --gpu-sandbox-start-early it
  shared the browser's namespaces.

Not verified: other GPUs and drivers, other distributions, VMs, packaged
builds, official Google Chrome, a provider login under any of these switches,
and whether a CEF built to allow threads at sandbox start would work.

### Layout and library path
- The bundle settings are in tauri.linux.conf.json, which Tauri merges over
  tauri.conf.json; the removal build.rs makes through TAURI_CONFIG applies on
  top of the merged result.
- .deb and .rpm: usr/lib/Quiet Rabbit/cef/. Every Linux build has the RUNPATH
  entry $ORIGIN/../lib/<productName>/cef, with or without the Privacy Filter.
- AppImage (accepted exception): linuxdeploy replaces the binary's RUNPATH with
  $ORIGIN/../lib and AppRun puts usr/lib first on LD_LIBRARY_PATH, so
  appimage.files also copies the stage flat into usr/lib/. That copy is the one
  loaded; the one under the resource directory is unused.
- The binary's RUNPATH reaches cef/, so a dlopen of "libvulkan.so.1" made by
  code in the binary gets CEF's loader, not the system's (measured with a probe
  program, not the app; on the development machine both listed the same
  devices). hardware_probe's wgpu enumeration loads it by that name.

### Package check
After building, from the repo root:

    python3 scripts/cef/check_package.py --work-dir <new dir> <package>...
    python3 scripts/cef/check_package.py --work-dir <dir> --self-test

It also checks qr-cef-helper: present, resolving the package's libcef.so, and
loading no GTK or WebKitGTK (items.id=1010).
It compares with resources/cef/ from the same release build, hides the repo and
the local CEF folders during `ldd`, and for an AppImage also resolves with
AppRun's library path. It launches nothing from a package. The Linux release
job runs it (the test jobs do not).
Its list of folders hidden during `ldd`, which the ggml check shares, drops any
folder inside another. A --work-dir inside a hidden folder is refused.

### The Debian 12 release job (runs 46358118928 and 46368070809)
What the two logs show; nothing from a package was launched. The job is in the
build-and-ci rule file, "Linux releases".
(These runs bundled the AppImage in Debian 12; since items.id=1010 it is built
in ubuntu:24.04, the build-and-ci rule file.)
- The bundle step set LD_LIBRARY_PATH (Ollama's lib/ollama), NO_STRIP=true and
  LDAI_RUNTIME_FILE, ran under `unshare --net` with the six pinned tools and
  tauri-cli 2.11.2, and built all three packages. No run left one of the three
  settings out, so which of them bookworm needs is not verified. NO_STRIP only
  stops stripping: linuxdeploy still set search paths.
- The CEF check passed on all three. The AppImage loads usr/lib/libcef.so, and
  packaging changed libvk_swiftshader.so and libvulkan.so.1 there.
- linuxdeploy copied the container's libraries into the AppImage, WebKitGTK
  (Debian's 2.50.6-1~deb12u2) among them. The logs show no copy of NSS's
  softokn3, freebl or nssckbi modules.
- SQLite and OpenSSL in that AppImage. In these two runs, before
  items.id=1001, linuxdeploy copied the job's own SQLCipher build, then shared,
  as libsqlite3.so and libsqlite3.so.0. Since items.id=1001 SQLCipher and
  OpenSSL are inside the app binary: in run 46480859592 the one library of
  these that the bundle log shows being copied is Debian's plain
  libsqlite3.so.0, with no libssl, libcrypto or SQLCipher file. That run's
  AppImage was not unpacked to list its contents.
- The pinned GTK plugin installed its AppRun hook, whose script sets
  GDK_BACKEND=x11.

### Building the AppImage on the development machine (Garuda)
Local packages prove file layout only and are never distributed
(decisions.id=980).
- The bundler downloads unpinned tools into ~/.cache/tauri/ and runs them, with
  no checksum check. Ask Jason before downloading any. If the AppImage type2
  runtime is there too (runtime-x86_64), LDAI_RUNTIME_FILE=<its path> stops the
  packing step fetching it. Running the build under
  `bwrap --dev-bind / / --unshare-net` shows nothing else is fetched.
- LD_LIBRARY_PATH=<repo>/src-tauri/resources/ollama/lib/ollama: without it
  linuxdeploy stops on Ollama's vulkan/libggml-vulkan.so, whose
  libggml-base.so.1 is one directory up. The linuxdeploy build in use ignores
  LINUXDEPLOY_EXCLUDED_LIBRARIES.
- NO_STRIP=true: linuxdeploy's bundled strip cannot read this host's system
  libraries.
- The bundler needs a square icon; bundle.icon lists them (the linux-packaging
  rule file, "Application icon").
- Measured on these builds, for items.id=985 and 218. They were made before
  items.id=1001, with SQLCipher and OpenSSL linked dynamically, so SQLCipher
  and OpenSSL are in the list for that reason. A local release build now links
  both statically, or dynamically with
  QR_ALLOW_RELEASE_WITH_SYSTEM_SQLCIPHER=1 (the build-and-ci rule file); no
  local AppImage has been built either way since, and nothing else in this
  paragraph has been measured again. linuxdeploy copies
  the host's system libraries into usr/lib (WebKitGTK, GTK, NSS without
  softokn3, freebl or nssckbi, SQLCipher, OpenSSL, libgomp) and copies of
  Ollama's libraries; it rewrites the RUNPATH of the Privacy Filter ggml
  libraries (these builds still had a build-machine path, which it kept;
  libraries built with `$ORIGIN` reach the AppImage unchanged, see the
  privacy-filter-build rule file, items.id=998) and of CEF's libvulkan.so.1
  and libvk_swiftshader.so; the Ollama files under the resource directory stay
  byte-identical. AppRun's
  LD_LIBRARY_PATH would be inherited by the sidecar (it is on its allowlist),
  and its GTK hook sets GDK_BACKEND=x11. None of this was run.
