// items.id=263 U4: the waiting list, on real encrypted files.

use super::*;
use crate::conductor::privacy::high_risk::Kind;
use crate::persistence::fact_proposal::Yes;
use crate::persistence::message_store::save_message;
use crate::persistence::personal_store;

const USER: &str = "fact-list-user";
const PERSONA: &str = "fact-list-persona";
const KEY: &str = "deadbeef00112233445566778899aabbccddeeff00112233445566778899aabb";
const CHAT: &str = "chat-a";
const OTHER_CHAT: &str = "chat-b";
const PASSPORT: &str = "123456789";

struct DataRoot {
    _lock: tokio::sync::MutexGuard<'static, ()>,
    saved: Option<String>,
    _dir: tempfile::TempDir,
}

impl DataRoot {
    async fn new() -> Self {
        let lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved = std::env::var("QR_DATA_ROOT").ok();
        let dir = tempfile::tempdir().unwrap();
        std::env::set_var("QR_DATA_ROOT", dir.path());
        Self {
            _lock: lock,
            saved,
            _dir: dir,
        }
    }
}

impl Drop for DataRoot {
    fn drop(&mut self) {
        match self.saved.take() {
            Some(v) => std::env::set_var("QR_DATA_ROOT", v),
            None => std::env::remove_var("QR_DATA_ROOT"),
        }
    }
}

fn fact(label: &str, value: &str) -> ProposedFact {
    ProposedFact {
        quote: value.to_owned(),
        label: label.to_owned(),
        value: value.to_owned(),
        sensitivity: "personal",
        held: None,
    }
}

fn held(label: &str, value: &str, kind: Kind) -> ProposedFact {
    ProposedFact {
        held: Some(kind),
        ..fact(label, value)
    }
}

async fn notice_one(chat: &str, message: &str, f: ProposedFact) -> Noticed {
    notice(USER, PERSONA, KEY, chat, message, &[f])
        .await
        .unwrap()
}

async fn listed() -> Vec<Suggestion> {
    list(USER, PERSONA, KEY, chrono::Utc::now()).await.unwrap()
}

async fn raw_rows() -> Vec<(String, Option<String>, Option<String>, Option<String>)> {
    let mut conn = open_outputs_db(USER, PERSONA, KEY).await.unwrap();
    sqlx::query_as("SELECT label, value, held_kind, message_id FROM fact_suggestions ORDER BY id")
        .fetch_all(&mut conn)
        .await
        .unwrap()
}

fn on_disk_in_clear(needle: &str) -> bool {
    fn walk(dir: &std::path::Path, needle: &[u8]) -> bool {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return false;
        };
        entries.flatten().any(|entry| {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, needle)
            } else {
                std::fs::read(&path).is_ok_and(|b| b.windows(needle.len()).any(|w| w == needle))
            }
        })
    }
    walk(
        &crate::persistence::path_segment::persona_dir(USER, PERSONA).unwrap(),
        needle.as_bytes(),
    )
}

#[tokio::test]
async fn the_list_is_encrypted_on_disk() {
    let _env = DataRoot::new().await;
    let value = "Wolverhampton-Quiet-Canary";
    assert_eq!(
        notice_one(CHAT, "m1", fact("home city", value)).await.added,
        1
    );
    assert_eq!(listed().await[0].value.as_deref(), Some(value));
    assert!(!on_disk_in_clear(value));
    assert!(!on_disk_in_clear("home city"));
}

/// Archiving a chat removes its suggestions, and only its own.
#[tokio::test]
async fn a_suggestion_goes_when_its_chat_is_archived() {
    let _env = DataRoot::new().await;
    notice_one(CHAT, "m1", fact("employer", "Acme Ltd")).await;
    notice_one(OTHER_CHAT, "m2", fact("pet", "Rex")).await;
    notice_one(
        CHAT,
        "m3",
        held("passport number", PASSPORT, Kind::Passport),
    )
    .await;
    crate::persistence::chat_clear::clear_chat(USER, PERSONA, KEY, CHAT)
        .await
        .unwrap();
    let left = listed().await;
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].chat_id, OTHER_CHAT);
}

/// A dismissed fact is not suggested again; another value of the same label is.
#[tokio::test]
async fn a_dismissed_fact_is_not_offered_again() {
    let _env = DataRoot::new().await;
    notice_one(CHAT, "m1", fact("Favourite food", "Ramen")).await;
    let id = listed().await[0].id;
    dismiss(USER, PERSONA, KEY, id).await.unwrap();
    assert!(listed().await.is_empty());
    let again = notice_one(OTHER_CHAT, "m9", fact("favourite_food", " ramen ")).await;
    assert_eq!((again.added, again.skipped), (0, 1));
    assert!(listed().await.is_empty());
    assert_eq!(
        notice_one(CHAT, "m10", fact("favourite food", "Pho"))
            .await
            .added,
        1
    );
    assert!(matches!(
        dismiss(USER, PERSONA, KEY, 999_999).await,
        Err(FactSuggestionError::NotFound)
    ));
    // The fingerprint holds no value.
    let mut conn = open_outputs_db(USER, PERSONA, KEY).await.unwrap();
    let prints: Vec<String> =
        sqlx::query_scalar("SELECT fingerprint FROM fact_suggestion_dismissals")
            .fetch_all(&mut conn)
            .await
            .unwrap();
    assert_eq!(prints.len(), 1);
    assert!(!prints[0].to_lowercase().contains("ramen"));
    assert_eq!(prints[0].len(), 64);
}

/// One per label: a newer different value replaces the older; the same value again
/// moves to where it was last said; a fact already saved is not listed at all.
#[tokio::test]
async fn a_newer_value_replaces_the_older_and_a_saved_fact_is_not_listed() {
    let _env = DataRoot::new().await;
    notice_one(CHAT, "m1", fact("job title", "nurse")).await;
    let replaced = notice_one(CHAT, "m2", fact("Job", "midwife")).await;
    assert_eq!(replaced.replaced, 1);
    let rows = listed().await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].value.as_deref(), Some("midwife"));
    let before = listed().await[0].id;
    let again = notice_one(OTHER_CHAT, "m3", fact("job", "Midwife")).await;
    assert_eq!(
        (again.added, again.replaced, again.skipped),
        (0, 0, 1),
        "the same value again is not a new suggestion"
    );
    let rows = listed().await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id, before, "the same row moves");
    assert_eq!(
        (rows[0].chat_id.as_str(), rows[0].message_id.as_deref()),
        (OTHER_CHAT, Some("m3"))
    );
    personal_store::save_personal_field(
        USER,
        PERSONA,
        KEY,
        "location_city",
        "Bath",
        "personal",
        "user",
        "self",
        "pass",
        "pass",
        "ipc",
        None,
    )
    .await
    .unwrap();
    let same = notice_one(CHAT, "m4", fact("City", "bath")).await;
    assert_eq!((same.added, same.skipped), (0, 1));
    assert_eq!(listed().await.len(), 1);
}

/// decisions.id=1014 addendum (f): a passport number is listed as its kind and its
/// message only; on Add the fixed patterns find it in that message again.
#[tokio::test]
async fn a_high_risk_detail_waits_as_its_kind_and_message_only() {
    let _env = DataRoot::new().await;
    let said = format!("For the visa form, my passport number is {PASSPORT}.");
    let message = save_message(USER, PERSONA, KEY, CHAT, "user", &said, None)
        .await
        .unwrap();
    notice_one(
        CHAT,
        &message.id,
        held("passport number", PASSPORT, Kind::Passport),
    )
    .await;
    let rows = raw_rows().await;
    assert_eq!(
        rows,
        vec![(
            "passport number".to_owned(),
            None,
            Some("passport".to_owned()),
            Some(message.id.clone())
        )]
    );
    assert!(!on_disk_in_clear(PASSPORT));
    let id = listed().await[0].id;
    let Fill::Form(form) = fill(USER, PERSONA, KEY, id).await.unwrap() else {
        panic!("the number is found again");
    };
    assert_eq!(form.value, PASSPORT);
    assert_eq!(form.label, "passport number");
    // Without the user's yes it is not saved, and it stays listed.
    assert_eq!(
        accept(USER, PERSONA, KEY, id, &form, Yes::default())
            .await
            .unwrap(),
        Saved::AskFirst { kind: "passport" }
    );
    assert_eq!(listed().await.len(), 1);
    let yes = Yes {
        high_risk: true,
        replace: false,
    };
    let saved = accept(USER, PERSONA, KEY, id, &form, yes).await.unwrap();
    assert!(
        matches!(
            saved,
            Saved::Saved {
                held: Some("passport"),
                ..
            }
        ),
        "{saved:?}"
    );
    assert!(listed().await.is_empty());
}

/// A held row keeps no word the model wrote: its label comes from the kind, and a
/// number in an ordinary proposal's label or value makes the row a held one.
#[tokio::test]
async fn a_held_row_keeps_no_word_the_model_wrote() {
    let _env = DataRoot::new().await;
    notice_one(
        CHAT,
        "m1",
        held("my passport 123456789", PASSPORT, Kind::Passport),
    )
    .await;
    notice_one(
        CHAT,
        "m2",
        fact("passport office note", "4111 1111 1111 1111"),
    )
    .await;
    let rows = raw_rows().await;
    assert_eq!(
        rows,
        vec![
            (
                "passport number".to_owned(),
                None,
                Some("passport".to_owned()),
                Some("m1".to_owned())
            ),
            (
                "card number".to_owned(),
                None,
                Some("card_number".to_owned()),
                Some("m2".to_owned())
            ),
        ]
    );
    assert!(!on_disk_in_clear(PASSPORT));
    assert!(!on_disk_in_clear("4111 1111"));
}

/// The number cannot be found again: the message is gone, holds two numbers of that
/// kind, or is not in the suggestion's chat. The form is not filled.
#[tokio::test]
async fn a_high_risk_detail_not_found_again_is_not_filled() {
    let _env = DataRoot::new().await;
    let two = save_message(
        USER,
        PERSONA,
        KEY,
        CHAT,
        "user",
        "My passport number is 123456789 and my old passport number was 987654321.",
        None,
    )
    .await
    .unwrap();
    let elsewhere = save_message(
        USER,
        PERSONA,
        KEY,
        OTHER_CHAT,
        "user",
        "My passport number is 123456789.",
        None,
    )
    .await
    .unwrap();
    for message in [two.id.as_str(), elsewhere.id.as_str(), "no-such-message"] {
        notice_one(
            CHAT,
            message,
            held("passport number", PASSPORT, Kind::Passport),
        )
        .await;
    }
    for s in listed().await {
        assert_eq!(
            fill(USER, PERSONA, KEY, s.id).await.unwrap(),
            Fill::HeldNotFound
        );
    }
}

/// A dismissed high-risk detail is not listed again for that message.
#[tokio::test]
async fn a_dismissed_high_risk_detail_is_not_listed_again_for_its_message() {
    let _env = DataRoot::new().await;
    notice_one(
        CHAT,
        "m1",
        held("passport number", PASSPORT, Kind::Passport),
    )
    .await;
    dismiss(USER, PERSONA, KEY, listed().await[0].id)
        .await
        .unwrap();
    let again = notice_one(
        CHAT,
        "m1",
        held("passport number", PASSPORT, Kind::Passport),
    )
    .await;
    assert_eq!(again.skipped, 1);
    assert!(listed().await.is_empty());
}

/// A secret never reaches the list, whatever the caller hands in.
#[tokio::test]
async fn a_secret_is_never_listed() {
    let _env = DataRoot::new().await;
    let n = notice(
        USER,
        PERSONA,
        KEY,
        CHAT,
        "m1",
        &[
            fact("password", "Rm4!vexed99"),
            fact("card security code", "737"),
        ],
    )
    .await
    .unwrap();
    assert_eq!((n.added, n.skipped), (0, 2));
    assert!(raw_rows().await.is_empty());
    assert!(!on_disk_in_clear("Rm4!vexed99"));
}

/// Nothing leaves because of its age: an old suggestion stays, is not counted on the
/// card, and leaves only when the user dismisses the older ones.
#[tokio::test]
async fn nothing_is_removed_because_of_its_age() {
    let _env = DataRoot::new().await;
    notice_one(CHAT, "m1", fact("pet", "Rex")).await;
    notice_one(CHAT, "m2", fact("employer", "Acme Ltd")).await;
    let old = (chrono::Utc::now() - chrono::Duration::days(400)).to_rfc3339();
    {
        let mut conn = open_outputs_db(USER, PERSONA, KEY).await.unwrap();
        sqlx::query("UPDATE fact_suggestions SET noticed_at = ? WHERE label = 'pet'")
            .bind(&old)
            .execute(&mut conn)
            .await
            .unwrap();
    }
    let now = chrono::Utc::now();
    let rows = list(USER, PERSONA, KEY, now).await.unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(
        rows.iter()
            .map(|s| (s.label.as_str(), s.recent))
            .collect::<Vec<_>>(),
        [("employer", true), ("pet", false)]
    );
    assert_eq!(count_recent(USER, PERSONA, KEY, now).await.unwrap(), 1);
    // A year later nothing has gone by itself.
    let later = now + chrono::Duration::days(365);
    assert_eq!(list(USER, PERSONA, KEY, later).await.unwrap().len(), 2);
    assert_eq!(count_recent(USER, PERSONA, KEY, later).await.unwrap(), 0);
    assert_eq!(dismiss_older(USER, PERSONA, KEY, now).await.unwrap(), 1);
    let left = listed().await;
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].label, "employer");
}

/// Accepting an ordinary suggestion saves it through U2 as a found fact and takes it
/// off the list; a missing suggestion is NotFound and saves nothing.
#[tokio::test]
async fn accepting_saves_through_the_one_path_and_clears_the_row() {
    let _env = DataRoot::new().await;
    notice_one(CHAT, "m1", fact("employer", "Acme Ltd")).await;
    let id = listed().await[0].id;
    let Fill::Form(mut form) = fill(USER, PERSONA, KEY, id).await.unwrap() else {
        panic!()
    };
    form.value = "Acme Limited".to_owned();
    let saved = accept(USER, PERSONA, KEY, id, &form, Yes::default())
        .await
        .unwrap();
    assert!(
        matches!(saved, Saved::Saved { held: None, .. }),
        "{saved:?}"
    );
    assert!(listed().await.is_empty());
    let fields = personal_store::list_personal_fields(USER, PERSONA, KEY, None, None)
        .await
        .unwrap();
    assert_eq!(fields.len(), 1);
    assert_eq!(fields[0].field_name, "employer");
    assert!(matches!(
        accept(USER, PERSONA, KEY, id, &form, Yes::default()).await,
        Err(FactSuggestionError::NotFound)
    ));
}

#[test]
fn a_suggestion_is_never_printed() {
    let s = Suggestion {
        id: 1,
        chat_id: CHAT.to_owned(),
        message_id: None,
        label: "employer".to_owned(),
        value: Some("Acme-Canary".to_owned()),
        held_kind: None,
        sensitivity: "personal".to_owned(),
        noticed_at: "t".to_owned(),
        recent: true,
    };
    assert!(!format!("{s:?}").contains("Acme-Canary"));
}
