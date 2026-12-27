// src-tauri/tests/build_gate.rs
//
// items.id=618: the release gate and rpath decisions build.rs makes, run as
// plain unit tests. build.rs itself has no test target, so the decisions live
// in build_gate.rs, which build.rs includes with `mod` and this file with
// `#[path]`. What build.rs does with the answers (panic, warning, link arg)
// is checked by the manual matrix in the item's handoff, not here.

#[path = "../build_gate.rs"]
mod build_gate;

use build_gate::{
    blocked_message, cef_blocked_message, cef_rpath_link_arg, config_without_resources,
    dev_backend_dir_env, is_release_profile, ollama_blocked_message, ollama_blocks_build,
    ollama_platform, ollama_required_files, ollama_stage_problem, ollama_warning, opt_out_warning,
    release_gate, rpath_link_arg, Gate,
};
use build_gate::{
    check_runpaths, readelf_command, runpath_blocked_message, runpath_problems, stage_if_changed,
    unexpected_entries, unexpected_message, PF_CMAKE_COMMANDS,
};
use build_gate::{cpu_variants_block_build, no_cpu_variants_message};
use build_gate::{
    embeds_own_manifest, exclude_libs_link_arg, macos_crypto_link_lines,
    macos_deployment_target_problem, macos_sqlcipher_blocked_message,
    macos_static_sqlcipher_problems, sqlcipher_blocked_message, sqlcipher_gate,
    sqlcipher_opt_out_warning, sqlcipher_static_value_message, static_sqlcipher_message,
    static_sqlcipher_problems, unsupported_target_message, windows_crypto_link_lines,
    windows_manifest_link_lines, windows_sqlcipher_blocked_message,
    windows_static_sqlcipher_problems, SqlcipherGate, StaticSqlcipherEnv, MACOS_MIN_VERSION,
    SYSTEM_SQLCIPHER_OPT_OUT,
};
use build_gate::{no_pane_host_message, require_pane_host};
use build_gate::{old_ollama_copy_is_fatal, old_ollama_copy_warning, remove_old_ollama_copies};
use build_gate::{symbol_hiding_link_arg, MACOS_EXPORT_LIST};
use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

const LIB: Option<&str> = Some("/opt/privacy-filter.cpp/build/release-portable");

#[test]
fn lib_dir_set_is_live_in_every_profile() {
    for profile in [Some("release"), Some("debug"), None] {
        for opt_out in [None, Some("1"), Some("0")] {
            assert_eq!(release_gate(profile, LIB, opt_out), Gate::Live);
        }
    }
}

#[test]
fn debug_without_the_filter_only_warns() {
    for lib in [None, Some("")] {
        for opt_out in [None, Some("1")] {
            assert_eq!(
                release_gate(Some("debug"), lib, opt_out),
                Gate::DebugWithoutPrivacyFilter
            );
        }
    }
}

#[test]
fn unset_profile_is_not_a_release() {
    assert_eq!(
        release_gate(None, None, None),
        Gate::DebugWithoutPrivacyFilter
    );
    assert!(!is_release_profile(None));
    assert!(!is_release_profile(Some("debug")));
    assert!(is_release_profile(Some("release")));
}

#[test]
fn release_without_the_filter_is_blocked() {
    assert_eq!(
        release_gate(Some("release"), None, None),
        Gate::ReleaseBlocked
    );
}

#[test]
fn an_empty_lib_dir_counts_as_unset() {
    assert_eq!(
        release_gate(Some("release"), Some(""), None),
        Gate::ReleaseBlocked
    );
    assert_eq!(
        release_gate(Some("release"), Some(""), Some("1")),
        Gate::ReleaseOptOut
    );
}

#[test]
fn only_the_exact_string_1_opts_out() {
    assert_eq!(
        release_gate(Some("release"), None, Some("1")),
        Gate::ReleaseOptOut
    );
    for other in ["0", "true", "yes", "", " 1", "1 ", "11"] {
        assert_eq!(
            release_gate(Some("release"), None, Some(other)),
            Gate::ReleaseBlocked,
            "opt-out value {other:?} must not opt out"
        );
    }
}

#[test]
fn release_rpath_is_only_the_installed_relative_path() {
    let arg = rpath_link_arg(true, "Quiet Rabbit", "/home/dev/pf/ggml/src");
    assert_eq!(
        arg,
        "cargo:rustc-link-arg=-Wl,-rpath,$ORIGIN/../lib/Quiet Rabbit/ggml-backends"
    );
    assert!(!arg.contains("/home/dev"));
    // No second, colon-joined rpath entry after the "cargo:" prefix.
    assert!(!arg["cargo:".len()..].contains(':'), "{arg}");
}

#[test]
fn debug_rpath_keeps_the_absolute_build_path() {
    let arg = rpath_link_arg(false, "Quiet Rabbit", "/home/dev/pf/ggml/src");
    assert_eq!(
        arg,
        "cargo:rustc-link-arg=-Wl,-rpath,$ORIGIN/../lib/Quiet Rabbit/ggml-backends:/home/dev/pf/ggml/src"
    );
}

#[test]
fn a_release_build_gets_no_dev_backend_dir() {
    assert_eq!(dev_backend_dir_env(true, "/home/dev/pf/bin"), None);
    assert_eq!(
        dev_backend_dir_env(false, "/home/dev/pf/bin").as_deref(),
        Some("cargo:rustc-env=PRIVACY_FILTER_BACKEND_DIR_DEV=/home/dev/pf/bin")
    );
    // build.rs has no test target: read it, so the setting cannot come back
    // around the function above.
    let build_rs = include_str!("../build.rs");
    assert!(!build_rs.contains("rustc-env=PRIVACY_FILTER_BACKEND_DIR_DEV"));
    assert!(build_rs.contains("build_gate::dev_backend_dir_env(release, &backend_bin_dir)"));
}

#[test]
fn the_cef_rpath_is_only_the_installed_relative_path() {
    let arg = cef_rpath_link_arg("Quiet Rabbit");
    assert_eq!(
        arg,
        "cargo:rustc-link-arg=-Wl,-rpath,$ORIGIN/../lib/Quiet Rabbit/cef"
    );
    assert!(!arg["cargo:".len()..].contains(':'), "{arg}");
    assert!(cef_blocked_message("why").contains("why"));
}

#[test]
fn the_messages_name_what_the_builder_needs() {
    let blocked = blocked_message();
    assert!(blocked.contains("PRIVACY_FILTER_LIB_DIR"));
    assert!(blocked.contains("QR_ALLOW_RELEASE_WITHOUT_PRIVACY_FILTER=1"));
    assert!(blocked.contains("cmake --preset release-portable"));
    assert!(blocked.contains(PF_CMAKE_COMMANDS));
    assert!(blocked.contains("scripts/privacy_filter/pf-set-backend-dir.patch"));
    assert!(opt_out_warning().starts_with("cargo:warning="));
    assert!(opt_out_warning().contains("NO Privacy Filter"));
}

// -- items.id=998: the staged ggml libraries -----------------------------------

/// `readelf -d` output with these lines in its dynamic section.
fn dynamic(lines: &[&str]) -> String {
    format!(
        "\nDynamic section at offset 0xc000 contains 3 entries:\n  Tag        Type  Name/Value\n \
         0x0000000000000001 (NEEDED)             Shared library: [libggml-base.so.0]\n{}\n",
        lines.join("\n")
    )
}

fn runpath_line(value: &str) -> String {
    format!(" 0x000000000000001d (RUNPATH)            Library runpath: [{value}]")
}

#[test]
fn an_origin_relative_or_absent_search_path_is_accepted() {
    assert!(runpath_problems(&dynamic(&[])).is_empty());
    for good in [
        "$ORIGIN",
        "$ORIGIN/sub",
        "$ORIGIN/../lib",
        "$ORIGIN:$ORIGIN/../x y",
    ] {
        let found = runpath_problems(&dynamic(&[&runpath_line(good)]));
        assert!(found.is_empty(), "{good}: {found:?}");
    }
}

#[test]
fn an_empty_search_path_entry_is_refused() {
    // The first is what today's CMake build tree writes.
    for value in [
        "/home/dev/pf/ggml/src:",
        "$ORIGIN:",
        ":$ORIGIN",
        "$ORIGIN::$ORIGIN/x",
        "",
    ] {
        let found = runpath_problems(&dynamic(&[&runpath_line(value)]));
        assert!(
            found.iter().any(|p| p.starts_with("empty RUNPATH entry")),
            "{value:?}: {found:?}"
        );
    }
}

#[test]
fn an_entry_not_under_origin_is_refused() {
    for value in [
        "/home/dev/pf/ggml/src",
        "/usr/lib",
        "lib",
        ".",
        "../lib",
        "$ORIGINAL",
        "${ORIGIN}",
        "$LIB",
        "$ORIGIN:/home/dev",
        "/home/dev:$ORIGIN",
    ] {
        let found = runpath_problems(&dynamic(&[&runpath_line(value)]));
        assert!(
            found.iter().any(|p| p.contains("not under $ORIGIN")),
            "{value:?}: {found:?}"
        );
    }
}

#[test]
fn dt_rpath_is_refused_whatever_it_holds() {
    let line = " 0x000000000000000f (RPATH)              Library rpath: [$ORIGIN]";
    let found = runpath_problems(&dynamic(&[line]));
    assert!(
        found.iter().any(|p| p.starts_with("has DT_RPATH")),
        "{found:?}"
    );
}

#[test]
fn output_that_cannot_be_read_is_a_problem() {
    for output in ["", "There is no dynamic section in this file.\n"] {
        assert!(!runpath_problems(output).is_empty(), "{output:?}");
    }
    let cut = " 0x000000000000001d (RUNPATH)            Library runpath: [/x";
    assert!(!runpath_problems(&dynamic(&[cut])).is_empty());
}

#[test]
fn readelf_runs_untranslated() {
    let command = readelf_command(OsStr::new("readelf"), Path::new("/x/lib.so"));
    let lc_all = command.get_envs().find(|(name, _)| *name == "LC_ALL");
    assert_eq!(lc_all, Some((OsStr::new("LC_ALL"), Some(OsStr::new("C")))));
    let args: Vec<_> = command.get_args().collect();
    assert_eq!(args, ["-d", "/x/lib.so"]);
}

#[test]
fn a_missing_or_failing_readelf_fails_the_check() {
    let libraries = [PathBuf::from("/x/libggml.so.0")];
    let missing = check_runpaths(OsStr::new("/nonexistent/qr-readelf"), &libraries);
    assert!(missing.unwrap_err().contains("could not be run"));
    // `true` and `false` stand in for readelf, so the rest needs a unix (items.id=700).
    if cfg!(not(unix)) {
        return;
    }
    let failing = check_runpaths(OsStr::new("false"), &libraries);
    assert!(failing
        .unwrap_err()
        .contains("readelf failed on /x/libggml.so.0"));
    // Succeeds and says nothing: still not a pass.
    assert!(check_runpaths(OsStr::new("true"), &libraries).is_err());
    assert!(check_runpaths(OsStr::new("true"), &[]).is_err());
}

/// Real libraries through the real readelf, so the parser is held to the
/// format this binutils writes.
#[cfg(target_os = "linux")]
#[test]
fn real_libraries_are_judged_by_their_search_path() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("empty.c");
    std::fs::write(&source, "int qr_marker(void) { return 1; }\n").unwrap();
    let library = |name: &str, args: &[&str]| {
        let out = dir.path().join(name);
        let status = std::process::Command::new("cc")
            .args(["-shared", "-fPIC", "-o"])
            .arg(&out)
            .arg(&source)
            .args(args)
            .status()
            .expect("cc is needed to build the fixtures");
        assert!(status.success(), "cc failed for {name}");
        out
    };
    const NEW: &str = "-Wl,--enable-new-dtags";
    let check = |libs: &[PathBuf]| check_runpaths(OsStr::new("readelf"), libs);

    let origin = library("liborigin.so", &[NEW, "-Wl,-rpath,$ORIGIN"]);
    let none = library("libnone.so", &[]);
    check(&[origin.clone(), none]).unwrap();

    for (name, args, wanted) in [
        (
            "libabs.so",
            [NEW, "-Wl,-rpath,/home/dev/pf"],
            "not under $ORIGIN",
        ),
        (
            "libtrail.so",
            [NEW, "-Wl,-rpath,$ORIGIN:"],
            "empty RUNPATH entry",
        ),
        ("librel.so", [NEW, "-Wl,-rpath,lib"], "not under $ORIGIN"),
        (
            "libold.so",
            ["-Wl,--disable-new-dtags", "-Wl,-rpath,$ORIGIN"],
            "has DT_RPATH",
        ),
    ] {
        // One bad library among good ones is enough, and is named.
        let problem = check(&[origin.clone(), library(name, &args)]).unwrap_err();
        assert!(problem.contains(wanted), "{name}: {problem}");
        assert!(problem.contains(name), "{name}: {problem}");
        assert!(!problem.contains("liborigin.so"), "{problem}");
    }
}

#[test]
fn the_search_path_failure_gives_the_cmake_settings() {
    let message = runpath_blocked_message("libggml.so.0: why");
    assert!(message.contains("libggml.so.0: why"));
    for setting in [
        "cmake --preset release-portable",
        "-DCMAKE_BUILD_WITH_INSTALL_RPATH=ON",
        "'-DCMAKE_INSTALL_RPATH=$ORIGIN'",
        "-DPF_BUILD_TOOLS=OFF",
        "-DPF_BUILD_TESTS=OFF",
        "\"-DCMAKE_C_FLAGS=-ffile-prefix-map=$PWD=.\"",
        "\"-DCMAKE_CXX_FLAGS=-ffile-prefix-map=$PWD=.\"",
        "cmake --build --preset release-portable --clean-first -j",
    ] {
        assert!(message.contains(setting), "{setting}\n{message}");
    }
}

#[test]
fn staging_writes_only_when_the_content_differs() {
    let dir = tempfile::tempdir().unwrap();
    let (src, dest) = (dir.path().join("src.so"), dir.path().join("dest.so"));
    let old = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
    let age = |path: &Path| {
        let file = std::fs::File::options().write(true).open(path).unwrap();
        file.set_modified(old).unwrap();
    };
    let modified = |path: &Path| std::fs::metadata(path).unwrap().modified().unwrap();

    std::fs::write(&src, b"first").unwrap();
    assert!(stage_if_changed(&src, &dest).unwrap(), "absent: written");
    assert_eq!(std::fs::read(&dest).unwrap(), b"first");

    age(&dest);
    assert!(
        !stage_if_changed(&src, &dest).unwrap(),
        "identical: left alone"
    );
    assert_eq!(
        modified(&dest),
        old,
        "an identical file must not be touched"
    );

    // A rebuilt library, at the same size and at another.
    for rebuilt in [&b"later"[..], &b"rebuilt, longer"[..]] {
        std::fs::write(&src, rebuilt).unwrap();
        assert!(stage_if_changed(&src, &dest).unwrap());
        assert_eq!(std::fs::read(&dest).unwrap(), rebuilt);
    }

    assert!(stage_if_changed(&dir.path().join("gone.so"), &dest).is_err());
}

#[test]
fn files_the_build_did_not_stage_are_named_and_kept() {
    let dir = tempfile::tempdir().unwrap();
    let staged: BTreeSet<OsString> = ["libggml.so.0".into()].into();
    std::fs::write(dir.path().join("libggml.so.0"), b"x").unwrap();
    assert!(unexpected_entries(dir.path(), &staged).unwrap().is_empty());

    std::fs::write(dir.path().join("libggml-cpu-old.so"), b"x").unwrap();
    std::fs::write(dir.path().join(".hidden"), b"x").unwrap();
    std::fs::create_dir(dir.path().join("sub")).unwrap();
    let found = unexpected_entries(dir.path(), &staged).unwrap();
    assert_eq!(found, [".hidden", "libggml-cpu-old.so", "sub"]);
    for name in &found {
        assert!(dir.path().join(name).exists(), "{name} was removed");
    }
    let message = unexpected_message(dir.path(), &found);
    assert!(message.contains("libggml-cpu-old.so"), "{message}");
}

#[test]
fn a_release_with_no_cpu_variant_is_blocked() {
    assert!(cpu_variants_block_build(true, 0));
    // A partial set is not the build's to judge (the package check lists all).
    for some in [1, 13, 14, 15] {
        assert!(!cpu_variants_block_build(true, some), "{some}");
    }
    for any in [0, 1, 14] {
        assert!(!cpu_variants_block_build(false, any), "debug, {any}");
    }
    let message = no_cpu_variants_message("/home/dev/pf/bin");
    assert!(message.contains("/home/dev/pf/bin"), "{message}");
    assert!(message.contains("GGML_CPU_ALL_VARIANTS"), "{message}");
}

/// build.rs has no test target and CI never links the library: read it.
#[test]
fn build_rs_stages_and_checks_through_these_functions() {
    let build_rs: String = include_str!("../build.rs")
        .lines()
        .filter(|l| !l.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n");
    let flat: String = build_rs.split_whitespace().collect();
    assert!(flat.contains("build_gate::stage_if_changed(src,dest)"));
    assert!(
        !flat.contains("fs::copy("),
        "a copy around stage_if_changed"
    );
    assert!(
        !flat.contains("dest.exists()"),
        "the copy-if-absent rule is back"
    );
    assert!(flat.contains("if!unexpected.is_empty(){"));
    assert!(flat.contains("ifrelease{panic!(\"{message}\");}"));
    assert!(flat.contains(
        "ifrelease&&target_os==\"linux\"{letlibraries:Vec<_>=\
         staged.iter().map(|name|dest_dir.join(name)).collect();"
    ));
    for part in [
        "build_gate::check_runpaths(std::ffi::OsStr::new(\"readelf\"),&libraries)",
        "panic!(\"{}\",build_gate::runpath_blocked_message(&problem));",
    ] {
        assert!(flat.contains(part), "{part}");
    }
    for watched in [
        "cargo:rerun-if-changed={backend_bin_dir}",
        "cargo:rerun-if-changed={lib_dir}/lib{lib_name}.a",
        "println!(\"cargo:rerun-if-changed={}\", src.display());",
    ] {
        assert!(build_rs.contains(watched), "{watched}");
    }
    // The variant count is what was staged, and none stops a release, before
    // anything else is staged or checked.
    assert!(flat.contains("letmutcpu_variants=0usize;"));
    assert_eq!(flat.matches("cpu_variants+=1;").count(), 1);
    assert!(flat.contains("staged.insert(name);cpu_variants+=1;"));
    let gate = "ifbuild_gate::cpu_variants_block_build(release,cpu_variants){panic!(\
                \"{}\",build_gate::no_cpu_variants_message(&backend_bin_dir));}";
    assert!(flat.contains(gate), "the zero-variant gate");
    assert!(flat.find(gate) < flat.find("build_gate::unexpected_entries("));
    // Every library goes in through stage_library, which watches its source.
    assert_eq!(flat.matches("stage_library(&").count(), 2);
}

/// The pins name the patch by content, and the patch still adds the one symbol
/// the app needs and upstream lacks. The rule file shows the commands the build
/// errors print.
#[test]
fn the_pinned_privacy_filter_source_matches_what_the_build_asks_for() {
    use sha2::{Digest, Sha256};

    let pins: serde_json::Value =
        serde_json::from_str(include_str!("../../scripts/privacy_filter/pins.json")).unwrap();
    let patch = include_str!("../../scripts/privacy_filter/pf-set-backend-dir.patch");
    assert_eq!(pins["patch"]["file"], "pf-set-backend-dir.patch");
    let digest: String = Sha256::digest(patch.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    assert_eq!(pins["patch"]["sha256"], digest.as_str());
    for commit in ["privacy_filter_cpp", "ggml"] {
        let hash = pins[commit]["commit"].as_str().unwrap();
        assert_eq!(hash.len(), 40, "{commit}: a full commit hash");
        assert!(hash.bytes().all(|b| b.is_ascii_hexdigit()), "{commit}");
    }
    let touched: Vec<&str> = patch
        .lines()
        .filter_map(|l| l.strip_prefix("+++ b/"))
        .collect();
    assert_eq!(
        touched,
        [
            "include/pf.h",
            "src/backend.cpp",
            "src/backend.h",
            "src/pf.cpp"
        ]
    );
    assert!(patch.contains("\n+void pf_set_backend_dir(const char * dir_path);"));

    let rule = include_str!("../../.claude/rules/privacy-filter-build.md");
    let squeeze = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(squeeze(rule).contains(&squeeze(PF_CMAKE_COMMANDS)));
}

/// The release job's script (items.id=1000) is the third place the build
/// commands are written; it must run these ones.
#[test]
fn the_release_script_builds_privacy_filter_with_the_same_commands() {
    let script = include_str!("../../scripts/release/build_privacy_filter.sh");
    // Comment lines do not count: the commands have to be run.
    let code: String = script
        .lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .collect::<Vec<_>>()
        .join("\n");
    let squeeze = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(squeeze(&code).contains(&squeeze(PF_CMAKE_COMMANDS)));
}

// -- items.id=984: the bundled Ollama ------------------------------------------

const PIN: &str = include_str!("../../scripts/ollama/pin.json");

fn stamp_for(platform: &str) -> serde_json::Value {
    let pin: serde_json::Value = serde_json::from_str(PIN).unwrap();
    serde_json::json!({
        "version": pin["version"],
        "platform": platform,
        "asset": pin["platforms"][platform]["asset"],
        "sha256": pin["platforms"][platform]["sha256"],
    })
}

#[test]
fn every_supported_target_has_a_complete_pin_entry() {
    let pin: serde_json::Value = serde_json::from_str(PIN).unwrap();
    let version = pin["version"].as_str().unwrap();
    assert!(pin["base_url"].as_str().unwrap().ends_with(version));
    for (os, arch) in [
        ("linux", "x86_64"),
        ("windows", "x86_64"),
        ("macos", "x86_64"),
        ("macos", "aarch64"),
    ] {
        let platform = ollama_platform(os, arch).unwrap();
        let entry = &pin["platforms"][platform];
        let sha = entry["sha256"].as_str().unwrap();
        assert_eq!(sha.len(), 64, "{platform}");
        assert!(sha.bytes().all(|b| b.is_ascii_hexdigit()), "{platform}");
        assert!(entry["size"].as_u64().unwrap() > 0, "{platform}");
        assert_eq!(
            ollama_stage_problem(
                PIN,
                Some(&stamp_for(platform).to_string()),
                Some(platform),
                true
            ),
            None
        );
    }
    assert_eq!(ollama_platform("linux", "aarch64"), None);
}

#[test]
fn a_stage_that_does_not_match_the_pin_is_a_problem() {
    let good = stamp_for("linux-amd64");
    let linux = Some("linux-amd64");
    let problem = |stamp: Option<&serde_json::Value>, platform, files| {
        ollama_stage_problem(
            PIN,
            stamp.map(|s| s.to_string()).as_deref(),
            platform,
            files,
        )
    };

    assert!(problem(None, linux, true).is_some(), "never staged");
    assert!(
        problem(Some(&good), None, true).is_some(),
        "unpinned target"
    );
    assert!(
        problem(Some(&good), linux, false).is_some(),
        "files missing"
    );
    assert!(
        problem(Some(&stamp_for("windows-amd64")), linux, true).is_some(),
        "staged for another platform"
    );
    for (key, value) in [("version", "0.0.1"), ("sha256", "00")] {
        let mut stale = good.clone();
        stale[key] = value.into();
        assert!(problem(Some(&stale), linux, true).is_some(), "{key}");
    }
    assert!(ollama_stage_problem(PIN, Some("not json"), linux, true).is_some());
    assert!(ollama_stage_problem("{}", Some(&good.to_string()), linux, true).is_some());
}

#[test]
fn only_a_release_build_is_blocked_and_there_is_no_opt_out() {
    assert!(ollama_blocks_build(true, Some("x")));
    assert!(!ollama_blocks_build(false, Some("x")));
    assert!(!ollama_blocks_build(true, None));
    for text in [ollama_blocked_message("why"), ollama_warning("why")] {
        assert!(text.contains("why"));
        assert!(text.contains("scripts/ollama/stage_ollama.py"));
    }
    assert!(ollama_warning("why").starts_with("cargo:warning="));
}

#[test]
fn the_required_files_are_the_sidecar_and_its_runner() {
    assert_eq!(
        ollama_required_files("linux-amd64"),
        ["bin/qr-ollama", "lib/ollama/llama-server"]
    );
    assert_eq!(
        ollama_required_files("darwin"),
        ollama_required_files("linux-amd64")
    );
    assert_eq!(
        ollama_required_files("windows-amd64"),
        ["bin/qr-ollama.exe", "lib/ollama/llama-server.exe"]
    );
}

#[test]
fn both_absent_resources_go_into_one_override() {
    let got = config_without_resources(None, &["a/*", "b/"]).unwrap();
    let got: serde_json::Value = serde_json::from_str(&got).unwrap();
    assert_eq!(
        got,
        serde_json::json!({"bundle": {"resources": {"a/*": null, "b/": null}}})
    );
}

#[test]
fn an_existing_override_is_kept() {
    let existing = r#"{"identifier":"x","bundle":{"active":false,"resources":{"c":"d"}}}"#;
    let got = config_without_resources(Some(existing), &["a/*"]).unwrap();
    let got: serde_json::Value = serde_json::from_str(&got).unwrap();
    assert_eq!(
        got,
        serde_json::json!({
            "identifier": "x",
            "bundle": {"active": false, "resources": {"c": "d", "a/*": null}}
        })
    );

    // A resource list replaces the whole map, so it is left as it is.
    let list = r#"{"bundle":{"resources":["z"]}}"#;
    let got = config_without_resources(Some(list), &["a/*"]).unwrap();
    assert_eq!(got, list);

    assert!(config_without_resources(Some("{"), &["a/*"]).is_err());
}

// -- items.id=1001: SQLCipher and OpenSSL linkage ------------------------------

const PROFILES: [Option<&str>; 3] = [Some("release"), Some("debug"), None];

#[test]
fn a_linux_release_without_static_mode_is_blocked() {
    for opt_out in [None, Some(""), Some("0"), Some("true"), Some("1 ")] {
        assert_eq!(
            sqlcipher_gate("linux", Some("release"), None, opt_out),
            SqlcipherGate::ReleaseBlocked,
            "{opt_out:?}"
        );
    }
}

#[test]
fn only_the_exact_string_1_opts_out_of_static_sqlcipher() {
    assert_eq!(
        sqlcipher_gate("linux", Some("release"), None, Some("1")),
        SqlcipherGate::SystemReleaseOptOut
    );
}

#[test]
fn debug_and_test_builds_use_the_system_sqlcipher() {
    for profile in [Some("debug"), None] {
        for opt_out in [None, Some("1")] {
            assert_eq!(
                sqlcipher_gate("linux", profile, None, opt_out),
                SqlcipherGate::System
            );
        }
    }
}

#[test]
fn static_mode_is_static_in_every_linux_profile_whatever_the_opt_out() {
    for profile in PROFILES {
        for opt_out in [None, Some("1")] {
            assert_eq!(
                sqlcipher_gate("linux", profile, Some("1"), opt_out),
                SqlcipherGate::Static
            );
        }
    }
}

#[test]
fn any_other_static_value_fails_the_build() {
    // libsqlite3-sys and pkg-config disagree about each of these.
    for value in ["0", "", "yes", "true", "1 "] {
        for profile in PROFILES {
            assert_eq!(
                sqlcipher_gate("linux", profile, Some(value), Some("1")),
                SqlcipherGate::BadStaticValue,
                "{value:?}"
            );
        }
    }
}

/// items.id=700, decisions.id=995: macOS never links a system SQLCipher, and no
/// other OS but Linux may fall back to one.
#[test]
fn macos_links_only_a_static_sqlcipher_in_every_profile_with_no_opt_out() {
    for profile in PROFILES {
        for opt_out in [None, Some("1")] {
            for (static_env, wanted) in [
                (None, SqlcipherGate::MacosNeedsStatic),
                (Some("1"), SqlcipherGate::Static),
                (Some("0"), SqlcipherGate::BadStaticValue),
                (Some(""), SqlcipherGate::BadStaticValue),
                (Some("anything"), SqlcipherGate::BadStaticValue),
            ] {
                assert_eq!(
                    sqlcipher_gate("macos", profile, static_env, opt_out),
                    wanted,
                    "{profile:?} {static_env:?} {opt_out:?}"
                );
            }
        }
    }
    let blocked = macos_sqlcipher_blocked_message();
    for name in [
        "SQLCIPHER_STATIC=1",
        "SQLCIPHER_NO_PKG_CONFIG=1",
        "OPENSSL_STATIC=1",
        "build_sqlcipher.sh --static",
        "no opt-out",
        "Homebrew",
    ] {
        assert!(blocked.contains(name), "{name}");
    }
}

#[test]
fn no_target_but_linux_falls_back_to_the_system_sqlcipher() {
    for target_os in ["freebsd", "android", "ios", "", "Linux", "MacOS"] {
        for profile in PROFILES {
            for static_env in [None, Some("1"), Some("0")] {
                assert_eq!(
                    sqlcipher_gate(target_os, profile, static_env, Some("1")),
                    SqlcipherGate::UnsupportedTarget,
                    "{target_os:?} {profile:?} {static_env:?}"
                );
            }
        }
    }
    assert!(unsupported_target_message("freebsd").contains("freebsd"));
}

/// items.id=798, decisions.id=995: Windows never links a system SQLCipher.
#[test]
fn windows_links_only_a_static_sqlcipher_in_every_profile_with_no_opt_out() {
    for profile in [Some("release"), Some("debug"), None] {
        for opt_out in [None, Some("1")] {
            for (static_env, wanted) in [
                (None, SqlcipherGate::WindowsNeedsStatic),
                (Some("1"), SqlcipherGate::Static),
                (Some("0"), SqlcipherGate::BadStaticValue),
                (Some(""), SqlcipherGate::BadStaticValue),
            ] {
                assert_eq!(
                    sqlcipher_gate("windows", profile, static_env, opt_out),
                    wanted,
                    "{profile:?} {static_env:?} {opt_out:?}"
                );
            }
        }
    }
    let blocked = windows_sqlcipher_blocked_message();
    for name in [
        "SQLCIPHER_STATIC=1",
        "SQLCIPHER_LIB_DIR",
        "OPENSSL_DIR",
        "OPENSSL_STATIC=1",
        "SQLCIPHER_NO_PKG_CONFIG=1",
        "build_sqlcipher.sh --static",
        "no opt-out",
    ] {
        assert!(blocked.contains(name), "{name}: {blocked}");
    }
    assert!(!blocked.contains(SYSTEM_SQLCIPHER_OPT_OUT), "{blocked}");
}

/// A COFF archive holding these members.
fn archive(members: &[&[u8]]) -> Vec<u8> {
    let mut bytes = b"!<arch>\n".to_vec();
    for member in members {
        let header = format!(
            "{:<16}{:<12}{:<6}{:<6}{:<8}{:<10}`\n",
            "a.obj/",
            0,
            0,
            0,
            0,
            member.len()
        );
        bytes.extend_from_slice(header.as_bytes());
        bytes.extend_from_slice(member);
        if member.len() % 2 == 1 {
            bytes.push(b'\n');
        }
    }
    bytes
}

/// An x64 object file's first bytes (odd length, to cross the padding).
const OBJECT: &[u8] = &[0x64, 0x86, 1, 0, 0, 0, 0];
/// A bigobj: 00 00 FF FF like an import record, with version 2.
const BIGOBJ: &[u8] = &[0, 0, 0xff, 0xff, 2, 0, 0x64, 0x86];
const IMPORT: &[u8] = &[0, 0, 0xff, 0xff, 0, 0, 0x64, 0x86];

/// SQLCIPHER_LIB_DIR and OPENSSL_DIR in one directory.
fn windows_prefix(sqlcipher: &[u8], libcrypto: &[u8]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("lib")).unwrap();
    std::fs::write(dir.path().join("sqlcipher.lib"), sqlcipher).unwrap();
    std::fs::write(dir.path().join("lib").join("libcrypto.lib"), libcrypto).unwrap();
    dir
}

fn windows_problems(dir: &tempfile::TempDir) -> Vec<String> {
    let path = dir.path().to_str().unwrap();
    windows_static_sqlcipher_problems(StaticSqlcipherEnv {
        lib_dir: Some(path),
        include_dir: Some(path),
        openssl_dir: Some(path),
        openssl_static: Some("1"),
        no_pkg_config: Some("1"),
    })
}

#[test]
fn a_windows_prefix_with_two_static_libraries_is_accepted() {
    let good = archive(&[OBJECT, BIGOBJ, OBJECT]);
    let dir = windows_prefix(&good, &good);
    assert_eq!(windows_problems(&dir), Vec::<String>::new());
}

#[test]
fn a_windows_import_library_is_refused_whatever_its_name() {
    let good = archive(&[OBJECT]);
    // An import library holds ordinary objects too, so every member counts.
    let import = archive(&[OBJECT, IMPORT]);
    for (dir, name) in [
        (windows_prefix(&import, &good), "sqlcipher.lib"),
        (windows_prefix(&good, &import), "libcrypto.lib"),
    ] {
        let problems = windows_problems(&dir);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(problems[0].contains(name), "{problems:?}");
        assert!(problems[0].contains("import library"), "{problems:?}");
    }
}

#[test]
fn a_windows_library_that_is_no_archive_is_refused() {
    let good = archive(&[OBJECT]);
    let mut cut = archive(&[OBJECT, OBJECT]);
    cut.truncate(cut.len() - 4);
    for bad in [&b""[..], b"MZ not an archive", &cut, b"!<arch>\nshort"] {
        let dir = windows_prefix(bad, &good);
        let problems = windows_problems(&dir);
        assert_eq!(problems.len(), 1, "{bad:?}: {problems:?}");
        assert!(
            problems[0].ends_with("is not a library archive"),
            "{problems:?}"
        );
    }
    let dir = windows_prefix(&good, &good);
    std::fs::remove_file(dir.path().join("lib").join("libcrypto.lib")).unwrap();
    let problems = windows_problems(&dir);
    assert!(
        problems.join("|").contains("cannot be read"),
        "{problems:?}"
    );
}

#[test]
fn a_windows_static_build_needs_every_variable() {
    let all = windows_static_sqlcipher_problems(StaticSqlcipherEnv::default());
    assert_eq!(all.len(), 5, "{all:?}");
    for name in [
        "SQLCIPHER_LIB_DIR",
        "SQLCIPHER_INCLUDE_DIR",
        "OPENSSL_DIR",
        "OPENSSL_STATIC",
        "SQLCIPHER_NO_PKG_CONFIG",
    ] {
        assert!(all.join("|").contains(name), "{name}: {all:?}");
    }
}

#[test]
fn a_windows_static_build_has_pkg_config_turned_off() {
    let good = archive(&[OBJECT]);
    let dir = windows_prefix(&good, &good);
    let path = dir.path().to_str().unwrap();
    for no_pkg_config in [None, Some(""), Some("0"), Some("true")] {
        let problems = windows_static_sqlcipher_problems(StaticSqlcipherEnv {
            lib_dir: Some(path),
            include_dir: Some(path),
            openssl_dir: Some(path),
            openssl_static: Some("1"),
            no_pkg_config,
        });
        assert_eq!(
            problems,
            ["SQLCIPHER_NO_PKG_CONFIG is not 1"],
            "{no_pkg_config:?}"
        );
    }
    // A change of the variable reruns the gate.
    assert!(include_str!("../build.rs").contains("\"SQLCIPHER_NO_PKG_CONFIG\","));
}

#[test]
fn the_recipe_links_the_windows_libraries_the_app_links() {
    let script = include_str!("../../scripts/release/build_sqlcipher.sh");
    let linked: Vec<String> = windows_crypto_link_lines("C:/prefix")
        .iter()
        .filter_map(|line| line.strip_prefix("cargo:rustc-link-lib=dylib="))
        .map(str::to_owned)
        .collect();
    let wanted = format!("WINDOWS_CRYPTO_LIBS=({})", linked.join(" "));
    assert!(script.lines().any(|line| line == wanted), "{wanted}");
}

#[test]
fn a_windows_static_build_links_libcrypto_and_what_it_needs() {
    let lines = windows_crypto_link_lines("C:/prefix");
    assert!(lines[0].starts_with("cargo:rustc-link-search=native=C:/prefix"));
    assert!(lines[0].ends_with("lib"), "{lines:?}");
    assert_eq!(
        lines[1..],
        [
            "cargo:rustc-link-lib=static=libcrypto",
            "cargo:rustc-link-lib=dylib=ws2_32",
            "cargo:rustc-link-lib=dylib=gdi32",
            "cargo:rustc-link-lib=dylib=advapi32",
            "cargo:rustc-link-lib=dylib=crypt32",
            "cargo:rustc-link-lib=dylib=user32",
        ]
    );
}

fn prefix(files: &[&str]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for file in files {
        std::fs::write(dir.path().join(file), b"x").unwrap();
    }
    dir
}

fn static_env(lib_dir: &str) -> StaticSqlcipherEnv<'_> {
    StaticSqlcipherEnv {
        lib_dir: Some(lib_dir),
        include_dir: Some("/p/include"),
        openssl_dir: Some("/p/openssl"),
        openssl_static: Some("1"),
        no_pkg_config: None,
    }
}

#[test]
fn a_prefix_with_only_the_static_archive_is_accepted() {
    let dir = prefix(&["libsqlcipher.a"]);
    std::fs::create_dir(dir.path().join("pkgconfig")).unwrap();
    let problems = static_sqlcipher_problems(static_env(dir.path().to_str().unwrap()));
    assert_eq!(problems, Vec::<String>::new());
}

#[test]
fn a_prefix_without_the_archive_is_refused() {
    for files in [&[][..], &["libsqlite3.a"][..]] {
        let dir = prefix(files);
        let problems = static_sqlcipher_problems(static_env(dir.path().to_str().unwrap()));
        assert!(
            problems.join("|").contains("no libsqlcipher.a"),
            "{problems:?}"
        );
    }
    // A directory by that name is not an archive.
    let dir = prefix(&[]);
    std::fs::create_dir(dir.path().join("libsqlcipher.a")).unwrap();
    let problems = static_sqlcipher_problems(static_env(dir.path().to_str().unwrap()));
    assert!(
        problems.join("|").contains("no libsqlcipher.a"),
        "{problems:?}"
    );
}

#[test]
fn a_shared_sqlcipher_or_sqlite_beside_the_archive_is_refused() {
    for shared in [
        "libsqlcipher.so",
        "libsqlcipher.so.0",
        "libsqlite3.so",
        "libsqlite3.so.3.51.3",
    ] {
        let dir = prefix(&["libsqlcipher.a", shared]);
        let problems = static_sqlcipher_problems(static_env(dir.path().to_str().unwrap()));
        assert_eq!(problems.len(), 1, "{shared}: {problems:?}");
        assert!(problems[0].ends_with(shared), "{problems:?}");
    }
    // A dangling link is still something the linker is told to look at.
    // Unix symlink; not built on Windows (items.id=798).
    #[cfg(unix)]
    {
        let dir = prefix(&["libsqlcipher.a"]);
        std::os::unix::fs::symlink("/nowhere", dir.path().join("libsqlite3.so")).unwrap();
        let problems = static_sqlcipher_problems(static_env(dir.path().to_str().unwrap()));
        assert_eq!(problems.len(), 1, "{problems:?}");
    }
}

#[test]
fn a_static_build_needs_every_variable() {
    let all = static_sqlcipher_problems(StaticSqlcipherEnv::default()).join("|");
    for name in [
        "SQLCIPHER_LIB_DIR",
        "SQLCIPHER_INCLUDE_DIR",
        "OPENSSL_DIR",
        "OPENSSL_STATIC",
    ] {
        assert!(all.contains(name), "{name}: {all}");
    }
    let dir = prefix(&["libsqlcipher.a"]);
    let lib = dir.path().to_str().unwrap();
    for openssl_static in [None, Some("0"), Some("")] {
        let env = StaticSqlcipherEnv {
            openssl_static,
            ..static_env(lib)
        };
        assert_eq!(static_sqlcipher_problems(env), ["OPENSSL_STATIC is not 1"]);
    }
    let env = StaticSqlcipherEnv {
        include_dir: Some(""),
        openssl_dir: Some(""),
        ..static_env(lib)
    };
    assert_eq!(static_sqlcipher_problems(env).len(), 2);
    let gone = static_sqlcipher_problems(static_env("/qr-1001-no-such-dir"));
    assert!(gone.join("|").contains("cannot be read"), "{gone:?}");
}

#[test]
fn the_static_build_hides_every_archives_symbols() {
    assert_eq!(
        exclude_libs_link_arg(),
        "cargo:rustc-link-arg=-Wl,--exclude-libs,ALL"
    );
}

#[test]
fn the_sqlcipher_messages_name_what_the_builder_needs() {
    let blocked = sqlcipher_blocked_message();
    assert!(blocked.contains("build_sqlcipher.sh --static"));
    assert!(blocked.contains("build.env"));
    assert!(blocked.contains(&format!("{SYSTEM_SQLCIPHER_OPT_OUT}=1")));
    assert_eq!(
        SYSTEM_SQLCIPHER_OPT_OUT,
        "QR_ALLOW_RELEASE_WITH_SYSTEM_SQLCIPHER"
    );
    let warning = sqlcipher_opt_out_warning();
    assert!(warning.starts_with("cargo:warning=") && warning.contains("Do not ship"));
    assert!(sqlcipher_static_value_message("yes").contains("'yes'"));
    assert!(static_sqlcipher_message(&["one".to_owned(), "two".to_owned()]).contains("one\ntwo"));
}

/// What build.rs does with the answers, checked as text (it has no test target).
#[test]
fn build_rs_gates_sqlcipher_through_these_functions() {
    let build_rs =
        std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("build.rs")).unwrap();
    let body = &build_rs[build_rs.find("fn link_sqlcipher() {").unwrap()..];
    let body = &body[..body.find("\n}\n").unwrap()];
    assert!(
        build_rs.contains("\n    link_sqlcipher();\n"),
        "main must call it"
    );
    for needle in [
        "build_gate::sqlcipher_gate(",
        "var(\"CARGO_CFG_TARGET_OS\")",
        "SqlcipherGate::ReleaseBlocked => panic!(",
        "SqlcipherGate::BadStaticValue => panic!(",
        "SqlcipherGate::WindowsNeedsStatic => {",
        "SqlcipherGate::MacosNeedsStatic => {",
        "build_gate::macos_sqlcipher_blocked_message()",
        "SqlcipherGate::UnsupportedTarget => {",
        "build_gate::macos_static_sqlcipher_problems(env)",
        "build_gate::windows_sqlcipher_blocked_message()",
        "build_gate::windows_static_sqlcipher_problems(env)",
        "build_gate::windows_crypto_link_lines(&openssl_dir)",
        "build_gate::static_sqlcipher_problems(",
        "panic!(\"{}\", build_gate::static_sqlcipher_message(&problems))",
        "build_gate::symbol_hiding_link_arg(&target_os, &manifest_dir)",
        "cargo:rerun-if-env-changed={name}",
        "\"SQLCIPHER_STATIC\",",
        "\"SQLCIPHER_LIB_DIR\",",
        "\"OPENSSL_STATIC\",",
        "build_gate::SYSTEM_SQLCIPHER_OPT_OUT,",
    ] {
        assert!(
            body.contains(needle),
            "link_sqlcipher no longer has `{needle}`"
        );
    }
    // The one pkg-config probe is in the system arm, after the static arm.
    assert_eq!(build_rs.matches(".probe(\"sqlcipher\")").count(), 1);
    let static_arm = body.find("SqlcipherGate::Static => {").unwrap();
    let system_arm = body.find("gate @ (SqlcipherGate::System").unwrap();
    let hide = body.find("build_gate::symbol_hiding_link_arg(").unwrap();
    let probe = body.find(".probe(\"sqlcipher\")").unwrap();
    assert!(static_arm < hide && hide < system_arm && system_arm < probe);
}

// -- items.id=700: the macOS prefix -----------------------------------------

/// SQLCIPHER_LIB_DIR and OPENSSL_DIR/lib as build_sqlcipher.sh --static leaves them.
fn macos_prefix(lib_files: &[&str], openssl_files: &[&str]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("lib")).unwrap();
    std::fs::create_dir_all(dir.path().join("openssl/lib")).unwrap();
    for file in lib_files {
        std::fs::write(dir.path().join("lib").join(file), b"x").unwrap();
    }
    for file in openssl_files {
        std::fs::write(dir.path().join("openssl/lib").join(file), b"x").unwrap();
    }
    dir
}

fn macos_problems(dir: &tempfile::TempDir, no_pkg_config: Option<&str>) -> Vec<String> {
    let root = dir.path().to_str().unwrap();
    let lib = format!("{root}/lib");
    let openssl = format!("{root}/openssl");
    macos_static_sqlcipher_problems(StaticSqlcipherEnv {
        lib_dir: Some(&lib),
        include_dir: Some(root),
        openssl_dir: Some(&openssl),
        openssl_static: Some("1"),
        no_pkg_config,
    })
}

#[test]
fn a_macos_prefix_with_static_archives_only_is_accepted() {
    let dir = macos_prefix(&["libsqlcipher.a"], &["libcrypto.a", "libssl.a"]);
    assert_eq!(macos_problems(&dir, Some("1")), Vec::<String>::new());
}

#[test]
fn a_macos_build_must_switch_pkg_config_off() {
    // A Homebrew sqlcipher.pc could otherwise replace the checked folder.
    let dir = macos_prefix(&["libsqlcipher.a"], &["libcrypto.a", "libssl.a"]);
    for value in [None, Some(""), Some("0"), Some("true")] {
        assert_eq!(
            macos_problems(&dir, value),
            ["SQLCIPHER_NO_PKG_CONFIG is not 1"],
            "{value:?}"
        );
    }
}

#[test]
fn a_macos_prefix_with_a_dylib_or_a_missing_archive_is_refused() {
    let cases: [(&[&str], &[&str], &str); 6] = [
        (&[], &["libcrypto.a", "libssl.a"], "holds no libsqlcipher.a"),
        (
            &["libsqlcipher.a", "libsqlcipher.dylib"],
            &["libcrypto.a", "libssl.a"],
            "libsqlcipher.dylib",
        ),
        (
            &["libsqlcipher.a", "libsqlite3.0.dylib"],
            &["libcrypto.a", "libssl.a"],
            "libsqlite3.0.dylib",
        ),
        (&["libsqlcipher.a"], &["libssl.a"], "holds no libcrypto.a"),
        (&["libsqlcipher.a"], &["libcrypto.a"], "holds no libssl.a"),
        (
            &["libsqlcipher.a"],
            &["libcrypto.a", "libssl.a", "libcrypto.3.dylib"],
            "libcrypto.3.dylib",
        ),
    ];
    for (lib, openssl, wanted) in cases {
        let dir = macos_prefix(lib, openssl);
        let problems = macos_problems(&dir, Some("1"));
        assert_eq!(problems.len(), 1, "{wanted}: {problems:?}");
        assert!(problems[0].contains(wanted), "{wanted}: {problems:?}");
    }
}

/// No crate links OpenSSL for a macOS target, so build.rs names the archive.
#[test]
fn macos_links_libcrypto_from_the_prefix_and_nothing_else() {
    assert_eq!(
        macos_crypto_link_lines("/p/openssl"),
        [
            "cargo:rustc-link-search=native=/p/openssl/lib",
            "cargo:rustc-link-lib=static=crypto"
        ]
    );
    let build_rs =
        std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("build.rs")).unwrap();
    let call = build_rs
        .find("build_gate::macos_crypto_link_lines(")
        .unwrap();
    let guard = build_rs[..call]
        .rfind("if target_os == \"macos\" {")
        .unwrap();
    assert!(call - guard < 80, "only a macOS build emits them");
}

#[test]
fn an_unset_macos_environment_names_every_variable() {
    let all = macos_static_sqlcipher_problems(StaticSqlcipherEnv::default()).join("|");
    for name in [
        "SQLCIPHER_LIB_DIR",
        "SQLCIPHER_INCLUDE_DIR",
        "OPENSSL_DIR",
        "OPENSSL_STATIC",
        "SQLCIPHER_NO_PKG_CONFIG",
    ] {
        assert!(all.contains(name), "{name}");
    }
}

/// Apple's linker has no --exclude-libs: build.rs passes it on Linux only, and
/// on macOS passes an exported-symbols list that names nothing instead.
#[test]
fn each_os_hides_the_archives_symbols_with_its_own_linker_option() {
    assert_eq!(
        symbol_hiding_link_arg("linux", "/repo/src-tauri").as_deref(),
        Some(exclude_libs_link_arg())
    );
    // Apple's ld has no --exclude-libs, and the plain link argument is the only
    // kind that reaches the library's unit-test binary.
    assert_eq!(
        symbol_hiding_link_arg("macos", "/repo/src-tauri").as_deref(),
        Some("cargo:rustc-link-arg=-Wl,-exported_symbols_list,/repo/src-tauri/macos-exports.txt")
    );
    for target_os in ["windows", "freebsd", ""] {
        assert_eq!(symbol_hiding_link_arg(target_os, "/repo"), None);
    }
}

#[test]
fn the_macos_export_list_names_no_symbol() {
    let list =
        std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join(MACOS_EXPORT_LIST))
            .unwrap();
    for line in list.lines() {
        assert!(line.is_empty() || line.starts_with('#'), "{line:?}");
    }
}

#[test]
fn build_rs_takes_the_symbol_hiding_line_from_the_gate() {
    let build_rs =
        std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("build.rs")).unwrap();
    assert_eq!(build_rs.matches("symbol_hiding_link_arg(").count(), 1);
    assert!(build_rs
        .contains("println!(\"cargo:rerun-if-changed={}\", build_gate::MACOS_EXPORT_LIST);"));
    assert!(
        !build_rs.contains("load_hidden"),
        "a guess, not a measurement"
    );
}

// -- items.id=706: no release without a Cloud Chat pane host ----------------

#[test]
fn a_release_without_a_pane_host_is_refused() {
    for target_os in ["windows", "macos"] {
        let panic =
            std::panic::catch_unwind(|| require_pane_host(target_os, Some("release"))).unwrap_err();
        assert_eq!(
            panic.downcast_ref::<String>(),
            Some(&no_pane_host_message(target_os))
        );
    }
}

#[test]
fn debug_builds_and_linux_builds_pass_the_pane_host_gate() {
    for profile in [Some("debug"), None] {
        for target_os in ["windows", "macos", "linux"] {
            require_pane_host(target_os, profile);
        }
    }
    require_pane_host("linux", Some("release"));
}

/// The decision is only worth something if build.rs asks for it.
#[test]
fn build_rs_runs_the_pane_host_gate_first() {
    let code: Vec<&str> = include_str!("../build.rs")
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with("//"))
        .collect();
    let main = code.iter().position(|l| *l == "fn main() {").unwrap();
    assert_eq!(code[main + 1], "build_gate::require_pane_host(");
    assert_eq!(
        code[main + 2],
        r#"&std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default(),"#
    );
    assert_eq!(
        code[main + 3],
        r#"std::env::var("PROFILE").ok().as_deref(),"#
    );
}

// -- items.id=798: old Ollama copies ------------------------------------------

#[test]
fn old_ollama_copies_are_removed_under_each_targets_names() {
    for (target_os, sidecar) in [("linux", "qr-ollama"), ("windows", "qr-ollama.exe")] {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("ollama/bin")).unwrap();
        std::fs::write(dir.path().join("ollama/bin/x"), b"x").unwrap();
        std::fs::write(dir.path().join(sidecar), b"x").unwrap();
        std::fs::write(dir.path().join("kept"), b"x").unwrap();
        let problems = remove_old_ollama_copies(dir.path(), target_os);
        assert_eq!(problems, Vec::<String>::new(), "{target_os}");
        assert!(!dir.path().join("ollama").exists());
        assert!(!dir.path().join(sidecar).exists(), "{target_os}");
        assert!(dir.path().join("kept").exists());
    }
}

/// A read-only directory makes the removal fail, as a running program does on
/// Windows. Root ignores the mode, so the test then has nothing to see.
#[cfg(unix)]
#[test]
fn a_copy_that_cannot_be_removed_is_reported_and_the_rest_is_still_removed() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let locked = dir.path().join("ollama");
    std::fs::create_dir(&locked).unwrap();
    std::fs::write(locked.join("x"), b"x").unwrap();
    std::fs::write(dir.path().join("qr-ollama"), b"x").unwrap();
    let mode = |m| std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(m)).unwrap();
    mode(0o500);
    let is_root = std::fs::File::create(locked.join("probe")).is_ok();
    let problems = remove_old_ollama_copies(dir.path(), "linux");
    if !is_root {
        mode(0o700);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(problems[0].contains("ollama"), "{problems:?}");
        assert!(!dir.path().join("qr-ollama").exists());
    }
}

#[test]
fn only_a_windows_debug_build_goes_on_past_a_copy_it_cannot_remove() {
    assert!(!old_ollama_copy_is_fatal(true, false));
    assert!(old_ollama_copy_is_fatal(true, true));
    assert!(old_ollama_copy_is_fatal(false, false));
    assert!(old_ollama_copy_is_fatal(false, true));
    let warning = old_ollama_copy_warning("failed to remove x");
    assert!(warning.starts_with("cargo:warning=failed to remove x"));
    assert!(warning.contains("Stop the running app"), "{warning}");
}

/// build.rs has no test target, so what it does with these is checked as text.
#[test]
fn build_rs_removes_old_ollama_copies_through_these_functions() {
    let build_rs = include_str!("../build.rs");
    for needle in [
        "let left_behind = remove_old_ollama_copies(release);",
        "return left_behind.then_some(\"resources/ollama/\");",
        "build_gate::remove_old_ollama_copies(",
        "if build_gate::old_ollama_copy_is_fatal(cfg!(windows), release) {",
        "build_gate::old_ollama_copy_warning(problem)",
    ] {
        assert!(
            build_rs.contains(needle),
            "build.rs no longer has `{needle}`"
        );
    }
}

// -- items.id=700: the macOS minimum and the Windows manifest -----------------

#[test]
fn a_macos_build_must_target_the_version_the_archives_were_built_for() {
    for value in [None, Some(""), Some("13.0"), Some("14"), Some("15.0")] {
        let problem = macos_deployment_target_problem(value);
        assert!(problem.is_some_and(|p| p.contains("14.0")), "{value:?}");
    }
    assert_eq!(
        macos_deployment_target_problem(Some(MACOS_MIN_VERSION)),
        None
    );
}

#[test]
fn the_recipe_and_the_bundle_name_the_same_macos_minimum() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let recipe =
        std::fs::read_to_string(root.join("../scripts/release/build_sqlcipher.sh")).unwrap();
    assert!(recipe.contains(&format!("\nMACOS_MIN_VERSION={MACOS_MIN_VERSION}\n")));
    let conf = std::fs::read_to_string(root.join("tauri.macos.conf.json")).unwrap();
    let conf: serde_json::Value = serde_json::from_str(&conf).unwrap();
    assert_eq!(
        conf["bundle"]["macOS"]["minimumSystemVersion"],
        MACOS_MIN_VERSION
    );
    let build = std::fs::read_to_string(root.join("build.rs")).unwrap();
    assert!(build.contains("build_gate::macos_deployment_target_problem("));
}

#[test]
fn every_windows_executable_gets_the_common_controls_manifest() {
    assert!(embeds_own_manifest("windows", "msvc"));
    for (os, env) in [("windows", "gnu"), ("linux", "gnu"), ("macos", "")] {
        assert!(!embeds_own_manifest(os, env), "{os} {env}");
    }
    let lines = windows_manifest_link_lines("C:\\qr\\m.xml");
    // The plain link argument: -bins and -tests each leave executables out.
    assert!(lines
        .iter()
        .all(|l| l.starts_with("cargo:rustc-link-arg=/")));
    assert!(lines[1].ends_with("/MANIFESTINPUT:C:\\qr\\m.xml"));
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let manifest = std::fs::read_to_string(root.join("windows-app-manifest.xml")).unwrap();
    for part in [
        "Microsoft.Windows.Common-Controls",
        "version=\"6.0.0.0\"",
        "publicKeyToken=\"6595b64144ccf1df\"",
    ] {
        assert!(manifest.contains(part), "{part}");
    }
    let build = std::fs::read_to_string(root.join("build.rs")).unwrap();
    assert!(build.contains("WindowsAttributes::new_without_app_manifest()"));
    assert!(!build.contains("tauri_build::build()\n}"));
}

// items.id=650: the release profile in Cargo.toml. Thin LTO, one codegen unit and
// a stripped binary, and NEVER panic = "abort" in any profile: the parser child
// (doc_parse.rs), the writer gate, the registry and the providers catch panics
// with catch_unwind, and abort would turn each caught panic into a dead process.
// A plain text read of the manifest: no TOML crate is a dependency of this test.
fn manifest_sections() -> Vec<(String, Vec<(String, String)>)> {
    let text = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml"))
        .expect("Cargo.toml reads");
    let mut sections: Vec<(String, Vec<(String, String)>)> = Vec::new();
    for raw in text.lines() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') {
            sections.push((line.trim_matches(['[', ']']).trim().to_owned(), Vec::new()));
        } else if let (Some((key, value)), Some(last)) = (line.split_once('='), sections.last_mut())
        {
            last.1.push((
                key.trim().to_owned(),
                value.trim().trim_matches('"').to_owned(),
            ));
        }
    }
    sections
}

#[test]
fn the_release_profile_is_thin_lto_one_unit_and_stripped() {
    let sections = manifest_sections();
    let release: Vec<&(String, String)> = sections
        .iter()
        .filter(|(name, _)| name == "profile.release")
        .flat_map(|(_, keys)| keys)
        .collect();
    let get = |k: &str| {
        release
            .iter()
            .find(|(key, _)| key == k)
            .map(|(_, v)| v.as_str())
    };
    assert_eq!(get("lto"), Some("thin"), "{release:?}");
    assert_eq!(get("codegen-units"), Some("1"), "{release:?}");
    assert_eq!(get("strip"), Some("symbols"), "{release:?}");
}

#[test]
fn no_profile_sets_panic_abort() {
    let sections = manifest_sections();
    let profiles: Vec<&String> = sections
        .iter()
        .filter(|(name, _)| name.starts_with("profile."))
        .map(|(name, _)| name)
        .collect();
    assert!(
        profiles.iter().any(|n| n.as_str() == "profile.release"),
        "the release profile is declared: {profiles:?}"
    );
    for (name, keys) in &sections {
        if !name.starts_with("profile.") {
            continue;
        }
        for (key, value) in keys {
            assert!(
                !(key == "panic" && value != "unwind"),
                "[{name}] sets panic = {value}: catch_unwind would stop working"
            );
        }
    }
    // A cargo config beside the manifest could set it too.
    for dir in [".cargo", "../.cargo"] {
        for file in ["config", "config.toml"] {
            let p = Path::new(env!("CARGO_MANIFEST_DIR")).join(dir).join(file);
            if let Ok(text) = std::fs::read_to_string(&p) {
                assert!(!text.contains("panic"), "{} names panic", p.display());
            }
        }
    }
}
