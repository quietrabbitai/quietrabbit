---
paths:
  - "src-tauri/cef_stage.rs"
  - "src-tauri/tests/cef_stage.rs"
  - "src-tauri/build.rs"
  - "src-tauri/build_gate.rs"
  - "src-tauri/Cargo.toml"
  - "src-tauri/tauri.linux.conf.json"
  - "scripts/cef/**"
---

## CEF in the Linux packages (items.id=996, decisions.id=981)

The binary NEEDs libcef.so. CEF reads icudtl.dat, the V8 snapshot, the paks and
locales/ from the directory of the libcef.so that was loaded, so they always
travel together. A package can pass `ldd` and still be unable to start CEF.
Verified here by file layout and `ldd` only; a packaged run is items.id=985 and
218.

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
- Not shipped: chrome-sandbox and build inputs. The sandbox is items.id=647
  (bootstrap.rs still sets no_sandbox: 1).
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

It compares with resources/cef/ from the same release build, hides the repo and
the local CEF folders during `ldd`, and for an AppImage also resolves with
AppRun's library path. It launches nothing from a package. The Linux release
job runs it (the test jobs do not).
Its list of folders hidden during `ldd`, which the ggml check shares, drops any
folder inside another. A --work-dir inside a hidden folder is refused.

### The Debian 12 release job (runs 46358118928 and 46368070809)
What the two logs show; nothing from a package was launched. The job is in the
build-and-ci rule file, "Linux releases".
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
- The bundler needs a square icon and bundle.icon is empty until items.id=654.
  The check builds passed the placeholder for one run:
  --config '{"bundle":{"icon":["icons/icon.png"]}}'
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
