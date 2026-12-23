// src-tauri/build_gate.rs
//
// items.id=618: the build-script decisions about the Privacy Filter, kept as
// functions over their arguments so tests/build_gate.rs can run them under
// plain `cargo test` (a build script has no test target of its own). build.rs pulls this file in
// with `mod build_gate;` and the integration test with `#[path]`; keep it free
// of anything that needs the build-script environment.

use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

/// What build.rs does about the Privacy Filter for this build.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gate {
    /// PRIVACY_FILTER_LIB_DIR is set: link the filter.
    Live,
    /// No filter in a debug or test build: warn and carry on.
    DebugWithoutPrivacyFilter,
    /// No filter in a release build, with the explicit opt-out: warn loudly.
    ReleaseOptOut,
    /// No filter in a release build and no opt-out: the build must fail.
    ReleaseBlocked,
}

/// `profile` is cargo's PROFILE for the target ("release", or "debug" for
/// every profile that inherits dev). `lib_dir` is PRIVACY_FILTER_LIB_DIR, with
/// an empty value counted as unset. `opt_out` is
/// QR_ALLOW_RELEASE_WITHOUT_PRIVACY_FILTER; only the exact string "1" opts out.
pub fn release_gate(profile: Option<&str>, lib_dir: Option<&str>, opt_out: Option<&str>) -> Gate {
    if lib_dir.is_some_and(|d| !d.is_empty()) {
        return Gate::Live;
    }
    if !is_release_profile(profile) {
        return Gate::DebugWithoutPrivacyFilter;
    }
    if opt_out == Some("1") {
        Gate::ReleaseOptOut
    } else {
        Gate::ReleaseBlocked
    }
}

/// Only cargo's literal "release" counts; PROFILE unset (not run by cargo) is
/// not a release build.
pub fn is_release_profile(profile: Option<&str>) -> bool {
    profile == Some("release")
}

/// The line that bakes the build machine's ggml backend directory into the app,
/// for debug and test processes with no Tauri resource dir. A release build
/// gets none (items.id=998): it must never search the build machine.
pub fn dev_backend_dir_env(release: bool, backend_bin_dir: &str) -> Option<String> {
    (!release).then(|| format!("cargo:rustc-env=PRIVACY_FILTER_BACKEND_DIR_DEV={backend_bin_dir}"))
}

/// The linker rpath line for the ggml libs. A release binary gets only the
/// path relative to the installed executable; the absolute build-machine
/// `ggml_src_dir` is for debug and test binaries, which run from target/.
pub fn rpath_link_arg(release: bool, product_name: &str, ggml_src_dir: &str) -> String {
    let installed = format!("$ORIGIN/../lib/{product_name}/ggml-backends");
    if release {
        format!("cargo:rustc-link-arg=-Wl,-rpath,{installed}")
    } else {
        format!("cargo:rustc-link-arg=-Wl,-rpath,{installed}:{ggml_src_dir}")
    }
}

/// The linker rpath line for the packaged CEF (items.id=996). Every Linux
/// profile gets it; the linker adds it to the same RUNPATH as the ggml entry.
pub fn cef_rpath_link_arg(product_name: &str) -> String {
    format!("cargo:rustc-link-arg=-Wl,-rpath,$ORIGIN/../lib/{product_name}/cef")
}

/// The panic text when a release build cannot stage CEF. There is no opt-out.
pub fn cef_blocked_message(problem: &str) -> String {
    format!("refusing to build a release without a complete CEF runtime (items.id=996): {problem}.")
}

/// The panic text for Gate::ReleaseBlocked.
pub fn blocked_message() -> String {
    format!(
        "refusing to build a release without the Privacy Filter (items.id=618).\n\
     \n\
     PRIVACY_FILTER_LIB_DIR is not set (or is empty), so the Privacy Filter would be\n\
     compiled out and the shipped app would run its Focus-run privacy review without it.\n\
     \n\
     To fix, build privacy-filter.cpp and point PRIVACY_FILTER_LIB_DIR at the build root:\n\
     \x20 git clone https://github.com/localai-org/privacy-filter.cpp\n\
     \x20 cd privacy-filter.cpp\n\
     then check out the commit in scripts/privacy_filter/pins.json, run\n\
     git submodule update --init, and git apply this repo's\n\
     scripts/privacy_filter/pf-set-backend-dir.patch. Then:\n\
     {PF_CMAKE_COMMANDS}\n\
     \x20 export PRIVACY_FILTER_LIB_DIR=/path/to/privacy-filter.cpp/build/release-portable\n\
     (libpf.a, ggml/src/libggml-base.so.0, ggml/src/libggml.so.0 and bin/libggml-cpu-*.so\n\
     are expected under it; PRIVACY_FILTER_LIB_NAME overrides the library name.)\n\
     \n\
     For a local release build that deliberately has no Privacy Filter (never for a shipped\n\
     artifact), set QR_ALLOW_RELEASE_WITHOUT_PRIVACY_FILTER=1. The app then reports the\n\
     privacy check as unavailable."
    )
}

/// The cargo:warning text for Gate::ReleaseOptOut.
pub fn opt_out_warning() -> &'static str {
    "cargo:warning=QR_ALLOW_RELEASE_WITHOUT_PRIVACY_FILTER=1: this RELEASE build has NO Privacy \
     Filter. Do not ship it. Set PRIVACY_FILTER_LIB_DIR for a shippable build."
}

// -- items.id=706: no release without a Cloud Chat pane host ----------------

/// Panics for a release build of any target but Linux. Only Linux has a Cloud
/// Chat pane host; elsewhere the app is built with a stub that must not ship
/// (decisions.id=874). There is no opt-out. Debug and test builds, and every
/// Linux build, pass. Whoever builds a platform's pane host removes that
/// platform from this gate.
pub fn require_pane_host(target_os: &str, profile: Option<&str>) {
    if target_os != "linux" && is_release_profile(profile) {
        panic!("{}", no_pane_host_message(target_os));
    }
}

/// The panic text of [`require_pane_host`].
pub fn no_pane_host_message(target_os: &str) -> String {
    format!(
        "refusing to build a release for {target_os}: Cloud Chat has no pane host there yet, only \
         a stub that must not ship (items.id=706, decisions.id=874). Build without --release."
    )
}

// -- items.id=1001: SQLCipher and OpenSSL linkage ------------------------------
//
// Linux (decisions.id=980 is the baseline): dev, test and CI builds link the
// system's SQLCipher, and a release links the static prefix that
// scripts/release/build_sqlcipher.sh --static builds (decisions.id=983).
// Windows (items.id=798) and macOS (items.id=700), decisions.id=995: every
// profile links a static prefix, with no opt-out. Any other OS is refused: the
// system's SQLCipher is a Linux development convenience and nothing else.

/// Lets a local release build link the system's SQLCipher. Only the exact
/// string "1" opts out. Never for a shipped artifact: the release job's guards
/// refuse a tag with it set.
pub const SYSTEM_SQLCIPHER_OPT_OUT: &str = "QR_ALLOW_RELEASE_WITH_SYSTEM_SQLCIPHER";

/// What build.rs does about SQLCipher for this build.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SqlcipherGate {
    /// The system's SQLCipher, found with pkg-config.
    System,
    /// A static build (Linux, or any Windows or macOS build): check the prefix,
    /// then hide the archives' symbols (Linux), link libcrypto (Windows) or
    /// leave the exported symbols to scripts/release/check_macos_linkage.py.
    Static,
    /// A Linux release with the system's SQLCipher and the explicit opt-out.
    SystemReleaseOptOut,
    /// A Linux release without static mode and no opt-out: the build must fail.
    ReleaseBlocked,
    /// SQLCIPHER_STATIC is set to something other than "1": the build must fail.
    BadStaticValue,
    /// A Windows build without static mode, in any profile: the build must fail.
    WindowsNeedsStatic,
    /// A macOS build without static mode, in any profile: the build must fail
    /// (decisions.id=995). The system's and Homebrew's SQLCipher are never linked.
    MacosNeedsStatic,
    /// Any target other than Linux, Windows and macOS: the build must fail.
    UnsupportedTarget,
}

/// `target_os` is CARGO_CFG_TARGET_OS (the target, not the build script's
/// host), `profile` cargo's PROFILE, `static_env` SQLCIPHER_STATIC.
///
/// Only an unset SQLCIPHER_STATIC and "1" are accepted, because the two crates
/// that read it disagree: libsqlite3-sys links statically for anything but
/// "0", pkg-config for any value at all. Any other value could link statically
/// while this script saw a system build and hid no symbol.
pub fn sqlcipher_gate(
    target_os: &str,
    profile: Option<&str>,
    static_env: Option<&str>,
    opt_out: Option<&str>,
) -> SqlcipherGate {
    // Windows and macOS: static in every profile, no opt-out (decisions.id=995).
    for (os, missing) in [
        ("windows", SqlcipherGate::WindowsNeedsStatic),
        ("macos", SqlcipherGate::MacosNeedsStatic),
    ] {
        if target_os == os {
            return match static_env {
                Some("1") => SqlcipherGate::Static,
                Some(_) => SqlcipherGate::BadStaticValue,
                None => missing,
            };
        }
    }
    // No other OS falls back to the system's SQLCipher.
    if target_os != "linux" {
        return SqlcipherGate::UnsupportedTarget;
    }
    match static_env {
        Some("1") => SqlcipherGate::Static,
        Some(_) => SqlcipherGate::BadStaticValue,
        None if !is_release_profile(profile) => SqlcipherGate::System,
        None if opt_out == Some("1") => SqlcipherGate::SystemReleaseOptOut,
        None => SqlcipherGate::ReleaseBlocked,
    }
}

/// The variables a static build reads, as build.env writes them. An empty
/// value counts as unset.
#[derive(Debug, Default, Clone, Copy)]
pub struct StaticSqlcipherEnv<'a> {
    pub lib_dir: Option<&'a str>,
    pub include_dir: Option<&'a str>,
    pub openssl_dir: Option<&'a str>,
    pub openssl_static: Option<&'a str>,
    /// SQLCIPHER_NO_PKG_CONFIG; a Windows or macOS build requires it.
    pub no_pkg_config: Option<&'a str>,
}

/// Everything wrong with a static build's prefix. The linker must find
/// libsqlcipher.a in SQLCIPHER_LIB_DIR and no shared SQLCipher or SQLite
/// beside it. OpenSSL must be the static one SQLCipher was compiled against.
pub fn static_sqlcipher_problems(env: StaticSqlcipherEnv) -> Vec<String> {
    let set = |value: Option<&str>| value.filter(|v| !v.is_empty()).map(str::to_owned);
    let mut problems = Vec::new();
    match set(env.lib_dir) {
        None => problems.push("SQLCIPHER_LIB_DIR is not set".to_owned()),
        Some(dir) => match file_names(Path::new(&dir)) {
            Err(e) => problems.push(format!("SQLCIPHER_LIB_DIR {dir} cannot be read: {e}")),
            Ok(names) => {
                if !(names.contains(OsStr::new("libsqlcipher.a"))
                    && Path::new(&dir).join("libsqlcipher.a").is_file())
                {
                    problems.push(format!("{dir} holds no libsqlcipher.a"));
                }
                for name in names {
                    let name = name.to_string_lossy();
                    let shared_so =
                        name.starts_with("libsqlcipher.so") || name.starts_with("libsqlite3.so");
                    let shared_dylib = name.ends_with(".dylib")
                        && (name.starts_with("libsqlcipher.") || name.starts_with("libsqlite3."));
                    if shared_so || shared_dylib {
                        problems.push(format!("{dir} holds a shared library: {name}"));
                    }
                }
            }
        },
    }
    if set(env.include_dir).is_none() {
        problems.push("SQLCIPHER_INCLUDE_DIR is not set".to_owned());
    }
    if set(env.openssl_dir).is_none() {
        problems.push("OPENSSL_DIR is not set".to_owned());
    }
    if env.openssl_static != Some("1") {
        problems.push("OPENSSL_STATIC is not 1".to_owned());
    }
    problems
}

/// Everything wrong with a Windows static build's prefix (items.id=798).
/// SQLCIPHER_LIB_DIR must hold sqlcipher.lib and OPENSSL_DIR\lib must hold
/// libcrypto.lib. A DLL's import library has the same name as a static one, so
/// the file's contents are checked, not only its name.
///
/// pkg-config must be off (items.id=1046): libsqlite3-sys asks it even when
/// SQLCIPHER_LIB_DIR is set, and a sqlcipher.pc that it finds replaces the
/// link lines for the folder checked here.
pub fn windows_static_sqlcipher_problems(env: StaticSqlcipherEnv) -> Vec<String> {
    let set = |value: Option<&str>| value.filter(|v| !v.is_empty()).map(PathBuf::from);
    let mut problems = Vec::new();
    match set(env.lib_dir) {
        None => problems.push("SQLCIPHER_LIB_DIR is not set".to_owned()),
        Some(dir) => problems.extend(static_library_problem(&dir.join("sqlcipher.lib"))),
    }
    if set(env.include_dir).is_none() {
        problems.push("SQLCIPHER_INCLUDE_DIR is not set".to_owned());
    }
    match set(env.openssl_dir) {
        None => problems.push("OPENSSL_DIR is not set".to_owned()),
        Some(dir) => problems.extend(static_library_problem(
            &dir.join("lib").join("libcrypto.lib"),
        )),
    }
    if env.openssl_static != Some("1") {
        problems.push("OPENSSL_STATIC is not 1".to_owned());
    }
    if env.no_pkg_config != Some("1") {
        problems.push("SQLCIPHER_NO_PKG_CONFIG is not 1".to_owned());
    }
    problems
}

/// Everything wrong with a macOS static build's prefix (items.id=700,
/// decisions.id=995). The Linux checks hold (libsqlcipher.a, no shared SQLCipher
/// or SQLite beside it, OPENSSL_STATIC=1), and so do two more:
/// - SQLCIPHER_NO_PKG_CONFIG must be 1. libsqlite3-sys asks pkg-config even when
///   SQLCIPHER_LIB_DIR is set, and a Mac with Homebrew's sqlcipher.pc would let
///   that one replace the link lines for the folder checked here (the same hole
///   items.id=1046 closed on Windows).
/// - OPENSSL_DIR/lib must hold libcrypto.a and libssl.a and no .dylib, so that
///   openssl-sys cannot link a shared OpenSSL (decisions.id=995 point 3, 6).
pub fn macos_static_sqlcipher_problems(env: StaticSqlcipherEnv) -> Vec<String> {
    let mut problems = static_sqlcipher_problems(env);
    if env.no_pkg_config != Some("1") {
        problems.push("SQLCIPHER_NO_PKG_CONFIG is not 1".to_owned());
    }
    if let Some(dir) = env.openssl_dir.filter(|d| !d.is_empty()) {
        let lib = Path::new(dir).join("lib");
        match file_names(&lib) {
            Err(e) => problems.push(format!("{} cannot be read: {e}", lib.display())),
            Ok(names) => {
                for archive in ["libcrypto.a", "libssl.a"] {
                    if !lib.join(archive).is_file() {
                        problems.push(format!("{} holds no {archive}", lib.display()));
                    }
                }
                for name in names {
                    let name = name.to_string_lossy();
                    if name.ends_with(".dylib") {
                        problems.push(format!("{} holds a shared library: {name}", lib.display()));
                    }
                }
            }
        }
    }
    problems
}

/// Why `path` is not a static library, or None. A COFF archive starts with
/// "!<arch>\n"; each member has a 60-byte header and is padded to an even
/// length. A member starting 00 00 FF FF 00 00 is an import record: it names a
/// symbol in a DLL, so the library is that DLL's import library. Anything that
/// cannot be read as an archive is refused.
fn static_library_problem(path: &Path) -> Option<String> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) => return Some(format!("{} cannot be read: {e}", path.display())),
    };
    let bad = || Some(format!("{} is not a library archive", path.display()));
    let Some(mut rest) = bytes.strip_prefix(b"!<arch>\n") else {
        return bad();
    };
    while !rest.is_empty() {
        let Some((header, after)) = rest.split_at_checked(60) else {
            return bad();
        };
        let size = std::str::from_utf8(&header[48..58])
            .ok()
            .and_then(|s| s.trim().parse::<usize>().ok());
        let Some((member, after)) = size.and_then(|n| after.split_at_checked(n)) else {
            return bad();
        };
        if member.starts_with(&[0, 0, 0xff, 0xff, 0, 0]) {
            return Some(format!(
                "{} is a DLL's import library, not a static library",
                path.display()
            ));
        }
        // The pad byte of an odd-sized last member may be left out.
        rest = after.get(member.len() % 2..).unwrap_or_default();
    }
    None
}

/// The link lines of a Windows static build. libsqlite3-sys links
/// sqlcipher.lib and nothing it needs, so libcrypto and the Windows libraries
/// that a static libcrypto uses are named here.
pub fn windows_crypto_link_lines(openssl_dir: &str) -> Vec<String> {
    let lib_dir = Path::new(openssl_dir).join("lib");
    let mut lines = vec![
        format!("cargo:rustc-link-search=native={}", lib_dir.display()),
        "cargo:rustc-link-lib=static=libcrypto".to_owned(),
    ];
    for name in ["ws2_32", "gdi32", "advapi32", "crypt32", "user32"] {
        lines.push(format!("cargo:rustc-link-lib=dylib={name}"));
    }
    lines
}

/// The link lines of a macOS static build. libsqlite3-sys links libsqlcipher.a
/// and nothing it needs. On Linux openssl-sys links libcrypto (native-tls needs
/// it there); on macOS native-tls uses Apple's Security framework, so no crate
/// in the target's graph links OpenSSL (cargo tree -e normal,build,no-proc-macro
/// for aarch64- and x86_64-apple-darwin finds no openssl-sys, items.id=700). The
/// archive SQLCipher was compiled against is named here. SQLCipher uses only
/// libcrypto, not libssl.
pub fn macos_crypto_link_lines(openssl_dir: &str) -> Vec<String> {
    vec![
        format!(
            "cargo:rustc-link-search=native={}",
            Path::new(openssl_dir).join("lib").display()
        ),
        "cargo:rustc-link-lib=static=crypto".to_owned(),
    ]
}

fn file_names(dir: &Path) -> io::Result<BTreeSet<OsString>> {
    std::fs::read_dir(dir)?
        .map(|entry| entry.map(|e| e.file_name()))
        .collect()
}

/// The linker line of a static build. Every symbol that comes from a static
/// archive stays out of the executable's dynamic symbol table. Without it the
/// executable exports each sqlite3_* that a shared library on the link line
/// uses, and WebKitGTK and libsoup, which need the system's plain SQLite, are
/// rebound to the app's SQLCipher. It names ALL because rustc puts
/// libsqlcipher.a inside an rlib, so naming the archive does nothing.
pub fn exclude_libs_link_arg() -> &'static str {
    "cargo:rustc-link-arg=-Wl,--exclude-libs,ALL"
}

/// The linker line of a static build that keeps the archives' symbols out of
/// what the binaries export, or None where no linker option does it. Linux:
/// exclude_libs_link_arg. macOS: Apple's ld has no --exclude-libs, so the list
/// of exported symbols is an empty file, macos-exports.txt in `manifest_dir`.
/// It is a plain rustc-link-arg, the only kind that also reaches the library's
/// unit-test binary. rustc passes a list of its own for the cdylib, and ld is
/// expected to merge the two, so the cdylib keeps what rustc exports. Measured
/// by the macOS CI job, not by any test here (items.id=700).
pub fn symbol_hiding_link_arg(target_os: &str, manifest_dir: &str) -> Option<String> {
    match target_os {
        "linux" => Some(exclude_libs_link_arg().to_owned()),
        "macos" => Some(format!(
            "cargo:rustc-link-arg=-Wl,-exported_symbols_list,{}",
            Path::new(manifest_dir).join(MACOS_EXPORT_LIST).display()
        )),
        _ => None,
    }
}

/// The exported-symbols list of a macOS static build: comments only.
pub const MACOS_EXPORT_LIST: &str = "macos-exports.txt";

/// The panic text for SqlcipherGate::ReleaseBlocked.
pub fn sqlcipher_blocked_message() -> String {
    format!(
        "refusing to build a Linux release against the system's SQLCipher (items.id=1001).\n\
         \n\
         A release links SQLCipher and OpenSSL statically (decisions.id=983). To do that:\n\
         \x20 scripts/release/build_sqlcipher.sh --static <new directory>\n\
         then set every variable in <new directory>/build.env.\n\
         \n\
         For a local release build against the system's SQLCipher (never for a shipped\n\
         artifact), set {SYSTEM_SQLCIPHER_OPT_OUT}=1."
    )
}

/// The panic text for SqlcipherGate::WindowsNeedsStatic.
pub fn windows_sqlcipher_blocked_message() -> String {
    "refusing to build for Windows without a static SQLCipher (items.id=798, \
     decisions.id=995).\n\
     \n\
     Every Windows build links SQLCipher and OpenSSL statically. There is no opt-out.\n\
     Set SQLCIPHER_STATIC=1, SQLCIPHER_LIB_DIR (holding sqlcipher.lib),\n\
     SQLCIPHER_INCLUDE_DIR, OPENSSL_DIR (holding lib\\libcrypto.lib), OPENSSL_STATIC=1 and\n\
     SQLCIPHER_NO_PKG_CONFIG=1.\n\
     scripts/release/build_sqlcipher.sh --static <new directory>, run in Git Bash inside an\n\
     MSVC x64 environment, builds that prefix and writes the variables to its build.env."
        .to_owned()
}

/// The oldest macOS Quiet Rabbit runs on (decisions.id=1004). The same value is
/// in scripts/release/build_sqlcipher.sh (MACOS_MIN_VERSION) and
/// tauri.macos.conf.json; a test holds the three together.
pub const MACOS_MIN_VERSION: &str = "14.0";

/// Why `value` (MACOSX_DEPLOYMENT_TARGET) is not the one the static archives were
/// built for, or None. Unset, rustc picks an older minimum and the linker only
/// warns about the newer objects (items.id=700).
pub fn macos_deployment_target_problem(value: Option<&str>) -> Option<String> {
    (value != Some(MACOS_MIN_VERSION))
        .then(|| format!("MACOSX_DEPLOYMENT_TARGET is not {MACOS_MIN_VERSION}"))
}

/// Whether build.rs embeds the application manifest itself and turns Tauri's off.
/// Only the MSVC linker takes the options below.
pub fn embeds_own_manifest(target_os: &str, target_env: &str) -> bool {
    target_os == "windows" && target_env == "msvc"
}

/// The linker lines that embed `manifest` in every executable of the package:
/// the app, the CEF helper, the examples and each test binary (items.id=700).
/// Tauri's own manifest is a resource linked into `[[bin]]` targets only, so a
/// test binary did not start (no comctl32 version 6). The plain link argument
/// reaches them all; MANIFESTUAC:NO keeps the linker from adding a trustInfo
/// block that Tauri's manifest does not have.
pub fn windows_manifest_link_lines(manifest: &str) -> [String; 3] {
    [
        "cargo:rustc-link-arg=/MANIFEST:EMBED".to_owned(),
        format!("cargo:rustc-link-arg=/MANIFESTINPUT:{manifest}"),
        "cargo:rustc-link-arg=/MANIFESTUAC:NO".to_owned(),
    ]
}

/// The panic text for SqlcipherGate::MacosNeedsStatic.
pub fn macos_sqlcipher_blocked_message() -> String {
    "refusing to build for macOS without a static SQLCipher (items.id=700, \
     decisions.id=995).\n\
     \n\
     Every macOS build links SQLCipher and OpenSSL statically. There is no opt-out, and\n\
     neither the system's nor Homebrew's SQLCipher or OpenSSL is ever linked.\n\
     Run scripts/release/build_sqlcipher.sh --static <new directory> on this architecture\n\
     and set every variable in <new directory>/build.env (SQLCIPHER_STATIC=1,\n\
     SQLCIPHER_LIB_DIR, SQLCIPHER_INCLUDE_DIR, OPENSSL_DIR, OPENSSL_STATIC=1,\n\
     SQLCIPHER_NO_PKG_CONFIG=1 and MACOSX_DEPLOYMENT_TARGET=14.0)."
        .to_owned()
}

/// The panic text for SqlcipherGate::UnsupportedTarget.
pub fn unsupported_target_message(target_os: &str) -> String {
    format!(
        "refusing to build for target_os '{target_os}' (decisions.id=995): Quiet Rabbit \
         builds for Linux, Windows and macOS, and only Linux ever links the system's SQLCipher."
    )
}

/// The panic text for SqlcipherGate::BadStaticValue.
pub fn sqlcipher_static_value_message(value: &str) -> String {
    format!(
        "SQLCIPHER_STATIC is '{value}' (items.id=1001): set it to 1, as build.env does, or \
         unset it. libsqlite3-sys and pkg-config read other values differently."
    )
}

/// The panic text when a static build's prefix fails the check. No opt-out.
pub fn static_sqlcipher_message(problems: &[String]) -> String {
    format!(
        "refusing this static SQLCipher build (items.id=1001):\n\
         {}\n\
         Build the prefix with scripts/release/build_sqlcipher.sh --static and set every\n\
         variable in its build.env.",
        problems.join("\n")
    )
}

/// The cargo:warning text for SqlcipherGate::SystemReleaseOptOut.
pub fn sqlcipher_opt_out_warning() -> String {
    format!(
        "cargo:warning={SYSTEM_SQLCIPHER_OPT_OUT}=1: this RELEASE build links the system's \
         SQLCipher dynamically. Do not ship it."
    )
}

// -- items.id=798: old Ollama copies in the cargo output directory -------------

/// Removes what earlier builds left in `profile_dir`, the cargo output
/// directory, and returns one line for each that could not be removed:
/// - `ollama/`, so a file dropped by a new pin, or a copy that is no longer
///   staged, cannot be left behind and launched. Removing (not overwriting)
///   also works on Linux while a sidecar from this directory is running.
/// - the old externalBin copies: a file named `ollama`, which stands where the
///   directory now goes, and `qr-ollama` (`qr-ollama.exe` for Windows).
pub fn remove_old_ollama_copies(profile_dir: &Path, target_os: &str) -> Vec<String> {
    let exe = if target_os == "windows" { ".exe" } else { "" };
    let mut problems = Vec::new();
    for name in ["ollama".to_owned(), format!("qr-ollama{exe}")] {
        let path = profile_dir.join(name);
        let Ok(meta) = path.symlink_metadata() else {
            continue;
        };
        let removed = if meta.is_dir() {
            std::fs::remove_dir_all(&path)
        } else {
            std::fs::remove_file(&path)
        };
        if let Err(e) = removed {
            problems.push(format!("failed to remove the old {path:?}: {e}"));
        }
    }
    problems
}

/// Whether a copy that could not be removed fails the build. Windows cannot
/// delete a program that is running, which is the ordinary case in a dev loop,
/// so only there, and only in a debug build, the build goes on.
pub fn old_ollama_copy_is_fatal(windows_host: bool, release: bool) -> bool {
    !windows_host || release
}

/// The cargo:warning text for a copy that was left behind.
pub fn old_ollama_copy_warning(problem: &str) -> String {
    format!(
        "cargo:warning={problem}. The old copy stays and the staged Ollama is not copied \
         over it. Stop the running app and build again."
    )
}

// -- items.id=998: the staged ggml libraries -----------------------------------

/// How privacy-filter.cpp is configured and built, run from its checkout. The
/// two install-rpath settings give every ggml library the search path
/// `$ORIGIN`, so none carries a build-machine directory or an empty entry;
/// the prefix maps keep the checkout's path out of compiled-in source paths.
/// Tools and tests are off: with that search path they would not find the ggml
/// libraries.
pub const PF_CMAKE_COMMANDS: &str = "  cmake --preset release-portable \\\n\
\x20   -DCMAKE_BUILD_WITH_INSTALL_RPATH=ON '-DCMAKE_INSTALL_RPATH=$ORIGIN' \\\n\
\x20   -DPF_BUILD_TOOLS=OFF -DPF_BUILD_TESTS=OFF \\\n\
\x20   \"-DCMAKE_C_FLAGS=-ffile-prefix-map=$PWD=.\" \\\n\
\x20   \"-DCMAKE_CXX_FLAGS=-ffile-prefix-map=$PWD=.\"\n\
\x20 cmake --build --preset release-portable --clean-first -j";

/// Copies `src` to `dest` unless `dest` already holds the same bytes, and says
/// whether it wrote. Identical content must not be written: the Tauri file
/// watcher would see resources/ change and rebuild, which runs build.rs again
/// (items.id=227). Different content must be: a rebuilt library has to replace
/// the one staged before it.
pub fn stage_if_changed(src: &Path, dest: &Path) -> io::Result<bool> {
    let wanted = std::fs::read(src)?;
    match std::fs::read(dest) {
        Ok(staged) if staged == wanted => return Ok(false),
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    std::fs::copy(src, dest)?;
    Ok(true)
}

/// A release build must stage at least one CPU backend variant
/// (libggml-cpu-*.so): ggml loads its CPU backend from one of them, so a
/// package without any ships a Privacy Filter that cannot run. There is no
/// opt-out. Only none at all is refused here: which variants a package must
/// hold is listed in one place, scripts/ggml/check_package.py. A debug or test
/// build only warns.
pub fn cpu_variants_block_build(release: bool, staged_variants: usize) -> bool {
    release && staged_variants == 0
}

/// The panic text (release) and the debug cargo:warning body for a variant
/// directory with no CPU variant in it.
pub fn no_cpu_variants_message(backend_bin_dir: &str) -> String {
    format!(
        "no libggml-cpu-*.so variants found under {backend_bin_dir}, so CPU backend dispatch \
         would fail at run time (items.id=998). Was privacy-filter.cpp built with the \
         release-portable preset (GGML_CPU_ALL_VARIANTS=ON)?"
    )
}

/// Everything in `dir` that this build did not stage, sorted. The whole
/// directory is bundled (resources/ggml-backends/*), so each of these would
/// ship. They are only named: nothing here removes a file.
pub fn unexpected_entries(dir: &Path, staged: &BTreeSet<OsString>) -> io::Result<Vec<String>> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let name = entry?.file_name();
        if !staged.contains(&name) {
            found.push(name.to_string_lossy().into_owned());
        }
    }
    found.sort();
    Ok(found)
}

pub fn unexpected_message(dir: &Path, names: &[String]) -> String {
    format!(
        "{} holds files this build did not stage: {}. Everything in it is bundled. \
         Check each one and move it out of the directory (items.id=998).",
        dir.display(),
        names.join(", ")
    )
}

/// What is wrong with one library's search path, from the output of
/// `LC_ALL=C readelf -d`. Allowed: no entry at all, or a DT_RUNPATH whose
/// every entry is `$ORIGIN` or starts `$ORIGIN/`. Anything else is a problem,
/// and so is output that cannot be read.
pub fn runpath_problems(readelf_output: &str) -> Vec<String> {
    if !readelf_output.contains("Dynamic section at offset") {
        return vec!["readelf showed no dynamic section".to_owned()];
    }
    let mut problems = Vec::new();
    for line in readelf_output.lines() {
        if line.contains("(RPATH)") {
            problems.push(format!("has DT_RPATH: {}", line.trim()));
        }
        if !line.contains("(RUNPATH)") {
            continue;
        }
        let value = line
            .split_once('[')
            .and_then(|(_, rest)| rest.rsplit_once(']'))
            .map(|(value, _)| value);
        let Some(value) = value else {
            problems.push(format!("unreadable RUNPATH line: {}", line.trim()));
            continue;
        };
        // An empty entry is the current directory to the loader.
        for entry in value.split(':') {
            if entry.is_empty() {
                problems.push(format!("empty RUNPATH entry in [{value}]"));
            } else if entry != "$ORIGIN" && !entry.starts_with("$ORIGIN/") {
                problems.push(format!("RUNPATH entry not under $ORIGIN: {entry}"));
            }
        }
    }
    problems
}

/// The readelf call [`check_runpaths`] makes. LC_ALL=C: the parser reads the
/// untranslated output.
pub fn readelf_command(readelf: &OsStr, library: &Path) -> Command {
    let mut command = Command::new(readelf);
    command.arg("-d").arg(library).env("LC_ALL", "C");
    command
}

/// Reads every library's search path and fails on any problem, on a readelf
/// that cannot be run or exits with an error, and on an empty list. It never
/// rewrites a library.
pub fn check_runpaths(readelf: &OsStr, libraries: &[PathBuf]) -> Result<(), String> {
    if libraries.is_empty() {
        return Err("there are no staged libraries to check".to_owned());
    }
    let mut problems = Vec::new();
    for library in libraries {
        let output = readelf_command(readelf, library).output().map_err(|e| {
            format!(
                "{} could not be run (install binutils): {e}",
                readelf.to_string_lossy()
            )
        })?;
        if !output.status.success() {
            return Err(format!(
                "readelf failed on {} ({}): {}",
                library.display(),
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
        let name = library.file_name().unwrap_or_default().to_string_lossy();
        problems.extend(
            runpath_problems(&String::from_utf8_lossy(&output.stdout))
                .into_iter()
                .map(|problem| format!("{name}: {problem}")),
        );
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems.join("\n"))
    }
}

/// The panic text when a Linux release build's staged libraries fail the check.
/// There is no opt-out.
pub fn runpath_blocked_message(problem: &str) -> String {
    format!(
        "refusing to build a release with these Privacy Filter ggml libraries (items.id=998):\n\
         {problem}\n\
         \n\
         Rebuild privacy-filter.cpp from its checkout with these settings:\n\
         {PF_CMAKE_COMMANDS}"
    )
}

// -- items.id=984: the bundled Ollama ------------------------------------------

/// The platform key pin.json uses for this target, or None when no Ollama
/// build is pinned for it.
pub fn ollama_platform(target_os: &str, target_arch: &str) -> Option<&'static str> {
    match (target_os, target_arch) {
        ("linux", "x86_64") => Some("linux-amd64"),
        ("windows", "x86_64") => Some("windows-amd64"),
        // The macOS archive holds both architectures.
        ("macos", "x86_64" | "aarch64") => Some("darwin"),
        _ => None,
    }
}

/// The two files that must be present, relative to resources/ollama/: the
/// sidecar and its runner. Without the runner the sidecar still answers its
/// health check but cannot load a model.
pub fn ollama_required_files(platform: &str) -> [&'static str; 2] {
    if platform == "windows-amd64" {
        ["bin/qr-ollama.exe", "lib/ollama/llama-server.exe"]
    } else {
        ["bin/qr-ollama", "lib/ollama/llama-server"]
    }
}

/// Why resources/ollama/ cannot be bundled, or None when it holds the pinned
/// build for `platform`. `pin_json` is scripts/ollama/pin.json, `stamp_json`
/// the stage script's qr-stage.json, `files_present` whether both
/// [`ollama_required_files`] exist.
pub fn ollama_stage_problem(
    pin_json: &str,
    stamp_json: Option<&str>,
    platform: Option<&str>,
    files_present: bool,
) -> Option<String> {
    let Some(platform) = platform else {
        return Some("no Ollama build is pinned for this target".to_owned());
    };
    let Some(stamp_json) = stamp_json else {
        return Some("resources/ollama/ has not been staged".to_owned());
    };
    let (Ok(pin), Ok(stamp)) = (
        serde_json::from_str::<serde_json::Value>(pin_json),
        serde_json::from_str::<serde_json::Value>(stamp_json),
    ) else {
        return Some("pin.json or qr-stage.json is not valid JSON".to_owned());
    };
    let pinned_sha = &pin["platforms"][platform]["sha256"];
    if !pin["version"].is_string() || !pinned_sha.is_string() {
        return Some(format!("pin.json has no entry for {platform}"));
    }
    if stamp["platform"] != platform {
        return Some(format!("resources/ollama/ was not staged for {platform}"));
    }
    if stamp["version"] != pin["version"] || &stamp["sha256"] != pinned_sha {
        return Some("resources/ollama/ was staged from a different pin".to_owned());
    }
    if !files_present {
        return Some("resources/ollama/ is missing the sidecar or llama-server".to_owned());
    }
    None
}

/// A release build must carry the pinned Ollama; there is no opt-out. A debug
/// or test build only warns, and the app reports the local tier unavailable.
pub fn ollama_blocks_build(release: bool, problem: Option<&str>) -> bool {
    release && problem.is_some()
}

/// The panic text (release) and, via [`ollama_warning`], the debug warning.
pub fn ollama_blocked_message(problem: &str) -> String {
    format!(
        "refusing to build a release without the bundled Ollama (items.id=984): {problem}.\n\
         Run: python3 scripts/ollama/stage_ollama.py"
    )
}

pub fn ollama_warning(problem: &str) -> String {
    format!(
        "cargo:warning=bundled Ollama not included: {problem}. The local model tier will be \
         unavailable. Run: python3 scripts/ollama/stage_ollama.py"
    )
}

/// The TAURI_CONFIG value that removes `resources` from bundle.resources,
/// merged into any value already set (the Tauri CLI sets one for `--config`).
/// tauri-build applies it as an RFC 7386 merge patch, where null removes a key.
pub fn config_without_resources(
    existing: Option<&str>,
    resources: &[&str],
) -> Result<String, serde_json::Error> {
    use serde_json::{Map, Value};

    fn object(value: &mut Value) -> &mut Map<String, Value> {
        if !value.is_object() {
            *value = Value::Object(Map::new());
        }
        value.as_object_mut().expect("just made an object")
    }

    let mut config: Value = match existing.filter(|e| !e.trim().is_empty()) {
        Some(existing) => serde_json::from_str(existing)?,
        None => Value::Object(Map::new()),
    };
    let bundle = object(&mut config).entry("bundle").or_insert(Value::Null);
    let map = object(bundle).entry("resources").or_insert(Value::Null);
    // A list here replaces the whole map from tauri.conf.json, so none of our
    // map entries is left to remove.
    if !map.is_array() {
        let map = object(map);
        for resource in resources {
            map.insert((*resource).to_owned(), Value::Null);
        }
    }
    Ok(config.to_string())
}
