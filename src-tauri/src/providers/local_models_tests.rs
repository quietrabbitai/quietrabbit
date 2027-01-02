// items.id=753: the shipped model file and what reads it.

use super::*;

fn changed(from: &str, to: &str) -> String {
    assert!(
        BUNDLED_TEXT.contains(from),
        "the file no longer holds {from}"
    );
    BUNDLED_TEXT.replacen(from, to, 1)
}

#[test]
fn the_shipped_file_reads_and_holds_todays_names() {
    let m = bundled().expect("block_data/local_models.json reads");
    assert_eq!(m.for_task("code"), "qwen2.5:7b");
    assert_eq!(m.for_task("quick_response"), "llama3.2:3b");
    assert_eq!(m.for_task("summarization"), "llama3.2:3b");
    assert_eq!(m.for_task("creative_writing"), "llama3.1:8b");
    assert_eq!(m.for_task("generic"), "llama3.1:8b");
    assert_eq!(m.roles.writing, "card8");
    assert_eq!(m.num_ctx("llama3.2:3b"), Some(4096));
    assert_eq!(m.num_ctx("llama3.1:8b"), Some(8192));
    assert_eq!(m.num_ctx("qwen2.5:7b"), Some(8192));
    assert_eq!(m.num_ctx("gemma4:12b-it-q4_K_M"), Some(8192));
    assert_eq!(m.num_ctx("not-a-model:1b"), None);
    assert_eq!(m.judges, ["llama3.1:8b", "qwen2.5:7b"]);
    assert_eq!(
        m.startup_evaluation,
        ["llama3.2:3b", "llama3.1:8b", "qwen2.5:7b"]
    );
    assert_eq!(m.web_search_calibrated, ["llama3.1:8b"]);
}

/// The brief's test: changing the file alone changes the model.
#[test]
fn changing_the_file_alone_changes_the_model() {
    let text = changed(r#""chat": "llama3.1:8b""#, r#""chat": "qwen2.5:7b""#);
    let m = LocalModels::parse(&text).unwrap();
    assert_eq!(m.for_task("creative_writing"), "qwen2.5:7b");
    assert_eq!(m.for_task("quick_response"), "llama3.2:3b");

    let text = changed(
        r#""internal": "llama3.2:3b""#,
        r#""internal": "llama3.1:8b""#,
    );
    assert_eq!(
        LocalModels::parse(&text).unwrap().for_task("summarization"),
        "llama3.1:8b"
    );

    let text = changed(
        r#"{ "tag": "llama3.2:3b", "num_ctx": 4096 }"#,
        r#"{ "tag": "llama3.2:3b", "num_ctx": 6144 }"#,
    );
    assert_eq!(
        LocalModels::parse(&text).unwrap().num_ctx("llama3.2:3b"),
        Some(6144)
    );
}

#[test]
fn every_model_of_the_file_may_be_pulled_and_is_pinned() {
    use crate::providers::curated_models::{is_curated_local_model_tag, pinned_digest};
    let m = bundled().unwrap();
    for model in &m.models {
        assert!(is_curated_local_model_tag(&model.tag), "{}", model.tag);
        assert!(pinned_digest(&model.tag).is_some(), "{}", model.tag);
    }
}

/// The curated set is the file's models plus the writing profiles' models, in
/// both directions: a model nobody uses is not curated, and a used one is.
#[test]
fn the_curated_set_is_the_models_the_file_uses() {
    let m = bundled().unwrap();
    let mut used: Vec<&str> = m.models.iter().map(|x| x.tag.as_str()).collect();
    used.extend(
        crate::conductor::writing_profile::profiles()
            .iter()
            .map(|p| p.model_tag.as_str()),
    );
    used.sort_unstable();
    let mut curated = crate::providers::curated_models::CURATED_LOCAL_MODEL_TAGS.to_vec();
    curated.sort_unstable();
    assert_eq!(used, curated);
}

/// Why web search offers would stop for the chat role's model, if they would.
fn web_search_would_stop(m: &LocalModels) -> Option<String> {
    let chat = m.for_task("generic");
    (!m.web_search_calibrated.iter().any(|t| t == chat)).then(|| {
        format!(
            "web search offers would stop for the chat model {chat}: it is not in \
             web_search_calibrated (block_data/local_models.json). Calibrate it first."
        )
    })
}

/// Jason, 2027-01-02 (items.id=753): changing the chat model must not turn web
/// search off unnoticed.
#[test]
fn the_chat_model_is_calibrated_for_web_search() {
    assert_eq!(web_search_would_stop(&bundled().unwrap()), None);
    // The check notices another chat model.
    let text = changed(r#""chat": "llama3.1:8b""#, r#""chat": "qwen2.5:7b""#);
    let stops = web_search_would_stop(&LocalModels::parse(&text).unwrap());
    assert!(stops.is_some_and(|why| why.contains("qwen2.5:7b")));
}

#[test]
fn a_file_that_names_an_unknown_model_is_refused() {
    for (from, to) in [
        (r#""chat": "llama3.1:8b""#, r#""chat": "llama9:1b""#),
        (r#""code": "qwen2.5:7b""#, r#""code": """#),
        (r#""judges": ["llama3.1:8b""#, r#""judges": ["llama9:1b""#),
        (
            r#""web_search_calibrated": ["llama3.1:8b"]"#,
            r#""web_search_calibrated": ["gemma4:12b"]"#,
        ),
        (
            r#""startup_evaluation": ["llama3.2:3b""#,
            r#""startup_evaluation": ["llama3.2:1b""#,
        ),
        (r#""writing": "card8""#, r#""writing": "card9""#),
        (r#""num_ctx": 4096"#, r#""num_ctx": 0"#),
        (
            r#"{ "tag": "qwen2.5:7b", "num_ctx": 8192 }"#,
            r#"{ "tag": "llama3.1:8b", "num_ctx": 8192 }"#,
        ),
        (r#""num_ctx": 4096"#, r#""num_ctx": 4096, "size": 1"#),
    ] {
        let text = changed(from, to);
        assert!(LocalModels::parse(&text).is_err(), "{to} was accepted");
    }
}

// -- no model name in production code ---------------------------------------

/// Files that may name a model: the trust boundary (which tags may be pulled,
/// and their digest pins). The data files are not source.
const MAY_NAME_A_MODEL: &[&str] = &["providers/curated_models.rs"];

fn src_dir() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src")
}

fn rs_files(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            rs_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

fn rel(path: &std::path::Path) -> String {
    path.strip_prefix(src_dir())
        .unwrap()
        .to_string_lossy()
        .replace('\\', "/")
}

/// Source files and folders compiled only for tests: every module declared
/// `#[cfg(test)] mod name;` (with or without `#[path]`), and the test files.
fn test_only(files: &[std::path::PathBuf]) -> Vec<String> {
    let decl = regex::Regex::new(
        r#"(?m)^\s*#\[cfg\(test\)\]\s*\n(?:\s*#\[path\s*=\s*"([^"]+)"\]\s*\n)?\s*(?:pub(?:\([a-z]+\))?\s+)?mod\s+(\w+)\s*;"#,
    )
    .unwrap();
    let mut out = Vec::new();
    for path in files {
        let r = rel(path);
        let text = std::fs::read_to_string(path).unwrap();
        let file_dir = r.rsplit_once('/').map_or("", |(d, _)| d).to_owned();
        let name = r.rsplit('/').next().unwrap();
        let child_dir = if ["mod.rs", "lib.rs", "main.rs"].contains(&name) {
            file_dir.clone()
        } else {
            r.trim_end_matches(".rs").to_owned()
        };
        let join = |d: &str, f: &str| {
            if d.is_empty() {
                f.to_owned()
            } else {
                format!("{d}/{f}")
            }
        };
        for c in decl.captures_iter(&text) {
            if let Some(p) = c.get(1) {
                out.push(join(&file_dir, p.as_str()));
            } else {
                let m = &c[2];
                out.push(join(&child_dir, &format!("{m}.rs")));
                out.push(join(&child_dir, m) + "/");
            }
        }
    }
    out
}

fn is_test_file(rel: &str) -> bool {
    rel.ends_with("tests.rs") || rel.contains("/tests/") || rel == "test_support.rs"
}

/// Everything before a file's inline test module, comment lines blanked.
fn production_lines(text: &str) -> Vec<(usize, &str)> {
    let module =
        regex::Regex::new(r"(?m)^#\[cfg\(test\)\]\s*\n\s*(?:pub\(crate\)\s+)?mod\s+\w+\s*\{")
            .unwrap();
    let code = module.find(text).map_or(text, |m| &text[..m.start()]);
    code.lines()
        .enumerate()
        .filter(|(_, l)| !l.trim_start().starts_with("//"))
        .map(|(i, l)| (i + 1, l))
        .collect()
}

/// Every name the app knows for a local model, and any string literal that
/// looks like one of the model families it has used or tested.
fn names() -> (Vec<String>, regex::Regex) {
    let m = bundled().unwrap();
    let mut names: Vec<String> = m.models.iter().map(|x| x.tag.clone()).collect();
    for p in crate::conductor::writing_profile::profiles() {
        names.push(p.model_tag.clone());
        names.push(p.provider_id.clone());
    }
    names.extend(
        crate::providers::curated_models::PINNED_MODEL_DIGESTS
            .iter()
            .map(|(t, _)| (*t).to_owned()),
    );
    let family = regex::Regex::new(
        r#""(?:[a-z0-9._-]+/)?(?:ollama:)?(?:llama|qwen|gemma|granite|mistral|phi|deepseek|embeddinggemma|paddleocr|nomic-embed)[a-z0-9.-]*:[a-z0-9._-]+""#,
    )
    .unwrap();
    (names, family)
}

/// items.id=753: no production code outside the pins names a local model. A
/// model is named in block_data/local_models.json or its writing profile.
#[test]
fn no_production_code_names_a_local_model() {
    let mut files = Vec::new();
    rs_files(&src_dir(), &mut files);
    let skipped = test_only(&files);
    let (names, family) = names();
    let mut offenders = Vec::new();
    for path in &files {
        let r = rel(path);
        if is_test_file(&r)
            || MAY_NAME_A_MODEL.contains(&r.as_str())
            || skipped
                .iter()
                .any(|s| r == *s || (s.ends_with('/') && r.starts_with(s.as_str())))
        {
            continue;
        }
        let text = std::fs::read_to_string(path).unwrap();
        for (n, line) in production_lines(&text) {
            let quoted = names
                .iter()
                .any(|name| line.contains(&format!("\"{name}\"")));
            if quoted || family.is_match(line) {
                offenders.push(format!("{r}:{n}: {}", line.trim()));
            }
        }
    }
    assert!(
        offenders.is_empty(),
        "a local model is named in code; name it in block_data/local_models.json:\n{}",
        offenders.join("\n")
    );
}

/// The scan itself: the cuts it makes, and that it sees a name.
#[test]
fn the_scan_skips_tests_and_comments_only() {
    let (names, family) = names();
    let text = "const A: &str = \"llama3.2:3b\";\n// \"qwen2.5:7b\"\nfn f() {}\n\
                #[cfg(test)]\nmod tests {\n    const B: &str = \"gemma4:12b\";\n}\n";
    let lines = production_lines(text);
    assert_eq!(lines.len(), 2);
    assert!(names
        .iter()
        .any(|n| lines[0].1.contains(&format!("\"{n}\""))));
    assert!(family.is_match(r#"let m = "granite4.2:3b";"#));
    assert!(family.is_match(r#"let p = "ollama:gemma4:12b";"#));
    assert!(!family.is_match(r#"let k = "task:code";"#));
    let mut files = Vec::new();
    rs_files(&src_dir(), &mut files);
    let skipped = test_only(&files);
    for known in [
        "conductor/web_search/measure.rs",
        "conductor/facts/quality.rs",
        "conductor/instruction_pieces_measure.rs",
        "providers/local_models_tests.rs",
    ] {
        assert!(skipped.iter().any(|s| s == known), "{known} not skipped");
    }
    assert!(!skipped.iter().any(|s| s == "conductor/executor.rs"));
}
