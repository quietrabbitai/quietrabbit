// src-tauri/tests/cef_stage.rs
//
// items.id=996: the CEF staging a Linux release build runs, against a fake CEF
// directory and a fake `strip`. That build.rs calls it, and what the real strip
// does to the real libraries, is checked on built packages by
// scripts/cef/check_package.py.
#![cfg(unix)]

#[path = "../cef_stage.rs"]
mod cef_stage;

use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use cef_stage::{
    shipped_files, stage, Outcome, COPIED, MIN_LOCALES, NOT_SHIPPED, STAGE_DIR, STAMP_FILE,
    STRIPPED,
};

/// en-US, two named locales and fillers: as many as the floor asks for.
fn fixture_locales() -> Vec<String> {
    let named = ["en-US.pak", "de.pak", "de_FEMININE.pak"].map(str::to_owned);
    let fillers = (named.len()..220).map(|n| format!("x{n:03}.pak"));
    named.into_iter().chain(fillers).collect()
}

struct Fixture {
    _root: tempfile::TempDir,
    cef: PathBuf,
    resources: PathBuf,
    strip: PathBuf,
}

fn write(path: &Path, content: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

/// A `strip` that writes "stripped:<input>" to its -o argument. It is run as
/// `strip --strip-unneeded -o <out> <in>`.
fn fake_strip(path: &Path, body: &str) {
    let script = format!(
        "#!/bin/sh\n[ \"$1\" = --version ] && {{ echo 'fake strip 1'; exit 0; }}\n{body}\n"
    );
    // A child process writes it (items.id=1101): a program this process still
    // holds open for writing, or whose descriptor another test's fork carries,
    // cannot be started ("Text file busy").
    let status = Command::new("/bin/sh")
        .args([
            "-c",
            r#"printf %s "$1" > "$2" && chmod 755 "$2""#,
            "sh",
            &script,
        ])
        .arg(path)
        .status()
        .expect("run /bin/sh");
    assert!(status.success(), "could not write {path:?}: {status}");
}

const GOOD_STRIP: &str =
    "[ \"$1\" = --strip-unneeded ] && [ \"$2\" = -o ] || exit 2\n{ printf 'stripped:'; cat \"$4\"; } > \"$3\"";

fn fixture() -> Fixture {
    let root = tempfile::tempdir().unwrap();
    let cef = root.path().join("cef_linux_x86_64");
    for name in STRIPPED.iter().chain(COPIED.iter()) {
        write(&cef.join(name), name);
    }
    for name in NOT_SHIPPED {
        if ["cmake", "include", "libcef_dll"].contains(&name) {
            write(&cef.join(name).join("inside"), name);
        } else {
            write(&cef.join(name), name);
        }
    }
    for locale in fixture_locales() {
        write(&cef.join("locales").join(&locale), &locale);
    }
    let resources = root.path().join("resources");
    fs::create_dir_all(&resources).unwrap();
    let strip = root.path().join("strip");
    fake_strip(&strip, GOOD_STRIP);
    Fixture {
        _root: root,
        cef,
        resources,
        strip,
    }
}

impl Fixture {
    fn stage(&self) -> Result<Outcome, String> {
        stage(&self.cef, &self.resources, self.strip.as_os_str())
    }

    fn staged(&self, file: &str) -> PathBuf {
        self.resources.join(STAGE_DIR).join(file)
    }

    fn read_staged(&self, file: &str) -> String {
        fs::read_to_string(self.staged(file)).unwrap()
    }
}

fn tree(dir: &Path) -> Vec<String> {
    let mut out = Vec::new();
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name().into_string().unwrap();
        if entry.path().is_dir() {
            out.extend(tree(&entry.path()).iter().map(|n| format!("{name}/{n}")));
        } else {
            out.push(name);
        }
    }
    out.sort();
    out
}

/// The list approved in decisions.id=981, spelled out: a change to the
/// constants has to change this too.
#[test]
fn the_stage_holds_exactly_the_approved_files() {
    let f = fixture();
    assert_eq!(f.stage(), Ok(Outcome::Staged));
    let (locales, others): (Vec<String>, Vec<String>) = tree(&f.resources.join(STAGE_DIR))
        .into_iter()
        .partition(|file| file.starts_with("locales/"));
    assert_eq!(
        others,
        [
            "CREDITS.html",
            "chrome_100_percent.pak",
            "chrome_200_percent.pak",
            "icudtl.dat",
            "libcef.so",
            "libvk_swiftshader.so",
            "libvulkan.so.1",
            "resources.pak",
            "v8_context_snapshot.bin",
            "vk_swiftshader_icd.json",
        ]
    );
    let mut wanted: Vec<String> = fixture_locales()
        .iter()
        .map(|name| format!("locales/{name}"))
        .collect();
    wanted.sort();
    assert_eq!(locales, wanted);
    // The stamp is beside the stage, so it is not packaged.
    assert!(f.resources.join(STAMP_FILE).is_file());
}

#[test]
fn only_the_three_libraries_are_stripped_and_the_originals_are_untouched() {
    let f = fixture();
    let before = tree(&f.cef);
    f.stage().unwrap();
    for name in ["libcef.so", "libvk_swiftshader.so", "libvulkan.so.1"] {
        assert_eq!(f.read_staged(name), format!("stripped:{name}"));
        assert_eq!(fs::read_to_string(f.cef.join(name)).unwrap(), name);
    }
    for name in COPIED {
        assert_eq!(f.read_staged(name), name);
    }
    assert_eq!(tree(&f.cef), before);
}

#[test]
fn every_missing_file_fails_the_stage() {
    let names: Vec<&str> = STRIPPED
        .iter()
        .chain(COPIED.iter())
        .copied()
        .chain(["locales/en-US.pak"])
        .collect();
    for name in names {
        let f = fixture();
        fs::remove_file(f.cef.join(name)).unwrap();
        let problem = f.stage().expect_err(name);
        assert!(problem.contains("missing"), "{problem}");
        assert!(problem.contains(name), "{problem}");
        assert!(!f.resources.join(STAGE_DIR).exists());
        assert!(!f.resources.join(STAMP_FILE).exists());
    }
}

#[test]
fn fewer_locales_than_the_floor_fail_the_stage_and_more_are_fine() {
    assert_eq!(MIN_LOCALES, 220);

    let f = fixture();
    fs::remove_file(f.cef.join("locales/de.pak")).unwrap();
    let problem = f.stage().expect_err("one locale short");
    assert!(problem.contains("219 locale files"), "{problem}");
    assert!(
        problem.contains("a CEF bump changed the locale set"),
        "{problem}"
    );
    assert!(problem.contains("Decide"), "{problem}");
    assert!(!f.resources.join(STAGE_DIR).exists());
    assert!(!f.resources.join(STAMP_FILE).exists());

    let f = fixture();
    write(&f.cef.join("locales/zz.pak"), "zz.pak");
    assert_eq!(f.stage(), Ok(Outcome::Staged));
    assert!(f.staged("locales/zz.pak").is_file());
}

#[test]
fn an_unexpected_file_fails_the_stage() {
    for extra in [
        "libEGL.so",
        "new_100_percent.pak",
        "newdir/file",
        "locales/readme.txt",
        "locales/sub/x.pak",
    ] {
        let f = fixture();
        write(&f.cef.join(extra), "new");
        let problem = f.stage().expect_err(extra);
        assert!(problem.contains("unexpected"), "{problem}");
        let top = extra.trim_start_matches("locales/");
        let top = top.split('/').next().unwrap();
        assert!(problem.contains(top), "{problem}");
        assert!(!f.resources.join(STAGE_DIR).exists());
    }
}

#[test]
fn the_not_shipped_names_are_allowed_to_be_absent() {
    let f = fixture();
    fs::remove_file(f.cef.join("chrome-sandbox")).unwrap();
    fs::remove_dir_all(f.cef.join("include")).unwrap();
    assert!(shipped_files(&f.cef)
        .unwrap()
        .iter()
        .all(|file| !NOT_SHIPPED.contains(&file.as_str())));
}

#[test]
fn a_failed_strip_leaves_no_stage_and_no_temporary_directory() {
    for body in [
        "echo boom >&2; exit 1",
        // Part of a file, then a failure: only the exit status gives it away.
        "printf partial > \"$3\"; exit 1",
        ": > \"$3\"",
        "exit 0",
    ] {
        let f = fixture();
        fake_strip(&f.strip, body);
        assert!(f.stage().is_err(), "{body}");
        assert_eq!(fs::read_dir(&f.resources).unwrap().count(), 0, "{body}");
    }
}

#[test]
fn a_missing_strip_program_fails_the_stage() {
    let f = fixture();
    let problem = stage(&f.cef, &f.resources, OsStr::new("/nonexistent/strip")).unwrap_err();
    assert!(problem.contains("binutils"), "{problem}");
}

#[test]
fn an_unchanged_input_is_not_staged_again() {
    let f = fixture();
    f.stage().unwrap();
    // A strip that now fails shows nothing was run.
    fake_strip(&f.strip, "exit 1");
    assert_eq!(f.stage(), Ok(Outcome::UpToDate));
}

#[test]
fn a_changed_source_or_a_damaged_stage_is_staged_again() {
    type Change = fn(&Fixture);
    let changes: [(&str, Change); 6] = [
        ("a source changed", |f| {
            write(&f.cef.join("icudtl.dat"), "a newer icudtl.dat")
        }),
        ("another CEF archive", |f| {
            write(&f.cef.join("archive.json"), "another")
        }),
        ("a staged file is gone", |f| {
            fs::remove_file(f.staged("resources.pak")).unwrap()
        }),
        ("a staged file was cut short", |f| {
            write(&f.staged("libcef.so"), "s")
        }),
        ("a stray file is in the stage", |f| {
            write(&f.staged("libEGL.so"), "stray")
        }),
        ("the stamp is gone", |f| {
            fs::remove_file(f.resources.join(STAMP_FILE)).unwrap()
        }),
    ];
    for (what, change) in changes {
        let f = fixture();
        f.stage().unwrap();
        change(&f);
        assert_eq!(f.stage(), Ok(Outcome::Staged), "{what}");
        assert!(!f.staged("libEGL.so").exists(), "{what}");
        assert_eq!(f.read_staged("libcef.so"), "stripped:libcef.so", "{what}");
    }
}

#[test]
fn only_its_own_output_is_removed() {
    let f = fixture();
    let other = f.resources.join("ollama/bin/qr-ollama");
    write(&other, "keep");
    write(&f.resources.join("cefx/keep"), "keep");
    write(
        &f.resources.join("cef.tmp-1/partial"),
        "left by a killed build",
    );
    f.stage().unwrap();
    assert!(other.is_file());
    assert!(f.resources.join("cefx/keep").is_file());
    assert!(!f.resources.join("cef.tmp-1").exists());
}

/// The Linux config names the stage this code fills.
#[test]
fn the_linux_config_ships_the_stage_where_the_rpath_looks() {
    let conf: serde_json::Value =
        serde_json::from_str(include_str!("../tauri.linux.conf.json")).unwrap();
    assert_eq!(
        conf["bundle"]["resources"][cef_stage::RESOURCE_ENTRY],
        format!("{STAGE_DIR}/")
    );
    // An AppImage also carries the stage flat in usr/lib: linuxdeploy points
    // the binary at usr/lib, and AppRun puts it first on LD_LIBRARY_PATH, so
    // that libcef.so is the one loaded and its data must be beside it.
    assert_eq!(
        conf["bundle"]["linux"]["appimage"]["files"]["usr/lib"],
        format!("resources/{STAGE_DIR}")
    );
}
