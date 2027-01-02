//! items.id=1098: search stays inside one Persona and one account, finds only
//! listed chats, and follows edits and deletions.

use sqlx::Connection;
use tauri::Manager;

use super::*;
use crate::auth::kdf::MASTER_KEY_LEN;
use crate::persistence::{chat_store, message_store};
use crate::providers::loopback_test_server::{Canned, LoopbackServer};
use crate::test_support::ENV_MUTEX;

const USER: &str = "user-a";
const MINE: &str = "11111111-1111-4111-8111-111111111111";
const OTHER: &str = "22222222-2222-4222-8222-222222222222";
const THEIRS: &str = "33333333-3333-4333-8333-333333333333";
const KEY: [u8; MASTER_KEY_LEN] = [0x5Au8; MASTER_KEY_LEN];

struct Env {
    app: tauri::App<tauri::test::MockRuntime>,
    _dir: tempfile::TempDir,
    _lock: tokio::sync::MutexGuard<'static, ()>,
    saved_root: Option<String>,
}

impl Drop for Env {
    fn drop(&mut self) {
        match &self.saved_root {
            Some(v) => std::env::set_var("QR_DATA_ROOT", v),
            None => std::env::remove_var("QR_DATA_ROOT"),
        }
    }
}

async fn env() -> Env {
    let lock = ENV_MUTEX.lock().await;
    let saved_root = std::env::var("QR_DATA_ROOT").ok();
    let dir = tempfile::tempdir().unwrap();
    std::env::set_var("QR_DATA_ROOT", dir.path());
    let pool = crate::test_support::memory_pool_with_persona(USER, MINE).await;
    crate::test_support::grant_persona(&pool, USER, OTHER).await;
    crate::test_support::grant_persona(&pool, "user-b", THEIRS).await;
    let app = crate::test_support::mock_app_with_registry(pool);
    crate::test_support::populate_registry(&app.state::<KeyRegistry>(), USER, KEY).await;
    Env {
        app,
        _dir: dir,
        _lock: lock,
        saved_root,
    }
}

fn key() -> String {
    key_hex(&KEY).to_string()
}

/// A listed chat holding one message, saved as the app saves them.
async fn say(persona: &str, context: &str, sender: &str, text: &str) -> String {
    chat_store::ensure_chat_and_bump_activity(
        USER,
        persona,
        &key(),
        context,
        Some("a title"),
        None,
    )
    .await
    .unwrap();
    let mut conn = message_store::open_messages_db(USER, persona, &key())
        .await
        .unwrap();
    let id = uuid::Uuid::new_v4().to_string();
    sqlx::query(
        "INSERT INTO messages (id, context_key, sender, content, created_at)
         VALUES (?, ?, ?, ?, '2026-12-01T00:00:00Z')",
    )
    .bind(&id)
    .bind(context)
    .bind(sender)
    .bind(text)
    .execute(&mut conn)
    .await
    .unwrap();
    conn.close().await.unwrap();
    id
}

async fn run(persona: &str, sql: &str) {
    let mut conn = message_store::open_messages_db(USER, persona, &key())
        .await
        .unwrap();
    sqlx::query(sql).execute(&mut conn).await.unwrap();
    conn.close().await.unwrap();
}

async fn search(env: &Env, persona: &str, query: &str) -> Result<ChatWordResults, String> {
    search_chat_words(
        persona.to_owned(),
        query.to_owned(),
        env.app.state(),
        env.app.state(),
    )
    .await
}

async fn found(env: &Env, persona: &str, query: &str) -> Vec<String> {
    let mut ids: Vec<String> = search(env, persona, query)
        .await
        .unwrap()
        .hits
        .into_iter()
        .map(|h| h.message_id)
        .collect();
    ids.sort();
    ids
}

#[tokio::test]
async fn a_search_never_leaves_its_persona_or_account() {
    let env = env().await;
    let mine = say(MINE, "chat-1", "user", "the zebra enclosure").await;
    let other = say(OTHER, "chat-2", "user", "the zebra crossing").await;
    assert_eq!(found(&env, MINE, "zebra").await, [mine]);
    assert_eq!(found(&env, OTHER, "zebra").await, [other]);
    assert_eq!(
        search(&env, THEIRS, "zebra").await.unwrap_err(),
        "persona_not_found"
    );
    // A chats row of another Persona in this database is not shown either.
    run(MINE, &format!("UPDATE chats SET persona_id = '{OTHER}'")).await;
    assert!(found(&env, MINE, "zebra").await.is_empty());
}

#[tokio::test]
async fn a_search_without_a_session_is_refused() {
    let env = env().await;
    env.app.state::<KeyRegistry>().clear().await;
    assert!(search(&env, MINE, "zebra").await.is_err());
}

#[tokio::test]
async fn archived_chats_failure_notices_and_empty_rows_are_not_found() {
    let env = env().await;
    say(MINE, "chat-gone", "user", "walrus in an archived chat").await;
    run(
        MINE,
        "UPDATE chats SET archived_at = '2026-12-02T00:00:00Z'",
    )
    .await;
    let kept = say(MINE, "chat-1", "assistant", "walrus kept").await;
    say(MINE, "chat-1", "assistant", "walrus error notice").await;
    run(
        MINE,
        "UPDATE messages SET is_error = 1 WHERE content LIKE '%notice'",
    )
    .await;
    say(MINE, "chat-1", "assistant", "").await;
    assert_eq!(found(&env, MINE, "walrus").await, [kept]);
}

/// items.id=908: the check of a draft is written by code and repeats words of the
/// draft and of the user. It is neither found by words nor given a vector.
#[tokio::test]
async fn a_draft_check_message_is_not_searched() {
    let env = env().await;
    let kept = say(MINE, "chat-1", "user", "the walrus letter").await;
    let mut conn = message_store::open_messages_db(USER, MINE, &key())
        .await
        .unwrap();
    message_store::save_check_message(&mut conn, "chat-1", "The draft says walrus.", "{}")
        .await
        .unwrap();
    let waiting = crate::persistence::chat_search_store::pending(&mut conn, MINE, "mark", 10)
        .await
        .unwrap();
    assert_eq!(waiting.iter().map(|w| &w.0).collect::<Vec<_>>(), [&kept]);
    let progress = crate::persistence::chat_search_store::progress(&mut conn, MINE, "mark")
        .await
        .unwrap();
    assert_eq!(progress, (0, 1));
    conn.close().await.unwrap();
    assert_eq!(found(&env, MINE, "walrus").await, [kept]);
}

#[tokio::test]
async fn every_word_comes_before_any_word_and_says_which_it_is() {
    let env = env().await;
    let both = say(MINE, "chat-1", "user", "Planting tomatoes in clay soil").await;
    let one = say(MINE, "chat-1", "assistant", "Clay pots crack in frost").await;

    let all = search(&env, MINE, "tomato clay").await.unwrap();
    assert!(all.every_word);
    assert_eq!(all.hits.len(), 1);
    assert_eq!(all.hits[0].message_id, both);
    assert_eq!(all.hits[0].chat.context_key, "chat-1");
    assert_eq!(all.hits[0].chat.kind, "qr");
    assert!(all.hits[0].excerpt.contains("tomatoes"));

    let any = search(&env, MINE, "frost tomatoes").await.unwrap();
    assert!(!any.every_word);
    let mut ids: Vec<&str> = any.hits.iter().map(|h| h.message_id.as_str()).collect();
    ids.sort_unstable();
    let mut want = [both.as_str(), one.as_str()];
    want.sort_unstable();
    assert_eq!(ids, want);

    assert!(found(&env, MINE, "penguin").await.is_empty());
    assert!(found(&env, MINE, "\"*( ").await.is_empty());
}

#[tokio::test]
async fn an_edit_or_deletion_leaves_nothing_behind_in_the_index() {
    let env = env().await;
    let id = say(MINE, "chat-1", "user", "narwhal").await;
    run(MINE, "UPDATE messages SET content = 'otter'").await;
    assert!(found(&env, MINE, "narwhal").await.is_empty());
    assert_eq!(found(&env, MINE, "otter").await, [id]);
    run(MINE, "DELETE FROM messages").await;
    // The index itself holds no row, not only the join that hides one.
    let mut conn = message_store::open_messages_db(USER, MINE, &key())
        .await
        .unwrap();
    let left: (i64,) = sqlx::query_as(
        "SELECT COUNT(*) FROM messages_fts WHERE messages_fts MATCH '\"otter\" OR \"narwhal\"'",
    )
    .fetch_one(&mut conn)
    .await
    .unwrap();
    assert_eq!(left.0, 0);
}

#[tokio::test]
async fn messages_written_before_the_index_are_indexed_by_its_migration() {
    let env = env().await;
    say(MINE, "chat-1", "user", "an old pelican").await;
    // Back to version 7: no index, no triggers, one message.
    for sql in [
        "DROP TRIGGER messages_fts_insert",
        "DROP TRIGGER messages_fts_update",
        "DROP TRIGGER messages_fts_delete",
        "DROP TABLE messages_fts",
        "DROP TRIGGER message_vectors_delete",
        "DROP TRIGGER message_vectors_update",
        "DROP TABLE message_vectors",
        // items.id=908: messages_011.sql, applied again with the two above.
        "ALTER TABLE messages DROP COLUMN kind",
        "ALTER TABLE messages DROP COLUMN check_json",
        "ALTER TABLE messages DROP COLUMN is_draft",
        "ALTER TABLE chats DROP COLUMN focus_id",
        "DELETE FROM schema_version WHERE version > 7",
    ] {
        run(MINE, sql).await;
    }
    let path = crate::persistence::path_segment::persona_dir(USER, MINE)
        .unwrap()
        .join("messages.db");
    crate::persistence::migrations::forget_migrated_for_test(&path);
    assert_eq!(found(&env, MINE, "pelican").await.len(), 1);
}

#[tokio::test]
async fn the_index_holds_no_text_outside_the_encryption() {
    let env = env().await;
    say(MINE, "chat-1", "user", "xylophonequartz").await;
    assert_eq!(found(&env, MINE, "xylophonequartz").await.len(), 1);
    let mut files = 0;
    let mut stack = vec![env._dir.path().to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            if !path.to_string_lossy().contains("messages.db") {
                continue;
            }
            // A journal file can close away between the listing and the read.
            let Ok(bytes) = std::fs::read(&path) else {
                continue;
            };
            files += 1;
            assert!(
                !bytes.windows(9).any(|w| w == b"xylophone"),
                "plain text in {path:?}"
            );
        }
    }
    assert!(files > 0, "no messages.db was looked at");
}

/// Sends the sidecar address to a loopback server for one test.
struct Sidecar {
    server: LoopbackServer,
    _port: crate::ollama_sidecar::ForcedPortGuard,
}

impl Sidecar {
    fn answering(answers: Vec<Canned>) -> Self {
        let server = LoopbackServer::start(answers);
        let port = server.port();
        crate::ollama_sidecar::force_trust_for_test(true);
        Self {
            server,
            _port: crate::ollama_sidecar::ForcedPortGuard::set(port),
        }
    }
}

impl Drop for Sidecar {
    fn drop(&mut self) {
        crate::ollama_sidecar::force_trust_for_test(false);
    }
}

fn tags(digest: &str) -> Canned {
    Canned::json(
        200,
        &format!(r#"{{"models":[{{"name":"{SEARCH_MODEL_TAG}","digest":"{digest}"}}]}}"#),
    )
}

#[tokio::test]
async fn the_search_model_counts_as_installed_only_under_its_pinned_digest() {
    let _lock = ENV_MUTEX.lock().await;
    let pin = crate::providers::curated_models::pinned_digest(SEARCH_MODEL_TAG).unwrap();
    for (answer, want) in [
        (tags(pin), SearchModelState::Installed),
        (tags(&"0".repeat(64)), SearchModelState::NotInstalled),
        (
            Canned::json(200, r#"{"models":[]}"#),
            SearchModelState::NotInstalled,
        ),
        (Canned::json(500, "no"), SearchModelState::Unavailable),
    ] {
        let sidecar = Sidecar::answering(vec![answer]);
        assert_eq!(model_state(&OllamaClient::new()).await, want);
        assert_eq!(sidecar.server.captured().len(), 1);
    }
    crate::ollama_sidecar::force_trust_for_test(false);
    assert_eq!(
        model_state(&OllamaClient::new()).await,
        SearchModelState::Unavailable
    );
}

#[tokio::test]
async fn not_now_is_remembered_for_the_account_that_said_it() {
    let env = env().await;
    env.app
        .manage(tokio::sync::Mutex::new(PullCancellationRegistry::default()));
    env.app.manage(OllamaClient::new());
    let status = || {
        chat_search_model_status(
            env.app.state(),
            env.app.state(),
            env.app.state(),
            env.app.state(),
        )
    };
    let pool = env.app.state::<sqlx::SqlitePool>();
    sqlx::query("CREATE TABLE instance_config (key TEXT PRIMARY KEY, value TEXT NOT NULL)")
        .execute(pool.inner())
        .await
        .unwrap();
    assert!(!status().await.unwrap().offer_hidden);
    hide_chat_search_offer(env.app.state(), env.app.state())
        .await
        .unwrap();
    assert!(status().await.unwrap().offer_hidden);
    let other: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM instance_config WHERE key = ?")
        .bind(offer_key("user-b"))
        .fetch_one(pool.inner())
        .await
        .unwrap();
    assert_eq!(other.0, 0);
}

fn embedding(values: &[f32]) -> Canned {
    let mut vector = vec![0.0f32; meaning::DIMS];
    vector[..values.len()].copy_from_slice(values);
    Canned::json(
        200,
        &serde_json::json!({ "embeddings": [vector] }).to_string(),
    )
}

async fn give_vector(persona: &str, id: &str, text: &str, values: &[f32]) {
    let mut vector = vec![0.0f32; meaning::DIMS];
    vector[..values.len()].copy_from_slice(values);
    let mut conn = message_store::open_messages_db(USER, persona, &key())
        .await
        .unwrap();
    chat_search_store::save_vectors(
        &mut conn,
        id,
        text,
        &meaning::mark(),
        &[meaning::to_blob(&vector)],
    )
    .await
    .unwrap();
    conn.close().await.unwrap();
}

#[tokio::test]
async fn search_by_meaning_ranks_within_its_persona_and_says_how_far_it_got() {
    let env = env().await;
    env.app.manage(OllamaClient::new());
    let near = say(MINE, "chat-1", "user", "near").await;
    let far = say(MINE, "chat-1", "assistant", "far").await;
    say(MINE, "chat-1", "user", "not ready yet").await;
    let other = say(OTHER, "chat-2", "user", "other").await;
    give_vector(MINE, &near, "near", &[1.0, 0.1]).await;
    give_vector(MINE, &far, "far", &[0.0, 1.0]).await;
    give_vector(OTHER, &other, "other", &[1.0, 0.0]).await;

    let ask = |persona: &str| {
        search_chat_meaning(
            persona.to_owned(),
            "anything".to_owned(),
            env.app.state(),
            env.app.state(),
            env.app.state(),
        )
    };
    let pin = crate::providers::curated_models::pinned_digest(SEARCH_MODEL_TAG).unwrap();
    {
        let sidecar = Sidecar::answering(vec![tags(pin), embedding(&[1.0, 0.0])]);
        let got = ask(MINE).await.unwrap();
        assert_eq!(got.state, MeaningState::Ok);
        let ids: Vec<&str> = got.hits.iter().map(|h| h.message_id.as_str()).collect();
        assert_eq!(ids, [near.as_str(), far.as_str()]);
        assert_eq!((got.ready, got.total), (2, 3));
        assert_eq!(
            sidecar.server.captured()[1].json()["input"][0],
            "task: search result | query: anything"
        );
    }
    {
        let _sidecar = Sidecar::answering(vec![Canned::json(200, r#"{"models":[]}"#)]);
        assert_eq!(ask(MINE).await.unwrap().state, MeaningState::NoModel);
    }
    {
        let _sidecar = Sidecar::answering(vec![tags(pin), Canned::json(500, "no")]);
        assert_eq!(ask(MINE).await.unwrap().state, MeaningState::Unavailable);
    }
    assert_eq!(ask(THEIRS).await.unwrap_err(), "persona_not_found");
}

/// The addresses a person reads on the panel are the ones its links open.
#[test]
fn the_panel_shows_the_addresses_its_links_open() {
    let panel = include_str!("../../../frontend/src/navShell/ChatSearchDownload.tsx");
    for page in [SearchTermsPage::Terms, SearchTermsPage::ProhibitedUse] {
        let shown = page.url().strip_prefix("https://").unwrap();
        assert!(panel.contains(&format!("'{shown}'")), "{shown}");
    }
}
