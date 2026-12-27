// items.id=1087 part one (decisions.id=1012 addendum of 2026-12-26): every review
// of text that leaves meets the high-risk patterns. They are raised inside gate3
// for KeptPrivate::RemovesSpans, and by the web search check. These scans fail when
// a gate3 caller or a Privacy Filter call appears that is not accounted for here.

use std::path::Path;

/// Every production source under src/, as (path from src/, text before the test
/// module). Test files are left out.
fn sources() -> Vec<(String, String)> {
    fn walk(dir: &Path, root: &Path, out: &mut Vec<(String, String)>) {
        for entry in std::fs::read_dir(dir).expect("read_dir") {
            let path = entry.expect("entry").path();
            if path.is_dir() {
                walk(&path, root, out);
                continue;
            }
            let name = path
                .strip_prefix(root)
                .expect("under src")
                .to_string_lossy()
                .replace('\\', "/");
            if !name.ends_with(".rs") || name.ends_with("_tests.rs") || name.ends_with("/tests.rs")
            {
                continue;
            }
            let text = std::fs::read_to_string(&path).expect("source");
            let production = text
                .replace("\r\n", "\n")
                .split("#[cfg(test)]\nmod tests {")
                .next()
                .unwrap_or_default()
                .lines()
                .filter(|l| !l.trim_start().starts_with("//"))
                .collect::<Vec<_>>()
                .join("\n");
            out.push((name, production));
        }
    }
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut out = Vec::new();
    walk(&root, &root, &mut out);
    out.sort();
    out
}

/// The files that hold `needle`, with how often.
fn holding(needle: &str) -> Vec<(String, usize)> {
    sources()
        .into_iter()
        .map(|(name, text)| (name, text.matches(needle).count()))
        .filter(|(_, n)| *n > 0)
        .collect()
}

fn files(list: &[(&str, usize)]) -> Vec<(String, usize)> {
    list.iter().map(|(f, n)| ((*f).to_owned(), *n)).collect()
}

/// A gate3 call whose answers build the text that leaves passes RemovesSpans, and
/// that is what raises the patterns. A new call must be added here: outgoing text
/// takes RemovesSpans; StopsContent is only for a step's promotion, which sends
/// nothing itself.
#[test]
fn every_gate3_caller_is_known_and_every_outgoing_one_raises_the_patterns() {
    let want = [
        ("commands/api_chat.rs", "KeptPrivate::RemovesSpans"),
        ("commands/consent.rs", "KeptPrivate::RemovesSpans"),
        ("conductor/executor.rs", "KeptPrivate::StopsContent"),
        ("conductor/step_review.rs", "KeptPrivate::RemovesSpans"),
    ];
    let calls = holding(".gate3(");
    assert_eq!(
        calls,
        files(&want.map(|(f, _)| (f, 1))),
        "a gate3 call was added or removed"
    );
    for (name, text) in sources() {
        let Some((_, kept)) = want.iter().find(|(f, _)| *f == name) else {
            continue;
        };
        let call = text.split(".gate3(").nth(1).expect("call");
        let args = call.split(".await").next().expect("args");
        assert!(args.contains(kept), "{name}: {args}");
    }
    // The only other way in is the gateway's own forwarder.
    assert_eq!(
        holding("gate3::gate3("),
        files(&[("conductor/privacy/mod.rs", 1)])
    );
}

/// A call to the Privacy Filter is a review. One that looks at text on its way out
/// must meet the patterns too. output_scan.rs is the one exception: it scans a
/// saved output on this computer and nothing leaves on its result.
#[test]
fn every_privacy_filter_call_is_known_and_every_outgoing_one_meets_the_patterns() {
    let callers: Vec<String> = sources()
        .into_iter()
        .filter(|(name, _)| name != "conductor/privacy/privacy_filter.rs")
        .filter(|(_, text)| {
            text.contains("run_classify_blocking") || text.contains("classify_chunked")
        })
        .map(|(name, _)| name)
        .collect();
    assert_eq!(
        callers,
        [
            "conductor/privacy/gate3.rs",
            "conductor/privacy/output_scan.rs",
            "conductor/web_search/check.rs",
        ]
    );
    for (name, text) in sources() {
        match name.as_str() {
            "conductor/privacy/gate3.rs" => {
                assert!(text.contains("with_high_risk(content_text, source_spans)"));
                assert!(text.contains("high_risk::locate_all("));
            }
            "conductor/web_search/check.rs" => {
                assert!(text.contains("high_risk::locate_all(query)"));
            }
            _ => {}
        }
    }
}
