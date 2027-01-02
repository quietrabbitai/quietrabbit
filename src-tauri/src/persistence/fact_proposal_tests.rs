// items.id=263 U2: compare and the one save path, on real encrypted files.

use super::*;
use crate::persistence::facts_view_store::{provenance_of, FactProvenance};

const USER: &str = "fact-proposal-user";
const PERSONA: &str = "fact-proposal-persona";
const OTHER: &str = "fact-proposal-other";
const KEY: &str = "deadbeef00112233445566778899aabbccddeeff00112233445566778899aabb";
const PASSPORT: &str = "123456789";

/// Points QR_DATA_ROOT at a fresh directory for one test and restores it.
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

fn form(label: &str, value: &str) -> FactForm {
    FactForm {
        label: label.to_owned(),
        value: value.to_owned(),
        sensitivity: None,
    }
}

async fn put(persona: &str, label: &str, value: &str, origin: Origin, high_risk: bool) -> Saved {
    let yes = Yes {
        high_risk,
        replace: false,
    };
    save(USER, persona, KEY, &form(label, value), origin, yes)
        .await
        .unwrap()
}

/// (field_name, value, source, restricted, ended) of every row, oldest first.
async fn rows(persona: &str) -> Vec<(String, String, String, Option<i64>, bool)> {
    let mut conn = personal_store::open_personal_db(USER, persona, KEY)
        .await
        .unwrap();
    sqlx::query_as(
        "SELECT field_name, CAST(field_value AS TEXT), source, restricted,
                valid_until IS NOT NULL
         FROM entity_facts ORDER BY created_at, valid_until IS NULL",
    )
    .fetch_all(&mut conn)
    .await
    .unwrap()
}

async fn audit_events(persona: &str) -> Vec<String> {
    let mut conn = personal_store::open_personal_db(USER, persona, KEY)
        .await
        .unwrap();
    sqlx::query_scalar("SELECT event_type FROM consent_audit_records")
        .fetch_all(&mut conn)
        .await
        .unwrap()
}

#[tokio::test]
async fn the_same_value_offers_nothing_and_writes_nothing() {
    let _env = DataRoot::new().await;
    let first = put(PERSONA, "City", "Bath", Origin::Typed, false).await;
    let Saved::Saved { fact_id, held } = first else {
        panic!("{first:?}")
    };
    assert_eq!(held, None);
    let compared = compare(USER, PERSONA, KEY, "home city", " bath ")
        .await
        .unwrap();
    assert_eq!(
        compared,
        Compared::Same {
            fact_id: fact_id.clone()
        }
    );
    assert_eq!(
        put(PERSONA, "Home city", "BATH", Origin::Found, false).await,
        Saved::Unchanged { fact_id }
    );
    assert_eq!(rows(PERSONA).await.len(), 1, "no second row");
}

/// Same label, new value: offered as a change that shows the old one, and saved
/// under the saved label, ending the old row (no silent overwrite, no twin).
#[tokio::test]
async fn a_changed_value_is_offered_with_the_old_one() {
    let _env = DataRoot::new().await;
    put(PERSONA, "Favourite colour", "green", Origin::Typed, false).await;
    let compared = compare(USER, PERSONA, KEY, "favourite_colour", "blue")
        .await
        .unwrap();
    let Compared::Change {
        saved_label,
        old_value,
        ..
    } = compared
    else {
        panic!("{compared:?}")
    };
    assert_eq!(saved_label, "Favourite colour");
    assert_eq!(old_value, "green");
    // Without the yes to the change nothing is written, typed or found.
    for origin in [Origin::Typed, Origin::Found] {
        let asked = put(PERSONA, "favourite_colour", "blue", origin, false).await;
        assert!(matches!(asked, Saved::AskReplace { .. }), "{asked:?}");
    }
    assert_eq!(rows(PERSONA).await.len(), 1);
    let replace = Yes {
        high_risk: false,
        replace: true,
    };
    save(
        USER,
        PERSONA,
        KEY,
        &form("favourite_colour", "blue"),
        Origin::Found,
        replace,
    )
    .await
    .unwrap();
    let got = rows(PERSONA).await;
    let active: Vec<_> = got.iter().filter(|r| !r.4).collect();
    assert_eq!(active.len(), 1, "{got:?}");
    assert_eq!(active[0].0, "Favourite colour");
    assert_eq!(active[0].1, "blue");
    assert_eq!(active[0].2, SOURCE_FOUND);
    assert_eq!(
        compare(USER, PERSONA, KEY, "colour I like", "blue")
            .await
            .unwrap(),
        Compared::New
    );
}

/// decisions.id=1012 point 3: a passport number Quiet Rabbit found is not written
/// without the user's yes; with it, it is saved marked, recorded, and its source
/// says the user said yes.
#[tokio::test]
async fn a_found_passport_number_is_not_written_without_the_yes() {
    let _env = DataRoot::new().await;
    assert_eq!(
        put(PERSONA, "passport number", PASSPORT, Origin::Found, false).await,
        Saved::AskFirst { kind: "passport" }
    );
    assert!(rows(PERSONA).await.is_empty());
    assert!(audit_events(PERSONA).await.is_empty());
    let yes = put(PERSONA, "passport number", PASSPORT, Origin::Found, true).await;
    assert!(
        matches!(
            yes,
            Saved::Saved {
                held: Some("passport"),
                ..
            }
        ),
        "{yes:?}"
    );
    let got = rows(PERSONA).await;
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].2, SOURCE_HIGH_SENSITIVITY_CONSENT);
    assert_eq!(got[0].3, Some(1));
    assert_eq!(audit_events(PERSONA).await, ["high_sensitivity_storage"]);
}

/// Typed by the user: saved with the mark, no question.
#[tokio::test]
async fn a_typed_passport_number_is_saved_marked_with_no_question() {
    let _env = DataRoot::new().await;
    let typed = put(PERSONA, "passport number", PASSPORT, Origin::Typed, false).await;
    assert!(
        matches!(
            typed,
            Saved::Saved {
                held: Some("passport"),
                ..
            }
        ),
        "{typed:?}"
    );
    let got = rows(PERSONA).await;
    assert_eq!((got[0].2.as_str(), got[0].3), (SOURCE_TYPED, Some(1)));
    assert_eq!(audit_events(PERSONA).await, ["high_sensitivity_storage"]);
}

/// A password or a card security code is never written, typed or found, yes or no.
#[tokio::test]
async fn a_secret_is_never_written() {
    let _env = DataRoot::new().await;
    for origin in [Origin::Typed, Origin::Found] {
        for yes in [false, true] {
            assert_eq!(
                put(PERSONA, "password", "Rm4!vexed99", origin, yes).await,
                Saved::NotSaved { kind: "password" }
            );
            assert_eq!(
                put(PERSONA, "card security code", "737", origin, yes).await,
                Saved::NotSaved {
                    kind: "security_code"
                }
            );
        }
    }
    assert!(rows(PERSONA).await.is_empty());
    assert!(audit_events(PERSONA).await.is_empty());
}

/// Compare reads only the Persona asked about.
#[tokio::test]
async fn another_personas_facts_are_never_read() {
    let _env = DataRoot::new().await;
    put(OTHER, "employer", "Acme Ltd", Origin::Typed, false).await;
    assert_eq!(
        compare(USER, PERSONA, KEY, "employer", "Acme Ltd")
            .await
            .unwrap(),
        Compared::New
    );
    put(PERSONA, "employer", "Acme Ltd", Origin::Typed, false).await;
    assert_eq!(rows(PERSONA).await.len(), 1);
    assert_eq!(rows(OTHER).await.len(), 1);
}

#[tokio::test]
async fn an_empty_or_over_long_form_is_refused() {
    let _env = DataRoot::new().await;
    for (label, value) in [
        ("", "x"),
        ("label", "  "),
        (&"l".repeat(MAX_LABEL_CHARS + 1)[..], "x"),
        ("label", &"v".repeat(MAX_VALUE_CHARS + 1)[..]),
    ] {
        let err = save(
            USER,
            PERSONA,
            KEY,
            &form(label, value),
            Origin::Typed,
            Yes::default(),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, FactProposalError::InvalidForm));
    }
}

/// The sources this path writes all show "You confirmed this".
#[test]
fn every_source_this_path_writes_shows_you_confirmed() {
    for source in [SOURCE_TYPED, SOURCE_FOUND, SOURCE_HIGH_SENSITIVITY_CONSENT] {
        assert_eq!(
            provenance_of(source),
            Some(FactProvenance::YouConfirmed),
            "{source}"
        );
    }
}

/// The writer scan of held_fact_store_tests covers this path: it writes no row
/// itself and goes through save_personal_field.
#[test]
fn this_path_writes_through_the_one_general_fact_writer() {
    let source = include_str!("fact_proposal.rs");
    let code = source.split("\n#[cfg(test)]\n").next().unwrap();
    assert!(!code.contains("INTO entity_facts"));
    assert!(!code.contains("UPDATE entity_facts"));
    assert_eq!(code.matches("save_personal_field(").count(), 1);
}

#[test]
fn a_form_and_a_comparison_are_never_printed() {
    let f = form("passport number", PASSPORT);
    assert!(!format!("{f:?}").contains(PASSPORT));
    let c = Compared::Change {
        fact_id: "f".to_owned(),
        saved_label: "passport".to_owned(),
        old_value: PASSPORT.to_owned(),
    };
    assert!(!format!("{c:?}").contains(PASSPORT));
}

/// items.id=263 (task 228): saving a found fact writes neither its label nor its value
/// to the log, the short medical value included (personal_store's short-field warning).
#[tokio::test]
async fn a_saved_facts_label_and_value_never_reach_the_log() {
    let _env = DataRoot::new().await;
    let _ = log::set_logger(&crate::test_support::CaptureLogger);
    log::set_max_level(log::LevelFilter::Trace);
    let label = "zebrafin condition";
    let value = "Q7x";
    let found = FactForm {
        label: label.to_owned(),
        value: value.to_owned(),
        sensitivity: Some("medical".to_owned()),
    };
    let saved = save(USER, PERSONA, KEY, &found, Origin::Found, Yes::default())
        .await
        .unwrap();
    assert!(matches!(saved, Saved::Saved { .. }), "{saved:?}");
    let logs = crate::test_support::CAPTURED_LOGS
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone();
    assert!(
        logs.iter().any(|l| l.contains("short-field write")),
        "the short-field warning ran"
    );
    for line in &logs {
        assert!(!line.contains("zebrafin"), "the label was logged: {line}");
        assert!(!line.contains(value), "the value was logged: {line}");
    }
}
