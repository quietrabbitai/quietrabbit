---
paths:
  - ".github/**"
  - ".github/scripts/**"
  - "scripts/release/**"
  - "rust-toolchain.toml"
  - "src-tauri/Cargo.toml"
  - "src-tauri/build.rs"
  - "src-tauri/tauri.conf.json"
  - "src-tauri/tauri.linux.conf.json"
  - "src-tauri/deny.toml"
  - "src-tauri/src/main.rs"
  - "src-tauri/src/cloud_chat_gpu_pane/live_browsers.rs"
  - "src-tauri/src/lib.rs"
  - "src-tauri/src/test_support.rs"
  - "src-tauri/src/test_harness.rs"
  - "frontend/package.json"
---

## Dev Environment

`cargo tauri dev` always runs the app with CWD=src-tauri regardless of the
directory you invoke it from (items.id=316). find_focus_file() in
src-tauri/src/conductor/lifecycle.rs resolves the dev-workflow Focus-file
path relative to CARGO_MANIFEST_DIR (compile-time, fixed to src-tauri),
not CWD, so this no longer breaks chat under `cargo tauri dev` —
but keep it in mind if you add other CWD-relative paths in this codebase.

On Linux, SIGINT, SIGTERM and SIGHUP exit the app through the window-close path
(glib unix signal sources installed in main.rs's RunEvent::Ready arm after
initialize_cef; items.id=842), so Ctrl-C under `cargo tauri dev` stops the app
and its sidecar. A kill of cargo-tauri alone never signals the app (accepted,
dev-only limit). Windows and macOS equivalents are not built (items.id=843, deferred,
trigger items.id=700).

Closing on Linux (items.id=1020): RunEvent::Exit first arms exit_deadline.rs (15 s, then
it stops WebKit's helpers, removes the CEF profile, detaches the AppImage and `_exit(1)`s),
then takes the window off the screen (hide plus a display flush; without the flush the
window stays until the process ends), then cleans up for about 1.8 s, 1.5 s of it the fixed
wait in kill_process_group (left as it is). A new cleanup step goes after those two and
must fit the limit; if it matters after a forced exit it also goes in forced_cleanup().
forced_cleanup() also stops the live Ollama sidecar group (stop_live_group_before_exit,
items.id=1034), and FORCED_CLEANUP_WAIT is 8 s.
Not under the limit's care: abort_startup's dialog. A close during a sidecar start that is
failing can hold the lock past 15 s; the forced exit then ends it.
scripts/rig/close-check.sh checks the behaviour; CI runs only the textual order tests.

Waiting for CEF's browsers (items.id=992): between close_all_panes and cef::shutdown the
exit calls pane_host::wait_for_browsers_closed (2 s bound) and logs how long it took, or
how many were left. cloud_chat_gpu_pane/live_browsers.rs lists each pane and popup browser
from on_after_created to on_before_close, and counts pane browsers asked for but not yet
created. A new place that creates a browser must list it there. The wait first asks every
listed browser to close: the main thread is blocked, so a close queued on a GTK timer (the
last pane's site-data clear) cannot run. Exit only: sign-out calls close_all_panes and must
not wait. tests/cef_exit_wait.rs checks it on real CEF.

Every launch, `cargo tauri dev` included, prints two AT-SPI 'Connection refused' lines
about the accessibility bus. They are not a QR, Ollama or database failure; a real one
names the sidecar, Ollama, or port 21434 or 1420.

On Linux CEF's profile is a per-run directory on a tmpfs,
$XDG_RUNTIME_DIR/ai.quietrabbit.app/cef-<pid>-<random> (else
/dev/shm/ai.quietrabbit.app-<uid>/cef-<pid>-<random>), removed at exit. With no usable
tmpfs there is no CEF and Cloud Chat is unavailable for the run. Startup sweeps the old
persistent profile directories from app data (cloud_chat_gpu_pane/profile_dir.rs)
(decisions.id=959 changes this mechanism when items.id=850 lands; update this sentence
then).

`cargo tauri dev` does not enforce the CSP (tauri-2.11.2 source), so verify CSP changes with `cargo tauri build --debug --no-bundle` and the devtools console filtered on "Refused to".

CI's `check` Test step does not run plain `cargo test` (items.id=844, 1014): it runs
.github/scripts/ci-test-shards.sh, which builds once (plain `cargo test --no-run`,
which also compiles the examples), runs the quietrabbit_lib unit-test binary as five
test lists on four parallel single-thread lanes (own process, own ENV_MUTEX, own
TMPDIR/XDG dirs; --test-threads 1), then runs the other targets (bins,
src-tauri/tests/*.rs, doc tests) once. The definitions are in that script:
lane 1 = A (ollama_ownership:: ollama_sidecar::) then B (auth::key_rotation::
commands::key_rotation:: auth::writer_gate::); lane 2 = C1 (commands:: auth::);
lane 3 = C2 (moving_day:: persistence:: providers::); lane 4 = C3, everything
else (skips every filter above, so a new test module lands in C3). C1 and C2 also
skip every A and B filter. The trailing :: is mandatory, and filters are SUBSTRING
matches: `auth::` also matches `commands::auth::...` (48 tests), so filters that
collide sit in the same list. Measured locally, one thread each: lane 1 35+46 s,
C1 42 s, C2 59 s, C3 64 s, all four at once on 4 CPUs 85 s (CI before: A 28 s,
B 120 s, C 396 s). The count check runs BESIDE the lanes: it fails the job unless
the five lists are disjoint, non-empty, every explicit filter selects a test, and
their union equals the full `--list`; the job fails on it even when every lane is
green, and the lane results are still printed and summarised. A red lane, a signal
exit or a missing target also fail it, and every failure is reported. The target
check is fail closed: the executables that RAN (lanes' lib binary plus the explicit
selection) must equal the single `cargo test --no-run --message-format=json` set in
both directions, and --doc must report Doc-tests. phase() stamps every cargo call
(start offset and seconds) into the log and the step summary. There is no retry: a
crash is investigated. Plain `cargo test` stays the local standard (decisions.id=776);
`.github/scripts/ci-test-shards.sh check` runs only the count check locally.
Lanes share 4 vCPUs, so a test must not assert a pool size or a tight wall-clock
bound that a starved CPU can break: the idle_timeout leak test detects a leak by
pool exhaustion for that reason (items.id=844). The real-time bounds that exist
(providers::hosted_stream_tests at 4 s, 5 s, 3 s and 1.4 s, `webkit_children`
nothing_matching_is_a_quick_no_op at 500 ms) are watched under items.id=1011; a red
on one goes to items.id=876 or 847, never a retry or a loosened bound.

tauri-ci.yml names its five required checks in its header (lint, clippy, check,
frontend, package-scripts); a job rename must also update the ruleset (items.id=1011
U3). Its `concurrency` group cancels a superseded run for pull_request events only;
every other event gets a group of its own (the run id), because a shared group would
drop an older pending push run even without cancel-in-progress (items.id=1014).

CI (.github/workflows/tauri-ci.yml) splits the gate over parallel jobs: `lint` (fmt, deny, the Linux package table), `clippy`, `check` (the tests), `frontend` (items.id=787) and `package-scripts` (the .deb's scripts and AppArmor profile; linux-packaging rule file).

COVERAGE (items.id=672): .github/workflows/coverage.yml runs cargo llvm-cov (pinned) over plain `cargo test`
on Mondays 06:17 UTC and by hand (`gh workflow run coverage.yml --ref main`). It gates nothing; results are in
the run's step summary and in the `coverage-report` artifact (HTML report, coverage.json, summary.txt, the top 25
list; 14 days; public source only, upload nothing else). A failed test stops the script before the reports, so
such a run has no artifact. It must never run on a pull request or push, name a secret or get a write permission:
`ci-coverage.sh self-test` and `check`, in the required `package-scripts` job, hold that. It mirrors the `check`
job's apt list, SQLCipher and CEF steps and only restores their caches, so change them together; its
CI_RUST_TOOLCHAIN is in ci-toolchain-drift.sh. Branches behind the Privacy Filter library or a display show as
uncovered by construction (items.id=451).

The bundled Ollama is staged by `python3 scripts/ollama/stage_ollama.py` (see the ollama rule file; items.id=984). The test jobs never run it (debug builds and tests work without it and only warn); the Linux release job does.

Release builds (`cargo build --release`, `cargo tauri build`, any profile inheriting release) fail in build.rs unless PRIVACY_FILTER_LIB_DIR is set; QR_ALLOW_RELEASE_WITHOUT_PRIVACY_FILTER=1 is the explicit local opt-out and is never for a shipped artifact (items.id=618). They also fail unless the pinned Ollama is staged, with no opt-out (items.id=984), so the local `cargo test --release` runs below need it staged too. `cargo test --release` is not a supported gate: tests rely on debug-only fallbacks (the source-tree Focus path and the legacy privacy path). Release-only behaviour is covered by tests named release_*, run by name with `cargo test --release --lib -- release_` (a substring filter, so it also runs other tests that have release_ in their name; they pass in release).

A release-profile build for any target but Linux fails in build.rs, with no
opt-out (build_gate::require_pane_host, items.id=706): Cloud Chat has no pane
host there yet. Debug builds, `cargo check`, clippy and tests are unaffected.
The change that builds a platform's pane host removes that platform from the gate.

Off Linux, `cloud_chat_gpu_pane::pane_host` is `pane_host_stub.rs` (items.id=706,
decisions.id=874): scaffolding that must not ship in R1. `pane_host`, `render`,
`platform`, `linux`, `gl_loader`, `signal_removal` and `profile_dir` are Linux-only, main.rs starts no
CEF there, and the pane commands answer "Cloud Chat is not available on this
platform yet". `PaneCommand` is shared (pane_command.rs).

### Windows (items.id=798)
- What compiles: the whole crate, all targets, type check and clippy -D warnings
  (items.id=1045, which added Windows Ollama ownership; ollama rule file). No
  CI job runs clippy there; items.id=700 owns the Windows jobs.
- CI (items.id=700): platform-ci.yml's `windows-gate` (windows-2025, not
  required) builds the static prefix and the library against the pinned CEF,
  then runs sqlcipher_linkage and the lib tests of ollama_sidecar:: and
  ollama_job::. ci-require-tests.py fails it when either filter names no test.
  No Rust cache.
- Type check from Linux (no CI job runs it): `cargo check --locked --offline
  --target x86_64-pc-windows-msvc --features cef/dox --all-targets
  --keep-going` from src-tauri/, with SQLCIPHER_STATIC=1, SQLCIPHER_LIB_DIR=W,
  SQLCIPHER_INCLUDE_DIR=W, OPENSSL_DIR=W, OPENSSL_STATIC=1,
  SQLCIPHER_NO_PKG_CONFIG=1, where W holds two
  EMPTY archives (`printf '!<arch>\n'`) named sqlcipher.lib and
  lib/libcrypto.lib. They only get past build.rs: nothing is linked. Also set
  X86_64_UNKNOWN_LINUX_GNU_OPENSSL_DIR=/usr and
  X86_64_UNKNOWN_LINUX_GNU_OPENSSL_STATIC=0, or the host's openssl-sys (a
  proc-macro dependency) reads the placeholders. cef/dox skips the CEF
  download and build. It writes gen/schemas/windows-schema.json; delete it.
  Use its own CARGO_TARGET_DIR on a disk. `cargo clippy` takes the same
  arguments plus `-- -D warnings`. Not a build: MSVC, CEF's C++, the
  link and any run are untested.
- macOS type check from Linux: the same command with --target aarch64-apple-darwin
  and clippy's `-- -D warnings`, adding CC_aarch64_apple_darwin=clang,
  MACOSX_DEPLOYMENT_TARGET=14.0 and three empty archives in W (libsqlcipher.a,
  lib/libcrypto.a, lib/libssl.a). Delete gen/schemas/macOS-schema.json. Nothing
  is linked or run (items.id=1074).
- Application manifest (items.id=700): on windows-msvc build.rs turns Tauri's off
  (new_without_app_manifest) and has the linker embed
  src-tauri/windows-app-manifest.xml, a copy of Tauri 2.6.2's default (common
  controls 6), in EVERY executable: Tauri's reaches `[[bin]]` targets only, so
  test binaries did not start. Re-compare the two on a tauri-build bump. A new
  entry (DPI, long paths) goes in that file. Not yet linked on Windows.
- build.rs links SQLCipher and OpenSSL statically in EVERY Windows profile,
  with no opt-out (decisions.id=995): sqlcipher_gate answers Static or a panic.
  windows_static_sqlcipher_problems reads SQLCIPHER_LIB_DIR/sqlcipher.lib and
  OPENSSL_DIR/lib/libcrypto.lib and refuses a DLL's import library by its
  contents. build.rs emits the libcrypto and Windows-library link lines;
  libsqlite3-sys emits only sqlcipher.lib. It also refuses unless
  SQLCIPHER_NO_PKG_CONFIG is "1": libsqlite3-sys runs pkg-config even when
  SQLCIPHER_LIB_DIR is set, what it finds replaces the folder's link lines, and
  a target-specific PKG_CONFIG_PATH_* outranks the one it sets (items.id=1046).
  The recipe writes the variable to build.env; what builds the prefix is "The
  SQLCipher and OpenSSL recipe" below.
- Free space is GetDiskFreeSpaceExW (windows-sys, Windows only). The data root
  is in LocalAppData (database rule file).

Every macOS build also fails unless MACOSX_DEPLOYMENT_TARGET is exactly 14.0
(items.id=700, decisions.id=1004; build.env sets it): build_gate::MACOS_MIN_VERSION,
the recipe's MACOS_MIN_VERSION and tauri.macos.conf.json's minimumSystemVersion
are held together by tests/build_gate.rs.

### macOS job (.github/workflows/platform-ci.yml, items.id=700)
Not required. One job per chip: macos-26 (arm64), macos-26-intel (x64). It builds
the library, runs the SQLCipher linkage tests and the Ollama sidecar lib tests,
then checks with check_macos_linkage.py what the cdylib, both test binaries, the
app and qr-cef-helper link, export and import. No clippy, full test run or package.
- Read the result per job, never by the run's colour. arm64 often gets no runner
  ("not acquired by Runner", after about 15 minutes): re-run that job once by
  hand (`gh run rerun <run> --failed`), then report "arm64 NOT VERIFIED". It is
  never a pass, and arm64 is not made a required check while this lasts.
- Caches: the SQLCipher prefix and the CEF archive use actions/cache/restore and
  /save, each saved right after the step that verifies it, so a red job or a
  runner lost later keeps them. The Rust cache (dependencies only) is saved from
  main only, also from a red job; its key holds the recipe, the OpenSSL key file
  and the CEF pin, because libsqlite3-sys's cached rlib holds libsqlcipher.a.
- The repository's cache limit is GitHub's free 10 GB; macOS sizes are not yet
  measured. If it is too much, drop the arm64 Rust cache first.

A Linux release build also fails unless it links SQLCipher and OpenSSL statically (items.id=1001, below); the local opt-out is QR_ALLOW_RELEASE_WITH_SYSTEM_SQLCIPHER=1, never for a shipped artifact, so the local `cargo test --release` runs below need it (or a static prefix) on a development machine.

A Linux release that links the Privacy Filter also fails unless the ggml libraries were built with only `$ORIGIN` search paths (binutils `readelf` needed; the privacy-filter-build rule file, items.id=998).

A Linux release build also stages a stripped CEF and fails if it cannot (binutils `strip` needed; no opt-out), so the local `cargo test --release` runs above pay for it once. Debug builds and the test jobs ship no CEF. Staging, package layout, AppImage build settings and the package check: the cef-packaging rule file (items.id=996).

RELEASE PROFILE (items.id=650, Cargo.toml `[profile.release]`): thin LTO, codegen-units 1, strip = "symbols".
panic stays "unwind", in every profile: the parser child (doc_parse.rs), the writer gate, the registry and
web_search/open.rs rely on catch_unwind, which "abort" would turn into a dead process. tests/build_gate.rs
pins both. The stripped binary keeps .dynsym (the release checks read that) and has no .symtab, so a backtrace
or a crash report from it shows addresses only; where each release's unstripped binary is kept is not
decided. The release job's `cargo test --release` steps use this profile too. tauri-cli 2.11.2 patches the
bundle type into a stripped binary (tried with a local .deb). check_macos_linkage.py reads `nm`: before a
macOS release exists, check what stripping leaves it to see (items.id=700).

The Rust toolchain is pinned (rust-toolchain.toml at repo root, version
matched in the CI workflow's Install Rust step) rather than left on
`stable` -- an unpinned `dtolnay/rust-toolchain@stable` install can pick
up a newer clippy than the one a local gate run just passed against and
fail CI on lints that never fired locally (commit dbae287, 2026-10-03,
closed under items.id=586: a
`double_must_use` lint against `#[async_trait]`-generated methods, new
or tightened on a newer stable, failed CI on pre-existing code the same
day a local `cargo clippy -- -D warnings` run passed clean). The version is
in five places: rust-toolchain.toml, tauri-ci.yml, linux-release.yml,
security-advisories.yml and platform-ci.yml.
.github/scripts/ci-toolchain-drift.sh compares all five in `lint` (items.id=645;
its self-test runs in `package-scripts`), and the release guards compare
linux-release.yml with rust-toolchain.toml on a tag. Bump them together, deliberately, and re-run the full local gate
above (including clippy -D warnings) before pushing a bump.

CI supply chain (items.id=645):
- Every action in every workflow is pinned by commit SHA, with the version in a
  trailing comment; a new `uses:` follows. Nothing enforces it. Take the SHA of
  the tag's commit (`git ls-remote --tags`, the `^{}` line of an annotated tag).
- .github/dependabot.yml proposes action updates monthly, minor and patch in one
  PR. A bump in linux-release.yml is proven only by a release tag.
  dtolnay/rust-toolchain is ignored (an untagged master commit): move it by hand,
  in every workflow that uses it. Cargo and npm are not listed.
- tauri-ci.yml, linux-release.yml and privacy-model-release.yml set a read-only
  token at the top; only the model release's publish job asks for more.
- deny.toml denies any registry but crates.io and any git source; `allow-git` is
  empty.
- `frontend` runs `npm audit --audit-level=high --omit=dev --include=prod` after
  `npm ci`. --include=prod is required: frontend/.npmrc's include=dev overrides
  --omit=dev. A new advisory can turn the job red with nothing changed. Dev
  dependencies are not audited.

Known security problems in the Rust components (items.id=1092):
- security-advisories.yml runs daily and by hand (not a required check), and both
  release package legs run the same .github/scripts/ci-advisories.sh before the
  build. It installs cargo-deny 0.22.2 (size and SHA-256; bump it together with
  cargo-deny-action in tauri-ci.yml, which runs that version), deletes the cached
  advisory database, and fails on an advisory, a yanked crate or a failed fetch.
- A yanked crate only WARNS on pull requests (deny.toml keeps the default) and
  FAILS the daily run and a release (`--deny yanked`). The fix is
  `cargo update -p <crate>`.
- deny.toml sets `unmaintained = "all"`: a new notice on any crate in the graph,
  indirect ones included, turns `lint` red until it is reviewed.
- `check` deletes $CARGO_HOME/advisory-dbs (default ~/.cargo): run it locally with
  CARGO_HOME set to a scratch folder. `ci-advisories.sh self-test` needs no network.
- The release's cargo test and app build take --locked
  (`cargo tauri build -- --locked`), and each leg then fails if Cargo.lock changed.

Dev-only paths must be flagged in a comment where added and tracked for
removal before release: find_focus_file's compile-time CARGO_MANIFEST_DIR path
(items.id=617), the privacy-filter dev paths (QR_PRIVACY_FILTER_MODEL and the
$HOME/.local/share/quietrabbit/models/ fallback used only when no data root is
set, privacy_model/paths.rs, items.id=678: compiled in but never read by a
release build, pinned by release_ tests; see .claude/rules/privacy-model.md), the
calibration examples' CARGO_MANIFEST_DIR path to src-tauri/resources
(examples/support/mod.rs, items.id=984), and focus_dev's schema-directory path
(examples/focus_dev.rs and its use of CARGO_MANIFEST_DIR for emit-migration, items.id=898).
`QR_CEF_GPU_DIAG=1` turns on Chromium's verbose logging (enable-logging, v, vmodule).
`QR_CEF_PANE_DIAG` turns on pane diagnostics: `1` or `all`, or a comma list of `input`,
`resize`, `scale`. Both work in debug builds only.

## Linux releases (items.id=1000, decisions.id=980)

`.github/workflows/linux-release.yml` builds the .deb and .rpm in debian:12 and
the AppImage in ubuntu:24.04. The test jobs stay on ubuntu-24.04.

### Jobs (items.id=1010)
One matrix job, `linux-packages`, so that the recipe has one home, then `gate`.
| Leg | Container | Builds | glibc limits |
|---|---|---|---|
| deb-rpm | debian:12 | .deb, .rpm; no AppImage | debian12 (2.36) |
| appimage | ubuntu:24.04 | AppImage only | ubuntu2404 (2.39) |
| tests | debian:12 | the release tests, no package | none |
- All legs run on dry-run and release tags alike; release-guards.sh runs in each.
- The AppImage is on ubuntu:24.04 so that the WebKitGTK it carries is maintained
  (Debian 12's has had no security support since 2026-04-28). The appimage leg
  records the bundled version in versions.txt, only after the build ids of the
  bundled and the container's library agree. QR still has to rebuild to pick up
  its security updates.
- After bundling, the appimage leg runs repack_appimage.py (no libwayland)
  before every check and checksum.
- `gate` (.github/scripts/release-gate.sh, has self-test) runs always: it fails
  unless the whole matrix passed, SHA256SUMS.deb-rpm names exactly one .deb and
  .rpm, SHA256SUMS.appimage exactly one AppImage, both verifications passed, the
  AppImage's WebKitGTK is Ubuntu 24.04's and the three release test reports
  passed. It reads reports and moves ciphertext only.
- tauri-cli is the release's prebuilt binary (scripts/release/tauri_cli.json,
  size and SHA-256), checked against the leg's glibc limits. It joins the pin
  audit (items.id=1009) and is re-checked with appimage_tools.json on a bump.

### Trigger
- Only two tag patterns: `linux-dryrun-N` (dry run) and `vX.Y.Z` (release).
  A tag runs the workflow file of the tagged commit.
- A tag is pushed only on Chat-PM's verdict naming the tag and the full sha, of
  a commit that is on main with a green Tauri CI run (the job does not check
  that run; items.id=987). One tag at a time, never `--tags`:

      git tag linux-dryrun-N <full sha>
      git push origin refs/tags/linux-dryrun-N

- `permissions: contents: read`, no secrets, no caches. NO RELEASE IS CREATED
  for either kind of tag. Every run keeps `linux-release-reports-<leg>` (reports
  and that leg's SHA256SUMS, one day). The repo is public, so never upload a plaintext
  package. Publishing the checksums and signing are items.id=987; Linux is
  unsigned for R1.

### Encrypted dry-run packages (items.id=985, decisions.id=980 addenda i, ii)
- On a linux-dryrun-N run each package leg whose steps all passed uploads
  `unverified-encrypted-<leg>` (its `*.age` and `SHA256SUMS.<leg>`, of the
  plaintext). Only when `gate` passes does it upload them together as
  `linux-dryrun-packages-encrypted`. USE ONLY THAT ARTIFACT: the unverified ones
  exist even when another leg failed. A v-tag uploads no package. One day each.
- .github/scripts/release-encrypt.sh does it and fails closed. The recipient's
  only home is .github/pass-b-recipient.txt: public, classic X25519, because
  Debian 12's age 1.1.1 cannot use post-quantum recipients. The private key
  is on the development machine at ~/.config/quietrabbit/pass-b.key: never
  read, printed, copied or committed.
- `release-encrypt.sh self-test` (a key made for the test) runs in the release
  job and in tauri-ci.yml's package-scripts job. It also fails if
  linux-release.yml gains an upload path other than the reports and ciphertext.
- age gives secrecy, NOT authorship: anyone with the public recipient can make
  a file that decrypts. There are two checksum files. After
  `age -d -i <key> -o <name> <name>.age`, check that each SHA256SUMS.<leg> beside
  the ciphertext equals the one in that leg's reports artifact and the one in its
  job summary, then `cat SHA256SUMS.deb-rpm SHA256SUMS.appimage > SHA256SUMS` and
  `sha256sum -c --strict SHA256SUMS`. Use nothing unless all agree. One file over
  all three packages is the publication step's (items.id=987).
- This step is removed when items.id=987 publishes real release artifacts.

### The container
debian:12 and ubuntu:24.04, each pinned by digest, on ubuntu-24.04 runners. Every action is pinned
by commit. The container runs with SYS_ADMIN and seccomp and AppArmor
unconfined, for bwrap and `unshare --net`; third-party build scripts run with
that too, which is acceptable only while the job has no secret and a read-only
token. Debian 12's SQLCipher (3.4.1) and Node (18) are too old for the app:
scripts/release/build_sqlcipher.sh --static builds SQLCipher and OpenSSL and
setup-node provides Node 24. Every leg, the noble one included, builds that
static recipe. The container's own Python runs the scripts. Nothing is
added to the loader's path, so WebKitGTK sees Debian's own plain SQLite.
Observed, of a 150-minute limit, for the single debian:12 job before the legs
were split (items.id=1010; the legs have not run in CI): about 30 minutes in runs 46358118928 and
46368070809 (shared SQLCipher), about 45 in run 46480859592 (static; 101 s of
it to build SQLCipher and OpenSSL, 18 minutes in the release tests).

### The SQLCipher and OpenSSL recipe (items.id=1001, decisions.id=983)
GATE-CRITICAL (crypto source). scripts/release/build_sqlcipher.sh is the ONLY
home of the SQLCipher version, commit and configure flags and of the OpenSSL
pin; no workflow repeats any of them. Both copies of the tauri-ci.yml setup
block and linux-release.yml call it, and the CI cache keys hash the file.
- `--shared <prefix>`: SQLCipher against the system libcrypto, as libsqlite3.so.
  The test jobs.
- THE PIN is 4.21.0 (decisions.id=995, items.id=885). A development machine may
  be older (Garuda: 4.18.0): SQL must run on both, and CI decides
  (decisions.id=924).
- SQLITE_EXTRA_INIT_MUTEXED is defined beside SQLITE_EXTRA_INIT, both naming
  sqlcipher_extra_init. The test harness Once and exit drain stay: a system
  library older than 4.21.0 has neither upstream fix. 4.21.0 skips its exit
  cleanup while keyed connections are open; the app ends with `_exit`, so the
  handler does not run at app quit either way.
- tests/sqlcipher_linkage.rs opens databases written by 4.14.0 and 4.18.0
  (tests/fixtures/sqlcipher). Moving the pin: add a pair for the old one.
- `--static <prefix>`: the pinned OpenSSL 3.5 LTS (no-shared no-module
  no-tests no-autoload-config no-engine, hash-checked before it is unpacked), then lib/libsqlcipher.a
  compiled against its headers (the script fails on any other OpenSSL header),
  with its own sqlcipher.pc. Its probe needs FTS5, cipher_version, OpenSSL's
  version as cipher_provider_version and no shared SQLite or OpenSSL. The
  release job's build.
- Either writes <prefix>/build.env, the variables a cargo build needs.
- no-autoload-config (items.id=1048): OpenSSL reads no openssl.cnf on its own,
  neither the compiled openssldir's nor OPENSSL_CONF's; no-engine removes
  engines. The probe does not compile unless the headers define
  OPENSSL_NO_AUTOLOAD_CONFIG and OPENSSL_NO_ENGINE, and starts by fetching
  SHA-256 with OPENSSL_CONF naming a config that makes it unavailable if read.
  no-dso was not ruled and is not used (it would stop OpenSSL loading any module).
- Second layer: OpenSSL's prefix and openssldir are under /nonexistent (staged
  with DESTDIR), so no system openssl.cnf or module is found there.
  HTTPS roots come from openssl-probe through native-tls.
- OpenSSL publishes the hash only as the release's .sha256 file; the
  announcement states none.
- SIGNATURE (items.id=645): before unpacking, --static also verifies the
  release's .asc against scripts/release/openssl-release-key.asc and the primary
  fingerprint pinned in the script, in a keyring of its own. Bad, unknown and
  revoked are refused, and an expired primary key (2031-05-26); an expired
  signing subkey is accepted, because the hash fixes the bytes. A release signed
  by a newer subkey fails until the key file is exported again from
  openssl-library.org/source/pubkeys.asc. `--verify-openssl <tarball> <.asc>`
  runs both checks alone; `--self-test-openssl-signature` runs in
  `package-scripts` and the release job. The real 3.5.10 signature verified on
  Garuda (2026-12-06); the release containers' gpg has not run it.
- REBUILD TRIGGER: scripts/release/check_openssl_current.py (release job, before
  the long build; has --self-test) fails unless the pin is the newest 3.5.x
  linked from openssl-library.org/source/. It fails closed: no network, a
  changed page, or 3.5 leaving the page (end of life 2030-04-08) stop a build.
  Nothing runs it between releases.
- Building --static or running either mode on a development machine downloads
  sources: ask first.
- WINDOWS (items.id=1046): `--static` only, in Git Bash inside an MSVC x64
  environment, with a Windows Perl (Git's own cannot build for MSVC). The same
  pins and signature check. OpenSSL: `Configure VC-WIN64A` with the same
  options, `nmake build_libs`, libraries and headers taken from the build tree.
  SQLCipher: `nmake -f Makefile.msc sqlite3.c` only (no upstream file is
  edited), then cl /MD and lib make sqlcipher.lib. UPDATE/DELETE ... LIMIT has
  to be asked of the amalgamation step too.
  - Defines: SQLCIPHER_DEFINES is shared with Linux;
    SQLCIPHER_CONFIGURED_DEFINES names what ./configure adds there. Change it
    with SQLCIPHER_CONFIGURE.
  - OpenSSL's prefix is C:/Program Files/QuietRabbit-nonexistent/openssl, a
    second layer: a normal user can create C:\nonexistent and put an openssl.cnf
    there, and where C: is a data drive anyone may create the Program Files
    folder too (items.id=1048); no-autoload-config is what stops either file
    being read.
    OSSL_WINCTX is not defined, so no registry key moves the directories.
  - NASM is downloaded, pinned by version and SHA-256 in the script (nasm.us
    publishes no checksum: trusted on first use).
  - The probe plants an openssl.cnf in the compiled folder (the EXIT trap
    removes it), runs without OPENSSL_CONF, removes it, then runs with
    OPENSSL_CONF naming it; both must pass. Probe (cl -MD) and libcrypto
    (/MT /Zl, no runtime named) share the dynamic C runtime. Not yet run on
    Windows (items.id=1048); the check has been shown to fail on Linux only.
  - The probe also checks: an encrypted file on disk, DELETE ... LIMIT, the
    defines SQLite can report, the compiled-in directories and the registry
    context, and `dumpbin -dependents` shows no SQLite or OpenSSL DLL.
  - .github/workflows/windows-sqlcipher.yml runs it on windows-2025 on any
    branch push that changes the recipe or the gate, then
    ci-windows-sqlcipher-gate.sh: build.rs accepts the prefix and a decoy
    sqlcipher.pc does not replace it. NOT a required check: auto-merge does not
    wait for it. items.id=700 may absorb it.
  - On the windows-2025 image (20261207.335, Visual Studio 2026) Git Bash has no
    unzip (NASM is unpacked with System32's tar) and there is no pkg-config.exe:
    the gate's control runs Strawberry Perl's Perl pkg-config through a wrapper
    named in PKG_CONFIG, and fails if it cannot.

### Static link and symbol hiding (items.id=1001, decisions.id=983)
GATE-CRITICAL. Linux here; Windows is in "Windows (items.id=798)" above.
- macOS (items.id=700): Apple's ld has no --exclude-libs, so a static build
  passes `-Wl,-exported_symbols_list` with src-tauri/macos-exports.txt, which
  names nothing (build_gate::symbol_hiding_link_arg, which also gives Linux its
  flag). Without it the test binary exported 4108 (arm64) and 4123 (x64) archive
  symbols. It is a plain rustc-link-arg, the only kind that reaches the lib
  unit-test binary. rustc passes its own list for the cdylib, so what rustc
  exports there stays exported. Whether this holds through cargo is what the
  macOS job measures; before it, only a C probe had been measured.
- build.rs link_sqlcipher(), decisions in build_gate.rs (tests/build_gate.rs).
  SQLCIPHER_STATIC may only be unset or "1": libsqlite3-sys links statically
  for anything but "0", pkg-config for any value at all. A Linux RELEASE
  profile without static mode fails (opt-out above, exact value "1").
- Static mode: no pkg-config probe in build.rs; the prefix must hold
  libsqlcipher.a and no libsqlcipher.so* or libsqlite3.so*, with
  SQLCIPHER_INCLUDE_DIR, OPENSSL_DIR and OPENSSL_STATIC=1; then
  `-Wl,--exclude-libs,ALL`. No Cargo feature or Cargo.lock change.
- WHY THE FLAG: WebKitGTK, libsoup and tinysparql need the system's plain
  SQLite in the same process. Without it the full release app exported 51
  sqlite3_* symbols (their calls would be rebound to QR's copy); with it, 0.
  Measured on Garuda: exports went from 58 to 5 (C++ library tables). The 53
  removed: 51 sqlite3_*, imported only by those three, all also in the system
  libsqlite3, and 2 C++ instantiations nothing imports (libggml-base defines
  them too). `ldd -r` left nothing unresolved in the app, the 16 ggml files or
  the 3 CEF libraries. In Debian 12 (run 46480859592) the app binary in all
  three packages had the same 19 NEEDED libraries, none of them SQLite,
  SQLCipher or OpenSSL, and neither exported nor imported any of their names. Libraries loaded by name at run time (GTK and GIO
  modules, NSS, GPU drivers) were not enumerated, and the app was not
  launched. If one ever needs a hidden symbol, replace ALL with a version
  script that hides named patterns.
- ALL is what works: naming libsqlcipher.a does nothing, because rustc puts it
  inside an rlib. rustc's lld accepts the hidden references; GNU ld stops the
  link with "hidden symbol ... is referenced by DSO", so a change of linker
  fails loudly.
- A static build on a development machine: build_sqlcipher.sh --static into a
  directory on a disk (/tmp is memory on Garuda, and a second target
  directory takes many GB), export every line of its build.env, and use a
  separate CARGO_TARGET_DIR.

### Build-machine paths (items.id=999)
scripts/release/path_remap.py is the ONLY home of the mappings. It prints
`RUSTFLAGS=--remap-path-prefix=...` for HOME, the repository, RUSTUP_HOME,
CARGO_HOME (registry and git sources) and a target folder outside the
repository, shortest first because rustc applies the last match, to
/build/user-home, /build/src, /build/rustup, /build/cargo and /build/target
(std is already /rustc/<hash>). Stable cargo 1.97.1 has no `trim-paths`, and a
committed .cargo/config.toml cannot name paths that differ per machine.
- The release job appends it to $GITHUB_ENV after installing tauri-cli, before
  the release tests, so tests and app are built alike. The test jobs set no
  RUSTFLAGS.
- RUSTFLAGS replaces every other rustflags source, so the script refuses to run
  when it or CARGO_ENCODED_RUSTFLAGS is set. Add any other release flag IN the
  script, and check what it changes (deny.toml's curve25519 reason relies on
  these being remap flags only).
- A local release build (dev only, never distributed), when its paths matter:
  `export "$(python3 scripts/release/path_remap.py)"`, then `unset RUSTFLAGS`.
  Switching rebuilds target/release. build.rs does not require it.
- Not rewritten: env!() values, included file contents, symlinks, and what a C
  or C++ compiler records (the privacy-filter build has its own
  -ffile-prefix-map). check_build_paths.py, below, reads the result.
- The check has no exception. The bundler links the AppImage's .DirIcon to the
  build folder with an absolute path; repack_appimage.py makes it relative
  before the checks run (items.id=654), so a local AppImage that was not
  repacked fails.
- Windows and macOS release jobs do not exist (items.id=700): the script is
  Python so they can call it, but nothing was built or tried there.

### Guards (.github/scripts/release-guards.sh)
Any tag: of one of the two forms, on the checked-out commit, that commit on
origin/main, QR_ALLOW_RELEASE_WITHOUT_PRIVACY_FILTER,
PRIVACY_FILTER_BACKEND_DIR_DEV and QR_ALLOW_RELEASE_WITH_SYSTEM_SQLCIPHER
unset, CI_RUST_TOOLCHAIN equal to
rust-toolchain.toml. A release tag also: `v` + the version in tauri.conf.json,
a non-empty bundle.icon (items.id=654; a dry run bundles the same icons), and
an empty RELEASE_BLOCKERS list in the script (empty
now). A blocker is removed by the change that resolves it. The self-test injects
a made-up blocker to prove a non-empty list stops a release tag, and checks the
shipped list is empty.
`release-guards.sh self-test` runs locally. No release tag has been tried.

### AppImage tools and offline bundling
The bundler downloads a tool only when its cache lacks it and checks no hash.
scripts/release/appimage_tools.json pins six files (fixed tags or commits, size
and SHA-256), and fetch_appimage_tools.py places them in
$XDG_CACHE_HOME/tauri BEFORE bundling (the bundler rewrites three bytes of
linuxdeploy, so a cache no longer verifies afterwards). TWO ARE TRUSTED ON
FIRST USE, because upstream publishes no digest: linuxdeploy and
linuxdeploy-plugin-appimage. The six belong to the bundler inside
TAURI_CLI_VERSION: on a tauri-cli bump, read the new bundler's AppImage
download code, then update the list (never a `continuous`, `master` or `main`
URL; the script refuses them) and say which hashes are first-use. Downloading a
tool by hand needs Jason's approval. The same bump RE-RUNS THE .RPM REPACK
CHECK (linux-packaging rule file).
`cargo tauri build --no-bundle` runs online; `cargo tauri bundle` then runs
under `unshare --net`, with the settings in the cef-packaging rule file. If the
AppImage cannot be built with CEF, that goes to Jason (decisions.id=980): the
job does not drop it.

### The .rpm rebuild
Right after bundling, scripts/release/repack_rpm.py replaces Tauri's .rpm with
one that owns its directories (items.id=1002), so every check below and
SHA256SUMS read the rebuilt file. It fails closed and then leaves Tauri's file;
the job stays red. Details: the linux-packaging rule file.

### Checking a download against SHA256SUMS
items.id=1003, decisions.id=980 point 4. Put the package and its release's
SHA256SUMS in one directory and run there:

    sha256sum -c --ignore-missing SHA256SUMS

It passes only with exit status 0 and an `OK` line naming the package you
downloaded. `--ignore-missing` skips the packages you did not download; with
none verified it fails. A renamed file is not verified: keep the published
name. The published file names are decided in items.id=987, and a name that
differs from the SHA256SUMS line is not verified. The checksum shows the
download matches the list, not who made either (Linux is unsigned for R1).
User-facing wording: items.id=679.

THE RELEASE JOB: in each package leg .github/scripts/release-checksums.sh writes
SHA256SUMS.<leg> (plain file names) and its "Verify SHA256SUMS" step copies only the packages and the
file into a clean directory, requires one package of each of that leg's kinds, none of another, whose names
are exactly the lines' names (`sha256sum -c` alone passes with a line
missing), runs `sha256sum -c --strict`, then the command above on each package
alone. The result and the coreutils version are in the job summary and
check-sha256sums.txt. It shows nothing about a published or downloaded copy:
none exists yet. `release-checksums.sh self-test` runs locally, in the release
job and in tauri-ci.yml's package-scripts job.

### The seven package checks
Each has a --self-test, which the job runs before the long build. They run on
whatever was built, and a separate step requires exactly the leg's packages. None
installs or starts anything.

| Check | Shows | Does NOT show |
|---|---|---|
| scripts/cef/check_package.py | libcef.so resolves inside the package with its data beside it; the expected stripped files | that CEF starts; that dependencies are declared or the package carries them: its `ldd` runs in the build container |
| scripts/release/check_crypto_linkage.py | in usr/bin/quietrabbit of each package: no NEEDED libsqlite3*, libsqlcipher*, libssl* or libcrypto*; no sqlite3_*, sqlcipher_*, SSL_*, EVP_* or OPENSSL_* dynamic symbol, neither defined (exported) nor undefined (imported, weak ones too: it would come from a library another one pulls in); fails when readelf cannot show it. Prints NEEDED | that the shipped binary starts, opens an encrypted database or completes an HTTPS call (items.id=985); other ELF files, whose own SQLite and OpenSSL are legitimate |
| scripts/ggml/check_package.py | the expected ggml set, search paths under $ORIGIN, ggml-base resolved inside the package, no build-time backend directory in the binary | that the Privacy Filter loads (items.id=985); anything about Ollama's own libraries |
| scripts/release/check_glibc.py | no ELF file (and not the AppImage runtime) needs more than its leg's limits: GLIBC 2.36, GLIBCXX 3.4.30, CXXABI 1.3.13 (debian12) or 2.39, 3.4.33, 1.3.15 (ubuntu2404) | that anything loads or runs on another system |
| scripts/release/check_ollama_files.py | <resource_dir>/ollama equals the staged, hash-pinned tree | the staging itself (stage_ollama.py does that); copies linuxdeploy puts elsewhere in an AppImage |
| scripts/release/check_build_paths.py | in the packages (and the .deb's control archive), the built binary, the ggml libraries and the built frontend: none of this machine's own folders, in bytes (ASCII, UTF-16), names or link targets; in what QR builds, no /home/, /root/, /__w/ or /github/home at all; the app binary holds /build/cargo/registry/src/. `--mutation` (release job) shows the real compiler's output is caught without the flags | paths inside data a file holds compressed (the binary's embedded frontend is read from frontend/dist instead); host names; upstream binaries' own paths; anything but the Linux formats |
| scripts/release/check_dependencies.py | .deb and .rpm: every system NEEDED has a table row and the declarations are exactly the table; directory entries under the resource root; description, desktop entry, no homepage, no sandbox or security claim; the .deb's two scripts and profile byte for byte, none in .rpm or AppImage; the configuration's icons in all three formats and a relative .DirIcon (linux-packaging rule file); in bookworm, each library's owner and that apt accepts Depends | that a clean system installs or starts anything (items.id=985); libraries loaded by name beyond the table's own entries |

### What the dry-run packages are NOT
Not releases, not installable products, never distributed; they leave the job
only encrypted, for testing (above). Installed and started once, linux-dryrun-8
(items.id=985; results in the linux-packaging rule file). Unsigned, no combined
licence notices (items.id=600). The package metadata checks and the .rpm
rebuild (items.id=1002) first ran green on a tag in linux-dryrun-5 (run
46584015411). The job itself installs and starts nothing.
- SQLCIPHER AND OPENSSL are inside the app binary since items.id=1001. The
  release job also runs tests/sqlcipher_linkage.rs and
  tests/migration_on_disk_encrypted.rs in release (each must pass some tests):
  test binaries linked like the app, not the shipped file. In run 46480859592
  each passed 4 tests, beside 31 release_ lib tests. The dry runs before
  items.id=1001 (46358118928, 46368070809) used a shared SQLCipher installed as
  libsqlite3.so, which the .deb and .rpm did not carry.
- OLLAMA LINKS: the 10 staged library links ship as identical copies, because
  the bundler copies resources by value (run 46368070809: 10 of 10 in each
  package). That is 27.9 MB more unpacked per package (ollama rule file).
- PATCHELF ON qr-ollama: linuxdeploy sets library search paths on Ollama's
  files in the AppImage. For 34 of the 35 it logged in run 46358118928 the
  value was the one the file already had; qr-ollama has none, and patchelf
  fails on it ("maximum file size exceeded", both full runs) while bundling
  goes on. check_ollama_files.py showed the shipped file intact in run
  46368070809 (run 46358118928's packages were never compared). A tool update
  that made that call succeed would fail the check.

## Rust/Tauri Architecture

### Project structure
src-tauri/ lives at repo root.
  src-tauri/Cargo.toml       — package manifest + dependencies
  src-tauri/build.rs         — required Tauri build script
  src-tauri/tauri.conf.json  — Tauri v2 app config
  src-tauri/src/main.rs      — async entry point (#[tokio::main])
  src-tauri/src/lib.rs       — library root; mod declarations go here
Rust dev runs locally on Garuda via cargo. Python backend retired (commit a27a2b1).
