// src-tauri/src/providers/registry_manifest_tests.rs
//
// Tests for the registry manifest fetch (items.id=1062 B3). The format checks
// run on bytes; the request checks run against a 127.0.0.1 fixture server
// (providers/loopback_test_server.rs). Nothing leaves the machine. Model names
// are neutral fixtures (decisions.id=872).

use std::time::Duration;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::*;
use crate::providers::loopback_test_server::{Canned, LoopbackServer, StreamStep};

const SHORT: Duration = Duration::from_secs(2);

fn digest_of(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

fn layer_json(media_type: &str, body_or_seed: &[u8], size: u64) -> Value {
    json!({
        "mediaType": media_type,
        "digest": format!("sha256:{}", digest_of(body_or_seed)),
        "size": size,
    })
}

/// A manifest of the shape Ollama 0.40.19 reads, with these licence bodies.
fn manifest_json(licences: &[&[u8]]) -> Value {
    let mut layers = vec![
        layer_json(MODEL_LAYER_MEDIA_TYPE, b"weights", 2_019_377_376),
        layer_json("application/vnd.ollama.image.template", b"template", 1_429),
    ];
    for body in licences {
        layers.push(layer_json(
            LICENCE_LAYER_MEDIA_TYPE,
            body,
            body.len() as u64,
        ));
    }
    layers.push(layer_json(
        "application/vnd.ollama.image.params",
        b"params",
        96,
    ));
    json!({
        "schemaVersion": 2,
        "mediaType": MANIFEST_MEDIA_TYPE,
        "config": layer_json("application/vnd.docker.container.image.v1+json", b"config", 561),
        "layers": layers,
    })
}

fn body_of(v: &Value) -> Vec<u8> {
    serde_json::to_vec(v).unwrap()
}

fn name(s: &str) -> LibraryModelName {
    LibraryModelName::parse(s).expect("fixture name parses")
}

fn client(server: &LoopbackServer) -> RegistryClient {
    RegistryClient::for_loopback_tests(&server.base(), SHORT)
}

fn ok(body: Vec<u8>) -> Canned {
    Canned::bytes(200, body).with_header("Content-Type", MANIFEST_MEDIA_TYPE)
}

fn redirect_to(location: &str) -> Canned {
    Canned::bytes(302, Vec::new()).with_header("Location", location)
}

// ---------------------------------------------------------------------------
// Format
// ---------------------------------------------------------------------------

#[test]
fn a_good_manifest_gives_its_pin_its_size_and_its_layers() {
    let body = body_of(&manifest_json(&[b"licence text"]));
    let m = parse_manifest(&body).expect("accepted");
    assert_eq!(
        m.pin,
        digest_of(&body),
        "the pin is the SHA-256 of the body"
    );
    assert_eq!(
        m.size_bytes,
        2_019_377_376 + 1_429 + 12 + 96 + 561,
        "layers plus config, as Ollama's Manifest.Size"
    );
    assert_eq!(m.layers.len(), 4);
    assert_eq!(m.config.size, 561);
    assert_eq!(m.licence_layers().count(), 1);
}

#[test]
fn the_pin_is_of_the_bytes_received_not_of_the_parsed_json() {
    let compact = body_of(&manifest_json(&[]));
    let spaced = serde_json::to_vec_pretty(&manifest_json(&[])).unwrap();
    let a = parse_manifest(&compact).unwrap();
    let b = parse_manifest(&spaced).unwrap();
    assert_eq!(a.layers, b.layers);
    assert_ne!(a.pin, b.pin, "same JSON, different bytes, different pin");
}

#[test]
fn fields_ollama_adds_are_ignored() {
    let mut v = manifest_json(&[]);
    v["runner"] = json!("ggml");
    v["format"] = json!("gguf");
    v["layers"][0]["from"] = json!("/somewhere");
    v["layers"][0]["name"] = json!("tensor.name");
    assert!(parse_manifest(&body_of(&v)).is_ok());
}

#[test]
fn each_format_fault_is_refused_with_its_own_kind() {
    let good = manifest_json(&[]);
    let with = |path: &[&str], value: Value| {
        let mut v = good.clone();
        let mut at = &mut v;
        for (i, key) in path.iter().enumerate() {
            if i == path.len() - 1 {
                match key.parse::<usize>() {
                    Ok(n) => at[n] = value.clone(),
                    Err(_) => at[*key] = value.clone(),
                }
            } else if let Ok(n) = key.parse::<usize>() {
                at = &mut at[n];
            } else {
                at = &mut at[*key];
            }
        }
        body_of(&v)
    };
    let without = |key: &str| {
        let mut v = good.clone();
        v.as_object_mut().unwrap().remove(key);
        body_of(&v)
    };
    let hex64 = "a".repeat(64);
    let cases: Vec<(&str, Vec<u8>, ManifestError)> = vec![
        ("not JSON", b"<html>".to_vec(), ManifestError::NotJson),
        ("an array", b"[]".to_vec(), ManifestError::Field("manifest")),
        (
            "no mediaType",
            without("mediaType"),
            ManifestError::Field("mediaType"),
        ),
        (
            "a list",
            with(&["mediaType"], json!(MANIFEST_LIST_MEDIA_TYPE)),
            ManifestError::ManifestList,
        ),
        (
            "an OCI index",
            with(
                &["mediaType"],
                json!("application/vnd.oci.image.index.v1+json"),
            ),
            ManifestError::MediaType,
        ),
        (
            "schema 1",
            with(&["schemaVersion"], json!(1)),
            ManifestError::SchemaVersion,
        ),
        (
            "schema 2.5",
            with(&["schemaVersion"], json!(2.5)),
            ManifestError::SchemaVersion,
        ),
        (
            "schema \"2\"",
            with(&["schemaVersion"], json!("2")),
            ManifestError::Field("schemaVersion"),
        ),
        (
            "no schema",
            without("schemaVersion"),
            ManifestError::Field("schemaVersion"),
        ),
        (
            "no config",
            without("config"),
            ManifestError::Field("config"),
        ),
        (
            "config a string",
            with(&["config"], json!("x")),
            ManifestError::Field("config"),
        ),
        (
            "layers an object",
            with(&["layers"], json!({})),
            ManifestError::Field("layers"),
        ),
        (
            "a layer a number",
            with(&["layers", "0"], json!(7)),
            ManifestError::Field("layers[]"),
        ),
        (
            "mediaType a number",
            with(&["layers", "0", "mediaType"], json!(5)),
            ManifestError::Field("mediaType"),
        ),
        (
            "digest upper case",
            with(
                &["layers", "0", "digest"],
                json!(format!("sha256:{}", "A".repeat(64))),
            ),
            ManifestError::Digest,
        ),
        (
            "digest short",
            with(
                &["layers", "0", "digest"],
                json!(format!("sha256:{}", "a".repeat(63))),
            ),
            ManifestError::Digest,
        ),
        (
            "digest another hash",
            with(&["layers", "0", "digest"], json!(format!("sha512:{hex64}"))),
            ManifestError::Digest,
        ),
        (
            "digest without prefix",
            with(&["layers", "0", "digest"], json!(hex64)),
            ManifestError::Digest,
        ),
        (
            "size a string",
            with(&["layers", "0", "size"], json!("12")),
            ManifestError::Field("size"),
        ),
        (
            "size null",
            with(&["layers", "0", "size"], Value::Null),
            ManifestError::Field("size"),
        ),
        (
            "size negative",
            with(&["layers", "0", "size"], json!(-1)),
            ManifestError::SizeRange,
        ),
        (
            "size a fraction",
            with(&["layers", "0", "size"], json!(1.5)),
            ManifestError::SizeRange,
        ),
        (
            "size past int64",
            with(&["layers", "0", "size"], json!(i64::MAX as u64 + 1)),
            ManifestError::SizeRange,
        ),
        (
            "no model layer",
            with(
                &["layers", "0", "mediaType"],
                json!("application/vnd.ollama.image.template"),
            ),
            ManifestError::NoModelLayer,
        ),
    ];
    for (what, body, want) in cases {
        assert_eq!(parse_manifest(&body), Err(want), "{what}");
    }
}

#[test]
fn a_size_written_as_a_float_or_past_u64_is_refused() {
    // serde_json reads these as floats, never as whole numbers.
    for raw in ["1e3", "18446744073709551616", "99999999999999999999999"] {
        let mut text = String::from_utf8(body_of(&manifest_json(&[]))).unwrap();
        text = text.replacen("2019377376", raw, 1);
        assert_eq!(
            parse_manifest(text.as_bytes()),
            Err(ManifestError::SizeRange),
            "{raw}"
        );
    }
}

#[test]
fn sizes_that_add_up_past_int64_or_u64_are_refused_not_wrapped() {
    let max = i64::MAX as u64;
    let mut v = manifest_json(&[]);
    v["layers"][0]["size"] = json!(max);
    v["layers"][1]["size"] = json!(1);
    assert_eq!(
        parse_manifest(&body_of(&v)),
        Err(ManifestError::SizeOverflow),
        "past int64"
    );
    v["layers"][1]["size"] = json!(max);
    v["layers"][2]["size"] = json!(max);
    assert_eq!(
        parse_manifest(&body_of(&v)),
        Err(ManifestError::SizeOverflow),
        "past u64"
    );
    // Exactly int64's maximum is accepted.
    let mut v = manifest_json(&[]);
    v["layers"][0]["size"] = json!(max - 1_429 - 96 - 561);
    assert_eq!(parse_manifest(&body_of(&v)).unwrap().size_bytes, max);
}

// ---------------------------------------------------------------------------
// The request
// ---------------------------------------------------------------------------

#[tokio::test]
async fn one_get_to_the_library_path_asking_for_a_plain_manifest() {
    let body = body_of(&manifest_json(&[]));
    let server = LoopbackServer::start(vec![ok(body.clone())]);
    let m = client(&server)
        .fetch_manifest(&name("library/fixture-model:Tag-q4_K_M"))
        .await
        .expect("fetched");
    assert_eq!(m.pin, digest_of(&body));
    let seen = server.captured();
    assert_eq!(seen.len(), 1, "one request");
    assert_eq!(server.connections(), 1);
    let r = &seen[0];
    assert_eq!(r.method, "GET");
    assert_eq!(r.path, "/v2/library/fixture-model/manifests/Tag-q4_K_M");
    assert_eq!(r.header("accept"), Some(MANIFEST_MEDIA_TYPE));
    assert_eq!(r.header("user-agent"), None, "no User-Agent");
    assert_eq!(r.header("authorization"), None);
    assert_eq!(r.header("cookie"), None);
    assert!(r.body.is_empty());
}

#[tokio::test]
async fn a_missing_tag_asks_for_latest() {
    let server = LoopbackServer::start(vec![ok(body_of(&manifest_json(&[])))]);
    client(&server)
        .fetch_manifest(&name("fixture-model"))
        .await
        .unwrap();
    assert_eq!(
        server.captured()[0].path,
        "/v2/library/fixture-model/manifests/latest"
    );
}

#[tokio::test]
async fn a_body_of_exactly_the_cap_is_read() {
    let mut body = body_of(&manifest_json(&[]));
    body.resize(MANIFEST_MAX_BYTES as usize, b' ');
    let server = LoopbackServer::start(vec![ok(body.clone())]);
    let m = client(&server)
        .fetch_manifest(&name("fixture-model:tag"))
        .await
        .expect("64 KiB exactly is accepted");
    assert_eq!(m.pin, digest_of(&body));
}

#[tokio::test]
async fn a_declared_length_over_the_cap_is_refused() {
    let mut body = body_of(&manifest_json(&[]));
    body.resize(MANIFEST_MAX_BYTES as usize + 1, b' ');
    let server = LoopbackServer::start(vec![ok(body)]);
    let got = client(&server)
        .fetch_manifest(&name("fixture-model:tag"))
        .await;
    assert_eq!(got, Err(ManifestError::TooLarge));
}

#[tokio::test]
async fn a_chunked_body_over_the_cap_is_refused_as_it_arrives() {
    // No Content-Length: the count is what stops it.
    let piece = vec![b' '; 16 * 1024];
    let mut steps = vec![StreamStep::Chunk(b"{".to_vec())];
    for _ in 0..5 {
        steps.push(StreamStep::Chunk(piece.clone()));
    }
    let server = LoopbackServer::start(vec![Canned::chunked(200, MANIFEST_MEDIA_TYPE, steps)]);
    let got = client(&server)
        .fetch_manifest(&name("fixture-model:tag"))
        .await;
    assert_eq!(got, Err(ManifestError::TooLarge));
}

#[tokio::test]
async fn a_redirect_to_another_host_is_refused_and_not_followed() {
    let other = LoopbackServer::start(vec![ok(body_of(&manifest_json(&[])))]);
    let target = format!(
        "http://localhost:{}/v2/library/fixture-model/manifests/tag",
        other.port()
    );
    let server = LoopbackServer::start(vec![redirect_to(&target)]);
    let got = client(&server)
        .fetch_manifest(&name("fixture-model:tag"))
        .await;
    assert_eq!(got, Err(ManifestError::Redirected));
    assert_eq!(other.connections(), 0, "the other host was never contacted");
}

#[tokio::test]
async fn a_redirect_to_another_port_on_the_same_address_is_refused() {
    let other = LoopbackServer::start(vec![ok(body_of(&manifest_json(&[])))]);
    let target = format!("{}/v2/library/fixture-model/manifests/tag", other.base());
    let server = LoopbackServer::start(vec![redirect_to(&target)]);
    let got = client(&server)
        .fetch_manifest(&name("fixture-model:tag"))
        .await;
    assert_eq!(got, Err(ManifestError::Redirected));
    assert_eq!(other.connections(), 0);
}

#[tokio::test]
async fn a_redirect_on_the_registry_itself_is_followed() {
    let body = body_of(&manifest_json(&[]));
    let server = LoopbackServer::start(vec![redirect_to("/v2/elsewhere"), ok(body.clone())]);
    let m = client(&server)
        .fetch_manifest(&name("fixture-model:tag"))
        .await
        .expect("same-host hop followed");
    assert_eq!(m.pin, digest_of(&body));
    let seen = server.captured();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[1].path, "/v2/elsewhere");
}

#[tokio::test]
async fn more_than_three_same_host_redirects_are_refused() {
    let server = LoopbackServer::start(vec![redirect_to("/again")]);
    let got = client(&server)
        .fetch_manifest(&name("fixture-model:tag"))
        .await;
    assert_eq!(got, Err(ManifestError::Redirected));
    assert_eq!(server.connections(), MAX_REDIRECTS + 1);
}

#[tokio::test]
async fn a_redirect_status_without_a_location_is_refused() {
    let server = LoopbackServer::start(vec![Canned::bytes(307, Vec::new())]);
    let got = client(&server)
        .fetch_manifest(&name("fixture-model:tag"))
        .await;
    assert_eq!(got, Err(ManifestError::Redirected));
}

#[tokio::test]
async fn a_status_other_than_200_is_refused() {
    for (status, want) in [
        (404, ManifestError::NotFound),
        (401, ManifestError::Status(401)),
        (429, ManifestError::Status(429)),
        (500, ManifestError::Status(500)),
        (202, ManifestError::Status(202)),
    ] {
        let server =
            LoopbackServer::start(vec![Canned::bytes(status, body_of(&manifest_json(&[])))]);
        let got = client(&server)
            .fetch_manifest(&name("fixture-model:tag"))
            .await;
        assert_eq!(got, Err(want), "status {status}");
    }
}

#[tokio::test]
async fn a_body_that_trickles_in_past_the_time_limit_fails() {
    let mut steps = vec![StreamStep::Chunk(b"{".to_vec())];
    for _ in 0..20 {
        steps.push(StreamStep::Pause(Duration::from_millis(200)));
        steps.push(StreamStep::Chunk(b" ".to_vec()));
    }
    let server = LoopbackServer::start(vec![Canned::chunked(200, MANIFEST_MEDIA_TYPE, steps)]);
    let started = std::time::Instant::now();
    let got = RegistryClient::for_loopback_tests(&server.base(), Duration::from_secs(1))
        .fetch_manifest(&name("fixture-model:tag"))
        .await;
    assert_eq!(got, Err(ManifestError::Timeout));
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "stopped at the limit"
    );
}

#[tokio::test]
async fn a_server_that_never_answers_fails_at_the_time_limit() {
    let server = LoopbackServer::start(vec![
        ok(body_of(&manifest_json(&[]))).with_delay(Duration::from_secs(3))
    ]);
    let got = RegistryClient::for_loopback_tests(&server.base(), Duration::from_secs(1))
        .fetch_manifest(&name("fixture-model:tag"))
        .await;
    assert_eq!(got, Err(ManifestError::Timeout));
}

#[tokio::test]
async fn a_bad_body_from_the_server_is_refused_like_a_bad_file() {
    let mut v = manifest_json(&[]);
    v["layers"][0]["size"] = json!("big");
    let server = LoopbackServer::start(vec![ok(body_of(&v))]);
    let got = client(&server)
        .fetch_manifest(&name("fixture-model:tag"))
        .await;
    assert_eq!(got, Err(ManifestError::Field("size")));
}

// ---------------------------------------------------------------------------
// Licences
// ---------------------------------------------------------------------------

fn manifest_with(licences: &[&[u8]]) -> RegistryManifest {
    parse_manifest(&body_of(&manifest_json(licences))).unwrap()
}

#[tokio::test]
async fn each_licence_is_read_from_its_blob_verbatim_and_in_order() {
    let first: &[u8] =
        "Fixture licence, version 1.\n\n  Indented line; \u{00e9}t\u{00e9}.\n".as_bytes();
    let second: &[u8] = b"Second notice\r\n";
    let m = manifest_with(&[first, second]);
    let server = LoopbackServer::start(vec![
        Canned::bytes(200, first.to_vec()),
        Canned::bytes(200, second.to_vec()),
    ]);
    let got = client(&server)
        .fetch_licences(&name("fixture-model:tag"), &m)
        .await
        .expect("read");
    let texts: Vec<String> = got.iter().map(|l| l.text.clone()).collect();
    assert_eq!(
        texts,
        vec![
            String::from_utf8(first.to_vec()).unwrap(),
            String::from_utf8(second.to_vec()).unwrap(),
        ]
    );
    assert!(
        got.iter().all(|l| l.storage_host.is_none()),
        "served by the registry itself: no storage host to name"
    );
    let seen = server.captured();
    assert_eq!(
        seen[0].path,
        format!(
            "/v2/library/fixture-model/blobs/sha256:{}",
            digest_of(first)
        )
    );
    assert_eq!(
        seen[1].path,
        format!(
            "/v2/library/fixture-model/blobs/sha256:{}",
            digest_of(second)
        )
    );
}

#[tokio::test]
async fn no_licence_layer_means_no_request() {
    let m = manifest_with(&[]);
    let server = LoopbackServer::start(vec![Canned::bytes(200, Vec::new())]);
    let texts = client(&server)
        .fetch_licences(&name("fixture-model:tag"), &m)
        .await
        .unwrap();
    assert!(texts.is_empty());
    assert_eq!(server.connections(), 0);
}

#[tokio::test]
async fn a_licence_declared_over_the_cap_is_refused_before_any_request() {
    let small: &[u8] = b"short";
    let mut m = manifest_with(&[small, small]);
    let big = m
        .layers
        .iter_mut()
        .filter(|l| l.media_type == LICENCE_LAYER_MEDIA_TYPE)
        .nth(1)
        .unwrap();
    big.size = LICENCE_MAX_BYTES + 1;
    let server = LoopbackServer::start(vec![Canned::bytes(200, small.to_vec())]);
    let got = client(&server)
        .fetch_licences(&name("fixture-model:tag"), &m)
        .await;
    assert_eq!(got, Err(LicenceError::TooLarge));
    assert_eq!(server.connections(), 0, "not even the first, small licence");
}

#[tokio::test]
async fn too_many_licence_layers_are_refused_before_any_request() {
    let one: &[u8] = b"x";
    let many = vec![one; MAX_LICENCE_LAYERS + 1];
    let m = manifest_with(&many);
    let server = LoopbackServer::start(vec![Canned::bytes(200, one.to_vec())]);
    let got = client(&server)
        .fetch_licences(&name("fixture-model:tag"), &m)
        .await;
    assert_eq!(got, Err(LicenceError::TooManyLayers));
    assert_eq!(server.connections(), 0);
}

#[tokio::test]
async fn a_licence_of_another_length_or_digest_or_not_text_is_refused() {
    let text: &[u8] = b"Fixture licence.";
    let m = manifest_with(&[text]);
    let mut wrong_bytes = text.to_vec();
    wrong_bytes[0] = b'f';
    let not_utf8: &[u8] = &[0xff, 0xfe, 0xfd];
    let m_bin = manifest_with(&[not_utf8]);
    let cases: Vec<(&str, &RegistryManifest, Canned, LicenceError)> = vec![
        (
            "longer",
            &m,
            Canned::bytes(200, [text, b"!"].concat()),
            LicenceError::SizeMismatch,
        ),
        (
            "shorter",
            &m,
            Canned::bytes(200, text[..4].to_vec()),
            LicenceError::SizeMismatch,
        ),
        (
            "other bytes",
            &m,
            Canned::bytes(200, wrong_bytes),
            LicenceError::DigestMismatch,
        ),
        (
            "not UTF-8",
            &m_bin,
            Canned::bytes(200, not_utf8.to_vec()),
            LicenceError::NotText,
        ),
        (
            "404",
            &m,
            Canned::bytes(404, Vec::new()),
            LicenceError::Status(404),
        ),
    ];
    for (what, manifest, canned, want) in cases {
        let server = LoopbackServer::start(vec![canned]);
        let got = client(&server)
            .fetch_licences(&name("fixture-model:tag"), manifest)
            .await;
        assert_eq!(got, Err(want), "{what}");
    }
}

#[tokio::test]
async fn a_licence_redirected_off_the_registry_is_not_followed() {
    let text: &[u8] = b"Fixture licence.";
    let m = manifest_with(&[text]);
    let storage = LoopbackServer::start(vec![Canned::bytes(200, text.to_vec())]);
    let target = format!("http://localhost:{}/blob", storage.port());
    let server = LoopbackServer::start(vec![redirect_to(&target)]);
    let got = client(&server)
        .fetch_licences(&name("fixture-model:tag"), &m)
        .await;
    assert_eq!(got, Err(LicenceError::Redirected));
    assert_eq!(storage.connections(), 0);
}

// ---------------------------------------------------------------------------
// The one storage hop (ruling of 2026-12-26, task 186)
// ---------------------------------------------------------------------------

fn client_with_storage(server: &LoopbackServer, storage: &LoopbackServer) -> RegistryClient {
    RegistryClient::for_loopback_tests_with_storage(&server.base(), &storage.base(), SHORT)
}

#[tokio::test]
async fn a_licence_follows_one_redirect_to_storage_and_names_the_host() {
    let text: &[u8] = b"Fixture licence, served from storage.\n";
    let m = manifest_with(&[text]);
    let storage = LoopbackServer::start(vec![Canned::bytes(200, text.to_vec())]);
    let target = format!("{}/blobs/abc?X-Signature=fixture", storage.base());
    let server = LoopbackServer::start(vec![
        Canned::bytes(307, Vec::new()).with_header("Location", &target)
    ]);
    let got = client_with_storage(&server, &storage)
        .fetch_licences(&name("fixture-model:tag"), &m)
        .await
        .expect("one storage hop is followed");
    assert_eq!(
        got,
        vec![FetchedLicence {
            text: String::from_utf8(text.to_vec()).unwrap(),
            storage_host: Some("127.0.0.1".to_owned()),
        }]
    );
    assert_eq!(server.connections(), 1);
    assert_eq!(storage.connections(), 1);
    assert_eq!(storage.captured()[0].path, "/blobs/abc?X-Signature=fixture");
}

/// task 199 (review of items.id=1062): the storage hop carries nothing from the
/// registry request. reqwest sets a Referer on a redirect by default, and the
/// registry URL names the model, which only the registry may see (D7, ruling of
/// 2026-12-26). No User-Agent, Authorization or Cookie either.
#[tokio::test]
async fn the_storage_hop_sends_no_referer_or_credentials() {
    let text: &[u8] = b"Fixture licence, served from storage.\n";
    let m = manifest_with(&[text]);
    let storage = LoopbackServer::start(vec![Canned::bytes(200, text.to_vec())]);
    let target = format!("{}/blobs/abc?X-Signature=fixture", storage.base());
    let server = LoopbackServer::start(vec![
        Canned::bytes(307, Vec::new()).with_header("Location", &target)
    ]);
    client_with_storage(&server, &storage)
        .fetch_licences(&name("fixture-model:tag"), &m)
        .await
        .expect("one storage hop is followed");
    let hop = &storage.captured()[0];
    assert_eq!(hop.header("referer"), None, "no Referer naming the model");
    assert_eq!(hop.header("user-agent"), None);
    assert_eq!(hop.header("authorization"), None);
    assert_eq!(hop.header("cookie"), None);
}

#[tokio::test]
async fn same_host_hops_on_the_registry_then_the_storage_hop_are_followed() {
    let text: &[u8] = b"Fixture licence.";
    let m = manifest_with(&[text]);
    let storage = LoopbackServer::start(vec![Canned::bytes(200, text.to_vec())]);
    let target = format!("{}/blob", storage.base());
    let server = LoopbackServer::start(vec![redirect_to("/v2/moved"), redirect_to(&target)]);
    let got = client_with_storage(&server, &storage)
        .fetch_licences(&name("fixture-model:tag"), &m)
        .await
        .expect("followed");
    assert_eq!(got[0].storage_host.as_deref(), Some("127.0.0.1"));
    assert_eq!(server.captured()[1].path, "/v2/moved");
}

#[tokio::test]
async fn a_second_hop_off_the_registry_is_refused() {
    let text: &[u8] = b"Fixture licence.";
    let m = manifest_with(&[text]);
    // Storage sends the request on to a third origin.
    let third = LoopbackServer::start(vec![Canned::bytes(200, text.to_vec())]);
    let storage = LoopbackServer::start(vec![redirect_to(&format!("{}/blob", third.base()))]);
    let server = LoopbackServer::start(vec![redirect_to(&format!("{}/blob", storage.base()))]);
    let got = client_with_storage(&server, &storage)
        .fetch_licences(&name("fixture-model:tag"), &m)
        .await;
    assert_eq!(got, Err(LicenceError::Redirected));
    assert_eq!(storage.connections(), 1);
    assert_eq!(
        third.connections(),
        0,
        "the third origin was never contacted"
    );
}

#[tokio::test]
async fn a_second_hop_on_the_storage_host_itself_is_refused() {
    let text: &[u8] = b"Fixture licence.";
    let m = manifest_with(&[text]);
    let storage = LoopbackServer::start(vec![
        redirect_to("/again"),
        Canned::bytes(200, text.to_vec()),
    ]);
    let server = LoopbackServer::start(vec![redirect_to(&format!("{}/blob", storage.base()))]);
    let got = client_with_storage(&server, &storage)
        .fetch_licences(&name("fixture-model:tag"), &m)
        .await;
    assert_eq!(got, Err(LicenceError::Redirected));
    assert_eq!(storage.connections(), 1, "one request to storage, no more");
}

#[tokio::test]
async fn a_licence_redirected_to_a_host_other_than_storage_is_refused() {
    let text: &[u8] = b"Fixture licence.";
    let m = manifest_with(&[text]);
    let storage = LoopbackServer::start(vec![Canned::bytes(200, text.to_vec())]);
    let other = LoopbackServer::start(vec![Canned::bytes(200, text.to_vec())]);
    for target in [
        format!("{}/blob", other.base()),
        format!("http://localhost:{}/blob", storage.port()),
    ] {
        let server = LoopbackServer::start(vec![redirect_to(&target)]);
        let got = client_with_storage(&server, &storage)
            .fetch_licences(&name("fixture-model:tag"), &m)
            .await;
        assert_eq!(got, Err(LicenceError::Redirected), "{target}");
    }
    assert_eq!(other.connections(), 0);
    assert_eq!(storage.connections(), 0);
}

/// With the production rule, a hop to plain http or to a look-alike name is
/// refused by the policy itself: the answer is Redirected, not a network error
/// from trying to reach the name (no request leaves the machine).
#[tokio::test]
async fn plain_http_and_look_alike_storage_hops_are_refused_before_any_request() {
    let text: &[u8] = b"Fixture licence.";
    let m = manifest_with(&[text]);
    for target in [
        "http://dd20bb891979d25aebc8bec07b2b3bbc.r2.cloudflarestorage.com/blob",
        "http://dd20bb891979d25aebc8bec07b2b3bbc.r2.cloudflarestorage.com:443/blob",
        "https://r2.cloudflarestorage.com.example.invalid/blob",
        "https://dd20bb891979d25aebc8bec07b2b3bbcr2.cloudflarestorage.com.invalid/blob",
        "https://registry.ollama.ai.example.invalid/blob",
    ] {
        let server = LoopbackServer::start(vec![redirect_to(target)]);
        let got = client(&server)
            .fetch_licences(&name("fixture-model:tag"), &m)
            .await;
        assert_eq!(got, Err(LicenceError::Redirected), "{target}");
    }
}

#[tokio::test]
async fn a_licence_from_storage_is_still_checked_for_size_digest_and_text() {
    let text: &[u8] = b"Fixture licence.";
    let m = manifest_with(&[text]);
    let mut wrong_bytes = text.to_vec();
    wrong_bytes[0] = b'f';
    let not_utf8: &[u8] = &[0xff, 0xfe, 0xfd];
    let m_bin = manifest_with(&[not_utf8]);
    let cases: Vec<(&str, &RegistryManifest, Canned, LicenceError)> = vec![
        (
            "longer",
            &m,
            Canned::bytes(200, [text, b"!"].concat()),
            LicenceError::SizeMismatch,
        ),
        (
            "shorter",
            &m,
            Canned::bytes(200, text[..4].to_vec()),
            LicenceError::SizeMismatch,
        ),
        (
            "other bytes",
            &m,
            Canned::bytes(200, wrong_bytes),
            LicenceError::DigestMismatch,
        ),
        (
            "not UTF-8",
            &m_bin,
            Canned::bytes(200, not_utf8.to_vec()),
            LicenceError::NotText,
        ),
        (
            "403 from storage",
            &m,
            Canned::bytes(403, Vec::new()),
            LicenceError::Status(403),
        ),
    ];
    for (what, manifest, canned, want) in cases {
        let storage = LoopbackServer::start(vec![canned]);
        let server = LoopbackServer::start(vec![redirect_to(&format!("{}/blob", storage.base()))]);
        let got = client_with_storage(&server, &storage)
            .fetch_licences(&name("fixture-model:tag"), manifest)
            .await;
        assert_eq!(got, Err(want), "{what}");
        assert_eq!(storage.connections(), 1, "{what}: the hop was taken");
    }
}

#[tokio::test]
async fn the_manifest_request_never_takes_the_storage_hop() {
    let body = body_of(&manifest_json(&[]));
    let storage = LoopbackServer::start(vec![ok(body)]);
    let server = LoopbackServer::start(vec![redirect_to(&format!(
        "{}/v2/library/fixture-model/manifests/tag",
        storage.base()
    ))]);
    let got = client_with_storage(&server, &storage)
        .fetch_manifest(&name("fixture-model:tag"))
        .await;
    assert_eq!(got, Err(ManifestError::Redirected));
    assert_eq!(storage.connections(), 0);
}

#[test]
fn the_storage_rule_takes_one_label_under_r2_on_https_only() {
    let yes = [
        "https://dd20bb891979d25aebc8bec07b2b3bbc.r2.cloudflarestorage.com/ollama/docker/registry/v2/blobs/sha256/ab/data?X-Amz-Signature=x",
        "https://dd20bb891979d25aebc8bec07b2b3bbc.r2.cloudflarestorage.com:443/blob",
        // The url crate lower-cases a host.
        "https://ABC123.R2.CloudflareStorage.com/blob",
    ];
    for u in yes {
        assert!(is_ollama_storage_url(&Url::parse(u).unwrap()), "{u}");
    }
    let no = [
        // plain http, another port
        "http://abc.r2.cloudflarestorage.com/blob",
        "http://abc.r2.cloudflarestorage.com:443/blob",
        "https://abc.r2.cloudflarestorage.com:8443/blob",
        // a user or a password
        "https://user@abc.r2.cloudflarestorage.com/blob",
        "https://user:pw@abc.r2.cloudflarestorage.com/blob",
        "https://abc.r2.cloudflarestorage.com@evil.example/blob",
        // no label, two labels, an empty label
        "https://r2.cloudflarestorage.com/blob",
        "https://a.b.r2.cloudflarestorage.com/blob",
        "https://a.eu.r2.cloudflarestorage.com/blob",
        // look-alikes
        "https://xr2.cloudflarestorage.com/blob",
        "https://abc.r2.cloudflarestorage.com.evil.example/blob",
        "https://abc.r2.cloudflarestorage.com./blob",
        "https://abc.r2.cloudflarestorage.com%2eevil.example/blob",
        "https://abc.r2-cloudflarestorage.com/blob",
        "https://abc.r2.cloudflarestorage.co/blob",
        "https://abc.r2.cloudf1arestorage.com/blob",
        "https://abc_def.r2.cloudflarestorage.com/blob",
        // other hosts and addresses
        "https://registry.ollama.ai/blob",
        "https://storage.example/blob",
        "https://104.18.0.1/blob",
        "https://[::1]/blob",
    ];
    for u in no {
        let parsed = match Url::parse(u) {
            Ok(p) => p,
            Err(_) => continue, // not even a URL: refused before the rule
        };
        assert!(!is_ollama_storage_url(&parsed), "{u}");
    }
}

// ---------------------------------------------------------------------------
// Source checks
// ---------------------------------------------------------------------------

fn production_source() -> &'static str {
    let source = include_str!("registry_manifest.rs");
    &source[..source.find("#[cfg(test)]\n#[path").expect("tests marker")]
}

#[test]
fn the_production_client_is_https_only_on_the_fixed_host() {
    assert_eq!(REGISTRY_BASE, "https://registry.ollama.ai");
    let source = production_source();
    let ctor = source
        .split("pub fn new() -> Self {")
        .nth(1)
        .and_then(|rest| rest.split("\n    }\n").next())
        .expect("find RegistryClient::new");
    assert!(ctor.contains("Url::parse(REGISTRY_BASE)"));
    assert!(ctor.contains("https_only(true)"));
    assert!(ctor.contains("same_origin_redirects(base.clone())"));
    assert!(
        ctor.contains("licence_redirects(base.clone(), StorageRule::Ollama)"),
        "production licences use the production storage rule"
    );
    assert_eq!(
        ctor.matches("https_only(true)").count(),
        2,
        "both production clients are HTTPS only"
    );
    assert!(ctor.contains(".timeout(TOTAL_TIMEOUT)"));
    assert_eq!(
        ctor.matches(".referer(false)").count(),
        2,
        "neither production client sends a Referer on a redirect (task 199)"
    );
    assert!(
        !ctor.contains("no_proxy"),
        "production honours proxy settings"
    );
    // Assembled, so hosted_client_tests' scan for relaxed TLS does not match
    // this file.
    for needle in [
        concat!("danger", "_accept"),
        "Policy::limited",
        "default_headers",
        "user_agent(",
    ] {
        assert!(!source.contains(needle), "{needle}");
    }
}

/// B4 is the first caller, and it is a click (items.id=1062). Until then,
/// nothing outside this module and its declaration names it.
#[test]
fn nothing_calls_the_registry_yet() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut stack = vec![root];
    let mut callers = Vec::new();
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            if path.extension().is_none_or(|e| e != "rs") {
                continue;
            }
            let file = path.file_name().unwrap().to_string_lossy().into_owned();
            if file.starts_with("registry_manifest") {
                continue;
            }
            let text = std::fs::read_to_string(&path).unwrap();
            let named = text.contains("registry_manifest") || text.contains("RegistryClient");
            let declaration = path.ends_with("providers/mod.rs")
                && text.matches("registry_manifest").count() == 1
                && text.contains("pub mod registry_manifest;");
            if named && !declaration {
                callers.push(path.display().to_string());
            }
        }
    }
    assert!(callers.is_empty(), "callers before B4: {callers:?}");
}
