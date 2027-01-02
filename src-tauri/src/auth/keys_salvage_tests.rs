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
        "INSERT INTO model_baseline (provider_id, model_id, document, recorded_at) \
         VALUES ('p', 'm', '{}', 'now')",
        "INSERT INTO model_followed (provider_id, model_id, set_at) VALUES ('p', 'm', 'now')",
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
        ("SELECT count(*) FROM model_baseline", 0),
        (
            "SELECT count(*) FROM model_followed WHERE provider_id = 'p' AND model_id = 'm'",
            1,
        ),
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

/// A damaged page in either of the consent-per-model tables: no baseline and no
/// consent ever cross, and a lost followed model is named.
#[tokio::test]
async fn a_damaged_model_table_carries_no_baseline_and_no_consent() {
    for (table, named, followed) in [
        ("model_baseline", BTreeSet::new(), 1),
        ("model_followed", BTreeSet::from(["model_followed"]), 0),
    ] {
        let (_dir, path) = filled().await;
        let mut conn = open(&path, OLD).await;
        let page: i64 = sqlx::query_scalar("SELECT rootpage FROM sqlite_master WHERE name = ?")
            .bind(table)
            .fetch_one(&mut conn)
            .await
            .unwrap();
        conn.close().await.unwrap();
        let mut bytes = std::fs::read(&path).unwrap();
        let at = (page as usize - 1) * 4096 + 100;
        bytes[at..at + 16].iter_mut().for_each(|b| *b ^= 0xA5);
        std::fs::write(&path, &bytes).unwrap();

        let salvage = replace(&path, OLD, OLD, 3).await.unwrap().unwrap();
        assert_eq!(salvage.incomplete, named, "{table}");
        let mut new = open(&path, OLD).await;
        for (sql, want) in [
            ("SELECT count(*) FROM model_baseline", 0),
            ("SELECT count(*) FROM provider_consent", 0),
            ("SELECT count(*) FROM model_followed", followed),
        ] {
            assert_eq!(count(&mut new, sql).await, want, "{table}: {sql}");
        }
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

// items.id=1038: the sharing identity, the checked codes and the share keys.

const SHARING: [&str; 3] = ["identity_key", "identity_contacts", "persona_share_keys"];

async fn with_sharing_rows() -> (tempfile::TempDir, PathBuf) {
    let (dir, path) = filled().await;
    let mut conn = open(&path, OLD).await;
    for sql in [
        "INSERT INTO identity_key (id, seed, replaced_previous, created_at) \
         VALUES (1, zeroblob(32), 0, 'n')",
        "INSERT INTO identity_contacts (user_id, code, public_key_hex, sharing_epoch, checked_at) \
         VALUES ('peer', 'code', 'ab', 3, 'n')",
        "INSERT INTO persona_share_keys (share_id, role, share_type, persona_id, peer_user_id, \
         share_key, last_sequence, revoked_at, accept_completed_at, created_at) \
         VALUES ('s', 'owner', 'view_only', 'pe', 'peer', zeroblob(32), 9, 'then', 'done', 'n')",
    ] {
        sqlx::query(sql).execute(&mut conn).await.unwrap();
    }
    conn.close().await.unwrap();
    (dir, path)
}

/// Flip bytes in the one page of `table`.
async fn damage_table(path: &Path, table: &str) {
    let mut conn = open(path, OLD).await;
    let page: i64 = sqlx::query_scalar("SELECT rootpage FROM sqlite_master WHERE name = ?")
        .bind(table)
        .fetch_one(&mut conn)
        .await
        .unwrap();
    conn.close().await.unwrap();
    let mut bytes = std::fs::read(path).unwrap();
    let at = (page as usize - 1) * 4096 + 100;
    bytes[at..at + 16].iter_mut().for_each(|b| *b ^= 0xA5);
    std::fs::write(path, &bytes).unwrap();
}

/// How many rows of each sharing table the new file has.
async fn sharing_rows(path: &Path) -> [i64; 3] {
    let mut new = open(path, OLD).await;
    let mut rows = [0; 3];
    for (n, table) in rows.iter_mut().zip(SHARING) {
        *n = count(&mut new, &format!("SELECT count(*) FROM {table}")).await;
    }
    rows
}

#[tokio::test]
async fn the_sharing_identity_codes_and_share_keys_cross_whole() {
    let (_dir, path) = with_sharing_rows().await;
    let salvage = replace(&path, OLD, OLD, 3).await.unwrap().unwrap();
    assert_eq!(salvage.incomplete, BTreeSet::new());
    assert_eq!(sharing_rows(&path).await, [1, 1, 1]);
    let mut new = open(&path, OLD).await;
    for sql in [
        "SELECT count(*) FROM identity_contacts WHERE public_key_hex = 'ab' AND sharing_epoch = 3",
        "SELECT count(*) FROM persona_share_keys WHERE last_sequence = 9 \
         AND revoked_at = 'then' AND accept_completed_at = 'done'",
    ] {
        assert_eq!(count(&mut new, sql).await, 1, "{sql}");
    }
}

/// A lost share record with the identity kept would let an old grant be taken
/// again, at sequence zero. So the identity goes too, and with it every record
/// signed for or by it. The checked codes are about other people and stay.
#[tokio::test]
async fn the_identity_and_the_share_keys_cross_together_or_not_at_all() {
    for damaged in ["persona_share_keys", "identity_key"] {
        let (_dir, path) = with_sharing_rows().await;
        damage_table(&path, damaged).await;
        let salvage = replace(&path, OLD, OLD, 3).await.unwrap().unwrap();
        assert_eq!(sharing_rows(&path).await, [0, 1, 0], "{damaged}");
        assert_eq!(
            salvage.incomplete,
            BTreeSet::from(["identity_key", "persona_share_keys"]),
            "{damaged}"
        );
        assert_eq!(
            read_notice(path.parent().unwrap()),
            ["settings_file", "consents", "choices", "sharing"],
        );
    }
}

/// Share records without the identity they were made under join nothing.
#[tokio::test]
async fn share_keys_with_no_identity_do_not_cross() {
    let (_dir, path) = with_sharing_rows().await;
    let mut conn = open(&path, OLD).await;
    sqlx::query("DELETE FROM identity_key")
        .execute(&mut conn)
        .await
        .unwrap();
    conn.close().await.unwrap();
    replace(&path, OLD, OLD, 3).await.unwrap().unwrap();
    assert_eq!(sharing_rows(&path).await, [0, 1, 0]);
}

/// A lost contact is a code to type again: nothing is sent or applied meanwhile.
#[tokio::test]
async fn lost_contacts_leave_the_identity_and_the_share_keys() {
    let (_dir, path) = with_sharing_rows().await;
    damage_table(&path, "identity_contacts").await;
    let salvage = replace(&path, OLD, OLD, 3).await.unwrap().unwrap();
    assert_eq!(salvage.incomplete, BTreeSet::from(["identity_contacts"]));
    assert_eq!(sharing_rows(&path).await, [1, 0, 1]);
}

// ---------------------------------------------------------------------------
// items.id=1083 (182-F1): a ledger that lost rows never gives a cost limit
// more room than it had.
// ---------------------------------------------------------------------------

/// What each limit has used this period, as the spend gate counts it.
async fn used_per_limit(path: &Path) -> Vec<(String, i64, i64)> {
    use crate::persistence::provider_spend_store as store;
    let mut conn = open(path, OLD).await;
    let now = chrono::Utc::now();
    let mut out = Vec::new();
    for row in store::list_limits_conn(&mut conn).await.unwrap() {
        let since =
            store::period_start(row.spec.period, now, &chrono::Utc).map(store::ledger_timestamp);
        let filter = crate::spend::gate::filter_for(&row, None, since.as_deref());
        let used = store::usage_totals_conn(&mut conn, &filter).await.unwrap();
        out.push((row.id.clone(), used.cost_micros, row.spec.limit_value));
    }
    conn.close().await.unwrap();
    out
}

async fn salvaged_rows(path: &Path) -> Vec<(String, Option<String>, Option<String>, i64, i64)> {
    let mut conn = open(path, OLD).await;
    let rows = sqlx::query_as(
        "SELECT provider_id, persona_id, focus_id, cost_micros, requests \
         FROM provider_usage_ledger WHERE model_id = ? ORDER BY cost_micros",
    )
    .bind(SALVAGED_MODEL_ID)
    .fetch_all(&mut conn)
    .await
    .unwrap();
    conn.close().await.unwrap();
    rows
}

/// The case of task 182: a monthly cap of $10 with $9.00 spent this month, the
/// last pages of the file damaged. The cap must still have no more than $1.00
/// of room: it now counts as reached.
#[tokio::test]
async fn damage_to_the_ledger_never_lowers_what_a_cost_limit_has_used() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("integration_keys.db");
    crate::persistence::migrations::migrate_keys_db_with_key(&path, OLD)
        .await
        .unwrap();
    let mut c = open(&path, OLD).await;
    sqlx::query(
        "INSERT INTO provider_limits (id, metric, period, scope_kind, limit_value, created_at, \
         updated_at) VALUES ('cap', 'cost_usd', 'month', 'all', 10000000, 'n', 'n')",
    )
    .execute(&mut c)
    .await
    .unwrap();
    let at = crate::persistence::provider_spend_store::ledger_timestamp(chrono::Utc::now());
    // This month's spending, written last, so its newest pages end the file.
    for i in 0..3000 {
        sqlx::query(
            "INSERT INTO provider_usage_ledger (id, recorded_at, provider_id, model_id, \
             cost_micros) VALUES (?, ?, 'p', 'm', 3000)",
        )
        .bind(format!("u{i:05}"))
        .bind(&at)
        .execute(&mut c)
        .await
        .unwrap();
    }
    c.close().await.unwrap();
    let before = used_per_limit(&path).await;
    assert_eq!(before, vec![("cap".to_owned(), 9_000_000, 10_000_000)]);

    let mut bytes = std::fs::read(&path).unwrap();
    let pages = bytes.len() / 4096;
    for page in pages - 6..pages {
        let at = page * 4096 + 100;
        bytes[at..at + 16].iter_mut().for_each(|b| *b ^= 0xA5);
    }
    std::fs::write(&path, &bytes).unwrap();

    let salvage = replace(&path, OLD, OLD, 4).await.unwrap().unwrap();
    assert!(
        salvage.incomplete.contains("provider_usage_ledger"),
        "{salvage:?}"
    );
    assert!(
        !salvage.incomplete.contains("provider_limits"),
        "{salvage:?}"
    );
    let after = used_per_limit(&path).await;
    let (_, used, limit) = &after[0];
    assert!(
        used >= limit,
        "the cap has room again after the damage: {before:?} became {after:?}"
    );
}

/// Every carried cost limit counts as reached, in its own scope and no other;
/// a run limit and a token limit get nothing; and a ledger that came across
/// whole gets nothing at all.
#[tokio::test]
async fn each_cost_limit_gets_one_marked_row_in_its_own_scope() {
    let limits = "INSERT INTO provider_limits (id, metric, period, scope_kind, scope_id, \
         limit_value, created_at, updated_at) VALUES \
         ('all', 'cost_usd', 'week', 'all', NULL, 7000000, 'n', 'n'), \
         ('prov', 'cost_usd', 'day', 'provider', 'anthropic', 2000000, 'n', 'n'), \
         ('pers', 'cost_usd', 'month', 'persona', 'pe', 3000000, 'n', 'n'), \
         ('foc', 'cost_usd', 'month', 'focus', 'writing', 4000000, 'n', 'n'), \
         ('tok', 'tokens_out', 'month', 'all', NULL, 9000, 'n', 'n')";

    // The ledger's only page damaged: none of it crosses.
    let (_dir, path) = filled().await;
    let mut c = open(&path, OLD).await;
    sqlx::query(limits).execute(&mut c).await.unwrap();
    c.close().await.unwrap();
    damage_table(&path, "provider_usage_ledger").await;
    let salvage = replace(&path, OLD, OLD, 3).await.unwrap().unwrap();
    assert!(salvage.incomplete.contains("provider_usage_ledger"));
    assert_eq!(
        salvaged_rows(&path).await,
        vec![
            ("anthropic".to_owned(), None, None, 2_000_000, 0),
            (
                "salvaged".to_owned(),
                Some("pe".to_owned()),
                None,
                3_000_000,
                0
            ),
            (
                "salvaged".to_owned(),
                None,
                Some("writing".to_owned()),
                4_000_000,
                0
            ),
            ("salvaged".to_owned(), None, None, 7_000_000, 0),
        ],
        "one row per daily, weekly or monthly cost limit; none for the run or token limit"
    );
    for (id, used, limit) in used_per_limit(&path).await {
        if id != "tok" && id != "l" {
            assert!(used >= limit, "{id}: {used} of {limit}");
        }
    }

    // Another table damaged, the ledger whole: nothing is added.
    let (_dir2, path2) = filled().await;
    let mut c = open(&path2, OLD).await;
    sqlx::query(limits).execute(&mut c).await.unwrap();
    c.close().await.unwrap();
    damage_table(&path2, "persona_registry").await;
    let salvage = replace(&path2, OLD, OLD, 3).await.unwrap().unwrap();
    assert_eq!(salvage.incomplete, BTreeSet::from(["persona_registry"]));
    assert!(salvaged_rows(&path2).await.is_empty());
}
