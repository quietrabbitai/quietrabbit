//! items.id=1090: when an imported image is read, and how often.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use tauri::{Listener, Manager};

use super::*;
use crate::auth::kdf::MASTER_KEY_LEN;
use crate::persistence::ingested_document_store::{
    persist_ingested_document, INGESTED_DOCUMENT_OUTPUT_TYPE,
};
use crate::persistence::output_store::{TEXT_STATE_IMAGE_FAILED, TEXT_STATE_IMAGE_PENDING};
use crate::providers::curated_models::pinned_digest;
use crate::providers::loopback_test_server::{Canned, LoopbackServer};
use crate::test_support::ENV_MUTEX;

/// Its own account: the writer gate is per account and process-wide.
const USER: &str = "image-text-user";
const PERSONA: &str = "55555555-5555-4555-8555-555555555555";
const KEY: [u8; MASTER_KEY_LEN] = [0x5Bu8; MASTER_KEY_LEN];

fn key() -> String {
    key_hex(&KEY).to_string()
}

fn quiet_world() -> bool {
    false
}

struct Env {
    app: tauri::App<tauri::test::MockRuntime>,
    pool: sqlx::SqlitePool,
    scheduler: ConductorScheduler,
    events: Arc<Mutex<Vec<String>>>,
    _dir: tempfile::TempDir,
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
        crate::test_support::populate_registry(&app.state::<KeyRegistry>(), USER, KEY).await;
        let events = Arc::new(Mutex::new(Vec::new()));
        for name in [
            "ingested-document-content-ready",
            write_failure::WRITE_FAILED_EVENT,
        ] {
            let sink = Arc::clone(&events);
            app.listen(name, move |e| {
                sink.lock().unwrap().push(e.payload().to_owned());
            });
        }
        Self {
            app,
            pool,
            scheduler: ConductorScheduler::new(),
            events,
            _dir: dir,
            _lock: lock,
            saved_root,
        }
    }

    async fn step(&self, reader: &mut Reader) -> Tick {
        let keys = self.app.state::<KeyRegistry>();
        reader
            .step(
                &World {
                    pool: &self.pool,
                    keys: &keys,
                    scheduler: &self.scheduler,
                    other_work: quiet_world,
                },
                self.app.handle(),
            )
            .await
    }

    async fn image(&self, id: &str) {
        persist_ingested_document(
            USER,
            PERSONA,
            &KEY,
            &key(),
            id,
            INGESTED_DOCUMENT_OUTPUT_TYPE,
            "writing-assistant",
            None,
            "general",
            "scan.png",
            &Arc::new(b"made-up image bytes".to_vec()),
            None,
            Some(TEXT_STATE_IMAGE_PENDING),
        )
        .await
        .unwrap();
    }

    async fn text(&self, id: &str) -> Option<String> {
        output_store::get_output(USER, PERSONA, &key(), id)
            .await
            .unwrap()
            .unwrap()
            .content
    }

    async fn state(&self, id: &str) -> Option<String> {
        output_store::text_state(USER, PERSONA, &key(), id)
            .await
            .unwrap()
    }

    fn kinds(&self) -> Vec<String> {
        self.events.lock().unwrap().clone()
    }
}

fn sidecar(answers: Vec<Canned>) -> (LoopbackServer, crate::ollama_sidecar::ForcedPortGuard) {
    let server = LoopbackServer::start(answers);
    crate::ollama_sidecar::force_trust_for_test(true);
    let port = crate::ollama_sidecar::ForcedPortGuard::set(server.port());
    (server, port)
}

fn tags(digest: &str) -> Canned {
    Canned::json(
        200,
        &format!(r#"{{"models":[{{"name":"{OCR_MODEL_TAG}","digest":"{digest}"}}]}}"#),
    )
}

fn pinned() -> Canned {
    tags(pinned_digest(OCR_MODEL_TAG).unwrap())
}

fn absent() -> Canned {
    Canned::json(200, r#"{"models":[]}"#)
}

fn says(text: &str) -> Canned {
    Canned::json(
        200,
        &format!(
            "{}\n",
            serde_json::json!({ "response": text, "done": true })
        ),
    )
}

fn no_wait() -> Reader {
    Reader::new(OllamaClient::new(), Duration::ZERO)
}

fn paths(server: &LoopbackServer) -> Vec<String> {
    server.captured().into_iter().map(|c| c.path).collect()
}

fn reads(server: &LoopbackServer) -> usize {
    paths(server)
        .iter()
        .filter(|p| *p == "/api/generate")
        .count()
}

#[tokio::test]
async fn an_image_added_without_the_reader_is_read_once_when_it_arrives() {
    let env = Env::new().await;
    env.image("img-1").await;
    let (server, _port) = sidecar(vec![absent(), pinned(), says("Invoice 12"), pinned()]);
    let mut reader = no_wait();

    assert_eq!(env.step(&mut reader).await, Tick::NoModel);
    assert_eq!(reader.asked, 0, "no database is opened without the reader");
    assert_eq!(env.step(&mut reader).await, Tick::NoModel, "it rests");
    assert_eq!(server.captured().len(), 1);

    work_arrived();
    assert_eq!(env.step(&mut reader).await, Tick::Read);
    assert_eq!(env.text("img-1").await.as_deref(), Some("Invoice 12"));
    assert_eq!(env.state("img-1").await, None);
    assert_eq!(env.kinds(), [r#"{"output_id":"img-1"}"#]);

    assert_eq!(env.step(&mut reader).await, Tick::UpToDate);
    let asked = reader.asked;
    let requests = server.captured().len();
    for _ in 0..3 {
        assert_eq!(env.step(&mut reader).await, Tick::UpToDate);
    }
    assert_eq!(reader.asked, asked, "the databases are not asked again");
    assert_eq!(server.captured().len(), requests);
    assert_eq!(reads(&server), 1);
}

#[tokio::test]
async fn a_reader_under_another_digest_is_sent_nothing() {
    let env = Env::new().await;
    env.image("img-1").await;
    let (server, _port) = sidecar(vec![tags(&"0".repeat(64))]);
    assert_eq!(env.step(&mut no_wait()).await, Tick::NoModel);
    assert_eq!(reads(&server), 0);
    assert_eq!(
        env.state("img-1").await.as_deref(),
        Some(TEXT_STATE_IMAGE_PENDING)
    );
}

#[tokio::test]
async fn an_image_with_no_text_is_not_read_again() {
    let env = Env::new().await;
    env.image("img-1").await;
    let (server, _port) = sidecar(vec![pinned(), says(""), pinned()]);
    let mut reader = no_wait();
    assert_eq!(env.step(&mut reader).await, Tick::Read);
    assert_eq!(env.text("img-1").await, None);
    assert_eq!(env.state("img-1").await, None);
    assert_eq!(env.step(&mut no_wait()).await, Tick::UpToDate);
    assert_eq!(reads(&server), 1);
}

#[tokio::test]
async fn an_image_the_reader_refuses_is_given_up_and_said_once() {
    let env = Env::new().await;
    env.image("img-1").await;
    let (server, _port) = sidecar(vec![
        pinned(),
        Canned::json(400, r#"{"error":"Failed to load image or audio file"}"#),
        pinned(),
        pinned(),
    ]);
    assert_eq!(env.step(&mut no_wait()).await, Tick::Read);
    assert_eq!(
        env.state("img-1").await.as_deref(),
        Some(TEXT_STATE_IMAGE_FAILED)
    );
    assert_eq!(env.kinds(), [r#"{"kind":"image_unreadable"}"#]);
    assert_eq!(env.step(&mut no_wait()).await, Tick::UpToDate);
    assert_eq!(reads(&server), 1);
}

#[tokio::test]
async fn a_read_that_keeps_failing_is_tried_once_per_unlock_and_then_given_up() {
    let env = Env::new().await;
    env.image("img-1").await;
    let failing = || Canned::json(500, r#"{"error":"out of memory"}"#);
    let (server, _port) = sidecar(vec![
        pinned(),
        failing(),
        pinned(),
        pinned(),
        pinned(),
        failing(),
        pinned(),
        pinned(),
        failing(),
        pinned(),
        pinned(),
    ]);
    let mut reader = no_wait();
    assert_eq!(env.step(&mut reader).await, Tick::Interrupted);
    assert_eq!(env.step(&mut reader).await, Tick::UpToDate);
    assert_eq!(reads(&server), 1);
    assert!(env.kinds().is_empty());
    // Two more unlocks.
    assert_eq!(env.step(&mut no_wait()).await, Tick::Interrupted);
    assert_eq!(env.step(&mut no_wait()).await, Tick::Read);
    assert_eq!(
        env.state("img-1").await.as_deref(),
        Some(TEXT_STATE_IMAGE_FAILED)
    );
    assert_eq!(env.kinds(), [r#"{"kind":"image_unreadable"}"#]);
    assert_eq!(env.step(&mut no_wait()).await, Tick::UpToDate);
    assert_eq!(reads(&server), 3);
}

#[tokio::test]
async fn a_reader_removed_during_a_read_costs_the_image_nothing() {
    let env = Env::new().await;
    env.image("img-1").await;
    let (_server, _port) = sidecar(vec![
        pinned(),
        Canned::json(404, r#"{"error":"model not found"}"#),
        pinned(),
        says("later"),
    ]);
    let mut reader = no_wait();
    assert_eq!(env.step(&mut reader).await, Tick::NoModel);
    assert_eq!(
        env.state("img-1").await.as_deref(),
        Some(TEXT_STATE_IMAGE_PENDING)
    );
    assert!(env.kinds().is_empty());
    work_arrived();
    assert_eq!(env.step(&mut reader).await, Tick::Read);
    assert_eq!(env.text("img-1").await.as_deref(), Some("later"));
}

#[tokio::test]
async fn a_reply_a_rotation_or_a_sign_out_drops_the_read_and_keeps_the_mark() {
    for case in ["reply", "rotation", "sign-out"] {
        let env = Env::new().await;
        env.image("img-1").await;
        let (server, _port) = sidecar(vec![
            pinned(),
            says("too late").with_delay(Duration::from_secs(30)),
        ]);
        let mut reader = no_wait();
        let started = std::time::Instant::now();
        let mut held = None;
        let mut flag = None;
        let (tick, ()) = tokio::join!(env.step(&mut reader), async {
            while reads(&server) == 0 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            assert!(is_reading());
            match case {
                "reply" => held = Some(writer_gate::acquire(USER, Kind::Reply).unwrap()),
                "rotation" => flag = Some(crate::auth::epoch_guard::begin_rotation(USER).unwrap()),
                _ => env.app.state::<KeyRegistry>().clear().await,
            }
        });
        assert_eq!(tick, Tick::Interrupted, "{case}");
        assert!(started.elapsed() < Duration::from_secs(10), "{case}");
        assert!(!is_reading());
        drop((held, flag));
        assert_eq!(
            env.state("img-1").await.as_deref(),
            Some(TEXT_STATE_IMAGE_PENDING),
            "{case}"
        );
    }
}

#[tokio::test]
async fn nothing_is_read_while_something_else_runs() {
    let env = Env::new().await;
    env.image("img-1").await;
    let (server, _port) = sidecar(vec![pinned(), says("x")]);
    for kind in [Kind::Reply, Kind::FocusRun, Kind::Ingest] {
        let lease = writer_gate::acquire(USER, kind).unwrap();
        assert_eq!(env.step(&mut no_wait()).await, Tick::NotQuiet);
        drop(lease);
    }
    assert!(server.captured().is_empty());
    assert_eq!(env.step(&mut no_wait()).await, Tick::Read);
}

#[tokio::test]
async fn a_deleted_image_is_not_read() {
    let env = Env::new().await;
    env.image("img-1").await;
    output_store::delete_output(USER, PERSONA, &key(), "img-1", None)
        .await
        .unwrap();
    let (server, _port) = sidecar(vec![pinned()]);
    assert_eq!(env.step(&mut no_wait()).await, Tick::UpToDate);
    assert_eq!(reads(&server), 0);
}

#[tokio::test]
async fn a_database_that_cannot_be_read_is_asked_once_per_unlock() {
    let env = Env::new().await;
    let dir = crate::persistence::path_segment::persona_dir(USER, PERSONA).unwrap();
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("outputs.db"), vec![7u8; 4096]).unwrap();
    let (_server, _port) = sidecar(vec![pinned(), pinned()]);
    let mut reader = no_wait();
    assert_eq!(env.step(&mut reader).await, Tick::UpToDate);
    work_arrived();
    let _again = env.step(&mut reader).await;
    assert_eq!(reader.asked, 1);
}
