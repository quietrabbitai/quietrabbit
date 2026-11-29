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
    assert!(opt_out_warning().starts_with("cargo:warning="));
    assert!(opt_out_warning().contains("NO Privacy Filter"));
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
