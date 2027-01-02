// items.id=902 C1: a chat belongs to one Focus (chats.focus_id, messages_013).

use crate::commands::chats::to_chat_info;
use crate::commands::messages::{
    finalize_chat_reply, refuse_other_focus, ReplyOutcome, CHAT_FOCUS_MISMATCH,
};
use crate::conductor::lifecycle::RunResult;
use crate::persistence::persona_store::PLAIN_CHAT_FOCUS_ID;
use crate::persistence::{chat_search_store, chat_store, message_store, output_store};

const USER: &str = "focus-user";
const PERSONA: &str = "focus-persona";
const KEY: &str = "0909090909090909090909090909090909090909090909090909090909090909";
const WRITING: &str = "writing-assistant";

struct Env {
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
    let lock = crate::test_support::ENV_MUTEX.lock().await;
    let saved_root = std::env::var("QR_DATA_ROOT").ok();
    let dir = tempfile::tempdir().expect("tempdir");
    std::env::set_var("QR_DATA_ROOT", dir.path());
    Env {
        _dir: dir,
        _lock: lock,
        saved_root,
    }
}

/// A turn, its run in `focus` and the empty reply row, as a send leaves them.
async fn send(chat: &str, run: &str, focus: &str) {
    for (sender, text, run) in [
        ("user", "the lease letter", None),
        ("assistant", "", Some(run)),
    ] {
        message_store::save_message(USER, PERSONA, KEY, chat, sender, text, run)
            .await
            .expect("save");
    }
    output_store::test_seed_focus_run(USER, PERSONA, KEY, run, focus)
        .await
        .expect("run");
    let mut conn = output_store::open_outputs_db(USER, PERSONA, KEY)
        .await
        .expect("open");
    sqlx::query("UPDATE focus_runs SET context_key = ? WHERE id = ?")
        .bind(chat)
        .bind(run)
        .execute(&mut conn)
        .await
        .expect("the run's chat");
}

async fn reply(run: &str) -> ReplyOutcome {
    let drafted = Ok(RunResult {
        focus_run_id: run.to_owned(),
        status: "awaiting_user".to_owned(),
        output_id: None,
        output_content: Some("Dear neighbour".to_owned()),
        failure: None,
        crisis_resource_block: None,
    });
    finalize_chat_reply(USER, PERSONA, KEY, run, &drafted, None).await
}

/// What list_chats shows: chat and Focus, by chat.
async fn listed() -> Vec<(String, Option<String>)> {
    let mut chats: Vec<_> = chat_store::list_chats(USER, PERSONA, KEY)
        .await
        .expect("list")
        .into_iter()
        .map(|c| to_chat_info(c, None))
        .map(|c| (c.context_key, c.focus_id))
        .collect();
    chats.sort();
    chats
}

async fn may_send(chat: &str, focus: &str) -> Result<(), String> {
    refuse_other_focus(USER, PERSONA, KEY, chat, focus).await
}

#[tokio::test]
async fn the_first_reply_files_the_chat_with_its_focus() {
    let _env = env().await;
    send("chat-letter", "run-1", WRITING).await;
    send("chat-plain", "run-2", PLAIN_CHAT_FOCUS_ID).await;
    assert_eq!(reply("run-1").await, ReplyOutcome::ChatFiled);
    assert_eq!(reply("run-2").await, ReplyOutcome::ChatFiled);
    let expected = vec![
        ("chat-letter".to_owned(), Some(WRITING.to_owned())),
        ("chat-plain".to_owned(), None),
    ];
    assert_eq!(listed().await, expected);

    // Written once: a later reply changes nothing of it.
    chat_store::ensure_chat_and_bump_activity(USER, PERSONA, KEY, "chat-letter", None, None)
        .await
        .expect("bump");
    assert_eq!(listed().await, expected);

    // A chat opened from a search result opens in the same Focus.
    let hits = chat_search_store::search_words(USER, PERSONA, KEY, &["lease".to_owned()], 10)
        .await
        .expect("search");
    let mut found: Vec<_> = hits
        .hits
        .into_iter()
        .map(|h| (h.chat.context_key, h.chat.focus_id))
        .collect();
    found.sort();
    assert_eq!(found, expected);
}

#[tokio::test]
async fn a_send_in_another_focus_is_refused() {
    let _env = env().await;
    let refused = Err(CHAT_FOCUS_MISMATCH.to_owned());
    // Nothing sent yet: any Focus may begin.
    assert_eq!(may_send("chat-letter", WRITING).await, Ok(()));

    // Begun, and with no row in chats yet: its first run decides.
    send("chat-letter", "run-1", WRITING).await;
    assert!(listed().await.is_empty());
    assert_eq!(may_send("chat-letter", WRITING).await, Ok(()));
    assert_eq!(may_send("chat-letter", PLAIN_CHAT_FOCUS_ID).await, refused);

    reply("run-1").await;
    assert_eq!(may_send("chat-letter", WRITING).await, Ok(()));
    assert_eq!(may_send("chat-letter", PLAIN_CHAT_FOCUS_ID).await, refused);

    send("chat-plain", "run-2", PLAIN_CHAT_FOCUS_ID).await;
    reply("run-2").await;
    assert_eq!(may_send("chat-plain", PLAIN_CHAT_FOCUS_ID).await, Ok(()));
    assert_eq!(may_send("chat-plain", WRITING).await, refused);
}

/// The command cannot be driven here: the question comes before the turn is saved.
#[test]
fn the_focus_is_asked_before_the_turn_is_saved() {
    let source = include_str!("messages.rs");
    let body = source
        .split("async fn send_message_body(")
        .nth(1)
        .and_then(|s| s.split("\n}\n").next())
        .expect("the body of the command");
    let asked = body.find("refuse_other_focus(&user_id").expect("asked");
    let saved = body.find("save_user_turn_once(").expect("saved");
    assert!(asked < saved);
}

#[tokio::test]
async fn a_chat_cut_off_in_its_first_reply_keeps_its_focus() {
    let _env = env().await;
    send("chat-cut", "run-1", WRITING).await;
    let cut_off = ["chat-cut".to_owned()];
    let filed = chat_store::file_unlisted_chats(USER, PERSONA, KEY, &cut_off)
        .await
        .expect("file");
    assert_eq!(filed, 1);
    assert_eq!(
        listed().await,
        vec![("chat-cut".to_owned(), Some(WRITING.to_owned()))]
    );
}

#[test]
fn the_refusal_has_its_text_in_en_json() {
    let json: serde_json::Value =
        serde_json::from_str(include_str!("../../../frontend/src/i18n/en.json")).expect("json");
    let text = json["errors"]["chatFocusMismatch"].as_str().expect("text");
    assert!(!text.trim().is_empty() && !text.contains("QR"));
}
