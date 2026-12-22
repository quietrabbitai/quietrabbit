// src-tauri/tests/cef_pin.rs
//
// items.id=1037 (Duet audit M-11): the CEF archive is pinned by SHA-256 in the
// repository, the pin names the cef-dll-sys version Cargo.lock resolved, and
// build.rs's check (QR_REQUIRE_PINNED_CEF=1) refuses a CEF folder that
// scripts/cef/fetch_cef.py did not check against that pin.

#[path = "../cef_pin.rs"]
mod cef_pin;

use std::fs;
use std::path::Path;

fn manifest_dir() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn repo_pin() -> cef_pin::Pin {
    let path = manifest_dir().join(cef_pin::PIN_FILE);
    let text = fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("the CEF archive must be pinned in {}: {e}", path.display()));
    cef_pin::parse_pin(&text).unwrap()
}

#[test]
fn the_cef_archive_is_pinned_for_the_locked_cef_dll_sys_version() {
    let pin = repo_pin();
    let lock = fs::read_to_string(manifest_dir().join("Cargo.lock")).unwrap();
    assert_eq!(
        cef_pin::locked_version(&lock, "cef-dll-sys").as_deref(),
        Some(pin.cef_dll_sys.as_str()),
        "bump scripts/cef/cef-archive-pin.txt together with cef-dll-sys"
    );
    let build_metadata = pin.cef_dll_sys.split_once('+').map(|(_, b)| b).unwrap();
    assert!(
        pin.file
            .starts_with(&format!("cef_binary_{build_metadata}+")),
        "the pinned archive {} must be the CEF version cef-dll-sys {} uses",
        pin.file,
        pin.cef_dll_sys
    );
}

fn marker(dir: &Path, file: &str, sha256: &str) {
    fs::write(
        dir.join(cef_pin::PIN_MARKER),
        format!("file = {file}\nsha256 = {sha256}\n"),
    )
    .unwrap();
}

fn test_pin() -> cef_pin::Pin {
    cef_pin::parse_pin(&format!(
        "cef_dll_sys = 1.0.0+1.0.0\ntarget = x86_64-unknown-linux-gnu\nfile = cef_binary_1.0.0+g_linux64_minimal.tar.bz2\nsha256 = {}\n",
        "ab".repeat(32)
    ))
    .unwrap()
}

#[test]
fn a_cef_folder_the_fetch_script_did_not_check_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let problem = cef_pin::check_cef_dir(&test_pin(), dir.path()).unwrap_err();
    assert!(problem.contains(cef_pin::PIN_MARKER), "{problem}");
    // The build's panic names the switch that turned the check on and keeps
    // the reason whole.
    let message = cef_pin::blocked_message(&problem);
    assert!(
        message.contains(&format!("{}=1", cef_pin::REQUIRE_ENV)),
        "{message}"
    );
    assert!(message.contains(&problem), "{message}");
}

#[test]
fn a_cef_folder_checked_against_another_archive_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let pin = test_pin();
    marker(dir.path(), &pin.file, &"cd".repeat(32));
    assert!(cef_pin::check_cef_dir(&pin, dir.path()).is_err());
    marker(
        dir.path(),
        "cef_binary_2.0.0+g_linux64_minimal.tar.bz2",
        &pin.sha256,
    );
    assert!(cef_pin::check_cef_dir(&pin, dir.path()).is_err());
}

#[test]
fn a_cef_folder_checked_against_the_pin_passes() {
    let dir = tempfile::tempdir().unwrap();
    let pin = test_pin();
    marker(dir.path(), &pin.file, &pin.sha256);
    cef_pin::check_cef_dir(&pin, dir.path()).unwrap();
}

#[test]
fn a_pin_without_a_full_sha256_is_refused() {
    for bad in [
        "cef_dll_sys = 1\ntarget = t\nfile = f.tar.bz2\nsha256 = abc\n",
        "cef_dll_sys = 1\ntarget = t\nfile = f.tar.bz2\n",
        &format!(
            "target = t\nfile = f.tar.bz2\nsha256 = {}\n",
            "ab".repeat(32)
        ),
        &format!(
            "cef_dll_sys = 1\nfile = f.tar.bz2\nsha256 = {}\n",
            "ab".repeat(32)
        ),
        &format!(
            "cef_dll_sys = 1\ntarget = t\nfile = f.tar.bz2\nsha256 = {}\n",
            "AB".repeat(32)
        ),
    ] {
        assert!(cef_pin::parse_pin(bad).is_err(), "{bad}");
    }
}

#[test]
fn a_target_without_a_pin_is_refused() {
    let pin = repo_pin();
    cef_pin::check_target(&pin, "x86_64-unknown-linux-gnu").unwrap();
    for target in [
        "x86_64-pc-windows-msvc",
        "aarch64-apple-darwin",
        "x86_64-apple-darwin",
        "aarch64-unknown-linux-gnu",
    ] {
        let problem = cef_pin::check_target(&pin, target).unwrap_err();
        assert!(problem.contains(target), "{problem}");
    }
}

/// The body of the top-level function `name` in `source`.
fn body<'a>(source: &'a str, name: &str) -> &'a str {
    let start = source.find(&format!("\nfn {name}(")).expect(name);
    let end = source[start..].find("\n}\n").expect(name) + start;
    &source[start..end]
}

// build.rs cannot be run from a test, so the wiring is read from its source:
// inside bundled_cef the pin would be checked for Linux builds only.
#[test]
fn build_rs_checks_the_pin_for_every_target() {
    let source = fs::read_to_string(manifest_dir().join("build.rs")).unwrap();
    assert!(body(&source, "main").contains("\n    require_pinned_cef();"));
    assert!(!body(&source, "bundled_cef").contains("require_pinned_cef"));
}
