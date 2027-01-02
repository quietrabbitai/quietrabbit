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
    assert_eq!(m.num_ctx("gemma4:12b"), Some(8192));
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
