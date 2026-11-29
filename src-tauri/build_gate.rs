// src-tauri/build_gate.rs
//
// items.id=618: the build-script decisions about the Privacy Filter, kept as
// pure functions so tests/build_gate.rs can run them under plain `cargo test`
// (a build script has no test target of its own). build.rs pulls this file in
// with `mod build_gate;` and the integration test with `#[path]`; keep it free
// of anything that needs the build-script environment.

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
    "refusing to build a release without the Privacy Filter (items.id=618).\n\
     \n\
     PRIVACY_FILTER_LIB_DIR is not set (or is empty), so the Privacy Filter would be\n\
     compiled out and the shipped app would run its Focus-run privacy review without it.\n\
     \n\
     To fix, build privacy-filter.cpp and point PRIVACY_FILTER_LIB_DIR at the build root:\n\
     \x20 git clone https://github.com/localai-org/privacy-filter.cpp\n\
     \x20 cd privacy-filter.cpp\n\
     \x20 cmake --preset release-portable\n\
     \x20 cmake --build --preset release-portable -j\n\
     \x20 export PRIVACY_FILTER_LIB_DIR=/path/to/privacy-filter.cpp/build/release-portable\n\
     (libpf.a, ggml/src/libggml-base.so.0, ggml/src/libggml.so.0 and bin/libggml-cpu-*.so\n\
     are expected under it; PRIVACY_FILTER_LIB_NAME overrides the library name.)\n\
     \n\
     For a local release build that deliberately has no Privacy Filter (never for a shipped\n\
     artifact), set QR_ALLOW_RELEASE_WITHOUT_PRIVACY_FILTER=1. The app then reports the\n\
     privacy check as unavailable."
        .to_owned()
}

/// The cargo:warning text for Gate::ReleaseOptOut.
pub fn opt_out_warning() -> &'static str {
    "cargo:warning=QR_ALLOW_RELEASE_WITHOUT_PRIVACY_FILTER=1: this RELEASE build has NO Privacy \
     Filter. Do not ship it. Set PRIVACY_FILTER_LIB_DIR for a shippable build."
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
