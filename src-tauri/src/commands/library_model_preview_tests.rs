// items.id=1062 B4: the preview of a library model, against a loopback registry.
// Model names are neutral fixtures (decisions.id=872).

use std::time::Duration;

use serde_json::json;

use super::*;
use crate::conductor::writing_profile::tests::computer;
use crate::providers::loopback_test_server::{Canned, LoopbackServer};
use crate::providers::registry_manifest::{MANIFEST_MEDIA_TYPE, MODEL_LAYER_MEDIA_TYPE};

const GB: u64 = 1_000_000_000;

fn registry(server: &LoopbackServer) -> RegistryClient {
    RegistryClient::for_loopback_tests(&server.base(), Duration::from_secs(2))
}

/// A manifest whose weights have this size; the config adds nothing.
fn manifest(size: u64) -> Canned {
    let layer = |media: &str, size: u64| json!({"mediaType": media, "digest": format!("sha256:{}", "a".repeat(64)), "size": size});
    let body = json!({
        "schemaVersion": 2,
        "mediaType": MANIFEST_MEDIA_TYPE,
        "config": layer("application/vnd.docker.container.image.v1+json", 0),
        "layers": [
            layer(MODEL_LAYER_MEDIA_TYPE, size),
            layer("application/vnd.ollama.image.license", 0),
        ],
    });
    Canned::bytes(200, serde_json::to_vec(&body).unwrap())
}

#[tokio::test]
async fn a_preview_has_the_size_the_page_the_space_and_the_fit() {
    let server = LoopbackServer::start(vec![manifest(5 * GB)]);
    let (name, size) = look_up(&registry(&server), "fixture-model").await.unwrap();
    assert_eq!(
        server.connections(),
        1,
        "one request, and none for a licence"
    );
    let got = preview_of(&name, size, &computer(24_000, 32_000), Some(100 * GB));
    assert_eq!(
        got,
        LibraryModelPreview {
            name: "fixture-model:latest".to_owned(),
            page_url: "https://ollama.com/library/fixture-model:latest".to_owned(),
            download_megabytes: 5_000,
            free_megabytes: Some(100_000),
            enough_space: Some(true),
            runs: RunsWellBand::Fast,
        }
    );
    // The disk that could not be read is not a refusal and not a yes.
    let unknown = preview_of(&name, size, &computer(0, 1_000), None);
    assert_eq!((unknown.free_megabytes, unknown.enough_space), (None, None));
    assert_eq!(unknown.runs, RunsWellBand::TooLarge);
}

/// Estimated from the size: about 1.2 times the file must fit, in graphics
/// memory with room to spare, just so, or only in main memory.
#[tokio::test]
async fn the_fit_follows_the_size() {
    let name = parse("fixture-model:tag").unwrap();
    for (vram, ram, want) in [
        (18_000, 32_000, RunsWellBand::Fast),
        (17_999, 32_000, RunsWellBand::Usable),
        (12_000, 32_000, RunsWellBand::Usable),
        (11_999, 32_000, RunsWellBand::Slow),
        (0, 12_000, RunsWellBand::Slow),
        (0, 11_999, RunsWellBand::TooLarge),
    ] {
        let got = preview_of(&name, 10 * GB, &computer(vram, ram), None);
        assert_eq!(got.runs, want, "{vram} {ram}");
    }
}

/// decisions.id=1001 point 3: more than size x 1.1 + 2 GiB, and no size cap.
#[test]
fn the_space_rule_keeps_a_tenth_and_two_gib() {
    let need = 11 * GB + SPARE_BYTES;
    assert!(
        !enough_space(need, 10 * GB),
        "exactly as much is not enough"
    );
    assert!(enough_space(need + 1, 10 * GB));
    assert!(
        enough_space(u64::MAX, 900 * GB),
        "a big model is not refused"
    );
    assert!(!enough_space(u64::MAX, u64::MAX), "no overflow");
}

/// The disk of the models folder counts once it is there; before, the data
/// folder's.
#[test]
fn the_space_is_read_where_the_models_are_kept() {
    let dir = tempfile::tempdir().unwrap();
    assert!(
        free_for_models(dir.path()).is_some(),
        "no models folder yet"
    );
    std::fs::create_dir(dir.path().join("ollama_models")).unwrap();
    assert!(free_for_models(dir.path()).is_some());
    assert_eq!(free_for_models(&dir.path().join("gone")), None);
}

/// A name that is not an official library name, and a model the app brings
/// itself, are answered without contacting the registry.
#[tokio::test]
async fn a_refused_name_and_a_built_in_model_ask_nothing() {
    let server = LoopbackServer::start(vec![manifest(GB)]);
    for (typed, want) in [
        ("", NAME),
        ("https://ollama.com/library/fixture-model", NAME),
        ("someone/fixture-model", NAME),
        ("fixture-model:cloud", NAME),
    ] {
        assert_eq!(
            look_up(&registry(&server), typed).await.unwrap_err(),
            want,
            "{typed}"
        );
    }
    for (tag, _) in curated_models::PINNED_MODEL_DIGESTS {
        let want = if tag.contains('/') { NAME } else { BUILT_IN };
        assert_eq!(
            look_up(&registry(&server), tag).await.unwrap_err(),
            want,
            "{tag}"
        );
    }
    assert_eq!(server.connections(), 0);
}

#[tokio::test]
async fn each_failure_has_a_code_for_the_screen() {
    for (canned, want) in [
        (Canned::bytes(404, Vec::new()), NOT_FOUND),
        (Canned::bytes(503, Vec::new()), UNREACHABLE),
        (Canned::bytes(200, b"not json".to_vec()), UNREADABLE),
        (
            Canned::bytes(302, Vec::new()).with_header("Location", "https://example.com/"),
            UNREADABLE,
        ),
    ] {
        let server = LoopbackServer::start(vec![canned]);
        let got = look_up(&registry(&server), "fixture-model:tag").await;
        assert_eq!(got.unwrap_err(), want);
    }
}

/// The address is built from a checked name, so what is typed cannot lead
/// anywhere but to a library page.
#[test]
fn the_page_is_the_models_own_on_ollama_com() {
    assert_eq!(
        page_url(&parse("library/fixture-model:q4_K_M").unwrap()),
        "https://ollama.com/library/fixture-model:q4_K_M"
    );
    for typed in [
        "../settings",
        "fixture-model?x=1",
        "fixture-model#a",
        "a b",
        "x@y",
    ] {
        assert!(parse(typed).is_err(), "{typed}");
    }
}
