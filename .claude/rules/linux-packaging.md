---
paths:
  - "scripts/release/linux_dependencies.json"
  - "scripts/release/check_dependencies.py"
  - "scripts/release/repack_rpm.py"
  - "packaging/linux/**"
  - "scripts/icons/**"
  - "src-tauri/icons/**"
  - ".github/scripts/ci-package-scripts.sh"
  - "src-tauri/tauri.linux.conf.json"
---

## Linux package metadata (items.id=1002, decisions.id=980 and 984)

What the .deb and .rpm declare, own and install. The release job is in the
build-and-ci rule file, "Linux releases"; CEF's layout in cef-packaging.

THE APP BINARY IS /usr/bin/quietrabbit; the AppArmor profile attaches to that
path. `/usr/lib/Quiet Rabbit/` holds resources only.

### Declared dependencies
- ONE HOME: scripts/release/linux_dependencies.json. tauri.linux.conf.json's
  lists are rendered from it; edit the table, then
  `python3 scripts/release/check_dependencies.py --config --write`. `--config`
  runs on every push (lint job).
- The inputs are the NEEDED names of every ELF file in a package: the app, CEF,
  Ollama and the ggml libraries. WebKitGTK is declared by the packages that own
  what the app links; its own needs are the distribution's dependencies.
- A NEEDED counts as shipped only if THE USING FILE'S OWN search path reaches a
  packaged file of that name. A match anywhere in the package would hide a real
  dependency: CEF ships a libvulkan.so.1 that Ollama's
  vulkan/libggml-vulkan.so cannot reach, hence libvulkan1 / vulkan-loader as a
  hard dependency. The one exception, listed in the table (loaded_by_parent):
  that file's libggml-base.so.1, loaded by its parent.
- .deb: where Ubuntu 24.04 renamed a library (t64) the clause is
  `<new> | <old>`, new first. On noble `apt-get install libasound2` alone has
  no installation candidate, and Ubuntu's virtual-package page lists an OSS
  compatibility package as a provider. Version floors on libc6 and libstdc++6
  ONLY: they refuse Ubuntu 22.04, which cannot start the binary.
- .rpm: requires the sonames themselves (`libx.so.1()(64bit)`), no Fedora
  package names (the table's "fedora" is information only), plus the glibc and
  libstdc++ symbol-version floors.
- Loaded by name, so listed by hand: Fedora's NSS softoken
  (libsoftokn3.so()(64bit); Debian and Ubuntu ship it inside libnss3).
  xdg-utils is Recommends (opening links). The name was checked on 2026-11-30
  in the file lists on packages.debian.org (bookworm, trixie) and
  packages.ubuntu.com (noble) and in Fedora 45's mdapi.fedoraproject.org.
- Also by hand (items.id=1026): libGLESv2.so.2 and libEGL.so.1, which the
  Cloud Chat pane host loads by name; without them the app runs with Cloud Chat
  off. .deb: the table's `deb_by_name` (libgles2, libegl1). .rpm: two
  `rpm_by_name` sonames. Checked on 2026-12-22 in the file lists on
  packages.debian.org (bookworm, trixie), Ubuntu noble (libegl1 on
  packages.ubuntu.com, both in archive.ubuntu.com's Contents) and Fedora
  rawhide's mdapi.fedoraproject.org (libglvnd-gles, libglvnd-egl).
- Other libraries that CEF names for loading at run time (libGL,
  libpulse, libpipewire, libpci and more) are NOT declared and were not
  examined one by one.
- tauri-cli appends libwebkit2gtk-4.1-0 and libgtk-3-0 (.rpm: the two sonames)
  itself. The check wants exactly the table plus these.
- No crypto package: SQLCipher and OpenSSL are in the binary (decisions.id=983).
- A CEF or Ollama bump that adds a NEEDED fails the release job's check, not
  an ordinary push: `--config` reads no package.

### Verified names (2026-11-30)
42 system sonames, all with a row. Each Debian name's file is in that package's
file list on packages.debian.org (bookworm, trixie) and packages.ubuntu.com
(noble); in Debian 12 and Ubuntu 24.04 VMs `dpkg -S` named the same owners; on
Fedora 45 every soname capability had a provider. The release job repeats the
bookworm half on each tag (`--debian-host`: owners, and apt accepts the Depends
line); the package-scripts CI job asks Ubuntu 24.04's apt the second half.

### The .rpm owns its directories
- Tauri's .rpm gives a directory entry to the resource root only, so removal
  on Fedora 45 left all 12 folders, the root included (it was not empty). No
  Tauri setting adds one (bundler 2.9.2: rpm.files takes files only).
- repack_rpm.py rebuilds it with rpmbuild, under the same name, after bundling
  and BEFORE every package check and the checksums. Only directories at or
  under `/usr/lib/Quiet Rabbit` are claimed.
- It fails closed on any header or payload difference. Every tag of Tauri's
  header must be compared or listed as build-tool output (GENERATED): a new
  scriptlet, conflict or other tag stops the build. Add a tag to GENERATED only
  after finding what it holds.
- **RE-RUN THE REPACK CHECK ON EVERY tauri-cli BUMP** (TAURI_CLI_VERSION,
  linux-release.yml): a new bundler may write another tag, compression or
  relationship. The first real proof is a dry-run tag.
- rpm2cpio 4.18.0 (Debian 12) exits 1 on Tauri's package although the archive
  it writes is complete (cause not established). Its status is therefore not
  the test: every file is compared with Tauri's header after the rebuild.
- check_dependencies.py separately requires the directory entries on the final
  .deb and .rpm, so a repack that did not run fails.

### Description and desktop entry
Summary, description, category (Productivity, written as `Office;`) and licence
are in tauri.conf.json; the maintainer (`publisher`) is in
tauri.linux.conf.json so that it is not another platform's publisher. Tauri's
default desktop entry takes them; there is no template. NO HOMEPAGE is set, in
either config or Cargo.toml, so neither a Homepage field nor a URL tag is
written. The check refuses any `sandbox`, `safe` or `secur` text in the
summary, description or desktop entry (decisions.id=986): the GPU process is
not sandboxed, and no product text may claim more than that page-rendering
processes are.

### Licence and copyright notice (items.id=1044)
- All three packages carry `/usr/lib/Quiet Rabbit/LICENSE` (the repository's
  LICENSE) and `COPYRIGHT` (packaging/linux/COPYRIGHT), through
  bundle.resources in tauri.conf.json. Under the resource root the .rpm repack
  already owns the directory. Being base resources, they are listed for Windows
  and macOS too (nothing built there).
- The .deb also has `/usr/share/doc/quiet-rabbit/copyright` (deb.files, the
  same notice). The .rpm and AppImage have no /usr/share/doc or
  /usr/share/licenses file.
- check_dependencies.py requires the resource entries (`--config`) and compares
  the files byte for byte in all three built packages.
- `bundle.copyright` in tauri.conf.json reaches only Windows and macOS
  metadata (tauri-bundler 2.9.2, read by Duet task 7), nothing in Linux packages.

### Application icon (items.id=654)
- Source: src-tauri/icons/app-icon.svg, the locked mark on its tile. The three
  Sage mist shapes share ONE group opacity. Regenerate with
  `bash scripts/icons/generate.sh`; never edit a generated file. icon.icns
  differs in bytes between runs (entry order), so no check compares it.
- bundle.icon lists five PNGs (32, 64, 128, 256, 512), icon.icns and icon.ico.
  **256x256.png stays first:** Tauri embeds the first PNG as the window icon.
  No `@2x` file: the Linux bundler files one under `256x256@2`.
- icon.icns alone has a margin (824 of 1024 px; the script widens the viewBox).
  The corner radius is the mark's. Nothing was built or seen on macOS, and how
  macOS 26 treats it is not verified.
- Packages: hicolor/<size>x<size>/apps/quietrabbit.png, the desktop entry's
  Icon=. In the AppImage, .DirIcon is relinked by repack_appimage.py.
- check_dependencies.py checks the list (`--config`) and the built packages.
- Window and taskbar: X11 takes the embedded icon. Wayland takes the desktop
  entry's, matched through StartupWMClass=quietrabbit (the file is
  `Quiet Rabbit.desktop`). NOT VERIFIED on an installed system. An AppImage with
  no desktop integration has no entry on the host to match.

### AppArmor profile and scripts (.deb only)
- packaging/linux/apparmor/quietrabbit: `abi <abi/4.0>`, `flags=(unconfined)`,
  `userns`, attached to /usr/bin/quietrabbit. Ubuntu 24.04 restricts
  unprivileged user namespaces, which Cloud Chat's sandbox needs. The probe in
  sandbox.rs runs /proc/self/exe, so the profile covers it by path; nothing in
  how Cloud Chat starts depends on these files.
- postinst (configure): a dry run (`apparmor_parser -QTK`) decides. Rejected or
  no parser: nothing installed, and an older profile is unloaded and deleted.
  Accepted: installed to /etc/apparmor.d/quietrabbit, and loaded unless the
  administrator disabled it, AppArmor is off or it is a chroot.
- postrm (remove and purge): unload, delete the file and its cache.
- RULES: always exit 0; one `quiet-rabbit:` line per run that configures,
  removes or purges; no network; nothing outside the profile, its cache and the
  package. /etc/apparmor.d/local/quietrabbit and .../disable/quietrabbit are
  the administrator's and are never touched. Edits to the installed profile
  are overwritten on upgrade and deleted on removal.
- RESIDUAL (inference, not tested): the grant is by path, so a local user who
  runs /usr/bin/quietrabbit with injected code (LD_PRELOAD, for one) gets the
  permission the restriction withholds. The chrome and firefox profiles that
  Ubuntu 24.04 ships have the same shape.
- No script and no profile in the .rpm or AppImage (decisions.id=984); the
  check enforces it, and the .deb's two scripts byte for byte.
- Debian 12 ships no abi/4.0 and its dry run rejected the profile (VM).
  Ubuntu 22.04's file list has none either, so the same is expected there (not
  run). Debian 13 and Ubuntu 24.04 ship it.

### Tests
- Every push: `check_dependencies.py --config` and both self-tests (lint job;
  repack_rpm.py's without rpm tools judges made-up headers only).
- Every push, job package-scripts: .github/scripts/ci-package-scripts.sh puts
  the real scripts and profile in a stub package on the runner and installs,
  upgrades, removes and purges it, including a rejected profile, a failed load
  and unload and a missing parser. It FAILS, never skips, without
  apparmor_parser, and prints whether AppArmor is live; loaded state, and the
  failed load and unload cases, run only where it is. It changes the system, so
  it needs QR_THROWAWAY_HOST=1: never set that on a machine you keep.
- Release job: `repack_rpm.py --self-test --require-rpm`, the repack, then
  `check_dependencies.py --debian-host` on the three packages.

### Seen in VMs while building (2026-11-30), with locally bundled packages
Packages bundled on the development machine (its binary and Privacy Filter
libraries, which do not run on these systems):
- .deb on a fresh Ubuntu 24.04: apt pulled every dependency, the profile loaded,
  CEF's libraries all resolved, remove and purge left nothing.
- repacked .rpm on Fedora 45: installed, `rpm -qf` knew every directory, the
  desktop entry validated, `dnf remove` left nothing.
- The profile's effect was shown with a COPY OF unshare at /usr/bin/quietrabbit,
  not with Quiet Rabbit: blocked without the profile, allowed with it.

### Release job packages (items.id=985, linux-dryrun-8, bcd7a11, 2026-12-05)
- Ubuntu 24.04 .deb: PASS. Dependencies pulled, profile loaded, renderers at
  seccomp 2, Cloud Chat loads; with the profile unloaded the app runs and Cloud
  Chat is unavailable; remove and purge left nothing in system paths.
- Fedora 45 .rpm: PASS (SELinux enforcing). Removal left nothing. `rpm -qf` of
  the mapped libraries was not completed (NOT VERIFIED below).
- Debian 12 .deb: FAIL, crashes at every start (cef-packaging, "WebKitGTK and
  the zygote"; items.id=1010). Installs (the profile is rejected) and removes
  cleanly.
- AppImage: FAIL for the same reason on Fedora 45 and Garuda (items.id=1010).
  On Ubuntu 24.04 it
  runs (FUSE) only because the sandbox is refused: Cloud Chat unavailable, no
  fallback; sidecar, generation, Privacy Filter and encrypted databases worked.
  There GIO's gvfs module failed to load against the bundled GLib, and on a
  640x480 screen the window opened mostly off screen.
- Garuda, extracted .deb (not an install): Cloud Chat loads, hardware WebGL and
  WebGL2 in the pane, renderers at seccomp 2 in their own namespaces.

Since then (items.id=1010) CEF's children run /usr/bin/qr-cef-helper and the
AppImage is built in ubuntu:24.04 (glibc floor 2.39: it no longer runs on
Debian 12) and repacked without libwayland.
- linux-dryrun-10 was installed and run (items.id=1010 Pass B); its AppImage
  crashed on opening Cloud Chat over bundled NSS. Since then the AppImage ships
  no NSS or NSPR and needs the host's (cef-packaging, "NSS and NSPR").
- The AppArmor profile attaches to /usr/bin/quietrabbit; that its permission
  reaches the helper by inheritance is NOT VERIFIED on Ubuntu 24.04.

- linux-dryrun-11's AppImage passed (items.id=1010, Garuda and Fedora 45):
  Cloud Chat loads with the host's NSS and TLS 1.3 in the pane, also under
  AppRun's GDK_BACKEND=x11 on a Wayland session (Garuda; clicks inside the pane
  were not exercised); renderers seccomp 2; no outside traffic when idle. On
  Ubuntu 24.04 (cloud image, Xvfb) Cloud Chat is still refused.

### What the AppImage needs from the host (items.id=1010, linux-dryrun-11)
- glibc 2.39 or newer; libstdc++ GLIBCXX_3.4.30 and CXXABI_1.3.11; GCC_4.2.0;
  NSS_3.30 and NSSUTIL_3.12.3 or newer.
- Libraries its ELF files NEED and it does not ship: ld-linux-x86-64.so.2,
  libc.so.6, libm.so.6, libdl.so.2, libpthread.so.0, libresolv.so.2,
  libgcc_s.so.1, libstdc++.so.6, libz.so.1, libexpat.so.1, libcom_err.so.2,
  libgmp.so.10, libgpg-error.so.0, libnss3.so, libnssutil3.so, libsmime3.so,
  libnspr4.so, libasound.so.2, libEGL.so.1, libGL.so.1, libgbm.so.1,
  libdrm.so.2, libX11.so.6, libX11-xcb.so.1, libxcb.so.1,
  libwayland-client.so.0, libwayland-cursor.so.0, libwayland-egl.so.1,
  libwayland-server.so.0, libfontconfig.so.1, libfreetype.so.6,
  libfribidi.so.0, libharfbuzz.so.0.
- Loaded by name: NSS's softokn and freebl; libGLESv2 (dry run 10's AppImage
  aborted without it on a minimal Fedora). Not a complete audit of dlopen.
- FUSE (fusermount), or extract-and-run; user namespaces for Cloud Chat.
- Clean cloud images lack some of these (Fedora 45 without NSS and NSPR: exit
  127, "libnspr4.so: cannot open shared object file").

### The AppImage's exit (items.id=1012, resolved)
Cause: the FUSE-mounted AppImage unmounted while the bundled WebKit helpers
(WebKitWebProcess, WebKitNetworkProcess, WebKitGPUProcess) still ran from its
pages, so they died with SIGBUS and left core dumps. A second fault: a systemd
service stop (KillMode=control-group) SIGTERMs the FUSE server too, and its race
with the runtime's own SIGTERM left a dead mount ("Transport endpoint is not
connected" until reboot). Three units fix it, all in main.rs's RunEvent::Exit:
- webkit_children.rs: SIGTERM the app's WebKit children, wait up to 3 s, SIGKILL,
  wait 1 s; logs "webkit_children: found N, sent SIGKILL to M, still running K".
- core_limit.rs: RLIMIT_CORE 0/0 at the start of main, release builds only
  (dev and test runs keep cores, items.id=800). The limit means no core is
  STORED, not that a crash goes unrecorded: the kernel still hands it to the
  handler. Verified on Garuda with systemd-coredump: it logs "Resource limits
  disable core dumping" and coredumpctl lists the signal with COREFILE none (no
  backtrace). So coredumpctl and journal checks for a SIGBUS or SIGTRAP remain
  valid on release builds. NOT verified: apport, abrt, a plain core_pattern file
  (nothing is written at limit 0).
- appimage_mount.rs, after remove_run_dir() and just before _exit(0): lazy
  `fusermount3|fusermount -u -z` of the AppImage's own mount, then remove_dir.
  Acts only if the running exe is under the canonical APPDIR and that is a FUSE
  mount point in /proc/self/mountinfo (logs "Detached" or "NotAnAppImageMount");
  skips PATH entries under APPDIR; 1 s limit; LD_* cleared for the tool.
Measured on the CI-built dry-run 13 AppImage (4303ddc): systemd-run with default
KillMode 12/12 clean on Garuda, shell 3/3, kioclient5 3/3, Fedora 45 guest 8/8;
app, helpers and mount gone about 1.6 to 1.8 s after SIGTERM; no stale mount or
leftover /tmp/.mount_* directory; core limit 0/0 on the app, WebKit and CEF
helpers and qr-ollama; a foreign mount survived a run that was not its own.
coredumpctl lists no WebKit SIGBUS since dry run 13's AppImage first ran (the
old ones, 00:21 EST, are dry run 11's). The only QR entry in that window is a
SIGTRAP from the ownership negative test's first attempt, run from the wrong
working directory (extracted binary, not through AppRun): CEF could not spawn
"././/lib/x86_64-linux-gnu/webkit2gtk-4.1/WebKitNetworkProcess" (relative path,
needs cwd=$APPDIR/usr), and a fatal glib log trapped. A test artifact, not the
product's launch path. The retry from usr/ without LD_LIBRARY_PATH also lacked
working WebKit helpers (libicudata.so.74 not found), so that test proved only
the ownership guard.
A cleanup that hangs is forced out after 15 s by exit_deadline.rs, which runs
the helper stop and the detach too, then `_exit(1)` (items.id=1020; not tried
on an AppImage).
Limit: the in-app detach does not cover an exit that skips it: SIGKILL or a
crash, abort_startup's _exit(1), and a second instance's exit. items.id=1013 is
the queued fix. A leftover-process check must match the WebKit names too.
Not tested: a Plasma 6 menu or KRunner launch, or any Fedora desktop launch.

NOT VERIFIED: Ubuntu 22.04 and Debian 13; Fedora before 45, openSUSE and RHEL;
the desktop entry's window matching
(StartupWMClass) and the icon (items.id=654); `rpm -qf` of the mapped libraries
was not completed on Fedora 45 (dnf pulled the dependencies and the app ran).
