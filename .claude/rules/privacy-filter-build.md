---
paths:
  - "scripts/privacy_filter/**"
  - "scripts/ggml/**"
  - "src-tauri/build.rs"
  - "src-tauri/build_gate.rs"
  - "src-tauri/tests/build_gate.rs"
  - "src-tauri/src/conductor/privacy/privacy_filter.rs"
---

## Building privacy-filter.cpp and its ggml libraries (items.id=998)

The app links privacy-filter.cpp (libpf.a) and ships ggml's shared libraries.
Both are built outside this repo; the repo pins the source, checks the result
and never rewrites a library.

### Source
scripts/privacy_filter/pins.json names the privacy-filter.cpp and ggml commits.
pf-set-backend-dir.patch beside it adds pf_set_backend_dir, which the app calls:
upstream does not have it, so an unpatched build does not link. Both projects
are MIT; the patch carries lines of privacy-filter.cpp, whose notice is
LICENSE.privacy-filter.cpp in the same folder (no ggml code is carried). The
lines the patch adds are offered under MIT too (decisions.id=982), as
PATCH-LICENSE.txt there says; the statement is outside the patch so the sha256
in pins.json does not change with it. The app's combined notices are
items.id=600.

    git clone https://github.com/localai-org/privacy-filter.cpp
    cd privacy-filter.cpp
    git checkout <privacy_filter_cpp.commit>
    git submodule update --init        # ggml.commit
    git apply <repo>/scripts/privacy_filter/pf-set-backend-dir.patch

A checkout that already has the patch skips these steps.

### Build (from the checkout)

    cmake --preset release-portable \
      -DCMAKE_BUILD_WITH_INSTALL_RPATH=ON '-DCMAKE_INSTALL_RPATH=$ORIGIN' \
      -DPF_BUILD_TOOLS=OFF -DPF_BUILD_TESTS=OFF \
      "-DCMAKE_C_FLAGS=-ffile-prefix-map=$PWD=." \
      "-DCMAKE_CXX_FLAGS=-ffile-prefix-map=$PWD=."
    cmake --build --preset release-portable --clean-first -j

- `$ORIGIN` stays single-quoted (the loader expands it, not the shell).
- Build in the preset's own folder: the preset fixes the CPU variants' output
  directory, so `-B` alone still writes them there.
- Tools and tests are off because with `$ORIGIN` alone they would not find the
  ggml libraries. Binaries from an earlier build stay in bin/, unused.
- The prefix maps keep the checkout path out of C and C++ source paths compiled
  into the libraries; Rust's own paths are items.id=999.
- The same commands are build_gate::PF_CMAKE_COMMANDS, which the build errors
  print; change both together.

### What the build checks (build.rs, build_gate.rs)
- Staging into resources/ggml-backends/ copies when the content differs, and a
  changed source library reruns the script. A release fails on any file there
  that it did not stage; it is named, never removed.
- A Linux release runs `LC_ALL=C readelf -d` on every staged library and fails
  on DT_RPATH, an empty entry, any entry other than `$ORIGIN` or `$ORIGIN/...`,
  or a readelf that is missing or fails. No entry at all passes this check; the
  package check's `ldd` is what catches it. No opt-out. Debug builds accept any
  search path.
- A release fails when it stages no CPU variant (libggml-cpu-*.so) at all; a
  debug build warns. A partial set is not checked by the build: the package
  check holds the one list of the expected variants.

### The backend directory at run time (privacy_filter.rs)
Given NULL or an empty string ggml searches the executable's directory and the
current directory. backend_dir() refuses an unset, empty, relative or
NUL-containing directory in every build, and load_with_backend_dir() is the only
way to pf_set_backend_dir and pf_load (a source scan pins it). A refusal leaves
the filter unavailable (reason model_unavailable) with the cause in the log. The
build-time directory (BACKEND_DIR_DEV_FALLBACK) exists in debug builds only.

- Release tests: `cargo test --release --lib -- release_`. To let
  release_backend_dir_has_no_dev_fallback fail on a lost cfg gate, set
  PRIVACY_FILTER_BACKEND_DIR_DEV to any path for that run (build.rs does not set
  it in a release).
- With the library linked, a release test binary needs
  `LD_LIBRARY_PATH=$PRIVACY_FILTER_LIB_DIR/ggml/src`: its search path is the
  installed layout only.
- Accepted risk (items.id=998 C2): ggml also loads whatever library the
  GGML_BACKEND_PATH environment variable names, whatever directory was set.
  Using it needs control of the app's environment. Do not code around it.

### Package check
After building, from the repo root, with the CEF check:

    python3 scripts/ggml/check_package.py --work-dir <new dir> \
      --pf-lib-dir "$PRIVACY_FILTER_LIB_DIR" <package>...
    python3 scripts/ggml/check_package.py --work-dir <dir> --self-test

--pf-lib-dir is the directory the packages were built with. The expected library
names are written out in the script. Ollama's libraries under the resource
directory's ollama/ are exempt from the search path rule: unmodified upstream
files pinned by hash, some with a build path and an empty entry (items.id=985).
The Linux release job runs it (the test jobs do not). linuxdeploy keeps a
library's search path and adds `$ORIGIN` when that exact entry is absent (read in its source). In a Garuda AppImage of
libraries built as above, the 16 in ggml-backends/ and the copies it placed flat
in usr/lib were byte-identical to the build (2026-11-29).

### In the Debian 12 release job (items.id=1000, decisions.id=980)
scripts/release/build_privacy_filter.sh clones the pinned source outside the
repo, checks both pins and the patch's sha256, applies the patch and runs the
commands above, with `-j "$(nproc)"` for the bare `-j` (so that make does not
start every compile at once). PRIVACY_FILTER_LIB_DIR is the preset's build
folder: libpf.a, ggml/src/libggml-base.so.0, ggml/src/libggml.so.0,
bin/libggml-cpu-*.so. The commands are written in three places
(build_gate::PF_CMAKE_COMMANDS, this file, the script; tests/build_gate.rs
compares them): change them together. The job needs binutils (readelf, and
strip for CEF), no patchelf of its own.

What runs 46358118928 and 46368070809 show:
- CMake 3.25.1 read the version-6 preset, and GCC 12.2.0 linked all 14 CPU
  variants.
- A fresh clone from GitHub had both pinned commits and took the patch.
- The release build passed build.rs's search path check, and the ggml package
  check passed on all three packages: the 16 expected files in ggml-backends/,
  search paths under $ORIGIN (20 files held to that rule in the AppImage),
  ggml-base resolved inside the package, and no build-time backend directory in
  the binary. The glibc check passed with these libraries included.

Not verified in Debian 12: whether the libraries or libpf.a hold other build
paths, whether the AppImage's copies equal the build byte for byte, and that
the filter loads from a package (items.id=985). libgomp.so.1 is a runtime
dependency, which the packages declare (linux-packaging rule file,
items.id=1002).
