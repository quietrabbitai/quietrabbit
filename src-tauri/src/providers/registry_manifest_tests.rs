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
            "application/vnd.ollama.image.license",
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
    assert!(ctor.contains(".timeout(TOTAL_TIMEOUT)"));
    assert!(
        ctor.contains(".referer(false)"),
        "no Referer on a redirect (task 199)"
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

/// decisions.id=1052, addendum of 2027-01-01: the preview links to the model's page,
/// so the app asks the registry for the manifest and for nothing else, and no
/// request leaves that host. A blob request would be a licence or the weights.
#[test]
fn the_manifest_is_the_only_request() {
    let code: String = production_source()
        .lines()
        .filter(|l| !l.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(code.matches(".send()").count(), 1);
    assert_eq!(
        code.matches("Client::builder()").count(),
        2,
        "one is the tests'"
    );
    assert_eq!(code.matches(".redirect(same_origin_redirects(").count(), 2);
    for gone in ["\"blobs\"", "cloudflarestorage", "license", "licence"] {
        assert!(!code.contains(gone), "{gone}");
    }
}

/// The preview command is the only caller, and it is a click (items.id=1062):
/// no other module names the client, and nothing in the app calls the command.
#[test]
fn only_the_preview_calls_the_registry() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut stack = vec![root];
    let (mut callers, mut previews) = (Vec::new(), Vec::new());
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
            if file.starts_with("registry_manifest") || file.ends_with("_tests.rs") {
                continue;
            }
            let text = std::fs::read_to_string(&path).unwrap();
            if text.contains("RegistryClient") || text.contains("registry_manifest::") {
                callers.push(file.clone());
            }
            if text.contains("preview_library_model") {
                previews.push(file);
            }
        }
    }
    previews.sort();
    assert_eq!(callers, ["library_model_preview.rs"]);
    assert_eq!(
        previews,
        ["ipc.rs", "library_model_preview.rs", "writer_gate.rs"],
        "the definition, its registration and the lease list"
    );
}
