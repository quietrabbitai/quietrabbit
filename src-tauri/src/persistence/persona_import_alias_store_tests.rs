use sqlx::sqlite::SqliteConnectOptions;
use sqlx::{ConnectOptions, SqliteConnection};

use super::*;
use crate::persistence::persona_registry_store::{self, PersonaRegistryEntry};

const AT: &str = "2026-11-28T10:00:00Z";

/// As the app opens the file: foreign keys on.
async fn conn() -> SqliteConnection {
    let mut conn = SqliteConnectOptions::new()
        .filename(":memory:")
        .foreign_keys(true)
        .connect()
        .await
        .expect("in-memory connection");
    crate::persistence::migrations::run_migrations(&mut conn, "keys", None)
        .await
        .expect("keys migrations must apply");
    conn
}

fn entry(id: &str, name: &str) -> PersonaRegistryEntry {
    PersonaRegistryEntry {
        persona_id: id.to_owned(),
        display_name: name.to_owned(),
        persona_type: "standard".to_owned(),
        color: None,
        created_at: AT.to_owned(),
    }
}

async fn target(conn: &mut SqliteConnection, source: &str) -> Option<String> {
    lookup_conn(conn, source).await.unwrap()
}

async fn set(conn: &mut SqliteConnection, source: &str, local: &str) {
    set_conn(conn, source, local, AT).await.unwrap();
}

async fn rows(conn: &mut SqliteConnection) -> Vec<(String, String, String)> {
    sqlx::query_as(
        "SELECT source_persona_id, persona_id, created_at FROM persona_import_aliases
         ORDER BY source_persona_id",
    )
    .fetch_all(conn)
    .await
    .unwrap()
}

#[tokio::test]
async fn one_target_for_each_source_and_setting_again_repoints_it() {
    let mut conn = conn().await;
    assert_eq!(target(&mut conn, "file-a").await, None);
    set(&mut conn, "file-a", "local-1").await;
    assert_eq!(
        target(&mut conn, "file-a").await.as_deref(),
        Some("local-1")
    );
    set_conn(&mut conn, "file-a", "local-2", "2026-12-01T00:00:00+01:00")
        .await
        .unwrap();
    assert_eq!(
        rows(&mut conn).await,
        [(
            "file-a".to_owned(),
            "local-2".to_owned(),
            "2026-11-30T23:00:00.000Z".to_owned()
        )]
    );
    // Many sources may stand for one Persona.
    set(&mut conn, "file-b", "local-2").await;
    assert_eq!(
        target(&mut conn, "file-b").await.as_deref(),
        Some("local-2")
    );
    assert_eq!(rows(&mut conn).await.len(), 2);
}

#[tokio::test]
async fn an_unusable_alias_writes_nothing() {
    let mut conn = conn().await;
    set(&mut conn, "file-a", "local-1").await;
    let before = rows(&mut conn).await;
    let long = "a".repeat(129);
    for bad in ["", "a b", "../x", long.as_str()] {
        for (source, local) in [(bad, "local-2"), ("file-a", bad)] {
            let result = set_conn(&mut conn, source, local, AT).await;
            assert!(
                matches!(result, Err(PersonaImportAliasError::Invalid(_))),
                "{bad}"
            );
        }
    }
    for (source, local, at) in [("same", "same", AT), ("file-a", "local-2", "soon")] {
        let result = set_conn(&mut conn, source, local, at).await;
        assert!(matches!(result, Err(PersonaImportAliasError::Invalid(_))));
    }
    assert_eq!(rows(&mut conn).await, before);
}

/// upsert_conn is INSERT OR REPLACE, which deletes the old registry row. With a
/// cascading foreign key the alias would go with it.
#[tokio::test]
async fn a_rename_in_the_registry_keeps_the_alias() {
    let mut conn = conn().await;
    persona_registry_store::insert_conn(&mut conn, &entry("local-1", "Health"))
        .await
        .unwrap();
    set(&mut conn, "file-a", "local-1").await;
    persona_registry_store::upsert_conn(&mut conn, &entry("local-1", "Renamed"))
        .await
        .unwrap();
    assert_eq!(
        target(&mut conn, "file-a").await.as_deref(),
        Some("local-1")
    );
}

/// A Persona can have no registry entry for this user, and may still be a target.
#[tokio::test]
async fn a_target_needs_no_registry_entry() {
    let mut conn = conn().await;
    set(&mut conn, "file-a", "local-unnamed").await;
    assert_eq!(
        target(&mut conn, "file-a").await.as_deref(),
        Some("local-unnamed")
    );
}

#[tokio::test]
async fn deleting_a_persona_removes_the_aliases_that_point_at_it_and_no_others() {
    let mut conn = conn().await;
    for id in ["local-1", "local-2"] {
        persona_registry_store::insert_conn(&mut conn, &entry(id, id))
            .await
            .unwrap();
    }
    set(&mut conn, "file-a", "local-1").await;
    set(&mut conn, "file-b", "local-1").await;
    set(&mut conn, "file-c", "local-2").await;
    // A SOURCE id equal to the deleted Persona points elsewhere and stays.
    set(&mut conn, "local-1", "local-2").await;

    assert!(persona_registry_store::delete_conn(&mut conn, "local-1")
        .await
        .unwrap());
    let left: Vec<String> = rows(&mut conn).await.into_iter().map(|r| r.0).collect();
    assert_eq!(left, ["file-c", "local-1"]);
    assert!(persona_registry_store::get_conn(&mut conn, "local-2")
        .await
        .unwrap()
        .is_some());

    // With no registry entry, the aliases still go.
    set(&mut conn, "file-d", "local-unnamed").await;
    assert!(
        !persona_registry_store::delete_conn(&mut conn, "local-unnamed")
            .await
            .unwrap()
    );
    assert_eq!(target(&mut conn, "file-d").await, None);
}

#[tokio::test]
async fn a_delete_that_fails_removes_neither_the_entry_nor_the_aliases() {
    let mut conn = conn().await;
    persona_registry_store::insert_conn(&mut conn, &entry("local-1", "Health"))
        .await
        .unwrap();
    set(&mut conn, "file-a", "local-1").await;
    sqlx::query(
        "CREATE TRIGGER refuse_delete BEFORE DELETE ON persona_registry
         BEGIN SELECT RAISE(ABORT, 'refused'); END",
    )
    .execute(&mut conn)
    .await
    .unwrap();

    persona_registry_store::delete_conn(&mut conn, "local-1")
        .await
        .expect_err("the trigger refuses");
    assert_eq!(
        target(&mut conn, "file-a").await.as_deref(),
        Some("local-1")
    );
    assert!(persona_registry_store::get_conn(&mut conn, "local-1")
        .await
        .unwrap()
        .is_some());
    // No transaction is left open.
    sqlx::query("BEGIN").execute(&mut conn).await.unwrap();
    sqlx::query("ROLLBACK").execute(&mut conn).await.unwrap();
}
