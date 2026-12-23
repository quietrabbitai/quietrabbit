// The release gate and rpath decisions live in build_gate.rs so
// tests/build_gate.rs can run them (items.id=618).
mod build_gate;
// The CEF staging for Linux release packages; tests/cef_stage.rs runs it
// (items.id=996).
mod cef_stage;
// items.id=1037: the CEF archive's SHA-256 pins (scripts/cef/cef-archive-pin*.txt).
mod cef_pin;

fn main() {
    // -- Cloud Chat pane host (items.id=706) --
    // First, so that this is the error a non-Linux release build shows.
    build_gate::require_pane_host(
        &std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default(),
        std::env::var("PROFILE").ok().as_deref(),
    );

    // -- CEF archive pin (items.id=1037) --
    // Every target, so that one without a pin is refused rather than built
    // with whatever cef-dll-sys downloaded.
    require_pinned_cef();

    // -- SQLCipher --
    link_sqlcipher();

    // -- Privacy Filter (privacy-filter.cpp) --
    //
    // Build the library once before setting this variable: the source pinned
    // and patched by scripts/privacy_filter/, built as
    // .claude/rules/privacy-filter-build.md says (the commands are also
    // build_gate::PF_CMAKE_COMMANDS; a Linux release fails without their
    // search path settings, items.id=998).
    //
    // Then point PRIVACY_FILTER_LIB_DIR at the build root:
    //   export PRIVACY_FILTER_LIB_DIR=/path/to/privacy-filter.cpp/build/release-portable
    //
    // Layout expected under PRIVACY_FILTER_LIB_DIR:
    //   libpf.a                  — static archive (linked directly)
    //   ggml/src/libggml-base.so — ggml base (ggml_init, ggml_new_tensor, etc.)
    //   ggml/src/libggml.so      — ggml backend registry (ggml_backend_load_all, etc.)
    //
    // If unset (or empty): Privacy Filter FFI is compiled out (cfg flag absent)
    // and gate3 uses the pre-filter sensitivity-based block. Acceptable for
    // debug and test builds.
    //
    // Release gate (items.id=618): a build whose cargo PROFILE is "release"
    // (cargo build --release, cargo tauri build, any profile inheriting
    // release) PANICS when PRIVACY_FILTER_LIB_DIR is unset, so a release cannot
    // ship with the Privacy Filter silently absent. The explicit opt-out is
    // QR_ALLOW_RELEASE_WITHOUT_PRIVACY_FILTER=1 (exact value): it builds with a
    // loud warning and the app reports the privacy check as unavailable. Never
    // use the opt-out for a shipped artifact. The decision is
    // build_gate::release_gate (unit-tested in tests/build_gate.rs).
    //
    // Override library name (default "pf") via PRIVACY_FILTER_LIB_NAME if your
    // cmake build produces a differently-named output (e.g. "privacy_filter").
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=build_gate.rs");
    println!("cargo:rerun-if-changed=cef_stage.rs");
    println!("cargo:rerun-if-changed=cef_pin.rs");
    println!("cargo:rerun-if-env-changed=PRIVACY_FILTER_LIB_DIR");
    println!("cargo:rerun-if-env-changed=PRIVACY_FILTER_LIB_NAME");
    println!("cargo:rerun-if-env-changed=QR_ALLOW_RELEASE_WITHOUT_PRIVACY_FILTER");
    println!("cargo:rustc-check-cfg=cfg(privacy_filter_available)");

    // bundle.resources entries whose source files are not there.
    let mut absent_resources: Vec<&str> = Vec::new();

    // cargo sets PROFILE for the target profile: "release", or "debug" for
    // every profile that inherits dev (dev, test, cargo tauri dev/--debug).
    let profile = std::env::var("PROFILE").ok();
    let release = build_gate::is_release_profile(profile.as_deref());
    let lib_dir_env = std::env::var("PRIVACY_FILTER_LIB_DIR").ok();
    let gate = build_gate::release_gate(
        profile.as_deref(),
        lib_dir_env.as_deref(),
        std::env::var("QR_ALLOW_RELEASE_WITHOUT_PRIVACY_FILTER")
            .ok()
            .as_deref(),
    );
    if gate == build_gate::Gate::ReleaseBlocked {
        panic!("{}", build_gate::blocked_message());
    }

    // An empty value counts as unset (release_gate agrees): it would
    // otherwise take this branch with lib_dir "" and fail confusingly at link.
    if let Some(lib_dir) = lib_dir_env.filter(|d| !d.is_empty()) {
        let lib_name = std::env::var("PRIVACY_FILTER_LIB_NAME").unwrap_or_else(|_| "pf".to_owned());

        println!("cargo:rustc-cfg=privacy_filter_available");
        println!("cargo:rustc-link-search=native={lib_dir}");
        println!("cargo:rustc-link-lib=static={lib_name}");
        // ggml libs live in ggml/src/ under the build root.
        // ggml-base: ggml_init, ggml_new_tensor, ggml_get_name, etc.
        // ggml:      ggml_backend_load_all, ggml_backend_dev_count, etc.
        println!("cargo:rustc-link-search=native={lib_dir}/ggml/src");
        println!("cargo:rustc-link-lib=dylib=ggml-base");
        println!("cargo:rustc-link-lib=dylib=ggml");

        // C++ standard library — required by the C++ runtime inside libpf.
        // Use CARGO_CFG_TARGET_OS (target, not host) to emit the right lib name.
        let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
        match target_os.as_str() {
            "linux" => println!("cargo:rustc-link-lib=stdc++"),
            "macos" => println!("cargo:rustc-link-lib=c++"),
            _ => {} // Windows: MSVC links C++ runtime automatically
        }

        // ggml's backend loader (ggml_backend_load_all, invoked internally by
        // pf_load) dynamically loads CPU-ISA-dispatched backend plugins —
        // bin/libggml-cpu-{zen4,alderlake,sandybridge,...}.so, ~14 variants,
        // scored and picked at runtime — from a directory it's told about via
        // pf_set_backend_dir() (privacy_filter.rs calls this with a path
        // resolved from Tauri's resource dir at startup; see main.rs setup()).
        // Stage those variant files, plus the ggml-base/ggml runtime libs,
        // into resources/ggml-backends/ so tauri.conf.json's bundle.resources
        // entry ships them with the packaged app.
        let backend_bin_dir = format!("{lib_dir}/bin");
        let dest_dir = std::path::Path::new(&std::env::var("CARGO_MANIFEST_DIR").unwrap())
            .join("resources/ggml-backends");
        std::fs::create_dir_all(&dest_dir).expect("failed to create resources/ggml-backends");

        // Everything this build puts there; anything else in dest_dir is not
        // ours (items.id=998).
        let mut staged: std::collections::BTreeSet<std::ffi::OsString> = Default::default();
        // Rebuilding privacy-filter.cpp must rerun this script, or the old
        // copies stay staged and the checks below do not run again. The
        // directory covers a variant being added or removed.
        println!("cargo:rerun-if-changed={backend_bin_dir}");
        println!("cargo:rerun-if-changed={lib_dir}/lib{lib_name}.a");

        let mut cpu_variants = 0usize;
        if let Ok(entries) = std::fs::read_dir(&backend_bin_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                let is_backend_so = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("libggml-cpu-") && n.ends_with(".so"));
                if is_backend_so {
                    let name = entry.file_name();
                    stage_library(&path, &dest_dir.join(&name));
                    staged.insert(name);
                    cpu_variants += 1;
                }
            }
        }
        // items.id=998: none at all stops a release; a partial set is the
        // package check's to notice.
        if build_gate::cpu_variants_block_build(release, cpu_variants) {
            panic!("{}", build_gate::no_cpu_variants_message(&backend_bin_dir));
        }
        if cpu_variants == 0 {
            println!(
                "cargo:warning={}",
                build_gate::no_cpu_variants_message(&backend_bin_dir)
            );
        }

        // Compile-time fallback for debug contexts with no Tauri
        // AppHandle/resource dir (`cargo test`, `cargo run --example`).
        // privacy_filter.rs uses it only when set_backend_dir() was never
        // called. Debug and test builds only (items.id=998).
        if let Some(line) = build_gate::dev_backend_dir_env(release, &backend_bin_dir) {
            println!("{line}");
        }

        // -- ggml-base/ggml runtime dylib discovery (separate problem from the
        // CPU-ISA dlopen() dispatch above) --
        //
        // The `dylib=ggml-base` / `dylib=ggml` links above (lines ~52-53) make
        // libggml-base.so.0 / libggml.so.0 *link-time* dependencies (DT_NEEDED
        // entries) of the quietrabbit binary itself. Unlike the CPU variants —
        // which ggml dlopen()s at its own discretion from a directory we pass
        // it explicitly at runtime via pf_set_backend_dir() — these two are
        // resolved by the dynamic linker (ld.so) before main() ever runs, and
        // ld.so has no way to ask the process where to look: it only checks
        // DT_RPATH/DT_RUNPATH baked into the binary, LD_LIBRARY_PATH, and the
        // system default paths (/etc/ld.so.cache, /usr/lib, ...). None of
        // those resolve for a packaged app with no launcher-set env var —
        // the binary fails to start at all, not just Privacy Filter.
        //
        // Fix: bake an RPATH at link time (ld.so does the $ORIGIN
        // substitution at load time, so no shell/build-time expansion here).
        // Stage the two libs into the same resources/ggml-backends/ dir as
        // the CPU variants (already wired into tauri.conf.json's
        // bundle.resources and app.path().resource_dir()/set_backend_dir()),
        // and point RPATH at it two ways:
        //
        //  1. $ORIGIN/../lib/<productName>/ggml-backends — for the installed/
        //     packaged binary. Verified against tauri-bundler (v2.9.0) source:
        //     debian.rs's generate_data() (reused as-is by appimage.rs) and
        //     rpm.rs independently both install the binary at usr/bin/<name>
        //     and bundle.resources at usr/lib/<productName>/ — i.e. the same
        //     fixed ../lib/<productName> offset from the executable's own
        //     directory on all three Linux bundle targets. This is also
        //     exactly the relative path tauri's own resource_dir() computes
        //     at runtime (crates/tauri-utils/src/platform.rs), which is what
        //     main.rs's setup() hook already relies on for set_backend_dir().
        //     productName is read from tauri.conf.json below (falling back to
        //     CARGO_PKG_NAME) rather than hardcoded, matching how
        //     tauri-codegen resolves PackageInfo.name.
        //  2. The absolute PRIVACY_FILTER_LIB_DIR/ggml/src path — for
        //     `cargo test` / `cargo build` and running the raw target/debug
        //     binary directly, none of which go through tauri-cli's
        //     resource-staging step that makes path (1) resolve in dev.
        //     Same "bake the dev machine's absolute build path" precedent as
        //     PRIVACY_FILTER_BACKEND_DIR_DEV above, just at the ELF rpath
        //     layer instead of the ggml_backend_load_all_from_path layer.
        //     Debug and test profiles ONLY (items.id=618): a release binary
        //     carries entry (1) alone, so it never resolves the ggml libs
        //     from the build machine's directory
        //     (build_gate::rpath_link_arg).
        let ggml_src_dir = format!("{lib_dir}/ggml/src");
        for soname in ["libggml-base.so.0", "libggml.so.0"] {
            let src = std::path::Path::new(&ggml_src_dir).join(soname);
            stage_library(&src, &dest_dir.join(soname));
            staged.insert(soname.into());
        }

        // items.id=998: the whole directory is bundled, so a release build
        // takes only what it just staged.
        let unexpected = build_gate::unexpected_entries(&dest_dir, &staged)
            .unwrap_or_else(|e| panic!("failed to read {dest_dir:?}: {e}"));
        if !unexpected.is_empty() {
            let message = build_gate::unexpected_message(&dest_dir, &unexpected);
            if release {
                panic!("{message}");
            }
            println!("cargo:warning={message}");
        }

        // items.id=998: no shipped ggml library may search a build-machine
        // directory or the current one. Checked, never rewritten, on what was
        // staged. Debug builds take any search path.
        if release && target_os == "linux" {
            let libraries: Vec<_> = staged.iter().map(|name| dest_dir.join(name)).collect();
            if let Err(problem) =
                build_gate::check_runpaths(std::ffi::OsStr::new("readelf"), &libraries)
            {
                panic!("{}", build_gate::runpath_blocked_message(&problem));
            }
        }

        if target_os == "linux" {
            let product_name = product_name();

            // Plain rustc-link-arg (not the -bins-only variant): the
            // regression test at tests/privacy_filter_backend_dir.rs links
            // its own separate test binary under target/debug/deps/, which
            // rustc-link-arg-bins does NOT cover (it's scoped to [[bin]]/
            // main.rs targets only) — per the Cargo book, plain
            // rustc-link-arg applies to bins, cdylib, examples, tests, and
            // benches alike, which is what both the packaged app binary and
            // `cargo test` need here.
            println!(
                "{}",
                build_gate::rpath_link_arg(release, &product_name, &ggml_src_dir)
            );
        }
    } else {
        if gate == build_gate::Gate::ReleaseOptOut {
            println!("{}", build_gate::opt_out_warning());
        }
        println!(
            "cargo:warning=PRIVACY_FILTER_LIB_DIR not set — \
             Privacy Filter FFI disabled. Gate3 will use pre-filter \
             sensitivity block. Set this variable for production builds."
        );

        // resources/ggml-backends/ is only staged above, inside the
        // PRIVACY_FILTER_LIB_DIR branch. Without it, tauri_build::build()'s
        // resource-glob validation panics on tauri.conf.json's
        // "resources/ggml-backends/*" entry (path doesn't exist) — on a
        // fresh checkout, in CI, or on any machine without Privacy Filter
        // built locally. The entry is removed through TAURI_CONFIG below.
        absent_resources.push("resources/ggml-backends/*");
    }

    if let Some(resource) = bundled_ollama(release) {
        absent_resources.push(resource);
    }
    if let Some(resource) = bundled_cef(release) {
        absent_resources.push(resource);
    }

    // TAURI_CONFIG is tauri-build's own supported config override: it's parsed
    // and RFC 7386 merge-patched into the config before resources are globbed
    // (tauri-build 2.6.2 lib.rs:487-489), and a null value there removes the
    // key entirely (json-patch 3.0.1 lib.rs:661-678). Must be
    // std::env::set_var, not cargo:rustc-env= — this needs to affect
    // tauri_build::build() in this same process, not the compiled binary. Set
    // once, with every absent entry: a second set would drop the first.
    if !absent_resources.is_empty() {
        let existing = std::env::var("TAURI_CONFIG").ok();
        let config = build_gate::config_without_resources(existing.as_deref(), &absent_resources)
            .unwrap_or_else(|e| panic!("TAURI_CONFIG is not valid JSON: {e}"));
        std::env::set_var("TAURI_CONFIG", config);
    }

    run_tauri_build();
}

/// tauri-build, with QR's own manifest on Windows (build_gate::embeds_own_manifest).
fn run_tauri_build() {
    let mut windows = tauri_build::WindowsAttributes::new();
    if build_gate::embeds_own_manifest(
        &std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default(),
        &std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default(),
    ) {
        windows = tauri_build::WindowsAttributes::new_without_app_manifest();
        let manifest = std::path::Path::new(&std::env::var("CARGO_MANIFEST_DIR").unwrap())
            .join("windows-app-manifest.xml");
        println!("cargo:rerun-if-changed={}", manifest.display());
        for line in build_gate::windows_manifest_link_lines(&manifest.display().to_string()) {
            println!("{line}");
        }
    }
    // What tauri_build::build() does, with these attributes.
    if let Err(error) =
        tauri_build::try_build(tauri_build::Attributes::new().windows_attributes(windows))
    {
        println!("{error:#}");
        std::process::exit(1);
    }
}

/// SQLCipher and, in a static build, OpenSSL (items.id=1001, decisions.id=983).
/// The decisions are build_gate::sqlcipher_gate and its neighbours. The linking
/// itself is done by libsqlite3-sys and openssl-sys, which read the same
/// variables; this script checks them, and in a static build hides the
/// archives' symbols.
fn link_sqlcipher() {
    use build_gate::SqlcipherGate;

    for name in [
        "SQLCIPHER_STATIC",
        "SQLCIPHER_LIB_DIR",
        "SQLCIPHER_INCLUDE_DIR",
        "OPENSSL_DIR",
        "OPENSSL_STATIC",
        "SQLCIPHER_NO_PKG_CONFIG",
        "MACOSX_DEPLOYMENT_TARGET",
        build_gate::SYSTEM_SQLCIPHER_OPT_OUT,
    ] {
        println!("cargo:rerun-if-env-changed={name}");
    }
    let var = |name: &str| std::env::var(name).ok();
    let static_env = var("SQLCIPHER_STATIC");
    let target_os = var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    match build_gate::sqlcipher_gate(
        &target_os,
        var("PROFILE").as_deref(),
        static_env.as_deref(),
        var(build_gate::SYSTEM_SQLCIPHER_OPT_OUT).as_deref(),
    ) {
        SqlcipherGate::ReleaseBlocked => panic!("{}", build_gate::sqlcipher_blocked_message()),
        SqlcipherGate::WindowsNeedsStatic => {
            panic!("{}", build_gate::windows_sqlcipher_blocked_message())
        }
        SqlcipherGate::MacosNeedsStatic => {
            panic!("{}", build_gate::macos_sqlcipher_blocked_message())
        }
        SqlcipherGate::UnsupportedTarget => {
            panic!("{}", build_gate::unsupported_target_message(&target_os))
        }
        SqlcipherGate::BadStaticValue => panic!(
            "{}",
            build_gate::sqlcipher_static_value_message(&static_env.unwrap_or_default())
        ),
        SqlcipherGate::Static => {
            let lib_dir = var("SQLCIPHER_LIB_DIR");
            let include_dir = var("SQLCIPHER_INCLUDE_DIR");
            let openssl_dir = var("OPENSSL_DIR");
            let openssl_static = var("OPENSSL_STATIC");
            let no_pkg_config = var("SQLCIPHER_NO_PKG_CONFIG");
            let env = build_gate::StaticSqlcipherEnv {
                lib_dir: lib_dir.as_deref(),
                include_dir: include_dir.as_deref(),
                openssl_dir: openssl_dir.as_deref(),
                openssl_static: openssl_static.as_deref(),
                no_pkg_config: no_pkg_config.as_deref(),
            };
            let windows = target_os == "windows";
            let problems = if windows {
                build_gate::windows_static_sqlcipher_problems(env)
            } else if target_os == "macos" {
                let mut problems = build_gate::macos_static_sqlcipher_problems(env);
                problems.extend(build_gate::macos_deployment_target_problem(
                    var("MACOSX_DEPLOYMENT_TARGET").as_deref(),
                ));
                problems
            } else {
                build_gate::static_sqlcipher_problems(env)
            };
            if !problems.is_empty() {
                panic!("{}", build_gate::static_sqlcipher_message(&problems));
            }
            // No pkg-config probe here: libsqlite3-sys finds the prefix itself.
            if windows {
                if let Some(dir) = lib_dir {
                    println!("cargo:rerun-if-changed={dir}/sqlcipher.lib");
                }
                let openssl_dir = openssl_dir.unwrap_or_default();
                println!("cargo:rerun-if-changed={openssl_dir}/lib/libcrypto.lib");
                for line in build_gate::windows_crypto_link_lines(&openssl_dir) {
                    println!("{line}");
                }
            } else {
                // A rebuilt archive, or a shared library appearing beside it.
                if let Some(dir) = lib_dir {
                    println!("cargo:rerun-if-changed={dir}");
                    println!("cargo:rerun-if-changed={dir}/libsqlcipher.a");
                }
                if target_os == "macos" {
                    for line in build_gate::macos_crypto_link_lines(
                        openssl_dir.as_deref().unwrap_or_default(),
                    ) {
                        println!("{line}");
                    }
                    // A prefix rebuilt in place must rerun this script.
                    let openssl = openssl_dir.as_deref().unwrap_or_default();
                    for archive in ["libcrypto.a", "libssl.a"] {
                        println!("cargo:rerun-if-changed={openssl}/lib/{archive}");
                    }
                }
                // Whether a macOS binary exports or imports an archive symbol is
                // measured with scripts/release/check_macos_linkage.py
                // (items.id=700).
                let manifest_dir = var("CARGO_MANIFEST_DIR").unwrap_or_default();
                if let Some(line) = build_gate::symbol_hiding_link_arg(&target_os, &manifest_dir) {
                    println!("cargo:rerun-if-changed={}", build_gate::MACOS_EXPORT_LIST);
                    println!("{line}");
                }
            }
        }
        gate @ (SqlcipherGate::System | SqlcipherGate::SystemReleaseOptOut) => {
            if gate == SqlcipherGate::SystemReleaseOptOut {
                println!("{}", build_gate::sqlcipher_opt_out_warning());
            }
            // Verify libsqlcipher is installed and discoverable before the build
            // proceeds. Minimum version 3.0 required for hex-key PRAGMA syntax
            // used by all QR openers.
            pkg_config::Config::new()
                .atleast_version("3.0")
                .probe("sqlcipher")
                .expect(
                    "libsqlcipher not found. Install the development package:\n  \
                     Arch/Garuda: sudo pacman -S sqlcipher\n  \
                     Debian/Ubuntu: sudo apt install libsqlcipher-dev\n  \
                     Then retry the build.",
                );
        }
    }
}

/// Stages one ggml library and has cargo rerun this script when its source
/// changes.
fn stage_library(src: &std::path::Path, dest: &std::path::Path) {
    println!("cargo:rerun-if-changed={}", src.display());
    build_gate::stage_if_changed(src, dest)
        .unwrap_or_else(|e| panic!("failed to stage {src:?} to {dest:?}: {e}"));
}

/// productName from tauri.conf.json, falling back to the package name, as
/// tauri-codegen resolves PackageInfo.name. It names usr/lib/<productName>/.
fn product_name() -> String {
    let conf_path =
        std::path::Path::new(&std::env::var("CARGO_MANIFEST_DIR").unwrap()).join("tauri.conf.json");
    let conf_text = std::fs::read_to_string(&conf_path)
        .unwrap_or_else(|e| panic!("failed to read {conf_path:?}: {e}"));
    let conf: serde_json::Value = serde_json::from_str(&conf_text)
        .unwrap_or_else(|e| panic!("failed to parse {conf_path:?}: {e}"));
    conf.get("productName")
        .and_then(|v| v.as_str())
        .map(str::to_owned)
        .unwrap_or_else(|| std::env::var("CARGO_PKG_NAME").unwrap())
}

/// CEF in the Linux packages (items.id=996, decisions.id=981). The binary
/// NEEDs libcef.so, so every Linux build gets the rpath to
/// <resource_dir>/cef/, with or without the Privacy Filter. A release build
/// stages the stripped runtime into resources/cef/ and fails if it cannot; a
/// debug build ships none (it runs from cargo's own copy, which cargo puts on
/// LD_LIBRARY_PATH). Returns the bundle.resources entry to drop. Other targets
/// have no such entry: it is in tauri.linux.conf.json.
fn bundled_cef(release: bool) -> Option<&'static str> {
    if std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default() != "linux" {
        return None;
    }
    println!("{}", build_gate::cef_rpath_link_arg(&product_name()));
    if !release {
        return Some(cef_stage::RESOURCE_ENTRY);
    }

    // The directory cef-dll-sys linked against.
    let cef_dir = std::env::var("DEP_CEF_DLL_WRAPPER_CEF_DIR")
        .expect("set by cargo from cef-dll-sys, a direct dependency");
    println!("cargo:rerun-if-changed={cef_dir}");
    let resources =
        std::path::Path::new(&std::env::var("CARGO_MANIFEST_DIR").unwrap()).join("resources");
    if let Err(problem) = cef_stage::stage(
        std::path::Path::new(&cef_dir),
        &resources,
        std::ffi::OsStr::new("strip"),
    ) {
        panic!("{}", build_gate::cef_blocked_message(&problem));
    }
    None
}

/// items.id=1037 (Duet audit M-11): with QR_REQUIRE_PINNED_CEF=1 (CI and the
/// release workflow), the pin must be for this build's target, and the CEF folder
/// cef-dll-sys linked against must be one scripts/cef/fetch_cef.py checked against the pinned SHA-256 and unpacked
/// under CEF_PATH. A folder cef-dll-sys downloaded itself (checked only against
/// the CDN's own SHA-1 index) has no such marker and stops the build. Off by
/// default, so a developer build still works without the script.
fn require_pinned_cef() {
    println!("cargo:rerun-if-env-changed={}", cef_pin::REQUIRE_ENV);
    println!("cargo:rerun-if-env-changed=CEF_PATH");
    if std::env::var(cef_pin::REQUIRE_ENV).as_deref() != Ok("1") {
        return;
    }
    let manifest = std::path::PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let target = std::env::var("TARGET").expect("set by cargo");
    let checked = cef_pin::pin_file(&target)
        .and_then(|file| {
            let pin_path = manifest.join(file);
            println!("cargo:rerun-if-changed={}", pin_path.display());
            std::fs::read_to_string(&pin_path)
                .map_err(|e| format!("cannot read {}: {e}", pin_path.display()))
        })
        .and_then(|text| cef_pin::parse_pin(&text))
        .and_then(|pin| {
            cef_pin::check_target(&pin, &target)?;
            // Read after the target: a target without a pin needs no folder.
            let cef_dir = std::env::var("DEP_CEF_DLL_WRAPPER_CEF_DIR")
                .expect("set by cargo from cef-dll-sys, a direct dependency");
            cef_pin::check_cef_dir(&pin, std::path::Path::new(&cef_dir))
        });
    if let Err(problem) = checked {
        panic!("{}", cef_pin::blocked_message(&problem));
    }
}

/// The bundled Ollama (items.id=984, decisions.id=977). scripts/ollama/
/// stage_ollama.py fills resources/ollama/; tauri-build copies it into the
/// cargo output directory, which is the resource directory of a dev build.
/// Returns the bundle.resources entry to drop when there is nothing usable.
fn bundled_ollama(release: bool) -> Option<&'static str> {
    use std::path::Path;

    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").expect("set by cargo");
    let manifest_dir = Path::new(&manifest_dir);
    let pin_path = manifest_dir.join("../scripts/ollama/pin.json");
    println!("cargo:rerun-if-changed={}", pin_path.display());
    // The whole resources/ directory, which always exists: watching the stage
    // stamp itself would rebuild on every run while it is absent.
    let resources = manifest_dir.join("resources");
    std::fs::create_dir_all(&resources).expect("failed to create resources/");
    println!("cargo:rerun-if-changed={}", resources.display());

    // Copies that could not be removed stay where tauri-build would copy the
    // resources, so tauri-build is told to copy none.
    let left_behind = remove_old_ollama_copies(release);

    let pin = std::fs::read_to_string(&pin_path)
        .unwrap_or_else(|e| panic!("failed to read {pin_path:?}: {e}"));
    let staged = resources.join("ollama");
    let stamp = std::fs::read_to_string(staged.join("qr-stage.json")).ok();
    let platform = build_gate::ollama_platform(
        &std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default(),
        &std::env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default(),
    );
    let files_present = platform.is_some_and(|p| {
        build_gate::ollama_required_files(p)
            .iter()
            .all(|f| staged.join(f).is_file())
    });

    let Some(problem) =
        build_gate::ollama_stage_problem(&pin, stamp.as_deref(), platform, files_present)
    else {
        return left_behind.then_some("resources/ollama/");
    };
    if build_gate::ollama_blocks_build(release, Some(&problem)) {
        panic!("{}", build_gate::ollama_blocked_message(&problem));
    }
    println!("{}", build_gate::ollama_warning(&problem));
    Some("resources/ollama/")
}

/// Removes what earlier builds left in the cargo output directory, before
/// tauri-build copies the resources there
/// (build_gate::remove_old_ollama_copies). Says whether a copy is still there,
/// which only a Windows debug build allows; any other build fails.
fn remove_old_ollama_copies(release: bool) -> bool {
    let out_dir = std::env::var("OUT_DIR").expect("set by cargo");
    // target/<profile>/build/<package>-<hash>/out, as tauri-build derives it.
    let Some(profile_dir) = std::path::Path::new(&out_dir).ancestors().nth(3) else {
        return false;
    };
    let problems = build_gate::remove_old_ollama_copies(
        profile_dir,
        &std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default(),
    );
    if problems.is_empty() {
        return false;
    }
    // cfg!(windows) is the build host, whose file locks these are.
    if build_gate::old_ollama_copy_is_fatal(cfg!(windows), release) {
        panic!("{}", problems.join("\n"));
    }
    for problem in &problems {
        println!("{}", build_gate::old_ollama_copy_warning(problem));
    }
    // A path that never exists makes cargo run this script again next build.
    println!(
        "cargo:rerun-if-changed={}",
        profile_dir.join("qr-ollama-left-behind").display()
    );
    true
}
