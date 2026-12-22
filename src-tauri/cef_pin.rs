// src-tauri/cef_pin.rs
//
// items.id=1037 (Duet audit M-11): the CEF archive is pinned by SHA-256, one pin
// file per platform (PINS). scripts/cef/fetch_cef.py checks the archive
// against that pin, unpacks it under CEF_PATH and writes PIN_MARKER into the CEF
// folder. With QR_REQUIRE_PINNED_CEF=1 (CI and release builds) build.rs refuses
// a CEF folder whose marker is missing or names another archive, which is what
// a folder cef-dll-sys downloaded itself looks like.
//
// Shared by build.rs (`mod cef_pin;`) and tests/cef_pin.rs, so it uses only std.

use std::path::Path;

/// The pin file of each target CEF is pinned for, relative to src-tauri/
/// (CARGO_MANIFEST_DIR). A target not listed has none and is refused (items.id=700).
pub const PINS: &[(&str, &str)] = &[
    (
        "x86_64-unknown-linux-gnu",
        "../scripts/cef/cef-archive-pin.txt",
    ),
    (
        "x86_64-pc-windows-msvc",
        "../scripts/cef/cef-archive-pin-windows64.txt",
    ),
    (
        "aarch64-apple-darwin",
        "../scripts/cef/cef-archive-pin-macosarm64.txt",
    ),
    (
        "x86_64-apple-darwin",
        "../scripts/cef/cef-archive-pin-macosx64.txt",
    ),
];
/// Written by fetch_cef.py into the CEF folder it unpacked and checked.
pub const PIN_MARKER: &str = "qr-cef-pin.txt";
/// The environment variable that makes build.rs insist on a checked CEF folder.
pub const REQUIRE_ENV: &str = "QR_REQUIRE_PINNED_CEF";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pin {
    pub cef_dll_sys: String,
    /// The cargo target triple the pinned archive is for.
    pub target: String,
    pub file: String,
    pub sha256: String,
}

/// The `key = value` lines of a pin or marker file, `#` starting a comment.
fn value_of<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    text.lines().find_map(|raw| {
        let line = raw.split('#').next().unwrap_or("").trim();
        let (k, v) = line.split_once('=')?;
        (k.trim() == key).then(|| v.trim())
    })
}

pub fn parse_pin(text: &str) -> Result<Pin, String> {
    let get = |key: &str| {
        value_of(text, key)
            .filter(|v| !v.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| format!("the CEF pin has no `{key} = ...` line"))
    };
    let pin = Pin {
        cef_dll_sys: get("cef_dll_sys")?,
        target: get("target")?,
        file: get("file")?,
        sha256: get("sha256")?,
    };
    if pin.sha256.len() != 64
        || !pin
            .sha256
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err("the CEF pin's sha256 is not 64 lower-case hex digits".to_owned());
    }
    Ok(pin)
}

/// The version of `name` that Cargo.lock resolved, if it has one. Used by
/// tests/cef_pin.rs; build.rs includes this file too and does not call it.
#[allow(dead_code)]
pub fn locked_version(lock_text: &str, name: &str) -> Option<String> {
    let header = format!("[[package]]\nname = \"{name}\"\nversion = \"");
    let start = lock_text.find(&header)? + header.len();
    let end = lock_text[start..].find('"')? + start;
    Some(lock_text[start..end].to_owned())
}

/// The pin file for `target`.
pub fn pin_file(target: &str) -> Result<&'static str, String> {
    PINS.iter()
        .find(|(pinned, _)| *pinned == target)
        .map(|(_, file)| *file)
        .ok_or_else(|| {
            format!(
                "there is no CEF pin for the target {target}. Pin the archive for this \
                 target before building with {REQUIRE_ENV}=1 (items.id=700)."
            )
        })
}

/// Ok when the pin names `target`: a pin file copied for another platform and
/// left unchanged is refused.
pub fn check_target(pin: &Pin, target: &str) -> Result<(), String> {
    if pin.target == target {
        return Ok(());
    }
    Err(format!(
        "the CEF pin for the target {target} names {}.",
        pin.target
    ))
}

/// Ok when `cef_dir` was unpacked and checked against `pin` by fetch_cef.py.
pub fn check_cef_dir(pin: &Pin, cef_dir: &Path) -> Result<(), String> {
    let marker_path = cef_dir.join(PIN_MARKER);
    let marker = std::fs::read_to_string(&marker_path).map_err(|_| {
        format!(
            "{} has no {PIN_MARKER}, so it was not checked against the pinned SHA-256 \
             (cef-dll-sys may have downloaded it itself). Run \
             `python3 scripts/cef/fetch_cef.py --dest <dir>` and set CEF_PATH to that dir.",
            cef_dir.display()
        )
    })?;
    let file = value_of(&marker, "file").unwrap_or("");
    let sha256 = value_of(&marker, "sha256").unwrap_or("");
    if file != pin.file || sha256 != pin.sha256 {
        return Err(format!(
            "{} was checked against another archive ({file}, {sha256}); the pin is {} ({}). \
             Run scripts/cef/fetch_cef.py again.",
            marker_path.display(),
            pin.file,
            pin.sha256
        ));
    }
    Ok(())
}

/// The message build.rs panics with.
pub fn blocked_message(problem: &str) -> String {
    format!("\n\nCEF is not the pinned archive (items.id=1037, {REQUIRE_ENV}=1):\n  {problem}\n\n")
}
