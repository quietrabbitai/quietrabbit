// src-tauri/cef_stage.rs
//
// items.id=996, decisions.id=981: stages the CEF runtime that a Linux release
// package carries into resources/cef/. build.rs includes this file with `mod`
// and tests/cef_stage.rs with `#[path]` (a build script has no test target of
// its own), so keep it free of anything that needs the build-script
// environment.
//
// resources/ is build.rs's own: this file writes and removes only
// resources/cef/, resources/cef.tmp-*/ and resources/cef-stage.json. The CEF
// directory it reads from is cargo's cache and is never written.

use std::ffi::OsStr;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::time::UNIX_EPOCH;

/// The bundle.resources entry (tauri.linux.conf.json) that ships the stage as
/// <resource_dir>/cef/.
pub const RESOURCE_ENTRY: &str = "resources/cef/";
/// The staged directory, under resources/.
pub const STAGE_DIR: &str = "cef";
/// The stamp, beside the staged directory and not inside it, so it is never
/// packaged.
pub const STAMP_FILE: &str = "cef-stage.json";
const TMP_PREFIX: &str = "cef.tmp-";

/// Libraries that are stripped into the stage. The distribution ships them with
/// their debug sections (libcef.so alone is about 1.5 GB).
pub const STRIPPED: [&str; 3] = ["libcef.so", "libvk_swiftshader.so", "libvulkan.so.1"];
/// Files copied as they are.
pub const COPIED: [&str; 7] = [
    "vk_swiftshader_icd.json",
    "v8_context_snapshot.bin",
    "icudtl.dat",
    "resources.pak",
    "chrome_100_percent.pak",
    "chrome_200_percent.pak",
    "CREDITS.html",
];
/// Every *.pak in this directory is shipped.
pub const LOCALES_DIR: &str = "locales";
/// The one locale Chromium falls back to.
pub const REQUIRED_LOCALE: &str = "en-US.pak";
/// The fewest *.pak files LOCALES_DIR may hold: the count CEF 156.0.15 and 158.0.7 carry.
/// Locales are not listed by name, so this is what notices a CEF bump that
/// drops languages. More is fine.
pub const MIN_LOCALES: usize = 220;
/// What the distribution also holds and QR does not ship: build inputs, and
/// the SUID sandbox helper (QR uses the user-namespace sandbox only,
/// decisions.id=984).
pub const NOT_SHIPPED: [&str; 6] = [
    "chrome-sandbox",
    "CMakeLists.txt",
    "archive.json",
    "cmake",
    "include",
    "libcef_dll",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Staged,
    UpToDate,
}

fn names_in(dir: &Path) -> Result<Vec<String>, String> {
    let mut names = Vec::new();
    for entry in fs::read_dir(dir).map_err(|e| format!("cannot read {dir:?}: {e}"))? {
        let entry = entry.map_err(|e| format!("cannot read {dir:?}: {e}"))?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|n| format!("unexpected file name {n:?} in {dir:?}"))?;
        names.push(name);
    }
    names.sort();
    Ok(names)
}

/// The files to ship, as paths relative to both the CEF directory and the
/// stage. An error for a missing file, and for anything the distribution holds
/// that is on neither list: a file added by a CEF bump is looked at before it
/// is shipped or left out.
pub fn shipped_files(cef_dir: &Path) -> Result<Vec<String>, String> {
    let mut unexpected: Vec<String> = Vec::new();
    for name in names_in(cef_dir)? {
        let known = STRIPPED.contains(&name.as_str())
            || COPIED.contains(&name.as_str())
            || NOT_SHIPPED.contains(&name.as_str())
            || name == LOCALES_DIR;
        if !known {
            unexpected.push(name);
        }
    }

    let mut files: Vec<String> = Vec::new();
    let mut missing: Vec<String> = Vec::new();
    for name in STRIPPED.iter().chain(COPIED.iter()) {
        if cef_dir.join(name).is_file() {
            files.push((*name).to_owned());
        } else {
            missing.push((*name).to_owned());
        }
    }

    let locales = cef_dir.join(LOCALES_DIR);
    let mut locale_count = 0;
    if locales.join(REQUIRED_LOCALE).is_file() {
        for name in names_in(&locales)? {
            let relative = format!("{LOCALES_DIR}/{name}");
            if name.ends_with(".pak") && locales.join(&name).is_file() {
                files.push(relative);
                locale_count += 1;
            } else {
                unexpected.push(relative);
            }
        }
    } else {
        missing.push(format!("{LOCALES_DIR}/{REQUIRED_LOCALE}"));
    }

    if !missing.is_empty() {
        return Err(format!("missing from {cef_dir:?}: {}", missing.join(", ")));
    }
    if !unexpected.is_empty() {
        return Err(format!(
            "unexpected in {cef_dir:?}: {}. A new CEF runtime file must be added to the \
             shipped or the not-shipped list in cef_stage.rs",
            unexpected.join(", ")
        ));
    }
    if locale_count < MIN_LOCALES {
        return Err(format!(
            "{locale_count} locale files in {locales:?}, fewer than {MIN_LOCALES}: a CEF bump \
             changed the locale set. Decide whether to ship the smaller set, then change \
             MIN_LOCALES in cef_stage.rs"
        ));
    }
    Ok(files)
}

fn strip_version(strip: &OsStr) -> Result<String, String> {
    let output = Command::new(strip)
        .arg("--version")
        .output()
        .map_err(|e| format!("cannot run {strip:?} (install binutils): {e}"))?;
    if !output.status.success() {
        return Err(format!("{strip:?} --version failed: {}", output.status));
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .next()
        .unwrap_or_default()
        .to_owned())
}

/// What the stage was made from. A different CEF, strip or file list gives a
/// different value.
fn inputs(cef_dir: &Path, files: &[String], strip: &OsStr) -> Result<serde_json::Value, String> {
    let archive = fs::read_to_string(cef_dir.join("archive.json")).unwrap_or_default();
    let mut sources = serde_json::Map::new();
    for file in files {
        let path = cef_dir.join(file);
        let meta = fs::metadata(&path).map_err(|e| format!("cannot read {path:?}: {e}"))?;
        let modified = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_nanos().to_string())
            .unwrap_or_default();
        sources.insert(file.clone(), serde_json::json!([meta.len(), modified]));
    }
    Ok(serde_json::json!({
        "archive": archive,
        "strip": strip_version(strip)?,
        "stripped": STRIPPED,
        "sources": sources,
    }))
}

/// The size of every file under `dir`, keyed by its relative path.
fn sizes(dir: &Path) -> Result<serde_json::Map<String, serde_json::Value>, String> {
    fn walk(
        root: &Path,
        dir: &Path,
        out: &mut serde_json::Map<String, serde_json::Value>,
    ) -> Result<(), String> {
        for name in names_in(dir)? {
            let path = dir.join(name);
            let meta =
                fs::symlink_metadata(&path).map_err(|e| format!("cannot read {path:?}: {e}"))?;
            if meta.is_dir() {
                walk(root, &path, out)?;
            } else {
                let relative = path.strip_prefix(root).map_err(|e| e.to_string())?;
                out.insert(relative.to_string_lossy().into_owned(), meta.len().into());
            }
        }
        Ok(())
    }
    let mut out = serde_json::Map::new();
    walk(dir, dir, &mut out)?;
    Ok(out)
}

fn is_current(resources: &Path, inputs: &serde_json::Value) -> bool {
    let Ok(text) = fs::read_to_string(resources.join(STAMP_FILE)) else {
        return false;
    };
    let Ok(stamp) = serde_json::from_str::<serde_json::Value>(&text) else {
        return false;
    };
    let Ok(staged) = sizes(&resources.join(STAGE_DIR)) else {
        return false;
    };
    stamp["inputs"] == *inputs && stamp["staged"] == serde_json::Value::Object(staged)
}

fn remove_if_present(path: &Path) -> Result<(), String> {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return Ok(());
    };
    let removed = if meta.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    };
    removed.map_err(|e| format!("cannot remove {path:?}: {e}"))
}

fn fill(cef_dir: &Path, into: &Path, files: &[String], strip: &OsStr) -> Result<(), String> {
    fs::create_dir_all(into.join(LOCALES_DIR))
        .map_err(|e| format!("cannot create {into:?}: {e}"))?;
    for file in files {
        let from = cef_dir.join(file);
        let to = into.join(file);
        if STRIPPED.contains(&file.as_str()) {
            // -o: the result goes to the stage, the cached original stays as it is.
            let status = Command::new(strip)
                .arg("--strip-unneeded")
                .arg("-o")
                .arg(&to)
                .arg(&from)
                .status()
                .map_err(|e| format!("cannot run {strip:?}: {e}"))?;
            if !status.success() {
                return Err(format!("{strip:?} failed on {from:?}: {status}"));
            }
            if !fs::metadata(&to).is_ok_and(|m| m.len() > 0) {
                return Err(format!("{strip:?} wrote nothing for {from:?}"));
            }
        } else {
            fs::copy(&from, &to).map_err(|e| format!("cannot copy {from:?} to {to:?}: {e}"))?;
        }
    }
    Ok(())
}

/// Fills <resources>/cef/ from `cef_dir`, or leaves it alone when the stamp
/// shows it was made from the same inputs and every staged file still has its
/// size. The file lists are checked on every call.
pub fn stage(cef_dir: &Path, resources: &Path, strip: &OsStr) -> Result<Outcome, String> {
    let files = shipped_files(cef_dir)?;
    let inputs = inputs(cef_dir, &files, strip)?;
    if is_current(resources, &inputs) {
        return Ok(Outcome::UpToDate);
    }

    // What an interrupted run left behind.
    for name in names_in(resources)? {
        if name.starts_with(TMP_PREFIX) {
            remove_if_present(&resources.join(name))?;
        }
    }

    // Built beside the old stage and renamed, so a failed run leaves no partial
    // resources/cef/.
    let tmp = resources.join(format!("{TMP_PREFIX}{}", std::process::id()));
    if let Err(e) = fill(cef_dir, &tmp, &files, strip) {
        let _ = remove_if_present(&tmp);
        return Err(e);
    }

    // The stamp goes first and comes back last: no stamp means not current.
    let stamp_path = resources.join(STAMP_FILE);
    let dest = resources.join(STAGE_DIR);
    remove_if_present(&stamp_path)?;
    remove_if_present(&dest)?;
    fs::rename(&tmp, &dest).map_err(|e| format!("cannot rename {tmp:?} to {dest:?}: {e}"))?;
    let stamp = serde_json::json!({ "inputs": inputs, "staged": sizes(&dest)? });
    fs::write(&stamp_path, stamp.to_string())
        .map_err(|e| format!("cannot write {stamp_path:?}: {e}"))?;
    Ok(Outcome::Staged)
}
