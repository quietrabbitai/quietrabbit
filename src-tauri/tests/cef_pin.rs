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

fn read_pin(file: &str) -> String {
    let path = manifest_dir().join(file);
    fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("the CEF archive must be pinned in {}: {e}", path.display()))
}

/// The value of a `key = value` line of a pin file.
fn value<'a>(text: &'a str, key: &str) -> &'a str {
    text.lines()
        .find_map(|l| l.strip_prefix(key)?.trim_start().strip_prefix('='))
        .unwrap_or_else(|| panic!("no {key} line"))
        .trim()
}

#[test]
fn every_cef_archive_is_pinned_for_the_locked_cef_dll_sys_version() {
    let lock = fs::read_to_string(manifest_dir().join("Cargo.lock")).unwrap();
    let locked = cef_pin::locked_version(&lock, "cef-dll-sys").unwrap();
    let linux = read_pin(cef_pin::pin_file("x86_64-unknown-linux-gnu").unwrap());
    for (target, file) in cef_pin::PINS {
        let text = read_pin(file);
        let pin = cef_pin::parse_pin(&text).unwrap();
        cef_pin::check_target(&pin, target).unwrap();
        assert_eq!(pin.cef_dll_sys, locked, "bump {file} with cef-dll-sys");
        let build_metadata = pin.cef_dll_sys.split_once('+').map(|(_, b)| b).unwrap();
        assert!(
            pin.file
                .starts_with(&format!("cef_binary_{build_metadata}+")),
            "{file}: {} must be the CEF version cef-dll-sys {locked} uses",
            pin.file,
        );
        // One CEF build for every platform: a bump that leaves one behind fails.
        assert_eq!(
            value(&text, "chromium"),
            value(&linux, "chromium"),
            "{file}"
        );
        let (dir, platform) = match *target {
            "x86_64-unknown-linux-gnu" => ("cef_linux_x86_64", "linux64"),
            "x86_64-pc-windows-msvc" => ("cef_windows_x86_64", "windows64"),
            "aarch64-apple-darwin" => ("cef_macos_aarch64", "macosarm64"),
            "x86_64-apple-darwin" => ("cef_macos_x86_64", "macosx64"),
            other => panic!("{other}: say which folder and archive it uses"),
        };
        assert_eq!(value(&text, "cef_dir"), dir, "{file}");
        assert!(
            pin.file.ends_with(&format!("_{platform}_minimal.tar.bz2")),
            "{file}: {}",
            pin.file
        );
    }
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
    for target in [
        "aarch64-unknown-linux-gnu",
        "aarch64-pc-windows-msvc",
        "i686-pc-windows-msvc",
    ] {
        let problem = cef_pin::pin_file(target).unwrap_err();
        assert!(problem.contains(target), "{problem}");
    }
    let problem = cef_pin::check_target(&test_pin(), "aarch64-apple-darwin").unwrap_err();
    assert!(problem.contains("aarch64-apple-darwin"), "{problem}");
}

/// The jobs of a workflow file: each `  name:` block under `jobs:`.
fn jobs(workflow: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    let body = workflow.lines().skip_while(|l| *l != "jobs:").skip(1);
    for line in body {
        let name = line
            .strip_prefix("  ")
            .filter(|l| !l.starts_with([' ', '#']))
            .and_then(|l| l.strip_suffix(':'));
        match name {
            Some(name) => out.push((name.to_owned(), String::new())),
            None => {
                if let Some((_, text)) = out.last_mut() {
                    if !line.trim_start().starts_with('#') {
                        text.push_str(line);
                        text.push('\n');
                    }
                }
            }
        }
    }
    out
}

#[test]
fn every_ci_job_that_compiles_the_app_requires_the_pinned_cef() {
    let dir = manifest_dir().join("../.github/workflows");
    let mut compiling = 0;
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        for (job, text) in jobs(&fs::read_to_string(&path).unwrap()) {
            let compiles = [
                "cargo build",
                "cargo clippy",
                "cargo test",
                "cargo rustc",
                "cargo tauri build",
                "ci-test-shards.sh",
            ]
            .iter()
            .any(|command| text.contains(command));
            if compiles {
                compiling += 1;
                assert!(
                    text.contains("QR_REQUIRE_PINNED_CEF=1"),
                    "{}: job {job} compiles without the CEF pin",
                    path.display()
                );
            }
        }
    }
    assert!(compiling >= 3, "the scan found {compiling} compiling jobs");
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
