// src-tauri/src/commands/document_session_tests.rs
//
// items.id=903 unit B: set_document_privacy_flag through its *_for_session body, against
// a real shared.db and the persona's encrypted outputs.db under a scratch data root.

use super::*;
use crate::persistence::persona_store;
use crate::persistence::session_store::latch_write_suppressed;
use crate::test_support::ENV_MUTEX;

const CHAT: &str = "chat-doc";
const FOCUS: &str = "doc-fixture";
const PLAIN: &str = "doc-plain";
const MASTER_KEY: [u8; crate::auth::kdf::MASTER_KEY_LEN] =
    [0xCDu8; crate::auth::kdf::MASTER_KEY_LEN];

struct Env {
    _tempdir: tempfile::TempDir,
    _lock: tokio::sync::MutexGuard<'static, ()>,
    saved_root: Option<String>,
    pool: sqlx::SqlitePool,
    user: String,
    persona: String,
    key: String,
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
    let tempdir = tempfile::tempdir().expect("tempdir");
    std::env::set_var("QR_DATA_ROOT", tempdir.path());
    crate::persistence::migrations::migrate_shared_db()
        .await
        .expect("shared.db");
    let pool =
        sqlx::SqlitePool::connect_with(crate::providers::utils::connect_options_unencrypted(
            &crate::providers::utils::db_path_shared(),
        ))
        .await
        .expect("pool");
    let key = crate::auth::registry::key_hex_plain(&MASTER_KEY);
    let user = uuid::Uuid::new_v4().to_string();
    crate::auth::user_store::create_user(
        &pool,
        &user,
        "Doc User",
        "user",
        false,
        &[0u8; crate::auth::kdf::SALT_LEN],
        crate::auth::kdf::DEFAULT_ARGON2_MEMORY_KIB,
        crate::auth::kdf::DEFAULT_ARGON2_ITERATIONS,
        crate::auth::kdf::DEFAULT_ARGON2_PARALLELISM,
        &[0u8; 32],
    )
    .await
    .expect("create_user");
    let persona = uuid::Uuid::new_v4().to_string();
    persona_store::create_persona(&pool, &persona, "P", "personal", &user, &key, None)
        .await
        .expect("create_persona");
    for focus in [FOCUS, PLAIN] {
        sqlx::query(
            "INSERT INTO focuses
                (focus_id, display_name, description, version, max_routing_tier,
                 output_type, suggest_in_focuses, multi_source_validation,
                 generic_title_template, status, created_at, updated_at)
             VALUES (?, 'Doc Fixture', '', '1.0', 'local_only', 'general', '[]', 0,
                     'Hidden', 'shipped', datetime('now'), datetime('now'))",
        )
        .bind(focus)
        .execute(&pool)
        .await
        .unwrap();
    }
    for sql in [
        "INSERT INTO focus_launch_questions
           (focus_id, question_id, slot, kind, sort_order, asked, default_option, prompt)
         VALUES ('doc-fixture', 'kind', 'document_type', 'choice', 0, 1, 'cover_letter', 'Which kind?')",
        "INSERT INTO focus_launch_options
           (focus_id, question_id, option_id, sort_order, label, hint)
         VALUES ('doc-fixture', 'kind', 'cover_letter', 0, 'Cover letter', ''),
                ('doc-fixture', 'kind', 'rma_letter', 1, 'RMA letter', '')",
    ] {
        sqlx::query(sql).execute(&pool).await.unwrap();
    }
    Env {
        _tempdir: tempdir,
        _lock: lock,
        saved_root,
        pool,
        user,
        persona,
        key,
    }
}

async fn set(
    e: &Env,
    chat: &str,
    focus: &str,
    flag: DocumentPrivacyFlag,
    output: Option<&str>,
) -> Result<DocumentSessionView, String> {
    set_document_privacy_flag_for_session(
        &e.pool, &e.user, &e.key, &e.persona, chat, focus, flag, output,
    )
    .await
}

async fn conn(e: &Env) -> sqlx::SqliteConnection {
    output_store::open_outputs_db_retrying(&e.user, &e.persona, &e.key)
        .await
        .unwrap()
}

#[tokio::test]
async fn the_flag_is_stored_with_the_runs_document_type() {
    let e = env().await;
    let v = set(&e, CHAT, FOCUS, DocumentPrivacyFlag::Medical, None)
        .await
        .unwrap();
    assert_eq!(v.document_type, "cover_letter", "the question's default");
    assert_eq!(v.document_privacy_flag, Some(DocumentPrivacyFlag::Medical));
    assert!(v.local_only);
    // A stored answer is the type, as the run start would select it.
    let mut c = conn(&e).await;
    sqlx::query(
        "INSERT INTO session_variables
            (context_key, focus_id, name, value, version, written_by_run, created_at, updated_at)
         VALUES (?, ?, 'document_type', 'rma_letter', 1, 'launch', 't', 't')",
    )
    .bind(CHAT)
    .bind(FOCUS)
    .execute(&mut c)
    .await
    .unwrap();
    let v = set(&e, CHAT, FOCUS, DocumentPrivacyFlag::General, None)
        .await
        .unwrap();
    assert_eq!(v.document_type, "rma_letter");
    assert!(!v.local_only);
}

#[tokio::test]
async fn a_focus_without_a_document_type_question_is_refused() {
    let e = env().await;
    assert_eq!(
        set(&e, CHAT, PLAIN, DocumentPrivacyFlag::Legal, None)
            .await
            .unwrap_err(),
        "no_document_type"
    );
}

#[tokio::test]
async fn a_one_time_chat_is_refused_with_its_own_code() {
    let e = env().await;
    let mut c = conn(&e).await;
    latch_write_suppressed(&mut c, CHAT, FOCUS, "run-1")
        .await
        .unwrap();
    assert_eq!(
        set(&e, CHAT, FOCUS, DocumentPrivacyFlag::Legal, None)
            .await
            .unwrap_err(),
        "one_time_chat"
    );
    assert!(document_session_store::get(&mut c, CHAT, FOCUS)
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn a_foreign_output_id_refuses_the_whole_command() {
    let e = env().await;
    let mut c = conn(&e).await;
    for (run, chat, out) in [("r1", CHAT, "o1"), ("r2", "chat-other", "o2")] {
        sqlx::query(
            "INSERT INTO focus_runs (id, focus_id, status, started_at, context_key)
             VALUES (?, ?, 'complete', datetime('now'), ?)",
        )
        .bind(run)
        .bind(FOCUS)
        .bind(chat)
        .execute(&mut c)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO outputs (id, focus_run_id, output_type, content, created_at, updated_at)
             VALUES (?, ?, 'document', 'x', datetime('now'), datetime('now'))",
        )
        .bind(out)
        .bind(run)
        .execute(&mut c)
        .await
        .unwrap();
    }
    assert_eq!(
        set(&e, CHAT, FOCUS, DocumentPrivacyFlag::Legal, Some("o2"))
            .await
            .unwrap_err(),
        "invalid_output_id"
    );
    assert!(
        document_session_store::get(&mut c, CHAT, FOCUS)
            .await
            .unwrap()
            .is_none(),
        "nothing was written"
    );
    set(&e, CHAT, FOCUS, DocumentPrivacyFlag::Legal, Some("o1"))
        .await
        .unwrap();
    let f: Option<String> =
        sqlx::query_scalar("SELECT document_privacy_flag FROM outputs WHERE id = 'o1'")
            .fetch_one(&mut c)
            .await
            .unwrap();
    assert_eq!(f.as_deref(), Some("legal"));
}

#[tokio::test]
async fn bad_ids_are_refused_before_any_read() {
    let e = env().await;
    let foreign = uuid::Uuid::new_v4().to_string();
    let r = set_document_privacy_flag_for_session(
        &e.pool,
        &e.user,
        &e.key,
        &foreign,
        CHAT,
        FOCUS,
        DocumentPrivacyFlag::Legal,
        None,
    )
    .await;
    assert_eq!(r.unwrap_err(), "persona_not_found");
    assert_eq!(
        set(&e, CHAT, "Bad Focus", DocumentPrivacyFlag::Legal, None)
            .await
            .unwrap_err(),
        "invalid_focus_id"
    );
    assert_eq!(
        set(&e, "", FOCUS, DocumentPrivacyFlag::Legal, None)
            .await
            .unwrap_err(),
        "invalid_context_key"
    );
}

#[test]
fn every_error_code_has_a_placeholder_key_in_en_json() {
    let json: serde_json::Value =
        serde_json::from_str(include_str!("../../../frontend/src/i18n/en.json")).unwrap();
    for code in ERROR_CODES {
        let text = json["document"]["error"][code]
            .as_str()
            .unwrap_or_else(|| panic!("en.json has no document.error.{code}"));
        assert!(!text.trim().is_empty(), "{code}");
    }
    assert_eq!(
        json["document"]["error"].as_object().unwrap().len(),
        ERROR_CODES.len()
    );
}

/// A flag only labels and tightens: the module names no spend gate, provider, plan,
/// approval, focus_settings writer or raise.
#[test]
fn the_command_raises_nothing_and_approves_nothing() {
    let src = include_str!("document_session.rs");
    let prod = src.split("#[cfg(test)]").next().unwrap();
    let code: String = prod
        .lines()
        .filter(|l| !l.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n");
    for banned in [
        "spend::",
        "provider",
        "plan_approval",
        "run_plan",
        "focus_settings",
        "set_raise",
        "raised_ceiling",
    ] {
        assert!(!code.contains(banned), "document_session.rs names {banned}");
    }
}

// -- items.id=906: the Library sources of a chat's document ------------------

use crate::conductor::library_sources;
use crate::persistence::pass_artifact_store::{put_artifact, ArtifactKind, ArtifactWrite};

/// An imported document of `persona`, filed under `focus_slug`.
async fn add_doc(
    e: &Env,
    persona: &str,
    id: &str,
    focus_slug: &str,
    sensitivity: &str,
    content: Option<&str>,
) {
    let run = output_store::create_ingest_focus_run(&e.user, persona, &e.key)
        .await
        .unwrap();
    output_store::save_ingested_output(
        &e.user,
        persona,
        &e.key,
        id,
        &run,
        "uploaded_document",
        sensitivity,
        focus_slug,
        None,
        "/nonexistent",
        &format!("{id}.txt"),
        content,
    )
    .await
    .unwrap();
}

async fn choose(e: &Env, chat: &str, ids: &[&str]) -> Result<DocumentSourcesView, String> {
    set_document_sources_for_session(
        &e.pool,
        &e.user,
        &e.key,
        &e.persona,
        chat,
        FOCUS,
        ids.iter().map(|s| (*s).to_owned()).collect(),
    )
    .await
}

async fn protect(e: &Env, focus: &str) {
    crate::persistence::focus_settings_store::ensure_focus_settings_default(
        &e.pool,
        &e.persona,
        focus,
        crate::conductor::tokens::ExternalAccess::LocalOnly,
    )
    .await
    .unwrap();
    sqlx::query(
        "UPDATE focus_settings SET focus_profile = 'protected'
         WHERE persona_id = ? AND focus_id = ?",
    )
    .bind(&e.persona)
    .bind(focus)
    .execute(&e.pool)
    .await
    .unwrap();
}

async fn record(e: &Env, chat: &str) -> Option<library_sources::SourceRecord> {
    library_sources::load(&mut conn(e).await, chat, FOCUS)
        .await
        .unwrap()
}

#[tokio::test]
async fn sources_are_stored_as_ids_with_their_titles_read_back() {
    let e = env().await;
    add_doc(&e, &e.persona, "a", FOCUS, "general", Some("alpha text")).await;
    add_doc(&e, &e.persona, "b", FOCUS, "medical", Some("beta text")).await;
    let v = choose(&e, CHAT, &["b", "a", "b"]).await.unwrap();
    let got: Vec<(&str, Option<&str>, bool)> = v
        .sources
        .iter()
        .map(|s| (s.output_id.as_str(), s.title.as_deref(), s.available))
        .collect();
    assert_eq!(
        got,
        [("b", Some("b.txt"), true), ("a", Some("a.txt"), true)]
    );
    assert_eq!(record(&e, CHAT).await.unwrap().severity, 3);
    let stored: String =
        sqlx::query_scalar("SELECT content FROM pass_artifacts WHERE kind = 'library_sources'")
            .fetch_one(&mut conn(&e).await)
            .await
            .unwrap();
    assert!(!stored.contains("text"), "ids and a level only: {stored}");
    // A lower or empty selection never lowers the level.
    choose(&e, CHAT, &["a"]).await.unwrap();
    assert_eq!(record(&e, CHAT).await.unwrap().severity, 3);
    assert!(choose(&e, CHAT, &[]).await.unwrap().sources.is_empty());
    assert_eq!(record(&e, CHAT).await.unwrap().severity, 3);
}

#[tokio::test]
async fn a_document_that_may_not_be_a_source_refuses_the_whole_call() {
    let e = env().await;
    let other = uuid::Uuid::new_v4().to_string();
    persona_store::create_persona(&e.pool, &other, "Q", "personal", &e.user, &e.key, None)
        .await
        .unwrap();
    add_doc(&e, &e.persona, "good", FOCUS, "general", Some("text")).await;
    add_doc(&e, &other, "foreign", FOCUS, "general", Some("text")).await;
    add_doc(&e, &e.persona, "guarded", PLAIN, "general", Some("text")).await;
    add_doc(&e, &e.persona, "opaque", FOCUS, "general", None).await;
    add_doc(&e, &e.persona, "blank", FOCUS, "general", Some("  \n")).await;
    protect(&e, PLAIN).await;
    for (id, code) in [
        ("missing", "source_not_found"),
        ("foreign", "source_not_found"),
        ("guarded", "source_not_found"),
        ("opaque", "source_no_text"),
        ("blank", "source_no_text"),
    ] {
        assert_eq!(
            choose(&e, CHAT, &["good", id]).await.unwrap_err(),
            code,
            "{id}"
        );
    }
    assert!(record(&e, CHAT).await.is_none(), "nothing was written");
}

#[tokio::test]
async fn at_most_five_documents_are_sources() {
    let e = env().await;
    let ids = ["1", "2", "3", "4", "5", "6"];
    for id in ids {
        add_doc(&e, &e.persona, id, FOCUS, "general", Some("text")).await;
    }
    assert_eq!(
        choose(&e, CHAT, &ids).await.unwrap_err(),
        "too_many_sources"
    );
    assert_eq!(choose(&e, CHAT, &ids[..5]).await.unwrap().sources.len(), 5);
}

#[tokio::test]
async fn a_started_or_one_time_chat_takes_no_sources() {
    let e = env().await;
    add_doc(&e, &e.persona, "a", FOCUS, "general", Some("text")).await;
    let mut c = conn(&e).await;
    for (chat, kind) in [
        ("briefed", ArtifactKind::ContentBrief),
        ("drafted", ArtifactKind::WorkingDraft),
    ] {
        put_artifact(
            &mut c,
            &ArtifactWrite {
                context_key: chat,
                focus_id: FOCUS,
                kind,
                content: "x",
                written_by_run: "r",
                expected_version: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(
            choose(&e, chat, &["a"]).await.unwrap_err(),
            "document_started"
        );
    }
    latch_write_suppressed(&mut c, CHAT, FOCUS, "run-1")
        .await
        .unwrap();
    assert_eq!(choose(&e, CHAT, &["a"]).await.unwrap_err(), "one_time_chat");
}

/// The level outlives both removals of a chat's saved data: the ids go with an
/// archive, and nothing removes the level.
#[tokio::test]
async fn the_source_level_survives_the_sweep_and_the_archive_hook() {
    let e = env().await;
    add_doc(&e, &e.persona, "a", FOCUS, "financial", Some("text")).await;
    choose(&e, CHAT, &["a"]).await.unwrap();
    let mut c = conn(&e).await;
    sqlx::query("BEGIN IMMEDIATE")
        .execute(&mut c)
        .await
        .unwrap();
    let swept = crate::persistence::pass_artifact_store::sweep_older_than_in_tx(&mut c, "9999")
        .await
        .unwrap();
    sqlx::query("COMMIT").execute(&mut c).await.unwrap();
    assert_eq!(swept, 0);
    crate::persistence::chat_clear::clear_chat_on(&mut c, CHAT)
        .await
        .unwrap();
    let r = record(&e, CHAT).await.unwrap();
    assert!(r.output_ids.is_empty(), "the ids go with the chat");
    assert_eq!(r.severity, 4);
}

/// A source deleted or protected after the choice is left out of the pass, and the
/// level it set stays.
#[tokio::test]
async fn a_source_later_deleted_or_protected_is_left_out_and_the_level_stays() {
    let e = env().await;
    add_doc(&e, &e.persona, "med", FOCUS, "medical", Some("scan result")).await;
    add_doc(
        &e,
        &e.persona,
        "fin",
        PLAIN,
        "financial",
        Some("bank balance"),
    )
    .await;
    add_doc(&e, &e.persona, "ok", FOCUS, "general", Some("kept text")).await;
    choose(&e, CHAT, &["med", "fin", "ok"]).await.unwrap();
    let mut c = conn(&e).await;
    sqlx::query("UPDATE outputs SET deleted_at = 'now' WHERE id = 'med'")
        .execute(&mut c)
        .await
        .unwrap();
    protect(&e, PLAIN).await;
    let got =
        library_sources::read_for_pass(&mut c, &e.pool, &e.user, &e.persona, &e.key, CHAT, FOCUS)
            .await
            .unwrap();
    assert_eq!(got.severity(), 4);
    let text = got.render(6000);
    assert!(text.contains("kept text"));
    assert!(!text.contains("scan result") && !text.contains("bank balance"));
    assert_eq!(text.matches("no longer available").count(), 2, "{text}");
}
