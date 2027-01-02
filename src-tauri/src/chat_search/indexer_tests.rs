//! items.id=1098: what the indexer writes, and everything that stops it.

use std::time::Duration;

use sqlx::Connection;

use super::*;
use crate::auth::kdf::MASTER_KEY_LEN;
use crate::persistence::chat_store;
use crate::providers::curated_models::pinned_digest;
use crate::providers::loopback_test_server::{Canned, LoopbackServer};
use crate::test_support::ENV_MUTEX;

/// Its own account: the writer gate is per account and process-wide.
const USER: &str = "indexer-user";
const PERSONA: &str = "44444444-4444-4444-8444-444444444444";
const KEY: [u8; MASTER_KEY_LEN] = [0x5Au8; MASTER_KEY_LEN];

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
        use tauri::Manager;
        let lock = ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let dir = tempfile::tempdir().unwrap();
        std::env::set_var("QR_DATA_ROOT", dir.path());
        let pool = crate::test_support::memory_pool_with_persona(USER, PERSONA).await;
        let app = crate::test_support::mock_app_with_registry(pool.clone());
        crate::test_support::populate_registry(&app.state::<KeyRegistry>(), USER, KEY).await;
        Self {
            app,
            pool,
            scheduler: ConductorScheduler::new(),
            _dir: dir,
            _lock: lock,
            saved_root,
        }
    }

    fn keys(&self) -> tauri::State<'_, KeyRegistry> {
        use tauri::Manager;
        self.app.state::<KeyRegistry>()
    }

    async fn step(&self, indexer: &mut Indexer) -> Tick {
        let keys = self.keys();
        indexer
            .step(&World {
                pool: &self.pool,
                keys: &keys,
                scheduler: &self.scheduler,
                other_work: quiet_world,
            })
            .await
    }

    async fn db(&self) -> sqlx::SqliteConnection {
        message_store::open_messages_db(USER, PERSONA, &key())
            .await
            .unwrap()
    }

    async fn run(&self, sql: &str) {
        let mut conn = self.db().await;
        sqlx::query(sql).execute(&mut conn).await.unwrap();
        conn.close().await.unwrap();
    }

    async fn say(&self, id: &str, text: &str) {
        chat_store::ensure_chat_and_bump_activity(USER, PERSONA, &key(), "chat-1", None, None)
            .await
            .unwrap();
        let mut conn = self.db().await;
        sqlx::query(
            "INSERT INTO messages (id, context_key, sender, content, created_at)
             VALUES (?, 'chat-1', 'user', ?, '2026-12-01T00:00:00Z')",
        )
        .bind(id)
        .bind(text)
        .execute(&mut conn)
        .await
        .unwrap();
        conn.close().await.unwrap();
    }

    /// (message id, piece, mark, dims) of every stored vector.
    async fn rows(&self) -> Vec<(String, i64, String, i64)> {
        let mut conn = self.db().await;
        let rows = sqlx::query_as(
            "SELECT message_id, piece, mark, dims FROM message_vectors
             ORDER BY message_id, piece",
        )
        .fetch_all(&mut conn)
        .await
        .unwrap();
        conn.close().await.unwrap();
        rows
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
        &format!(r#"{{"models":[{{"name":"{SEARCH_MODEL_TAG}","digest":"{digest}"}}]}}"#),
    )
}

fn pinned() -> Canned {
    tags(pinned_digest(SEARCH_MODEL_TAG).unwrap())
}

fn vectors(count: usize) -> Canned {
    let one = vec![0.5f32; meaning::DIMS];
    Canned::json(
        200,
        &serde_json::json!({ "embeddings": vec![one; count] }).to_string(),
    )
}

fn no_wait() -> Indexer {
    Indexer::new(OllamaClient::new(), Duration::ZERO)
}

fn paths(server: &LoopbackServer) -> Vec<String> {
    server.captured().into_iter().map(|c| c.path).collect()
}

#[tokio::test]
async fn messages_get_vectors_and_lose_them_with_their_text() {
    let env = Env::new().await;
    env.say("m1", "a short one").await;
    env.say("m2", &"A sentence that repeats. ".repeat(80)).await;
    let (server, _port) = sidecar(vec![pinned(), pinned(), vectors(2), pinned(), vectors(1)]);
    let mut indexer = no_wait();
    assert_eq!(env.step(&mut indexer).await, Tick::Indexed(2));

    let asked = server.captured();
    let embeds: Vec<serde_json::Value> = asked
        .iter()
        .filter(|c| c.path == "/api/embed")
        .map(|c| c.json())
        .collect();
    assert_eq!(embeds.len(), 2);
    for body in &embeds {
        assert_eq!(body["truncate"], false);
        assert_eq!(body["model"], SEARCH_MODEL_TAG);
        for input in body["input"].as_array().unwrap() {
            assert!(input.as_str().unwrap().starts_with("title: none | text: "));
        }
    }

    let mark = meaning::mark();
    let dims = i64::try_from(meaning::DIMS).unwrap();
    let row = |id: &str, piece| (id.to_owned(), piece, mark.clone(), dims);
    assert_eq!(env.rows().await, [row("m1", 0), row("m2", 0), row("m2", 1)]);

    env.run("UPDATE messages SET content = 'changed' WHERE id = 'm2'")
        .await;
    assert_eq!(env.rows().await, [row("m1", 0)]);
    env.run("DELETE FROM messages WHERE id = 'm1'").await;
    assert!(env.rows().await.is_empty());
}

#[tokio::test]
async fn nothing_is_sent_while_something_else_runs_or_ran_just_now() {
    let env = Env::new().await;
    env.say("m1", "text").await;
    let (server, _port) = sidecar(vec![pinned(), pinned(), vectors(1)]);

    let mut indexer = Indexer::new(OllamaClient::new(), QUIET);
    for kind in [Kind::Reply, Kind::FocusRun, Kind::Ingest] {
        let lease = writer_gate::acquire(USER, kind).unwrap();
        assert_eq!(env.step(&mut indexer).await, Tick::NotQuiet);
        drop(lease);
    }
    // Over, but not for long enough.
    assert_eq!(env.step(&mut indexer).await, Tick::NotQuiet);
    {
        let _slot = env
            .scheduler
            .inference_slot(
                "run-1",
                crate::conductor::concurrency::PathPriority::Interactive,
            )
            .await;
        assert_eq!(env.step(&mut no_wait()).await, Tick::NotQuiet);
    }
    assert!(server.captured().is_empty());
    assert_eq!(env.step(&mut no_wait()).await, Tick::Indexed(1));
}

/// Runs one step against a model that answers slowly, does `interrupt` once
/// the request is out, and expects the request to be dropped.
async fn interrupted_by<F, Fut>(env: &Env, interrupt: F)
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    env.say("m1", "text").await;
    let (server, _port) = sidecar(vec![
        pinned(),
        pinned(),
        vectors(1).with_delay(Duration::from_secs(30)),
    ]);
    let mut indexer = no_wait();
    let started = std::time::Instant::now();
    let (tick, ()) = tokio::join!(env.step(&mut indexer), async {
        while !paths(&server).iter().any(|p| p == "/api/embed") {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        interrupt().await;
    });
    assert_eq!(tick, Tick::Interrupted);
    assert!(started.elapsed() < Duration::from_secs(10));
}

#[tokio::test]
async fn a_new_message_drops_the_request_in_flight() {
    let env = Env::new().await;
    let mut held = None;
    interrupted_by(&env, || async {
        held = Some(writer_gate::acquire(USER, Kind::Reply).unwrap());
    })
    .await;
    assert!(env.rows().await.is_empty());
}

#[tokio::test]
async fn a_lock_drops_the_request_and_nothing_is_written() {
    let env = Env::new().await;
    interrupted_by(&env, || async { env.keys().clear().await }).await;
    assert!(env.rows().await.is_empty());
}

#[tokio::test]
async fn a_key_rotation_drops_the_request_and_is_not_kept_waiting() {
    let env = Env::new().await;
    let mut drain = None;
    interrupted_by(&env, || async {
        drain = Some(writer_gate::begin_drain(USER).unwrap());
    })
    .await;
    assert_eq!(writer_gate::live_leases(USER), 0);
}

#[tokio::test]
async fn another_digest_runs_nothing_and_keeps_what_is_there() {
    let env = Env::new().await;
    env.say("m1", "text").await;
    let (server, _port) = sidecar(vec![tags(&"0".repeat(64))]);
    assert_eq!(env.step(&mut no_wait()).await, Tick::NoModel);
    assert_eq!(paths(&server), ["/api/tags"]);
}

#[tokio::test]
async fn another_mark_is_rebuilt_and_a_removed_model_takes_its_vectors() {
    let env = Env::new().await;
    env.say("m1", "text").await;
    // A failure notice is never indexed again, so only the removal of other
    // marks takes its old vector away.
    env.say("m0", "a notice").await;
    env.run("UPDATE messages SET is_error = 1 WHERE id = 'm0'")
        .await;
    for id in ["m0", "m1"] {
        env.run(&format!(
            "INSERT INTO message_vectors VALUES ('{id}', 0, 'an older model', 1, x'00000000')"
        ))
        .await;
    }
    {
        let (_server, _port) = sidecar(vec![pinned(), pinned(), vectors(1)]);
        assert_eq!(env.step(&mut no_wait()).await, Tick::Indexed(1));
    }
    let rows = env.rows().await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].2, meaning::mark());

    let (server, _port) = sidecar(vec![Canned::json(200, r#"{"models":[]}"#)]);
    assert_eq!(env.step(&mut no_wait()).await, Tick::NoModel);
    assert_eq!(paths(&server), ["/api/tags"]);
    assert!(env.rows().await.is_empty());
}

#[tokio::test]
async fn an_input_the_model_refuses_is_marked_and_not_asked_for_again() {
    let env = Env::new().await;
    env.say("m1", "text").await;
    let refused = || Canned::json(400, "the input length exceeds the context length");
    let (_server, _port) = sidecar(vec![pinned(), pinned(), refused(), pinned(), refused()]);
    let mut indexer = no_wait();
    assert_eq!(env.step(&mut indexer).await, Tick::Indexed(1));
    assert_eq!(env.rows().await[0].3, 0);
}

#[tokio::test]
async fn vectors_are_stored_only_under_the_encryption_and_leave_on_removal() {
    let env = Env::new().await;
    env.say("m1", "text").await;
    let marker = b"VECTORMARKERBYTES123".to_vec();
    let mut conn = env.db().await;
    store::save_vectors(
        &mut conn,
        "m1",
        "text",
        "mark",
        std::slice::from_ref(&marker),
    )
    .await
    .unwrap();
    // Text that changed since it was read: nothing is stored for it.
    store::save_vectors(&mut conn, "m1", "older text", "other", &[vec![1, 2, 3, 4]])
        .await
        .unwrap();
    conn.close().await.unwrap();
    assert!(env.rows().await.is_empty());
    let mut conn = env.db().await;
    store::save_vectors(
        &mut conn,
        "m1",
        "text",
        "mark",
        std::slice::from_ref(&marker),
    )
    .await
    .unwrap();
    conn.close().await.unwrap();

    let holds = |bytes: Vec<u8>| bytes.windows(marker.len()).any(|w| w == marker);
    let mut files = 0;
    let mut stack = vec![env._dir.path().to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                stack.push(path);
            } else if path.to_string_lossy().contains("messages.db") {
                files += 1;
                assert!(!holds(std::fs::read(&path).unwrap()), "{path:?}");
            }
        }
    }
    assert!(files > 0);

    remove_all_vectors(&env.pool, USER, &key()).await.unwrap();
    assert!(env.rows().await.is_empty());
}

fn no_model() -> Canned {
    Canned::json(200, r#"{"models":[]}"#)
}

/// A look that does not wait out the rest after the last one.
async fn look(env: &Env, indexer: &mut Indexer) -> Tick {
    indexer.rest_until = None;
    env.step(indexer).await
}

const PLANTED: &str = "INSERT INTO message_vectors VALUES ('m1', 0, 'planted', 1, x'00000000')";

#[tokio::test]
async fn without_the_model_the_files_are_cleared_once_and_then_left_alone() {
    let env = Env::new().await;
    env.say("m1", "text").await;
    env.run(PLANTED).await;
    let (server, _port) = sidecar(vec![no_model(), no_model(), no_model()]);
    let mut indexer = no_wait();
    assert_eq!(env.step(&mut indexer).await, Tick::NoModel);
    assert_eq!(indexer.opens, 1);
    assert!(env.rows().await.is_empty());

    env.run(PLANTED).await;
    for _ in 0..2 {
        assert_eq!(look(&env, &mut indexer).await, Tick::NoModel);
    }
    assert_eq!(indexer.opens, 1);
    assert_eq!(env.rows().await.len(), 1);
    assert_eq!(paths(&server).len(), 3);
}

#[tokio::test]
async fn a_model_that_was_there_and_is_removed_is_cleared_after_again() {
    let env = Env::new().await;
    env.say("m1", "text").await;
    // The embed call reads the digest itself: two reads for one batch.
    let (_server, _port) = sidecar(vec![
        no_model(),
        pinned(),
        pinned(),
        pinned(),
        vectors(1),
        no_model(),
    ]);
    let mut indexer = no_wait();
    assert_eq!(env.step(&mut indexer).await, Tick::NoModel);
    // It has arrived: the quiet period starts before anything is sent.
    assert_eq!(look(&env, &mut indexer).await, Tick::NotQuiet);
    assert_eq!(env.step(&mut indexer).await, Tick::Indexed(1));
    assert_eq!(env.rows().await.len(), 1);
    assert_eq!(look(&env, &mut indexer).await, Tick::NoModel);
    assert!(env.rows().await.is_empty());
}

#[tokio::test]
async fn a_database_that_could_not_be_cleared_is_tried_again() {
    const BROKEN: &str = "66666666-6666-4666-8666-666666666666";
    let env = Env::new().await;
    env.say("m1", "text").await;
    crate::test_support::grant_persona(&env.pool, USER, BROKEN).await;
    let dir = crate::persistence::path_segment::persona_dir(USER, BROKEN).unwrap();
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("messages.db");
    std::fs::write(&db, b"not a database").unwrap();

    let (_server, _port) = sidecar(vec![no_model(), no_model(), no_model(), no_model()]);
    let mut indexer = no_wait();
    assert_eq!(env.step(&mut indexer).await, Tick::NoModel);
    assert_eq!(indexer.opens, 2);
    // Only the one that failed.
    assert_eq!(look(&env, &mut indexer).await, Tick::NoModel);
    assert_eq!(indexer.opens, 3);
    std::fs::remove_file(&db).unwrap();
    crate::persistence::migrations::forget_migrated_for_test(&db);
    drop(
        message_store::open_messages_db(USER, BROKEN, &key())
            .await
            .unwrap(),
    );
    assert_eq!(look(&env, &mut indexer).await, Tick::NoModel);
    assert_eq!(indexer.opens, 4);
    assert_eq!(look(&env, &mut indexer).await, Tick::NoModel);
    assert_eq!(indexer.opens, 4);
}

#[tokio::test]
async fn another_account_unlocked_later_gets_its_own_turn() {
    const SECOND: &str = "indexer-user-2";
    const THEIRS: &str = "77777777-7777-4777-8777-777777777777";
    let env = Env::new().await;
    env.say("m1", "text").await;
    crate::test_support::grant_persona(&env.pool, SECOND, THEIRS).await;
    chat_store::ensure_chat_and_bump_activity(SECOND, THEIRS, &key(), "chat-1", None, None)
        .await
        .unwrap();

    let (_server, _port) = sidecar(vec![no_model(), no_model(), no_model()]);
    let mut indexer = no_wait();
    assert_eq!(env.step(&mut indexer).await, Tick::NoModel);
    assert_eq!(indexer.opens, 1);
    env.keys().clear().await;
    assert_eq!(env.step(&mut indexer).await, Tick::NoAccount);
    crate::test_support::populate_registry(&env.keys(), SECOND, KEY).await;
    assert_eq!(look(&env, &mut indexer).await, Tick::NoModel);
    assert_eq!(indexer.opens, 2);

    // The first account again, after a lock: its own turn once more.
    env.keys().clear().await;
    assert_eq!(env.step(&mut indexer).await, Tick::NoAccount);
    crate::test_support::populate_registry(&env.keys(), USER, KEY).await;
    assert_eq!(look(&env, &mut indexer).await, Tick::NoModel);
    assert_eq!(indexer.opens, 3);
}

#[test]
fn with_no_model_the_task_wakes_once_a_minute() {
    assert_eq!(pause_after(Tick::NoModel), REST);
    assert_eq!(pause_after(Tick::Indexed(1)), WATCH);
    for tick in [
        Tick::NoAccount,
        Tick::NotQuiet,
        Tick::UpToDate,
        Tick::Failed,
    ] {
        assert_eq!(pause_after(tick), TICK, "{tick:?}");
    }
}

#[tokio::test]
async fn a_delete_that_failed_is_tried_again() {
    let env = Env::new().await;
    env.say("m1", "text").await;
    env.run(PLANTED).await;
    env.run(
        "CREATE TRIGGER planted_stop BEFORE DELETE ON message_vectors \
         BEGIN SELECT RAISE(ABORT, 'planted'); END",
    )
    .await;
    let (_server, _port) = sidecar(vec![no_model(), no_model(), no_model()]);
    let mut indexer = no_wait();
    assert_eq!(env.step(&mut indexer).await, Tick::NoModel);
    assert_eq!(env.rows().await.len(), 1);

    env.run("DROP TRIGGER planted_stop").await;
    assert_eq!(look(&env, &mut indexer).await, Tick::NoModel);
    assert!(env.rows().await.is_empty());
    assert_eq!(look(&env, &mut indexer).await, Tick::NoModel);
    assert_eq!(indexer.opens, 2);
}
