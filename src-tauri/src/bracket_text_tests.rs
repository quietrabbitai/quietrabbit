// src-tauri/src/bracket_text_tests.rs
//
// Handoff 4 task 11: no user-facing message may show button text in square
// brackets, such as "[Try again] [Get help]". Nothing in the frontend turns
// bracket text into buttons (no code parses it; ChatPane and the error rows
// print the message as plain text), so it reached the screen literally.
// This scans the production part of every source file, the gate golden
// vectors and the frontend's English strings.

use regex::Regex;
use std::path::{Path, PathBuf};

fn rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            rs_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// Everything before a file's inline test module.
fn production_text(text: &str) -> &str {
    let re =
        Regex::new(r"(?m)^#\[cfg\(test\)\]\s*\n\s*(?:pub\(crate\)\s+)?mod\s+\w+\s*\{").unwrap();
    re.find(text).map_or(text, |m| &text[..m.start()])
}

/// Button-like bracket text: two or more words starting with a capital
/// ("[Try again]", "[Use local AI instead]"), or a lone action word.
fn label_re() -> Regex {
    Regex::new(
        r"\[(?:[A-Z][a-z']+(?: [A-Za-z'{}_]+)+|Review|Continue|Stop|Retry|Cancel|Keep|Help)\]",
    )
    .unwrap()
}

/// Bracket text that is not a button: a placeholder the draft check looks for, and the
/// one code puts in place of a speaker label in a draft (conductor/signoff.rs).
const NOT_A_LABEL: &[&str] = &["[Your Name]", "[Your name]"];

fn hits_in(rel: &str, text: &str, comments: bool, out: &mut Vec<String>) {
    let re = label_re();
    for (n, line) in text.lines().enumerate() {
        let trimmed = line.trim_start();
        if comments && (trimmed.starts_with("//") || trimmed.starts_with("#[")) {
            continue;
        }
        for m in re.find_iter(line) {
            if !NOT_A_LABEL.contains(&m.as_str()) {
                out.push(format!("{rel}:{}: {}", n + 1, m.as_str()));
            }
        }
    }
}

#[test]
fn no_user_facing_message_shows_bracket_button_text() {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let src = manifest.join("src");
    let mut files = Vec::new();
    rs_files(&src, &mut files);
    let mut hits = Vec::new();
    for path in files {
        let rel = path
            .strip_prefix(&src)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        if rel.ends_with("tests.rs") || rel.contains("/tests/") || rel == "test_support.rs" {
            continue;
        }
        let text = std::fs::read_to_string(&path).unwrap();
        hits_in(&rel, production_text(&text), true, &mut hits);
    }
    let golden = manifest.join("tests/golden");
    for entry in std::fs::read_dir(&golden).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|e| e == "json") {
            let text = std::fs::read_to_string(&path).unwrap();
            let rel = format!(
                "tests/golden/{}",
                path.file_name().unwrap().to_string_lossy()
            );
            hits_in(&rel, &text, false, &mut hits);
        }
    }
    let en = manifest.join("../frontend/src/i18n/en.json");
    if let Ok(text) = std::fs::read_to_string(&en) {
        hits_in("frontend/src/i18n/en.json", &text, false, &mut hits);
    }
    assert!(
        hits.is_empty(),
        "{} messages show bracket button text, which the app prints literally:\n{}",
        hits.len(),
        hits.join("\n")
    );
}

#[test]
fn the_scan_finds_a_label_and_leaves_types_and_placeholders_alone() {
    let mut hits = Vec::new();
    hits_in(
        "x.rs",
        "let a = \"Failed. [Try again] [Get help]\";\nlet b = \"[Open {name}]\";\nfn f(p: &[Pin], b: &[u8]) {}\n\
         let d = \"Dear [Your Name], data: [DONE]\";\n// a comment [Try again]\n",
        true,
        &mut hits,
    );
    assert_eq!(
        hits,
        vec![
            "x.rs:1: [Try again]",
            "x.rs:1: [Get help]",
            "x.rs:2: [Open {name}]"
        ]
    );
}
