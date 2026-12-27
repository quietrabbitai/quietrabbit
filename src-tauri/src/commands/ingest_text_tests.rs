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
        PARSE_IN_PROCESS.store(false, std::sync::atomic::Ordering::SeqCst);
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
        PARSE_IN_PROCESS.store(true, std::sync::atomic::Ordering::SeqCst);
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

const PDF_NO_TEXT: &str = r#"{"kind":"pdf_no_text"}"#;

/// A PDF with one page for each content stream.
fn pdf(pages: &[String]) -> Vec<u8> {
    let n = pages.len();
    let kids: Vec<String> = (0..n).map(|i| format!("{} 0 R", 4 + 2 * i)).collect();
    let mut objects = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        format!("<< /Type /Pages /Kids [{}] /Count {n} >>", kids.join(" ")),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_owned(),
    ];
    for (i, content) in pages.iter().enumerate() {
        objects.push(format!(
            "<< /Type /Page /Parent 2 0 R /Resources << /Font << /F1 3 0 R >> >> \
             /MediaBox [0 0 200 200] /Contents {} 0 R >>",
            5 + 2 * i
        ));
        objects.push(format!(
            "<< /Length {} >>\nstream\n{content}\nendstream",
            content.len()
        ));
    }
    let mut out = b"%PDF-1.4\n".to_vec();
    let mut offsets = Vec::new();
    for (i, obj) in objects.iter().enumerate() {
        offsets.push(out.len());
        out.extend_from_slice(format!("{} 0 obj\n{obj}\nendobj\n", i + 1).as_bytes());
    }
    let xref = out.len();
    out.extend_from_slice(
        format!("xref\n0 {}\n0000000000 65535 f\r\n", objects.len() + 1).as_bytes(),
    );
    for off in &offsets {
        out.extend_from_slice(format!("{off:010} 00000 n\r\n").as_bytes());
    }
    out.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF",
            objects.len() + 1
        )
        .as_bytes(),
    );
    out
}

fn line(text: &str) -> String {
    format!("BT /F1 12 Tf 100 10 Td ({text}) Tj ET")
}

/// A page that draws something and writes nothing, as a scanner's does.
fn picture() -> String {
    "q 100 0 0 100 0 0 cm Q".to_owned()
}

#[tokio::test]
async fn a_pdf_with_no_text_says_so() {
    let env = Env::new().await;
    let numbered: Vec<String> = (1..=12).map(|n| line(&n.to_string())).collect();
    for (name, pages) in [
        ("scan.pdf", vec![picture(), picture()]),
        ("blank.PDF", vec![line("   ")]),
        ("numbered.pdf", numbered),
    ] {
        let id = env.import(name, &pdf(&pages)).await;
        assert_eq!(
            env.state(&id).await.as_deref(),
            Some(output_store::TEXT_STATE_PDF_NO_TEXT),
            "{name}: {:?}",
            env.text(&id).await
        );
    }
    assert_eq!(env.notices().await, [PDF_NO_TEXT; 3]);
}

#[tokio::test]
async fn a_pdf_with_little_text_says_nothing() {
    let env = Env::new().await;
    for (name, text) in [
        ("word.pdf", "Hi"),
        ("sum.pdf", "Total 4"),
        ("price.pdf", "12.50"),
    ] {
        let id = env.import(name, &pdf(&[line(text), picture()])).await;
        assert_eq!(env.state(&id).await, None, "{name}");
    }
    // Only a PDF: a text file of numbers is what its writer put there.
    let id = env.import("numbers.txt", b"1 2 3").await;
    assert_eq!(env.state(&id).await, None);
    assert!(env.notices().await.is_empty());
}

#[tokio::test]
async fn a_pdf_that_cannot_be_parsed_keeps_its_notice() {
    let env = Env::new().await;
    let id = env.import("broken.pdf", b"not a pdf at all").await;
    assert_eq!(env.state(&id).await, None);
    assert_eq!(env.text(&id).await, None);
    assert_eq!(env.notices().await, [r#"{"kind":"extracted_text"}"#]);
}
