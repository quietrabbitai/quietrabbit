// src-tauri/src/providers/curated_models.rs
//
// The curated set of local model tags QR's bundled Ollama sidecar may pull
// (items.id=856; decisions.id=840).
//
// TRUST BOUNDARY. QR must never load a model it did not pull from a curated,
// human-reviewed list, resolved against registry.ollama.ai and never against a
// user-suppliable registry host. A tag such as `host/name:tag` makes Ollama
// resolve against `host`, so the check is an EXACT allowlist, not a search for
// bad prefixes: a tag is acceptable only if it is byte-for-byte one of the
// entries below. No trimming, no case folding, no parsing.
//
// WHY A COMPILED-IN CONSTANT and not the seeded `providers` rows. The rows
// live in shared.db, which is unencrypted. Whoever can write that file can set
// `local_model_tag` to anything, and could add a matching row as well, so a
// check against the rows would not stop them. This list is part of the binary.
//
// KEEPING IT IN STEP. Every entry needs a seeded `providers` row
// (schema/shared_024.sql and later migrations) and every seeded local_model row
// needs an entry here; `seeded_local_model_rows_match_the_curated_set` fails
// the build when they drift in either direction. items.id=578 (curating more
// models) adds one line here per model. This list is deliberately NOT
// `evaluation::release_1_models()`: that is an evaluation list, and tying the
// trust boundary to it would widen the boundary whenever a model is added
// for evaluation.

/// Tags QR may pull. Exact match only; see the module comment.
pub const CURATED_LOCAL_MODEL_TAGS: &[&str] = &[
    "llama3.2:3b",
    "llama3.1:8b",
    "qwen2.5:7b",
    "gemma4:12b-it-q4_K_M",
];

/// A model QR now asks for under another of its names in Ollama's library.
pub struct RenamedModel {
    pub was: &'static str,
    pub now: &'static str,
}

/// Models whose name changed while the model did not: the pin is the same, so
/// a copy on disk under `was` is the model pinned under `now`. The start-up
/// reconciliation gives that copy its new name, with no download
/// (local_model_reconcile.rs). `was` stays the app's own name (is_compiled_name)
/// and has no pin, so nothing runs under it and no account can add it.
///
/// gemma4:12b (items.id=1105): on a Mac with an Apple chip, Ollama fetches a
/// second build under that name. See PINNED_MODEL_DIGESTS.
pub const RENAMED_MODELS: &[RenamedModel] = &[RenamedModel {
    was: "gemma4:12b",
    now: "gemma4:12b-it-q4_K_M",
}];

/// The name QR uses today for a model named in an older record.
pub fn current_name(tag: &str) -> &str {
    RENAMED_MODELS
        .iter()
        .find(|r| r.was == tag)
        .map_or(tag, |r| r.now)
}

/// The vision-OCR model ingestion runs (commands/ingest.rs). Not a curated
/// chat model: no providers row, never routed to, never offered as one. It can
/// be installed on its own (items.id=1090) and is pinned below like the curated
/// ones (items.id=1035 rider, Efficiency 15).
pub const OCR_MODEL_TAG: &str = "seriouswebby/paddleocr-vl-1.6:latest";

/// The model search by meaning runs (items.id=1098), an optional download. It
/// is the older EmbeddingGemma, chosen by the measurement of that item. Not a
/// chat model: no providers row, never routed to, never offered as one. The
/// vectors it made are marked with its digest (chat_search/meaning.rs).
pub const SEARCH_MODEL_TAG: &str = "embeddinggemma:latest";

/// items.id=1035 (M-6): the manifest digest each model QR runs must have.
/// Ollama reports a model's digest in `/api/tags` as the sha256 of its
/// manifest, so a tag that now points at different weights, or a model
/// replaced on disk through the sidecar's unauthenticated API, shows a
/// different digest. QR checks it after a pull and before every generate or
/// chat call, and refuses on any difference (fail closed).
///
/// A SECOND BUILD FOR MACS (items.id=1105). One name in Ollama's library can
/// hold several builds, and Ollama picks one by computer: a Mac with an Apple
/// chip prefers an MLX build where there is one (manifest/manifest.go,
/// runnerPreferences, 0.40.19). That build has another digest, so the app would
/// download it whole and then refuse it. RULE: before a model is pinned here,
/// check its name for a second Mac build. If it has one, pin a name that holds
/// only the build whose digest is pinned (usually the one that spells out the
/// quantization). The same check again when Ollama's pinned version changes.
///
/// State of each name, checked by Chat-PM on a Mac mini on 2027-01-01:
/// - gemma4:12b has a second build (MLX, c7597fc90b86...), so it is not used.
///   gemma4:12b-it-q4_K_M has the pinned digest in the registry, and a Mac asks
///   for the pinned file under it. A full download on a Mac is not tested.
/// - qwen2.5:7b, the search model and the image reader: a Mac asks for the
///   pinned file. llama3.1:8b and llama3.2:3b: equal by digest.
///
/// gemma4:12b-it-q4_K_M: the digest is that of the round 1 pull under
/// gemma4:12b, equal to what a second Ollama store listed on 2026-12-27.
///
/// Values: sha256 of the manifest body served by registry.ollama.ai on
/// 2026-12-14 (handoff 7 records). qwen2.5:7b was read from the registry
/// only. Changing a model means changing its line here, reviewed like a code
/// change.
pub const PINNED_MODEL_DIGESTS: &[(&str, &str)] = &[
    (
        "llama3.2:3b",
        "a80c4f17acd55265feec403c7aef86be0c25983ab279d83f3bcd3abbcb5b8b72",
    ),
    (
        "llama3.1:8b",
        "46e0c10c039e019119339687c3c1757cc81b9da49709a3b3924863ba87ca666e",
    ),
    (
        "qwen2.5:7b",
        "845dbda0ea48ed749caafd9e6037047aa19acfcfd82e704d7ca97d631a0b697e",
    ),
    (
        "gemma4:12b-it-q4_K_M",
        "6114515d63c17436a7c0417d82820ac65ad643e2806c5a3c89cb62846436ed0b",
    ),
    (
        SEARCH_MODEL_TAG,
        "85462619ee721b466c5927d109d4cb765861907d5417b9109caebc4e614679f1",
    ),
    (
        OCR_MODEL_TAG,
        "1869c3c942efa741250b7dada8dc4760db10fd46a52dc257afdf8f10134c2729",
    ),
];

/// The pinned digest for exactly `tag`, or `None` if QR has no pin for it
/// (and so must not run it).
pub fn pinned_digest(tag: &str) -> Option<&'static str> {
    PINNED_MODEL_DIGESTS
        .iter()
        .find(|(t, _)| *t == tag)
        .map(|(_, d)| *d)
}

/// Whether the app has a pin under `tag` in any spelling, or had one before the
/// model was renamed. Such a name is the app's own: an account's pin is never
/// read for it (providers::pin_set).
pub fn is_compiled_name(tag: &str) -> bool {
    PINNED_MODEL_DIGESTS
        .iter()
        .map(|(t, _)| *t)
        .chain(RENAMED_MODELS.iter().map(|r| r.was))
        .any(|t| t.eq_ignore_ascii_case(tag))
}

/// Whether the digest Ollama reports for an installed model is the pinned
/// one. Ollama writes it as bare hex; a `sha256:` prefix is accepted too.
/// Exact comparison otherwise (no case folding).
pub fn digest_matches_pin(tag: &str, reported: &str) -> bool {
    pinned_digest(tag).is_some_and(|pin| digest_is(pin, reported))
}

/// The same comparison against a pin already in hand.
pub fn digest_is(pin: &str, reported: &str) -> bool {
    reported.strip_prefix("sha256:").unwrap_or(reported) == pin
}

/// Whether `tag` is exactly one of [`CURATED_LOCAL_MODEL_TAGS`].
///
/// Everything else is refused: any registry host or path prefix
/// (`registry.ollama.ai/library/...`, `library/...`, `hf.co/...`,
/// `host:5000/name:tag`), a digest (`@sha256:...`), a different case, any
/// leading or trailing whitespace, an untagged name, a cloud tag, an empty
/// string and every tag nobody has curated.
pub fn is_curated_local_model_tag(tag: &str) -> bool {
    CURATED_LOCAL_MODEL_TAGS.contains(&tag)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// items.id=1035 (M-6): every curated tag and the OCR model have a pin,
    /// and every pin is a full lowercase sha256.
    #[test]
    fn every_model_qr_runs_has_a_digest_pin() {
        for tag in CURATED_LOCAL_MODEL_TAGS
            .iter()
            .chain([&OCR_MODEL_TAG, &SEARCH_MODEL_TAG])
        {
            let pin = pinned_digest(tag).unwrap_or_else(|| panic!("{tag} has no pin"));
            assert_eq!(pin.len(), 64, "{tag}");
            assert!(
                pin.bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
                "{tag}"
            );
        }
        assert_eq!(
            PINNED_MODEL_DIGESTS.len(),
            CURATED_LOCAL_MODEL_TAGS.len() + 2,
            "a pin for a model QR does not run widens nothing, but is a mistake"
        );
    }

    #[test]
    fn only_the_pinned_digest_matches() {
        let pin = pinned_digest("llama3.2:3b").unwrap();
        assert!(digest_matches_pin("llama3.2:3b", pin));
        assert!(digest_matches_pin("llama3.2:3b", &format!("sha256:{pin}")));
        assert!(!digest_matches_pin("llama3.2:3b", &pin.to_uppercase()));
        assert!(!digest_matches_pin("llama3.2:3b", &pin[..12]));
        assert!(!digest_matches_pin("llama3.2:3b", ""));
        assert!(!digest_matches_pin("llama3.1:8b", pin));
        assert!(!digest_matches_pin("llama3.2:1b", pin), "no pin, no match");
        assert_eq!(pinned_digest("llama3.2:latest"), None);
    }

    /// items.id=1105: under gemma4:12b a Mac with an Apple chip downloads
    /// another build than the pinned one, so QR asks for the name that holds
    /// only the pinned one.
    #[test]
    fn the_writing_model_has_the_name_with_one_build() {
        assert!(!is_curated_local_model_tag("gemma4:12b"));
        assert_eq!(pinned_digest("gemma4:12b"), None, "nothing runs under it");
        assert_eq!(
            pinned_digest("gemma4:12b-it-q4_K_M"),
            Some("6114515d63c17436a7c0417d82820ac65ad643e2806c5a3c89cb62846436ed0b")
        );
    }

    /// A renamed model keeps its pin under the new name only, and the old name
    /// stays the app's own.
    #[test]
    fn a_renamed_model_is_pinned_under_its_new_name_only() {
        assert!(!RENAMED_MODELS.is_empty());
        for r in RENAMED_MODELS {
            assert!(pinned_digest(r.now).is_some(), "{}", r.now);
            assert_eq!(pinned_digest(r.was), None, "{}", r.was);
            assert!(!is_curated_local_model_tag(r.was), "{}", r.was);
            assert!(is_compiled_name(&r.was.to_uppercase()), "{}", r.was);
            assert_eq!(current_name(r.was), r.now);
            assert_eq!(current_name(r.now), r.now);
        }
        assert_eq!(current_name("llama3.2:3b"), "llama3.2:3b");
    }

    /// items.id=1098: the search model is pulled and pinned, and is not a
    /// model a chat could be given.
    #[test]
    fn the_search_model_is_not_a_chat_model() {
        assert!(!is_curated_local_model_tag(SEARCH_MODEL_TAG));
    }

    #[test]
    fn every_curated_tag_is_accepted() {
        assert!(!CURATED_LOCAL_MODEL_TAGS.is_empty());
        for tag in CURATED_LOCAL_MODEL_TAGS {
            assert!(is_curated_local_model_tag(tag), "{tag}");
        }
        for tag in ["llama3.2:3b", "llama3.1:8b", "qwen2.5:7b"] {
            assert!(is_curated_local_model_tag(tag), "{tag}");
        }
    }

    /// Host and path prefixes are what decisions.id=840 is about: none may
    /// pass, however the tag after the prefix looks.
    #[test]
    fn host_and_path_prefixes_are_rejected() {
        for tag in [
            "registry.ollama.ai/library/llama3.2:3b",
            "https://registry.ollama.ai/library/llama3.2:3b",
            "http://evil.example/llama3.2:3b",
            "library/llama3.2:3b",
            "/llama3.2:3b",
            "./llama3.2:3b",
            "../llama3.2:3b",
            "hf.co/someone/model:latest",
            "evil.example/llama3.2:3b",
            "evil.example:5000/library/llama3.2:3b",
            "127.0.0.1:11434/llama3.2:3b",
            "localhost/llama3.2:3b",
            "user@evil.example/llama3.2:3b",
            "evil.example/ns/qwen2.5:7b",
            "ns/llama3.1:8b",
            "\\\\evil\\share\\llama3.1:8b",
        ] {
            assert!(!is_curated_local_model_tag(tag), "{tag}");
        }
    }

    #[test]
    fn uncurated_and_malformed_tags_are_rejected() {
        for tag in [
            "llama3.3:70b",
            "llama3.2:1b",
            "llama3.2",
            "llama3.2:latest",
            "qwen2.5",
            "gpt-oss:20b",
            "gpt-oss:cloud",
            "llama3.2:3b-cloud",
            "LLAMA3.2:3B",
            "Llama3.2:3b",
            " llama3.2:3b",
            "llama3.2:3b ",
            "llama3.2:3b\n",
            "\tllama3.2:3b",
            "llama3.2:3b\0",
            "llama3.2:3b@sha256:0000000000000000000000000000000000000000000000000000000000000000",
            "llama3.2:3b,llama3.1:8b",
            "llama3.2:3b/evil",
            "\"llama3.2:3b\"",
            "",
            ":",
            "llama3.2:",
            ":3b",
        ] {
            assert!(!is_curated_local_model_tag(tag), "{tag:?}");
        }
    }

    /// The constant and the seeded `providers` rows must agree in both
    /// directions (items.id=578 will add to both). Reads the rows through the
    /// real migrations, the same way the provider_store seeding test does.
    #[tokio::test]
    async fn seeded_local_model_rows_match_the_curated_set() {
        use sqlx::{sqlite::SqliteConnectOptions, ConnectOptions, Row};

        let mut conn = SqliteConnectOptions::new()
            .filename(":memory:")
            .connect()
            .await
            .expect("in-memory connection failed");
        crate::persistence::migrations::run_migrations(&mut conn, "shared", None)
            .await
            .expect("run shared migrations");

        let rows = sqlx::query(
            "SELECT local_model_tag FROM providers \
             WHERE provider_type = 'local_model' ORDER BY local_model_tag",
        )
        .fetch_all(&mut conn)
        .await
        .expect("read seeded local_model rows");

        let mut seeded: Vec<String> = rows
            .iter()
            .map(|r| {
                r.try_get::<Option<String>, _>("local_model_tag")
                    .expect("local_model_tag column")
                    .expect("a seeded local_model row must carry a local_model_tag")
            })
            .collect();
        seeded.sort();
        let mut curated: Vec<String> = CURATED_LOCAL_MODEL_TAGS
            .iter()
            .map(|t| (*t).to_owned())
            .collect();
        curated.sort();

        assert_eq!(
            seeded, curated,
            "seeded local_model rows and CURATED_LOCAL_MODEL_TAGS must list the same tags"
        );
        for tag in &seeded {
            assert!(is_curated_local_model_tag(tag), "{tag}");
        }
    }
}
