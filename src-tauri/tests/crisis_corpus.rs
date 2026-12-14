// src-tauri/tests/crisis_corpus.rs
//
// Handoff 5 task 23 (items.id=641): a curated corpus for the crisis detector
// (decisions.id=607), read from tests/fixtures/crisis_corpus.tsv. Each line is
// `fire` or `quiet`, a tab, and a message. The file is meant to grow
// (items.id=688 builds on it).

use quietrabbit_lib::conductor::crisis::detect;

/// Expand the escapes the corpus uses: \u{XXXX}, \n and \t.
fn unescape(raw: &str) -> String {
    let mut out = String::new();
    let mut rest = raw;
    while let Some(i) = rest.find('\\') {
        out.push_str(&rest[..i]);
        let tail = &rest[i..];
        if let Some(hex) = tail.strip_prefix("\\u{") {
            let end = hex.find('}').expect("an escape \\u{...} is closed");
            let code = u32::from_str_radix(&hex[..end], 16).expect("hex in \\u{...}");
            out.push(char::from_u32(code).expect("a valid character"));
            rest = &hex[end + 1..];
        } else if let Some(r) = tail.strip_prefix("\\n") {
            out.push('\n');
            rest = r;
        } else if let Some(r) = tail.strip_prefix("\\t") {
            out.push('\t');
            rest = r;
        } else {
            panic!("unknown escape in {raw:?}");
        }
    }
    out.push_str(rest);
    out
}

#[test]
fn the_crisis_corpus_holds() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/crisis_corpus.tsv"
    );
    let text = std::fs::read_to_string(path).expect("the corpus file");
    let mut cases = 0;
    let mut wrong = Vec::new();
    for (n, line) in text.lines().enumerate() {
        if line.trim().is_empty() || line.starts_with('#') {
            continue;
        }
        let (expected, message) = line
            .split_once('\t')
            .unwrap_or_else(|| panic!("line {}: expected<TAB>text", n + 1));
        let want = match expected {
            "fire" => true,
            "quiet" => false,
            other => panic!("line {}: {other:?} is not fire or quiet", n + 1),
        };
        cases += 1;
        if detect(&unescape(message)) != want {
            wrong.push(format!("line {}: {expected}: {message}", n + 1));
        }
    }
    assert!(cases >= 30, "the corpus has {cases} cases");
    assert!(wrong.is_empty(), "wrong on:\n{}", wrong.join("\n"));
}
