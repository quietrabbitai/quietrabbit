use std::path::Path;

use sqlx::sqlite::SqliteConnectOptions;
use sqlx::{Column, ConnectOptions, Row, SqliteConnection, TypeInfo, ValueRef};

use super::*;
use crate::moving_day::payload::{
    Fact, PersonaBlock, Section, Sensitivity, StillActive, FORMAT_VERSION,
};

async fn conn() -> SqliteConnection {
    let mut conn = SqliteConnectOptions::new()
        .filename(":memory:")
        .connect()
        .await
        .expect("in-memory connection");
    crate::persistence::migrations::run_migrations(&mut conn, "keys", None)
        .await
        .expect("keys migrations must apply");
    conn
}

fn fact(n: usize) -> Fact {
    Fact {
        id: format!("CANARY-fact-id-{n}"),
        label: format!("CANARY-label-{n}"),
        value: format!("CANARY-value-{n}"),
        valid_from: "2026-01-01T00:00:00Z".to_owned(),
        valid_until: StillActive,
        source: "CANARY-source".to_owned(),
        sensitivity: Some(Sensitivity::Medical),
        copied_from: None,
    }
}

/// `blocks` is (Persona id, General facts, facts in each section).
fn export(export_id: &str, blocks: &[(&str, usize, &[usize])]) -> Export {
    let mut n = 0;
    let mut facts = |count: usize| {
        (0..count)
            .map(|_| {
                n += 1;
                fact(n)
            })
            .collect::<Vec<_>>()
    };
    Export {
        format_version: FORMAT_VERSION,
        export_id: export_id.to_owned(),
        created_at: "2026-11-28T10:00:00Z".to_owned(),
        personas: blocks
            .iter()
            .map(|&(id, general, sections)| PersonaBlock {
                id: id.to_owned(),
                name: "CANARY-persona-name".to_owned(),
                persona_type: None,
                general: facts(general),
                sections: sections
                    .iter()
                    .enumerate()
                    .map(|(i, &count)| Section {
                        id: format!("CANARY-section-id-{i}"),
                        entity_type: "CANARY-entity-type".to_owned(),
                        name: "CANARY-section-name".to_owned(),
                        parent_id: None,
                        owner_focus: None,
                        facts: facts(count),
                    })
                    .collect(),
            })
            .collect(),
    }
}

async fn record(
    conn: &mut SqliteConnection,
    export_id: &str,
    at: &str,
) -> Result<(), ExportEventError> {
    let export = export(export_id, &[("persona-a", 1, &[])]);
    record_conn(conn, &NewExportEvent::from_export(&export, at)).await
}

async fn ids_in_order(conn: &mut SqliteConnection) -> Vec<String> {
    list_conn(conn)
        .await
        .unwrap()
        .into_iter()
        .map(|e| e.export_id)
        .collect()
}

/// Every cell of every table, as text.
async fn every_cell(conn: &mut SqliteConnection) -> String {
    let tables: Vec<String> =
        sqlx::query_scalar("SELECT name FROM sqlite_master WHERE type = 'table'")
            .fetch_all(&mut *conn)
            .await
            .unwrap();
    let mut out = String::new();
    for table in tables {
        let rows = sqlx::query(&format!("SELECT * FROM {table}"))
            .fetch_all(&mut *conn)
            .await
            .unwrap();
        for row in rows {
            for column in row.columns() {
                let raw = row.try_get_raw(column.ordinal()).unwrap();
                if raw.is_null() {
                    continue;
                }
                let cell = match raw.type_info().name() {
                    "INTEGER" => row.get::<i64, _>(column.ordinal()).to_string(),
                    "REAL" => row.get::<f64, _>(column.ordinal()).to_string(),
                    "BLOB" => String::from_utf8_lossy(&row.get::<Vec<u8>, _>(column.ordinal()))
                        .into_owned(),
                    _ => row.get::<String, _>(column.ordinal()),
                };
                out.push_str(&cell);
                out.push('\n');
            }
        }
    }
    out
}

#[tokio::test]
async fn a_record_holds_each_personas_sections_and_facts() {
    let mut conn = conn().await;
    assert_eq!(latest_conn(&mut conn).await.unwrap(), None);
    let export = export(
        "export-1",
        &[
            ("persona-b", 2, &[3, 0, 1]),
            ("persona-a", 0, &[]),
            ("persona-c", 4, &[]),
        ],
    );
    let new = NewExportEvent::from_export(&export, "2026-11-28T11:30:00+01:00");
    record_conn(&mut conn, &new).await.unwrap();

    let count = |persona_id: &str, section_count, fact_count| PersonaExportCount {
        persona_id: persona_id.to_owned(),
        section_count,
        fact_count,
    };
    let expected = ExportEvent {
        export_id: "export-1".to_owned(),
        exported_at: "2026-11-28T10:30:00.000Z".to_owned(),
        // In the export's order, not sorted.
        personas: vec![
            count("persona-b", 3, 6),
            count("persona-a", 0, 0),
            count("persona-c", 0, 4),
        ],
    };
    assert_eq!(
        latest_conn(&mut conn).await.unwrap(),
        Some(expected.clone())
    );
    assert_eq!(list_conn(&mut conn).await.unwrap(), vec![expected]);
}

#[tokio::test]
async fn no_name_label_value_or_password_reaches_any_cell() {
    let mut conn = conn().await;
    let export = export("export-1", &[("persona-a", 3, &[2, 2])]);
    // A password is not part of the model, so there is no way to pass one in.
    record_conn(
        &mut conn,
        &NewExportEvent::from_export(&export, "2026-11-28T10:00:00Z"),
    )
    .await
    .unwrap();
    let cells = every_cell(&mut conn).await;
    assert!(cells.contains("export-1") && cells.contains("persona-a"));
    assert!(!cells.contains("CANARY"), "{cells}");
    for absent in ["medical", "financial"] {
        assert!(!cells.contains(absent), "{absent}");
    }
}

#[tokio::test]
async fn the_tables_have_only_these_columns() {
    let mut conn = conn().await;
    for (table, expected) in [
        ("export_events", vec!["export_id", "exported_at"]),
        (
            "export_event_personas",
            vec!["export_id", "persona_id", "section_count", "fact_count"],
        ),
        (
            "persona_import_aliases",
            vec!["source_persona_id", "persona_id", "created_at"],
        ),
    ] {
        let columns: Vec<String> =
            sqlx::query_scalar(&format!("SELECT name FROM pragma_table_info('{table}')"))
                .fetch_all(&mut conn)
                .await
                .unwrap();
        assert_eq!(columns, expected, "{table}");
    }
}

#[tokio::test]
async fn a_record_is_written_whole_or_not_at_all() {
    let mut conn = conn().await;
    record(&mut conn, "export-0", "2026-11-28T09:00:00Z")
        .await
        .unwrap();
    // The second Persona row repeats the first: it fails after the event row and
    // one Persona row are in.
    let twice = export("export-1", &[("persona-a", 1, &[]), ("persona-a", 1, &[])]);
    let result = record_conn(
        &mut conn,
        &NewExportEvent::from_export(&twice, "2026-11-28T10:00:00Z"),
    )
    .await;
    assert!(
        matches!(result, Err(ExportEventError::Database(_))),
        "{result:?}"
    );
    assert_eq!(ids_in_order(&mut conn).await, ["export-0"]);
    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM export_event_personas")
        .fetch_one(&mut conn)
        .await
        .unwrap();
    assert_eq!(rows, 1);
    // The connection is usable and in no open transaction.
    record(&mut conn, "export-2", "2026-11-28T11:00:00Z")
        .await
        .unwrap();
    sqlx::query("BEGIN").execute(&mut conn).await.unwrap();
    sqlx::query("ROLLBACK").execute(&mut conn).await.unwrap();
    assert_eq!(ids_in_order(&mut conn).await, ["export-2", "export-0"]);
}

#[tokio::test]
async fn an_export_is_recorded_once() {
    let mut conn = conn().await;
    record(&mut conn, "export-1", "2026-11-28T10:00:00Z")
        .await
        .unwrap();
    let before = every_cell(&mut conn).await;
    let again = record(&mut conn, "export-1", "2027-01-01T00:00:00Z").await;
    assert!(
        matches!(again, Err(ExportEventError::AlreadyRecorded)),
        "{again:?}"
    );
    assert_eq!(every_cell(&mut conn).await, before);
}

#[tokio::test]
async fn an_unusable_record_writes_nothing() {
    let mut conn = conn().await;
    let long = "a".repeat(129);
    for bad in ["", "a b", "../x", long.as_str()] {
        let result = record(&mut conn, bad, "2026-11-28T10:00:00Z").await;
        assert!(matches!(result, Err(ExportEventError::Invalid(_))), "{bad}");
        let persona = export("export-1", &[(bad, 0, &[])]);
        let result = record_conn(
            &mut conn,
            &NewExportEvent::from_export(&persona, "2026-11-28T10:00:00Z"),
        )
        .await;
        assert!(matches!(result, Err(ExportEventError::Invalid(_))), "{bad}");
    }
    for bad in ["", "yesterday", "2026-11-28", "2026-11-28T10:00:00"] {
        let result = record(&mut conn, "export-1", bad).await;
        assert!(matches!(result, Err(ExportEventError::Invalid(_))), "{bad}");
    }
    let none = export("export-1", &[]);
    let result = record_conn(
        &mut conn,
        &NewExportEvent::from_export(&none, "2026-11-28T10:00:00Z"),
    )
    .await;
    assert!(matches!(result, Err(ExportEventError::Invalid(_))));
    assert_eq!(list_conn(&mut conn).await.unwrap(), Vec::new());
}

#[test]
fn a_time_is_stored_in_utc_at_a_fixed_width() {
    for (given, stored) in [
        ("2026-11-28T10:00:00Z", "2026-11-28T10:00:00.000Z"),
        ("2026-11-28T10:00:00+00:00", "2026-11-28T10:00:00.000Z"),
        ("2026-11-28T10:00:00.5Z", "2026-11-28T10:00:00.500Z"),
        (
            "2026-11-28T10:00:00.123456789+00:00",
            "2026-11-28T10:00:00.123Z",
        ),
        ("2026-11-28T11:00:00+02:00", "2026-11-28T09:00:00.000Z"),
        ("2026-11-27T23:30:00-01:00", "2026-11-28T00:30:00.000Z"),
    ] {
        assert_eq!(fixed_width_utc(given).as_deref(), Some(stored), "{given}");
        assert_eq!(stored.len(), 24);
    }
    // Four-digit years only: another width would break the text order.
    assert_eq!(fixed_width_utc("9999-12-31T23:30:00-01:00"), None);
    assert!(fixed_width_utc("now").is_none());
}

/// The inputs differ in how many fraction digits they have, and one is in
/// another offset. AS GIVEN, their text order is not their time order, so the
/// order below holds only because each is normalised before it is stored.
#[tokio::test]
async fn newest_first_holds_for_times_given_in_different_shapes() {
    // Oldest to newest, in real time.
    let given = [
        ("a-offset", "2026-11-28T11:00:00+02:00"), // 09:00:00 UTC
        ("b-whole", "2026-11-28T10:00:00Z"),
        ("c-quarter", "2026-11-28T10:00:00.25+00:00"),
        ("d-half", "2026-11-28T10:00:00.5Z"),
        ("e-micro", "2026-11-28T10:00:00.750001Z"),
        ("f-next", "2026-11-28T10:00:01+00:00"),
    ];
    let mut as_text: Vec<&str> = given.iter().map(|(_, at)| *at).collect();
    as_text.sort_unstable();
    let in_time: Vec<&str> = given.iter().map(|(_, at)| *at).collect();
    assert_ne!(as_text, in_time, "the inputs must not sort as text");

    let mut conn = conn().await;
    // Recorded out of order, so insertion order cannot produce the answer.
    for i in [3, 0, 5, 1, 4, 2] {
        record(&mut conn, given[i].0, given[i].1).await.unwrap();
    }
    let newest_first: Vec<&str> = given.iter().rev().map(|(id, _)| *id).collect();
    assert_eq!(ids_in_order(&mut conn).await, newest_first);
    assert_eq!(
        latest_conn(&mut conn).await.unwrap().unwrap().export_id,
        "f-next"
    );
}

#[tokio::test]
async fn at_one_time_the_one_recorded_later_comes_first() {
    let mut conn = conn().await;
    // Different inputs that are the same time once stored (to the millisecond).
    for (id, at) in [
        ("first", "2026-11-28T10:00:00.0009Z"),
        ("second", "2026-11-28T10:00:00Z"),
        ("third", "2026-11-28T11:00:00.000+01:00"),
    ] {
        record(&mut conn, id, at).await.unwrap();
    }
    assert_eq!(ids_in_order(&mut conn).await, ["third", "second", "first"]);
    assert_eq!(
        latest_conn(&mut conn).await.unwrap().unwrap().export_id,
        "third"
    );
    // Today SQLite reads the time index backwards, which gives this order even
    // with no tie-break named. The ruling (decisions.id=974) must not rest on the
    // query planner, so both reads are pinned to name it.
    let clause = "ORDER BY exported_at DESC, rowid DESC";
    assert_eq!(
        include_str!("export_event_store.rs")
            .matches(clause)
            .count(),
        2
    );
}

fn rust_files(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("read_dir") {
        let path = entry.expect("entry").path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// Append-only: no statement anywhere in the source changes or removes a record,
/// and the store offers no function that sounds as if it would.
#[test]
fn nothing_updates_or_deletes_an_export_record() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let this_file = src.join("persistence/export_event_store_tests.rs");
    let mut files = Vec::new();
    rust_files(&src, &mut files);
    assert!(files.len() > 50, "the scan did not find the source tree");
    for file in files {
        if file == this_file {
            continue;
        }
        let text = std::fs::read_to_string(&file).expect("read");
        // One space between words, upper case, so a split statement is seen.
        let flat = text
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_uppercase();
        for forbidden in [
            "DELETE FROM EXPORT_EVENT",
            "UPDATE EXPORT_EVENT",
            "REPLACE INTO EXPORT_EVENT",
            "DROP TABLE EXPORT_EVENT",
        ] {
            // The one allowed drop is the migration test undoing versions 6 and 7.
            let allowed = forbidden.starts_with("DROP") && file.ends_with("migrations.rs");
            assert!(
                allowed || !flat.contains(forbidden),
                "{}: {forbidden}",
                file.display()
            );
        }
    }
    let store = include_str!("export_event_store.rs");
    for line in store.lines() {
        let code = line.trim_start();
        if code.starts_with("pub async fn") || code.starts_with("pub fn") {
            for word in ["delete", "remove", "update", "clear", "purge", "prune"] {
                assert!(!code.contains(word), "{code}");
            }
        }
        let upper = code.to_uppercase();
        if !code.starts_with("//") {
            assert!(
                !upper.contains("DELETE ") && !upper.contains("UPDATE "),
                "{code}"
            );
        }
    }
}
