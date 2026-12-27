use super::*;
use crate::persistence::message_store::{ReplyStatus, KIND_FACT_CHECK, KIND_TEXT};

const KEY: &str = "4455667788990011445566778899001144556677889900114455667788990011";

fn row(sender: &str, content: &str) -> MessageRecord {
    MessageRecord {
        id: "m".to_owned(),
        context_key: "c".to_owned(),
        sender: sender.to_owned(),
        content: content.to_owned(),
        focus_run_id: None,
        created_at: String::new(),
        is_error: false,
        personal_flagged: false,
        provider_id: None,
        model_id: None,
        reply_status: ReplyStatus::Complete,
        outbound_content: None,
        kind: KIND_TEXT.to_owned(),
        check_json: None,
        is_draft: false,
    }
}

fn given<'a>(user: &[&'a str]) -> Given<'a> {
    Given {
        user: user.to_vec(),
        other: Vec::new(),
    }
}

#[test]
fn only_the_users_own_messages_are_the_users_words() {
    let mut failed = row("user", "failed");
    failed.is_error = true;
    let mut ours = row("user", "ours");
    ours.kind = KIND_FACT_CHECK.to_owned();
    let history = [
        row("user", "The drill broke on 3 March."),
        row("assistant", "The drill broke on 13 March."),
        failed,
        ours,
        row("user", ""),
    ];
    assert_eq!(user_words(&history), ["The drill broke on 3 March."]);
}

#[test]
fn a_changed_value_is_asked_beside_the_users_own() {
    let record = examine(
        "o1",
        "The drill broke on 13 March.",
        &given(&["My drill broke on 3 March."]),
        &[],
    )
    .unwrap();
    assert_eq!(record.state, CheckState::Open);
    assert_eq!(
        message_text(&record),
        format!(
            "{HEADER}\nThe draft says 13 March. You wrote 3 March. Which is right?\n\
             You also told me 3 March. That isn't in the draft."
        )
    );
}

#[test]
fn a_value_never_given_says_so() {
    let record = examine(
        "o1",
        "I paid $45 for the repair.",
        &given(&["Ask for a repair."]),
        &[],
    )
    .unwrap();
    assert_eq!(
        message_text(&record),
        format!("{HEADER}\nThe draft says $45. You didn't give me that.")
    );
}

#[test]
fn notes_and_sources_are_allowed_and_are_not_reported_as_missing() {
    let other = Given {
        user: vec!["Write to them."],
        other: vec!["Bought on 3 March for $45."],
    };
    assert!(examine("o1", "I bought it on 3 March for $45.", &other, &[]).is_none());
    assert!(examine("o1", "I am writing about my order.", &other, &[]).is_none());
}

#[test]
fn a_kept_value_is_not_asked_again_and_a_clean_draft_says_nothing() {
    let user = given(&["Ask for a repair."]);
    let draft = "I paid $45 for the repair.";
    assert!(examine("o1", draft, &user, &["$45".to_owned()]).is_none());
    assert!(examine("o1", "I would like a repair.", &user, &[]).is_none());
    // Kept values are read from this chat's own records, open ones not.
    let mut kept = examine("o1", draft, &user, &[]).unwrap();
    let mut message = row("assistant", "x");
    message.kind = KIND_FACT_CHECK.to_owned();
    message.check_json = Some(serde_json::to_string(&kept).unwrap());
    assert!(kept_values(std::slice::from_ref(&message)).is_empty());
    kept.items[0].state = ItemState::Kept;
    message.check_json = Some(serde_json::to_string(&kept).unwrap());
    assert_eq!(kept_values(&[message]), ["$45"]);
}

#[test]
fn more_than_five_details_offer_one_rewrite() {
    let user = given(&["Ask for a repair."]);
    let five = "Pay $1, $2, $3, $4 and $5.";
    let six = "Pay $1, $2, $3, $4, $5 and $6.";
    let five = examine("o1", five, &user, &[]).unwrap();
    assert!(!five.offers_rewrite());
    assert!(message_text(&five).starts_with(HEADER));
    let six = examine("o1", six, &user, &[]).unwrap();
    assert_eq!(
        message_text(&six),
        "6 details in this draft don't match what you told me. Shall I write it again from your facts?"
    );
}

#[test]
fn the_missing_line_is_one_short_line() {
    let record = examine(
        "o1",
        "I would like a repair.",
        &given(&["Paid $1, $2, $3, $4, $5 and $6."]),
        &[],
    )
    .unwrap();
    assert!(record.items.is_empty());
    assert_eq!(record.state, CheckState::Answered);
    assert_eq!(
        message_text(&record),
        "You also told me $1, $2, $3, $4 and 2 more. That isn't in the draft."
    );
}

#[tokio::test]
async fn the_check_is_one_message_and_a_newer_draft_supersedes_it() {
    let _lock = crate::test_support::ENV_MUTEX.lock().await;
    let saved = std::env::var("QR_DATA_ROOT").ok();
    let dir = tempfile::tempdir().expect("tempdir");
    std::env::set_var("QR_DATA_ROOT", dir.path());

    let chat = ChatRef {
        user_id: "u",
        persona_id: "p",
        key_hex: KEY,
        context_key: "chat-1",
    };
    let save = |sender: &'static str, content: &'static str| {
        message_store::save_message("u", "p", KEY, "chat-1", sender, content, None)
    };
    save("user", "My drill broke on 3 March.").await.unwrap();
    // A reply holding the invented value does not make it the user's.
    save("assistant", "Pay me $45.").await.unwrap();
    let first = post(&chat, "o1", "Pay me $45 by Friday.", None, &[])
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first.items.len(), 2);
    let second = post(&chat, "o2", "Pay me $45.", None, &[])
        .await
        .unwrap()
        .unwrap();
    assert_eq!(second.items.len(), 1);
    let rows = message_store::list_messages("u", "p", KEY, "chat-1")
        .await
        .unwrap();
    let checks: Vec<CheckRecord> = rows.iter().filter_map(record_of).collect();
    assert_eq!(
        checks
            .iter()
            .map(|c| (c.output_id.as_str(), c.state))
            .collect::<Vec<_>>(),
        [("o1", CheckState::Superseded), ("o2", CheckState::Open)]
    );
    let last = rows.last().unwrap();
    assert_eq!(
        (last.sender.as_str(), last.focus_run_id.as_deref()),
        ("assistant", None)
    );
    assert_eq!(last.content, message_text(&second));
    // A clean draft adds no message, and overtakes the open check.
    assert!(post(&chat, "o3", "Please repair it.", None, &[])
        .await
        .unwrap()
        .is_none_or(|r| r.items.is_empty()));
    let rows = message_store::list_messages("u", "p", KEY, "chat-1")
        .await
        .unwrap();
    assert!(rows
        .iter()
        .filter_map(record_of)
        .all(|c| c.state != CheckState::Open));

    match saved {
        Some(v) => std::env::set_var("QR_DATA_ROOT", v),
        None => std::env::remove_var("QR_DATA_ROOT"),
    }
}
