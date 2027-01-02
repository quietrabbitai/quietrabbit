use std::sync::Mutex;

use super::*;
use crate::conductor::fact_check_answer::Choice;
use crate::conductor::fact_check_chat::{post, ItemState};
use crate::persistence::output_store;

const KEY: &str = "5566778899001122556677889900112255667788990011225566778899001122";
const USER: &str = "u";
const PERSONA: &str = "p";
const CHAT: &str = "chat-1";

const DRAFT: &str = "Dear Sir,\n\nThe drill broke on 13 March. I paid $45.\n\nThank you.";

fn chat() -> ChatRef<'static> {
    ChatRef {
        user_id: USER,
        persona_id: PERSONA,
        key_hex: KEY,
        context_key: CHAT,
    }
}

async fn sandbox<F: std::future::Future>(f: F) -> F::Output {
    let _lock = crate::test_support::ENV_MUTEX.lock().await;
    let saved = std::env::var("QR_DATA_ROOT").ok();
    let dir = tempfile::tempdir().expect("tempdir");
    std::env::set_var("QR_DATA_ROOT", dir.path());
    let out = f.await;
    match saved {
        Some(v) => std::env::set_var("QR_DATA_ROOT", v),
        None => std::env::remove_var("QR_DATA_ROOT"),
    }
    out
}

/// A chat holding the user's request and a saved draft with its check.
async fn drafted(store_working_draft: bool) -> (String, sqlx::SqlitePool) {
    message_store::save_message(
        USER,
        PERSONA,
        KEY,
        CHAT,
        "user",
        "My drill broke on 3 March. Ask for a repair.",
        None,
    )
    .await
    .unwrap();
    output_store::test_seed_focus_run(USER, PERSONA, KEY, "run-1", FOCUS_ID)
        .await
        .unwrap();
    output_store::save_output_with_metadata(
        USER,
        PERSONA,
        KEY,
        "run-1",
        "draft",
        DRAFT,
        "personal",
        Some("o1"),
        None,
        &output_store::OutputCreationMetadata {
            producing_model_id: Some("local-model".to_owned()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    if store_working_draft {
        let mut conn = output_store::open_outputs_db(USER, PERSONA, KEY)
            .await
            .unwrap();
        pass_artifact_store::put_artifact(
            &mut conn,
            &ArtifactWrite {
                context_key: CHAT,
                focus_id: FOCUS_ID,
                kind: ArtifactKind::WorkingDraft,
                content: DRAFT,
                written_by_run: "run-1",
                expected_version: None,
            },
        )
        .await
        .unwrap();
    }
    post(&chat(), "o1", DRAFT, None, &[], None)
        .await
        .unwrap()
        .unwrap();
    let pool = sqlx::SqlitePool::connect_lazy("sqlite::memory:").unwrap();
    (checks().await[0].0.clone(), pool)
}

async fn rows() -> Vec<MessageRecord> {
    message_store::list_messages(USER, PERSONA, KEY, CHAT)
        .await
        .unwrap()
}

async fn checks() -> Vec<(String, CheckRecord)> {
    rows()
        .await
        .iter()
        .filter_map(|m| record_of(m).map(|r| (m.id.clone(), r)))
        .collect()
}

async fn working_draft() -> Option<String> {
    let mut conn = output_store::open_outputs_db(USER, PERSONA, KEY)
        .await
        .unwrap();
    pass_artifact_store::get_artifact(&mut conn, CHAT, FOCUS_ID, ArtifactKind::WorkingDraft)
        .await
        .unwrap()
        .map(|a| a.content)
}

async fn documents() -> Vec<(String, String, Option<String>)> {
    let mut conn = output_store::open_outputs_db(USER, PERSONA, KEY)
        .await
        .unwrap();
    sqlx::query("SELECT id, content, superseded_by FROM outputs ORDER BY rowid")
        .fetch_all(&mut conn)
        .await
        .unwrap()
        .iter()
        .map(|r| (r.get("id"), r.get("content"), r.get("superseded_by")))
        .collect()
}

fn a(index: u32, choice: Choice) -> CheckAnswer {
    CheckAnswer {
        index,
        choice,
        value: None,
    }
}

async fn no_model(_: String, _: String) -> Option<String> {
    panic!("no sentence is reworded here")
}

#[tokio::test]
async fn a_swap_makes_a_new_version_and_the_old_one_stays() {
    sandbox(async {
        let (check, pool) = drafted(true).await;
        let done = answer(
            &chat(),
            &pool,
            &check,
            &[a(0, Choice::Yours)],
            false,
            no_model,
        )
        .await
        .unwrap();
        assert_eq!(done, Applied::Done { new_version: true });
        let new = DRAFT.replace("13 March", "3 March");
        let docs = documents().await;
        assert_eq!(docs.len(), 2);
        assert_eq!(
            (docs[0].1.as_str(), docs[0].2.as_ref()),
            (DRAFT, Some(&docs[1].0))
        );
        assert_eq!(
            (docs[1].1.as_str(), docs[1].2.as_ref()),
            (new.as_str(), None)
        );
        assert_eq!(working_draft().await.as_deref(), Some(new.as_str()));
        let rows = rows().await;
        let version = rows
            .iter()
            .find(|m| m.kind == "text" && m.check_json.is_some())
            .unwrap();
        assert_eq!(
            (version.content.as_str(), version.focus_run_id.as_deref()),
            (new.as_str(), None)
        );
        let note: VersionNote =
            serde_json::from_str(version.check_json.as_deref().unwrap()).unwrap();
        assert_eq!(
            (note.version, note.changed, note.output_id),
            (2, vec!["13 March → 3 March".to_owned()], docs[1].0.clone())
        );
        // The open detail is asked again of the new version, the settled one not.
        let checks = checks().await;
        assert_eq!(checks.len(), 2);
        assert_eq!(checks[0].1.state, CheckState::Superseded);
        assert_eq!(checks[1].1.output_id, docs[1].0);
        assert_eq!(
            checks[1]
                .1
                .items
                .iter()
                .map(|i| i.said.as_str())
                .collect::<Vec<_>>(),
            ["$45"]
        );
    })
    .await;
}

#[tokio::test]
async fn keeping_everything_changes_no_document() {
    sandbox(async {
        let (check, pool) = drafted(true).await;
        let all = [a(0, Choice::Keep), a(1, Choice::Keep)];
        let done = answer(&chat(), &pool, &check, &all, false, no_model)
            .await
            .unwrap();
        assert_eq!(done, Applied::Done { new_version: false });
        assert_eq!(documents().await.len(), 1);
        assert_eq!(working_draft().await.as_deref(), Some(DRAFT));
        let checks = checks().await;
        assert_eq!(checks.len(), 1);
        assert_eq!(checks[0].1.state, CheckState::Answered);
        assert!(checks[0].1.items.iter().all(|i| i.state == ItemState::Kept));
        // Kept values are not asked again, and the check cannot be answered twice.
        post(&chat(), "o1", DRAFT, None, &[], None).await.unwrap();
        assert!(self::checks()
            .await
            .iter()
            .all(|c| c.1.state != CheckState::Open));
        assert!(matches!(
            answer(&chat(), &pool, &check, &all, false, no_model).await,
            Err(ApplyError::NoOpenCheck)
        ));
    })
    .await;
}

#[tokio::test]
async fn a_typed_value_is_not_asked_about_again() {
    sandbox(async {
        let (check, pool) = drafted(true).await;
        let typed = CheckAnswer {
            index: 1,
            choice: Choice::Value,
            value: Some("$60".to_owned()),
        };
        answer(
            &chat(),
            &pool,
            &check,
            &[a(0, Choice::Yours), typed],
            false,
            no_model,
        )
        .await
        .unwrap();
        assert_eq!(
            working_draft().await.unwrap(),
            DRAFT.replace("13 March", "3 March").replace("$45", "$60")
        );
        assert!(checks().await.iter().all(|c| c.1.state != CheckState::Open));
    })
    .await;
}

#[tokio::test]
async fn a_removal_uses_an_accepted_rewording_and_otherwise_deletes_the_sentence() {
    for (reply, want) in [
        (
            Some("I paid for it."),
            "Dear Sir,\n\nThe drill broke on 13 March. I paid for it.\n\nThank you.",
        ),
        // A rewording that keeps the value, or adds one, is not used.
        (
            Some("I paid $45."),
            "Dear Sir,\n\nThe drill broke on 13 March.\n\nThank you.",
        ),
        (
            Some("I paid on 9 May."),
            "Dear Sir,\n\nThe drill broke on 13 March.\n\nThank you.",
        ),
        (
            None,
            "Dear Sir,\n\nThe drill broke on 13 March.\n\nThank you.",
        ),
    ] {
        sandbox(async {
            let (check, pool) = drafted(true).await;
            let asked: Mutex<Vec<(String, String)>> = Mutex::default();
            answer(
                &chat(),
                &pool,
                &check,
                &[a(1, Choice::Remove)],
                false,
                |m, p| {
                    asked.lock().unwrap().push((m, p));
                    async move { reply.map(str::to_owned) }
                },
            )
            .await
            .unwrap();
            assert_eq!(working_draft().await.as_deref(), Some(want), "{reply:?}");
            let asked = asked.into_inner().unwrap();
            assert_eq!(asked.len(), 1);
            assert_eq!(asked[0].0, "local-model");
            assert!(
                asked[0].1.ends_with("Sentence: I paid $45."),
                "{}",
                asked[0].1
            );
        })
        .await;
    }
}

#[tokio::test]
async fn a_late_answer_asks_first_and_then_changes_the_newest_draft() {
    sandbox(async {
        let (check, pool) = drafted(true).await;
        let newer = "Dear Sir,\n\nIt broke on 13 March. Please repair it.";
        output_store::test_seed_focus_run(USER, PERSONA, KEY, "run-2", FOCUS_ID)
            .await
            .unwrap();
        output_store::save_output_with_metadata(
            USER,
            PERSONA,
            KEY,
            "run-2",
            "draft",
            newer,
            "personal",
            Some("o2"),
            None,
            &Default::default(),
        )
        .await
        .unwrap();
        let mut conn = output_store::open_outputs_db(USER, PERSONA, KEY)
            .await
            .unwrap();
        pass_artifact_store::put_artifact(
            &mut conn,
            &ArtifactWrite {
                context_key: CHAT,
                focus_id: FOCUS_ID,
                kind: ArtifactKind::WorkingDraft,
                content: newer,
                written_by_run: "run-2",
                expected_version: Some(1),
            },
        )
        .await
        .unwrap();
        post(&chat(), "o2", newer, None, &[], None).await.unwrap();

        let yes = [a(0, Choice::Yours)];
        let first = answer(&chat(), &pool, &check, &yes, false, no_model)
            .await
            .unwrap();
        assert_eq!(first, Applied::Stale);
        assert_eq!(working_draft().await.as_deref(), Some(newer));
        let then = answer(&chat(), &pool, &check, &yes, true, no_model)
            .await
            .unwrap();
        assert_eq!(then, Applied::Done { new_version: true });
        assert_eq!(
            working_draft().await.unwrap(),
            newer.replace("13 March", "3 March")
        );
        let docs = documents().await;
        assert_eq!(docs[0].2, None, "the first draft is left as it was");
        assert_eq!(docs[1].2.as_ref(), Some(&docs[2].0));
    })
    .await;
}

#[tokio::test]
async fn a_one_time_chat_gets_its_new_version_without_storing_a_working_draft() {
    sandbox(async {
        let (check, pool) = drafted(false).await;
        answer(
            &chat(),
            &pool,
            &check,
            &[a(0, Choice::Yours)],
            false,
            no_model,
        )
        .await
        .unwrap();
        assert_eq!(documents().await.len(), 2);
        assert_eq!(working_draft().await, None);
    })
    .await;
}

/// Everything a failed answer must leave as it was.
async fn state() -> (
    Vec<(String, String, Option<String>)>,
    Option<String>,
    Vec<(String, Option<String>)>,
) {
    (
        documents().await,
        working_draft().await,
        rows()
            .await
            .into_iter()
            .map(|m| (m.content, m.check_json))
            .collect(),
    )
}

fn typed_value(value: &str) -> CheckAnswer {
    CheckAnswer {
        index: 0,
        choice: Choice::Value,
        value: Some(value.to_owned()),
    }
}

/// "The draft is as it was" has to be true: a longer value that would push the
/// working draft over its limit is refused before anything is written.
#[tokio::test]
async fn a_change_too_long_for_the_working_draft_writes_nothing() {
    sandbox(async {
        let (check, pool) = drafted(true).await;
        let mut conn = output_store::open_outputs_db(USER, PERSONA, KEY)
            .await
            .unwrap();
        let full = format!(
            "{DRAFT}{}",
            "x".repeat(pass_artifact_store::ARTIFACT_MAX_BYTES - DRAFT.len() - 2)
        );
        pass_artifact_store::put_artifact(
            &mut conn,
            &ArtifactWrite {
                context_key: CHAT,
                focus_id: FOCUS_ID,
                kind: ArtifactKind::WorkingDraft,
                content: &full,
                written_by_run: "run-1",
                expected_version: Some(1),
            },
        )
        .await
        .unwrap();
        let before = state().await;
        let done = answer(
            &chat(),
            &pool,
            &check,
            &[typed_value("13 September 2026")],
            false,
            no_model,
        )
        .await;
        assert!(matches!(done, Err(ApplyError::Store(_))), "{done:?}");
        assert_eq!(state().await, before);
    })
    .await;
}

/// The new version is taken back when the chat cannot show it.
#[tokio::test]
async fn a_version_the_chat_cannot_show_is_taken_back() {
    sandbox(async {
        let (check, pool) = drafted(true).await;
        let mut conn = message_store::open_messages_db(USER, PERSONA, KEY)
            .await
            .unwrap();
        sqlx::query(
            "CREATE TRIGGER no_version BEFORE INSERT ON messages
             WHEN NEW.sender = 'assistant' AND NEW.kind = 'text'
             BEGIN SELECT RAISE(ABORT, 'no'); END",
        )
        .execute(&mut conn)
        .await
        .unwrap();
        let before = state().await;
        let done = answer(
            &chat(),
            &pool,
            &check,
            &[a(0, Choice::Yours)],
            false,
            no_model,
        )
        .await;
        assert!(matches!(done, Err(ApplyError::Store(_))), "{done:?}");
        assert_eq!(state().await, before);
    })
    .await;
}

/// Once the new version is on screen the change is made: a record that cannot be
/// saved afterwards is not reported as "nothing changed".
#[tokio::test]
async fn a_failure_after_the_version_is_shown_still_reports_the_change() {
    sandbox(async {
        let (check, pool) = drafted(true).await;
        let mut conn = message_store::open_messages_db(USER, PERSONA, KEY)
            .await
            .unwrap();
        sqlx::query(
            "CREATE TRIGGER no_record BEFORE UPDATE OF check_json ON messages
             BEGIN SELECT RAISE(ABORT, 'no'); END",
        )
        .execute(&mut conn)
        .await
        .unwrap();
        let done = answer(
            &chat(),
            &pool,
            &check,
            &[a(0, Choice::Yours)],
            false,
            no_model,
        )
        .await
        .unwrap();
        assert_eq!(done, Applied::Done { new_version: true });
        assert_eq!(documents().await.len(), 2);
    })
    .await;
}

/// items.id=1086: a new version is saved without the output scan, as any
/// finished output is; it reads back as never scanned.
#[tokio::test]
async fn a_new_version_is_saved_without_the_output_scan() {
    sandbox(async {
        let (check, pool) = drafted(true).await;
        answer(
            &chat(),
            &pool,
            &check,
            &[a(0, Choice::Yours)],
            false,
            no_model,
        )
        .await
        .unwrap();
        let docs = documents().await;
        assert_eq!(docs.len(), 2);
        let mut conn = output_store::open_outputs_db(USER, PERSONA, KEY)
            .await
            .unwrap();
        let scanned: Option<String> =
            sqlx::query_scalar("SELECT pg_scan_completed_at FROM outputs WHERE id = ?")
                .bind(&docs[1].0)
                .fetch_one(&mut conn)
                .await
                .unwrap();
        assert_eq!(scanned, None, "the new version is saved as never scanned");
    })
    .await;
}
