use super::*;
use crate::persistence::facts_stop_store as stops;
use crate::persistence::migrations::parse_statements;
use crate::persistence::owned_entity_store::{self as owned, OwnedEntityError};
use sqlx::sqlite::SqliteConnectOptions;
use sqlx::{ConnectOptions, Row};

const CARD: &str = "4111 1111 1111 1111";
const PHRASE: &str = "legal winner thank year wave sausage worth useful legal winner thank yellow";

async fn db() -> SqliteConnection {
    let mut conn = SqliteConnectOptions::new()
        .filename(":memory:")
        .connect()
        .await
        .expect("in-memory connection");
    for schema in [
        include_str!("../../schema/personal_001.sql"),
        include_str!("../../schema/personal_002.sql"),
        include_str!("../../schema/personal_003.sql"),
        include_str!("../../schema/personal_010.sql"),
        include_str!("../../schema/personal_011.sql"),
        include_str!("../../schema/personal_019.sql"),
    ] {
        for stmt in parse_statements(schema) {
            sqlx::query(&stmt).execute(&mut conn).await.unwrap();
        }
    }
    conn
}

/// End the active row of `label` and write a new one, as every writer does.
async fn write(conn: &mut SqliteConnection, label: &str, value: &str) -> String {
    let id = uuid::Uuid::new_v4().to_string();
    sqlx::query(
        "UPDATE entity_facts SET valid_until = 't' WHERE field_name = ? AND valid_until IS NULL",
    )
    .bind(label)
    .execute(&mut *conn)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO entity_facts (id, field_name, field_value, sensitivity, source_persona_id)
         VALUES (?, ?, ?, 'personal', 'p')",
    )
    .bind(&id)
    .bind(label)
    .bind(value)
    .execute(&mut *conn)
    .await
    .unwrap();
    id
}

async fn mark_of(conn: &mut SqliteConnection, id: &str) -> Option<i64> {
    sqlx::query_scalar("SELECT restricted FROM entity_facts WHERE id = ?")
        .bind(id)
        .fetch_one(conn)
        .await
        .unwrap()
}

async fn audit_rows(conn: &mut SqliteConnection) -> Vec<(String, String, String)> {
    sqlx::query("SELECT event_type, focus_slug, content_summary FROM consent_audit_records")
        .fetch_all(conn)
        .await
        .unwrap()
        .iter()
        .map(|r| (r.get(0), r.get(1), r.get(2)))
        .collect()
}

#[test]
fn what_was_typed_decides() {
    assert_eq!(judge("colour", "green", false), Typed::Ordinary);
    assert_eq!(judge("card", CARD, false), Typed::Mark(Kind::CardNumber));
    assert_eq!(
        judge("password", "hunter42x", false),
        Typed::NotSaved(Kind::Password)
    );
    assert_eq!(
        judge("cvv", "812", false),
        Typed::NotSaved(Kind::SecurityCode)
    );
    assert_eq!(judge("password", "hunter42x", true), Typed::Released);
    assert_eq!(judge("card", CARD, true), Typed::Released);
    for not_one in [false, true] {
        assert_eq!(
            judge("recovery phrase", PHRASE, not_one),
            Typed::NotSaved(Kind::RecoveryPhrase)
        );
    }
}

#[tokio::test]
async fn a_marked_detail_is_recorded_and_its_mark_never_goes_down() {
    let mut conn = db().await;
    let first = write(&mut conn, "card", CARD).await;
    apply_conn(
        &mut conn,
        &first,
        Typed::Mark(Kind::CardNumber),
        MY_FACTS_SLUG,
    )
    .await
    .unwrap();
    assert_eq!(mark_of(&mut conn, &first).await, Some(1));
    assert_eq!(
        audit_rows(&mut conn).await,
        vec![(
            "high_sensitivity_storage".to_owned(),
            MY_FACTS_SLUG.to_owned(),
            "Saved on this computer only: card_number".to_owned()
        )]
    );
    for sql in [
        "UPDATE entity_facts SET restricted = 0 WHERE id = ?",
        "UPDATE entity_facts SET restricted = NULL WHERE id = ?",
    ] {
        assert!(sqlx::query(sql)
            .bind(&first)
            .execute(&mut conn)
            .await
            .is_err());
    }
    // A new value inherits, whatever it looks like.
    let second = write(&mut conn, "card", "see the drawer").await;
    assert_eq!(mark_of(&mut conn, &second).await, Some(1));
    // Another field does not.
    let other = write(&mut conn, "colour", "green").await;
    assert_eq!(mark_of(&mut conn, &other).await, None);
}

#[tokio::test]
async fn release_writes_a_new_ordinary_row_and_leaves_the_old_mark() {
    let mut conn = db().await;
    let first = write(&mut conn, "card", CARD).await;
    apply_conn(
        &mut conn,
        &first,
        Typed::Mark(Kind::CardNumber),
        MY_FACTS_SLUG,
    )
    .await
    .unwrap();
    let released = release_conn(&mut conn, &first).await.unwrap();
    assert_eq!(mark_of(&mut conn, &first).await, Some(1));
    assert_eq!(mark_of(&mut conn, &released).await, Some(0));
    assert_eq!(view("card", CARD, Some(0)), None);
    // The next value is judged again, not marked and not released.
    let next = write(&mut conn, "card", CARD).await;
    assert_eq!(mark_of(&mut conn, &next).await, None);
    // A value changed in place loses a release.
    let again = release_conn(&mut conn, &next).await.unwrap();
    sqlx::query("UPDATE entity_facts SET field_value = 'other' WHERE id = ?")
        .bind(&again)
        .execute(&mut conn)
        .await
        .unwrap();
    assert_eq!(mark_of(&mut conn, &again).await, None);
    assert!(matches!(
        release_conn(&mut conn, &first).await,
        Err(HeldFactError::NotFound)
    ));
}

#[tokio::test]
async fn a_recovery_phrase_is_never_released() {
    let mut conn = db().await;
    let id = write(&mut conn, "recovery phrase", PHRASE).await;
    assert!(matches!(
        release_conn(&mut conn, &id).await,
        Err(HeldFactError::NotReleasable)
    ));
    assert_eq!(
        view("recovery phrase", PHRASE, Some(0)).map(|h| h.releasable),
        Some(false)
    );
}

#[tokio::test]
async fn a_device_fact_is_judged_when_it_is_typed() {
    let mut conn = db().await;
    let device = owned::create_subject(&mut conn, "tech-support", "p", "Router", None, "r:1")
        .await
        .unwrap();
    let count = "SELECT COUNT(*) FROM entity_facts";
    let err = owned::put_owned_fact(
        &mut conn,
        "tech-support",
        "p",
        &device,
        "known_issues",
        "password: Rm4!vexed99",
    )
    .await
    .unwrap_err();
    assert!(matches!(err, OwnedEntityError::NotSaved("password")));
    assert!(!format!("{err} {err:?}").contains("Rm4!"));
    let n: i64 = sqlx::query_scalar(count)
        .fetch_one(&mut conn)
        .await
        .unwrap();
    assert_eq!(n, 0);

    // The app may not save a card number it found, or record consent for it.
    let found = owned::put_owned_fact(
        &mut conn,
        "tech-support",
        "p",
        &device,
        "known_issues",
        CARD,
    )
    .await;
    assert!(matches!(
        found,
        Err(OwnedEntityError::NotSaved("card_number"))
    ));
    assert!(audit_rows(&mut conn).await.is_empty());
    owned::put_owned_fact_judged(
        &mut conn,
        "tech-support",
        "p",
        &device,
        "known_issues",
        CARD,
        Some(false),
    )
    .await
    .unwrap();
    let facts = owned::list_active_facts(&mut conn, "tech-support", &device)
        .await
        .unwrap();
    assert_eq!(facts[0].restricted, Some(1));
    assert_eq!(audit_rows(&mut conn).await[0].1, "tech-support");

    owned::put_owned_fact_judged(
        &mut conn,
        "tech-support",
        "p",
        &device,
        "hardware_specs",
        "password: Rm4!vexed99",
        Some(true),
    )
    .await
    .unwrap();
    let facts = owned::list_active_facts(&mut conn, "tech-support", &device)
        .await
        .unwrap();
    let released = facts
        .iter()
        .find(|f| f.field_name == "hardware_specs")
        .unwrap();
    assert_eq!(released.restricted, Some(0));
}

/// Every place that writes a fact row. A new one must decide what the mark does:
/// the insert trigger of personal_019 keeps a marked field marked, and a writer
/// that copies a row copies its mark.
#[test]
fn the_writers_of_entity_facts_are_these() {
    fn walk(dir: &std::path::Path, found: &mut Vec<(String, usize)>, root: &std::path::Path) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(&path, found, root);
                continue;
            }
            let name = path
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            if !name.ends_with(".rs") || name.ends_with("_tests.rs") {
                continue;
            }
            let source = std::fs::read_to_string(&path).unwrap();
            let code = source.split("\n#[cfg(test)]\nmod ").next().unwrap_or("");
            let n = code
                .lines()
                .filter(|l| !l.trim_start().starts_with("//"))
                .filter(|l| l.contains("INTO entity_facts"))
                .count();
            if n > 0 {
                found.push((name, n));
            }
        }
    }
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut found = Vec::new();
    walk(&root, &mut found, &root);
    found.sort();
    let expected: Vec<(String, usize)> = [
        ("auth/persona_sharing.rs", 1),
        ("persistence/dedup_store.rs", 1),
        ("persistence/held_fact_store.rs", 1),
        ("persistence/personal_store.rs", 2),
        ("persona_sync/engine.rs", 1),
    ]
    .iter()
    .map(|(f, n)| (f.to_string(), *n))
    .collect();
    assert_eq!(found, expected);
}

/// The one loader of share, sync and view sync.
#[tokio::test]
async fn the_share_loader_leaves_out_what_is_held() {
    let mut conn = db().await;
    write(&mut conn, "colour", "green").await;
    write(&mut conn, "card", CARD).await;
    write(&mut conn, "password", "Rm4!vexed99").await;
    let marked = write(&mut conn, "nickname", "Robin").await;
    apply_conn(
        &mut conn,
        &marked,
        Typed::Mark(Kind::CardNumber),
        MY_FACTS_SLUG,
    )
    .await
    .unwrap();
    let released = write(&mut conn, "old_card", CARD).await;
    release_conn(&mut conn, &released).await.unwrap();
    let sent = crate::auth::persona_sharing::load_shared_entity_facts(&mut conn, &[])
        .await
        .unwrap();
    let names: Vec<&str> = sent.iter().map(|f| f.field_name.as_str()).collect();
    assert_eq!(names, ["colour", "old_card"]);
}

// A stopped row the user had allowed again, when a later row of the same label
// carries the mark: the restored row inherits it, and use again must not try to
// lower it.
#[tokio::test]
async fn use_again_brings_a_released_fact_back_marked_when_a_later_row_is_marked() {
    let mut conn = db().await;
    let first = write(&mut conn, "card", CARD).await;
    let released = release_conn(&mut conn, &first).await.unwrap();
    stops::stop_fact_conn(&mut conn, &released).await.unwrap();
    // A later row, marked, that ended before the stop did.
    sqlx::query(
        "INSERT INTO entity_facts
         (id, field_name, field_value, sensitivity, source_persona_id, valid_until, restricted)
         VALUES ('later', 'card', ?, 'personal', 'p', '2000-01-01', 1)",
    )
    .bind(CARD)
    .execute(&mut conn)
    .await
    .unwrap();
    stops::use_again_fact_conn(&mut conn, &released)
        .await
        .unwrap();
    let back: Option<i64> =
        sqlx::query_scalar("SELECT restricted FROM entity_facts WHERE valid_until IS NULL")
            .fetch_one(&mut conn)
            .await
            .unwrap();
    assert_eq!(back, Some(1));
}

// "It isn't one" on the device form, on a field whose earlier value was marked.
#[tokio::test]
async fn not_one_on_a_field_with_an_earlier_marked_value_saves_an_ordinary_row() {
    let mut conn = db().await;
    let device = owned::create_subject(&mut conn, "tech-support", "p", "Router", None, "r:1")
        .await
        .unwrap();
    for (value, not_one) in [(CARD, false), ("password: Rm4!vexed99", true)] {
        owned::put_owned_fact_judged(
            &mut conn,
            "tech-support",
            "p",
            &device,
            "known_issues",
            value,
            Some(not_one),
        )
        .await
        .unwrap();
    }
    let facts = owned::list_active_facts(&mut conn, "tech-support", &device)
        .await
        .unwrap();
    assert_eq!(facts.len(), 1);
    assert_eq!(facts[0].value, "password: Rm4!vexed99");
    assert_eq!(facts[0].restricted, Some(0));
}
