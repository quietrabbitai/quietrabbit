use super::*;
use crate::conductor::fact_check_chat::post;

const KEY: &str = "6677889900112233667788990011223366778899001122336677889900112233";
const DRAFT: &str = "The drill broke on 13 March.";

fn chat() -> ChatRef<'static> {
    ChatRef {
        user_id: "u",
        persona_id: "p",
        key_hex: KEY,
        context_key: "chat-1",
    }
}

async fn said() -> Vec<(String, String)> {
    message_store::list_messages("u", "p", KEY, "chat-1")
        .await
        .unwrap()
        .into_iter()
        .map(|m| (m.sender, m.content))
        .collect()
}

/// A typed message either answers the open check, asks which was meant, or is left
/// alone with nothing written.
#[tokio::test]
async fn a_typed_message_answers_only_when_it_is_an_answer() {
    let _lock = crate::test_support::ENV_MUTEX.lock().await;
    let saved = std::env::var("QR_DATA_ROOT").ok();
    let dir = tempfile::tempdir().expect("tempdir");
    std::env::set_var("QR_DATA_ROOT", dir.path());

    let pool = sqlx::SqlitePool::connect_lazy("sqlite::memory:").unwrap();
    let chat = chat();
    message_store::save_message(
        "u",
        "p",
        KEY,
        "chat-1",
        "user",
        "It broke on 3 March.",
        None,
    )
    .await
    .unwrap();
    // No check yet.
    assert!(!typed(&chat, &pool, "3 March").await.unwrap());
    crate::persistence::output_store::test_seed_focus_run(
        "u",
        "p",
        KEY,
        "run-1",
        "writing-assistant",
    )
    .await
    .unwrap();
    crate::persistence::output_store::save_output_with_metadata(
        "u",
        "p",
        KEY,
        "run-1",
        "draft",
        DRAFT,
        "personal",
        Some("o1"),
        None,
        &Default::default(),
    )
    .await
    .unwrap();
    post(&chat, "o1", DRAFT, None, &[], None)
        .await
        .unwrap()
        .unwrap();
    let before = said().await;

    assert!(!typed(&chat, &pool, "Make it shorter").await.unwrap());
    assert_eq!(said().await, before);

    assert!(typed(&chat, &pool, "no").await.unwrap());
    let after = said().await;
    assert_eq!(after.len(), before.len() + 1);
    assert_eq!(after[after.len() - 2], ("user".to_owned(), "no".to_owned()));
    let repeated = &after.last().unwrap().1;
    assert!(
        repeated.starts_with(
            "I didn't follow that. Use the buttons, or tell me what 13 March should be.\n"
        ),
        "{repeated}"
    );
    assert!(repeated.ends_with(&before.last().unwrap().1), "{repeated}");

    assert!(typed(&chat, &pool, "3 March").await.unwrap());
    let done = said().await;
    assert_eq!(
        done.last().unwrap(),
        &(
            "assistant".to_owned(),
            "The drill broke on 3 March.".to_owned()
        )
    );
    // Once answered, the same words are an ordinary message again.
    assert!(!typed(&chat, &pool, "3 March").await.unwrap());

    match saved {
        Some(v) => std::env::set_var("QR_DATA_ROOT", v),
        None => std::env::remove_var("QR_DATA_ROOT"),
    }
}

/// An answer that fails puts the words back in the box, so they are not left in
/// the chat as well.
#[tokio::test]
async fn a_typed_answer_that_fails_is_not_left_in_the_chat() {
    let _lock = crate::test_support::ENV_MUTEX.lock().await;
    let saved = std::env::var("QR_DATA_ROOT").ok();
    let dir = tempfile::tempdir().expect("tempdir");
    std::env::set_var("QR_DATA_ROOT", dir.path());

    let pool = sqlx::SqlitePool::connect_lazy("sqlite::memory:").unwrap();
    let chat = chat();
    message_store::save_message(
        "u",
        "p",
        KEY,
        "chat-1",
        "user",
        "It broke on 3 March.",
        None,
    )
    .await
    .unwrap();
    // A check of a document that is not there: carrying an answer out fails.
    post(&chat, "gone", DRAFT, None, &[], None)
        .await
        .unwrap()
        .unwrap();
    let before = said().await;
    assert!(typed(&chat, &pool, "3 March").await.is_err());
    assert_eq!(said().await, before);

    match saved {
        Some(v) => std::env::set_var("QR_DATA_ROOT", v),
        None => std::env::remove_var("QR_DATA_ROOT"),
    }
}
