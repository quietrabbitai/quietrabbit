// Salvage of a damaged integration_keys.db, on real encrypted files.

use std::path::{Path, PathBuf};

use sqlx::{ConnectOptions, Connection, SqliteConnection};

use super::*;

const OLD: &str = "1111111111111111111111111111111111111111111111111111111111111111";
const NEW: &str = "2222222222222222222222222222222222222222222222222222222222222222";

async fn open(path: &Path, key: &str) -> SqliteConnection {
    crate::providers::utils::connect_options_encrypted(path, key)
        .unwrap()
        .create_if_missing(false)
        .connect()
        .await
        .unwrap()
}

async fn count(conn: &mut SqliteConnection, sql: &str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(conn).await.unwrap()
}

/// A keys database with a row of every kind that matters.
async fn filled() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("integration_keys.db");
    crate::persistence::migrations::migrate_keys_db_with_key(&path, OLD)
        .await
        .unwrap();
    let mut conn = open(&path, OLD).await;
    for sql in [
        "INSERT INTO integration_keys (id, provider, key_type, credential_label, credential, \
         created_at) VALUES ('k', 'p', 't', 'l', 'secret', 'now')",
        "INSERT INTO provider_consent (id, provider_id, attributes_hash, consented_at, \
         no_cap_confirmed) VALUES ('c', 'p', 'h', 'now', 1)",
        "INSERT INTO provider_limits (id, metric, period, scope_kind, limit_value, created_at, \
         updated_at, approves_unattended) VALUES ('l', 'cost_usd', 'run', 'all', 5, 'n', 'n', 1)",
        "INSERT INTO provider_usage_ledger (id, recorded_at, provider_id, model_id, cost_micros) \
         VALUES ('u', 'now', 'p', 'm', 42)",
        "INSERT INTO persona_registry (persona_id, display_name, persona_type, created_at) \
         VALUES ('pe', 'Médical', 'protected', 'now')",
        "INSERT INTO user_provider_preference (id, user_id, provider_id, user_preference, \
         created_at) VALUES ('yes', 'u', 'p', 'preferred', 'n'), ('no', 'u', 'q', 'declined', 'n')",
        "INSERT INTO persona_share_sync_settings (persona_id, share_id, role, folder_path, \
         last_pushed_at, last_content_hash, updated_at) VALUES ('pe', 's', 'owner', '/f', 'n', \
         'revoked-tombstone', 'n')",
        "INSERT INTO recovery_confirmations (recovery_public_key_hex, confirmed_at) \
         VALUES ('ab', 'now')",
    ] {
        sqlx::query(sql).execute(&mut conn).await.unwrap();
    }
    conn.close().await.unwrap();
    (dir, path)
}

fn aside_of(path: &Path) -> PathBuf {
    path.with_file_name("integration_keys.db.damaged-e3")
}

#[tokio::test]
async fn only_safe_rows_cross_and_the_old_file_is_kept() {
    let (_dir, path) = filled().await;
    let before = std::fs::read(&path).unwrap();
    let salvage = replace(&path, OLD, NEW, 3).await.unwrap().unwrap();

    assert_eq!(salvage.incomplete, BTreeSet::new());
    assert!(salvage.consents_lost && salvage.choices_lost);
    assert_eq!(std::fs::read(aside_of(&path)).unwrap(), before);
    assert!(!is_unfinished(&path) && !beside(&path, ".rebuild").exists());

    let mut new = open(&path, NEW).await;
    assert_eq!(
        count(&mut new, "SELECT count(*) FROM provider_consent").await,
        0
    );
    for (sql, want) in [
        (
            "SELECT count(*) FROM integration_keys WHERE credential = 'secret'",
            1,
        ),
        (
            "SELECT count(*) FROM provider_limits WHERE limit_value = 5",
            1,
        ),
        ("SELECT approves_unattended FROM provider_limits", 0),
        ("SELECT cost_micros FROM provider_usage_ledger", 42),
        (
            "SELECT count(*) FROM persona_registry WHERE display_name = 'Médical'",
            1,
        ),
        ("SELECT count(*) FROM user_provider_preference", 1),
        (
            "SELECT count(*) FROM user_provider_preference WHERE user_preference = 'declined'",
            1,
        ),
        (
            "SELECT count(*) FROM persona_share_sync_settings WHERE folder_path = '/f' \
             AND last_content_hash IS NULL AND last_pushed_at IS NULL",
            1,
        ),
        ("SELECT count(*) FROM recovery_confirmations", 1),
    ] {
        assert_eq!(count(&mut new, sql).await, want, "{sql}");
    }
}

/// Damage one table's page: the others still cross, and that one is named.
#[tokio::test]
async fn a_damaged_table_is_named_and_the_others_cross() {
    let (_dir, path) = filled().await;
    let mut conn = open(&path, OLD).await;
    let page = count(
        &mut conn,
        "SELECT rootpage FROM sqlite_master WHERE name = 'persona_registry'",
    )
    .await;
    conn.close().await.unwrap();
    let mut bytes = std::fs::read(&path).unwrap();
    let at = (page as usize - 1) * 4096 + 100;
    bytes[at..at + 16].iter_mut().for_each(|b| *b ^= 0xA5);
    std::fs::write(&path, &bytes).unwrap();

    let salvage = replace(&path, OLD, OLD, 3).await.unwrap().unwrap();
    assert_eq!(salvage.incomplete, BTreeSet::from(["persona_registry"]));
    let mut new = open(&path, OLD).await;
    assert_eq!(
        count(&mut new, "SELECT count(*) FROM integration_keys").await,
        1
    );
    assert_eq!(
        count(&mut new, "SELECT count(*) FROM persona_registry").await,
        0
    );
    assert_eq!(
        count(&mut new, "SELECT count(*) FROM provider_usage_ledger").await,
        1
    );
}

#[tokio::test]
async fn an_unreadable_file_gives_an_empty_new_one_and_says_everything_is_lost() {
    let (_dir, path) = filled().await;
    let mut bytes = std::fs::read(&path).unwrap();
    bytes[0..16].iter_mut().for_each(|b| *b ^= 0xA5);
    std::fs::write(&path, &bytes).unwrap();

    let salvage = replace(&path, OLD, OLD, 3).await.unwrap().unwrap();
    assert!(salvage.incomplete.contains("provider_limits"));
    assert!(salvage.consents_lost && salvage.unreadable);
    assert_eq!(read_notice(path.parent().unwrap()), ["settings_unreadable"]);
    assert_eq!(std::fs::read(aside_of(&path)).unwrap(), bytes);
    let mut new = open(&path, OLD).await;
    assert_eq!(
        count(&mut new, "SELECT count(*) FROM integration_keys").await,
        0
    );
}

/// A stop after the file was set aside, with a half-filled new one left over.
#[tokio::test]
async fn a_stopped_replacement_is_finished_and_a_repeat_does_nothing() {
    let (_dir, path) = filled().await;
    std::fs::write(marker(&path), "integration_keys.db.damaged-e3").unwrap();
    std::fs::rename(&path, aside_of(&path)).unwrap();
    std::fs::write(beside(&path, ".rebuild"), b"half").unwrap();

    replace(&path, OLD, OLD, 3).await.unwrap().unwrap();
    let mut new = open(&path, OLD).await;
    assert_eq!(
        count(&mut new, "SELECT count(*) FROM integration_keys").await,
        1
    );
    new.close().await.unwrap();

    // Stopped between the rename and the marker's removal.
    std::fs::write(marker(&path), "integration_keys.db.damaged-e3").unwrap();
    let kept = std::fs::read(&path).unwrap();
    assert_eq!(replace(&path, OLD, OLD, 3).await.unwrap(), None);
    assert_eq!(std::fs::read(&path).unwrap(), kept);
    assert!(!is_unfinished(&path));
}

/// A new table in the keys schema has to say what crosses.
#[tokio::test]
async fn every_table_of_the_keys_database_is_listed() {
    let (_dir, path) = filled().await;
    let mut conn = open(&path, OLD).await;
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' \
         AND name NOT IN ('schema_version', 'migration_lock')",
    )
    .fetch_all(&mut conn)
    .await
    .unwrap();
    let listed: BTreeSet<&str> = TABLES.iter().map(|(t, _)| *t).collect();
    assert_eq!(
        tables.iter().map(String::as_str).collect::<BTreeSet<_>>(),
        listed
    );
}

/// With the folder of a received view-only share unreadable, its copy is set
/// aside; a share whose folder came across keeps it.
#[tokio::test]
async fn a_view_copy_whose_folder_was_lost_is_set_aside() {
    for lost in [false, true] {
        let (dir, path) = filled().await;
        let mut conn = open(&path, OLD).await;
        sqlx::query(
            "INSERT INTO persona_view_share_settings (recipient_user_id, share_id, folder_path, \
             updated_at) VALUES ('u', 's1', '/f', 'n')",
        )
        .execute(&mut conn)
        .await
        .unwrap();
        conn.close().await.unwrap();
        let cache = dir.path().join("persona_view_shares/s1/view_cache.db");
        std::fs::create_dir_all(cache.parent().unwrap()).unwrap();
        std::fs::write(&cache, b"cache").unwrap();
        if lost {
            let mut bytes = std::fs::read(&path).unwrap();
            bytes[0..16].iter_mut().for_each(|b| *b ^= 0xA5);
            std::fs::write(&path, &bytes).unwrap();
        }
        replace(&path, OLD, OLD, 3).await.unwrap();
        assert_eq!(cache.exists(), !lost);
        assert_eq!(
            cache.with_file_name("view_cache.db.damaged-e3").exists(),
            lost
        );
    }
}
