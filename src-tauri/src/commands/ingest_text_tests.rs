//! items.id=1090: what an import says when a file's text is not read at once.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use tauri::{Listener, Manager};

use super::*;
use crate::auth::kdf::MASTER_KEY_LEN;
use crate::providers::loopback_test_server::{Canned, LoopbackServer};
use crate::test_support::ENV_MUTEX;

const USER: &str = "import-text-user";
const PERSONA: &str = "66666666-6666-4666-8666-666666666666";
const KEY: [u8; MASTER_KEY_LEN] = [0x5Cu8; MASTER_KEY_LEN];

fn key() -> String {
    key_hex(&KEY).to_string()
}

struct Env {
    app: tauri::App<tauri::test::MockRuntime>,
    events: Arc<Mutex<Vec<String>>>,
    dir: tempfile::TempDir,
    _lock: tokio::sync::MutexGuard<'static, ()>,
    saved_root: Option<String>,
}

impl Drop for Env {
    fn drop(&mut self) {
        crate::ollama_sidecar::force_trust_for_test(false);
        match &self.saved_root {
            Some(v) => std::env::set_var("QR_DATA_ROOT", v),
            None => std::env::remove_var("QR_DATA_ROOT"),
        }
    }
}

impl Env {
    async fn new() -> Self {
        let lock = ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let dir = tempfile::tempdir().unwrap();
        std::env::set_var("QR_DATA_ROOT", dir.path());
        let pool = crate::test_support::memory_pool_with_persona(USER, PERSONA).await;
        let app = crate::test_support::mock_app_with_registry(pool.clone());
        app.manage(OllamaClient::new());
        crate::test_support::populate_registry(&app.state::<KeyRegistry>(), USER, KEY).await;
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&events);
        app.listen(crate::write_failure::WRITE_FAILED_EVENT, move |e| {
            sink.lock().unwrap().push(e.payload().to_owned());
        });
        Self {
            app,
            events,
            dir,
            _lock: lock,
            saved_root,
        }
    }

    /// Imports a file with these bytes; returns the new document's id.
    async fn import(&self, name: &str, bytes: &[u8]) -> String {
        let path = self.dir.path().join(name);
        std::fs::write(&path, bytes).unwrap();
        store_ingested_document(
            self.app.handle().clone(),
            PERSONA.to_owned(),
            self.app.state::<KeyRegistry>(),
            self.app.state::<sqlx::SqlitePool>(),
            "writing-assistant".to_owned(),
            None,
            "general".to_owned(),
            None,
            Some(path.to_string_lossy().into_owned()),
            None,
        )
        .await
        .unwrap()
        .output_id
        .unwrap()
    }

    async fn text(&self, id: &str) -> Option<String> {
        output_store::get_output(USER, PERSONA, &key(), id)
            .await
            .unwrap()
            .unwrap()
            .content
    }

    /// The notices so far, after the detached checks have had time to run.
    async fn notices(&self) -> Vec<String> {
        tokio::time::sleep(Duration::from_millis(400)).await;
        self.events.lock().unwrap().clone()
    }
}

fn sidecar(answers: Vec<Canned>) -> (LoopbackServer, crate::ollama_sidecar::ForcedPortGuard) {
    let server = LoopbackServer::start(answers);
    crate::ollama_sidecar::force_trust_for_test(true);
    let port = crate::ollama_sidecar::ForcedPortGuard::set(server.port());
    (server, port)
}

const WAITING: &str = r#"{"kind":"image_waiting"}"#;
const ENCODING: &str = r#"{"kind":"text_encoding"}"#;

impl Env {
    async fn state(&self, id: &str) -> Option<String> {
        output_store::text_state(USER, PERSONA, &key(), id)
            .await
            .unwrap()
    }
}

fn tags(digest: &str) -> Canned {
    Canned::json(
        200,
        &format!(r#"{{"models":[{{"name":"{OCR_MODEL}","digest":"{digest}"}}]}}"#),
    )
}

fn utf16(text: &str, big_endian: bool) -> Vec<u8> {
    let mut bytes = if big_endian {
        vec![0xFE, 0xFF]
    } else {
        vec![0xFF, 0xFE]
    };
    for unit in text.encode_utf16() {
        bytes.extend(if big_endian {
            unit.to_be_bytes()
        } else {
            unit.to_le_bytes()
        });
    }
    bytes
}

#[tokio::test]
async fn an_image_added_without_the_reader_is_kept_waiting_and_said() {
    let env = Env::new().await;
    let (server, _port) = sidecar(vec![Canned::json(200, r#"{"models":[]}"#)]);
    let id = env.import("scan.png", b"made-up image bytes").await;
    assert_eq!(env.text(&id).await, None);
    assert_eq!(
        env.state(&id).await.as_deref(),
        Some(output_store::TEXT_STATE_IMAGE_PENDING)
    );
    assert_eq!(env.notices().await, [WAITING]);
    assert!(
        server.captured().iter().all(|c| c.path == "/api/tags"),
        "the import itself reads nothing"
    );
}

#[tokio::test]
async fn an_image_added_with_the_reader_there_says_nothing() {
    let env = Env::new().await;
    let pin = crate::providers::curated_models::pinned_digest(OCR_MODEL).unwrap();
    let (_server, _port) = sidecar(vec![tags(pin)]);
    env.import("scan.png", b"made-up image bytes").await;
    assert!(env.notices().await.is_empty());
}

#[tokio::test]
async fn utf_16_with_its_mark_is_read_in_both_byte_orders() {
    let env = Env::new().await;
    for (name, big_endian) in [("le.txt", false), ("be.md", true)] {
        let text = format!("made up café 🐇 {name}");
        let id = env.import(name, &utf16(&text, big_endian)).await;
        assert_eq!(env.text(&id).await, Some(text));
        assert_eq!(env.state(&id).await, None);
    }
    assert!(env.notices().await.is_empty());
}

#[tokio::test]
async fn a_text_file_in_any_other_encoding_is_stored_and_said() {
    let env = Env::new().await;
    let mut odd = utf16("made up", false);
    odd.push(0x41);
    let mut lone_surrogate = utf16("made up", false);
    lone_surrogate.extend(0xD800u16.to_le_bytes());
    let without_mark = utf16("made up", false)[2..].to_vec();
    let mut utf32 = vec![0xFF, 0xFE, 0, 0];
    utf32.extend("made up".chars().flat_map(|c| u32::from(c).to_le_bytes()));
    let cases: [(&str, Vec<u8>); 5] = [
        // "café" and curly quotes in Windows-1252.
        ("w1252.txt", vec![0x93, b'c', b'a', b'f', 0xE9, 0x94]),
        ("odd.txt", odd),
        ("surrogate.txt", lone_surrogate),
        ("bare.txt", without_mark),
        ("utf32.html", utf32),
    ];
    for (name, bytes) in cases {
        let id = env.import(name, &bytes).await;
        assert_eq!(env.text(&id).await, None, "{name}");
        assert_eq!(
            env.state(&id).await.as_deref(),
            Some(output_store::TEXT_STATE_ENCODING),
            "{name}"
        );
    }
    // One event per file: the screen shows each kind once.
    assert_eq!(env.notices().await, [ENCODING; 5]);
}

#[tokio::test]
async fn utf_8_is_mirrored_as_before() {
    let env = Env::new().await;
    let id = env.import("note.markdown", "made up café".as_bytes()).await;
    assert_eq!(env.text(&id).await.as_deref(), Some("made up café"));
    assert_eq!(env.state(&id).await, None);
    assert!(env.notices().await.is_empty());
}
