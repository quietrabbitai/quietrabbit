// The spare copy of shared.db, on real files.

use std::path::Path;

use sqlx::ConnectOptions;

use super::*;

/// A data root whose shared.db holds `name` as its one account, with the
/// account's folder.
async fn root_with(name: &str) -> (tempfile::TempDir, sqlx::SqlitePool) {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(root.path().join("instance")).unwrap();
    std::fs::create_dir_all(root.path().join("users/u1/personas")).unwrap();
    std::fs::write(root.path().join("users/u1/integration_keys.db"), b"x").unwrap();
    let pool = sqlx::SqlitePool::connect_with(
        crate::providers::utils::quiet_connect_options()
            .filename(main_path(root.path()))
            .create_if_missing(true)
            .journal_mode(sqlx::sqlite::SqliteJournalMode::Delete),
    )
    .await
    .unwrap();
    for sql in [
        "CREATE TABLE users (name TEXT)".to_owned(),
        format!("INSERT INTO users VALUES ('{name}')"),
    ] {
        sqlx::query(&sql).execute(&pool).await.unwrap();
    }
    (root, pool)
}

async fn name_in(path: &Path) -> String {
    let mut conn = crate::providers::utils::quiet_connect_options()
        .filename(path)
        .connect()
        .await
        .unwrap();
    sqlx::query_scalar("SELECT name FROM users")
        .fetch_one(&mut conn)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_damaged_main_file_is_replaced_and_kept() {
    let (root, pool) = root_with("alice").await;
    write_spare(&pool).await.unwrap();
    pool.close().await;
    let main = main_path(root.path());
    let mut bytes = std::fs::read(&main).unwrap();
    bytes[0..16].iter_mut().for_each(|b| *b ^= 0xA5);
    std::fs::write(&main, &bytes).unwrap();

    assert_eq!(recover(root.path()).await.unwrap(), Outcome::Restored);
    assert_eq!(name_in(&main).await, "alice");
    let aside = root.path().join("instance/shared.db.damaged-e0");
    assert_eq!(std::fs::read(aside).unwrap(), bytes);
    assert_eq!(
        keys_salvage::read_notice(&root.path().join("users/u1")),
        ["main_restored"]
    );
}

#[tokio::test]
async fn a_missing_or_emptied_main_file_comes_back() {
    for empty in [false, true] {
        let (root, pool) = root_with("alice").await;
        write_spare(&pool).await.unwrap();
        pool.close().await;
        let main = main_path(root.path());
        std::fs::remove_file(&main).unwrap();
        if empty {
            std::fs::write(&main, b"").unwrap();
        }
        assert_eq!(recover(root.path()).await.unwrap(), Outcome::Restored);
        assert_eq!(name_in(&main).await, "alice");
    }
}

#[tokio::test]
async fn without_a_spare_the_outcome_says_what_is_wrong_and_moves_nothing() {
    let (root, pool) = root_with("alice").await;
    pool.close().await;
    let main = main_path(root.path());
    std::fs::write(&main, vec![7u8; 8192]).unwrap();
    assert_eq!(recover(root.path()).await.unwrap(), Outcome::DamagedNoSpare);
    assert_eq!(std::fs::read(&main).unwrap(), vec![7u8; 8192]);
    std::fs::remove_file(&main).unwrap();
    assert_eq!(recover(root.path()).await.unwrap(), Outcome::MissingNoSpare);
}

#[tokio::test]
async fn a_sound_file_and_a_fresh_install_are_left_alone() {
    let (root, pool) = root_with("alice").await;
    write_spare(&pool).await.unwrap();
    sqlx::query("UPDATE users SET name = 'newer'")
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;
    assert_eq!(recover(root.path()).await.unwrap(), Outcome::Fine);
    assert_eq!(name_in(&main_path(root.path())).await, "newer");

    let fresh = tempfile::tempdir().unwrap();
    assert_eq!(recover(fresh.path()).await.unwrap(), Outcome::Fine);
    // An account creation that stopped: no Persona folder yet.
    std::fs::create_dir_all(fresh.path().join("users/u1")).unwrap();
    assert_eq!(recover(fresh.path()).await.unwrap(), Outcome::Fine);
}

#[tokio::test]
async fn an_emptied_file_does_not_replace_the_spare() {
    let (root, pool) = root_with("alice").await;
    write_spare(&pool).await.unwrap();
    sqlx::query("DELETE FROM users")
        .execute(&pool)
        .await
        .unwrap();
    write_spare(&pool).await.unwrap();
    assert_eq!(name_in(&spare_path(root.path())).await, "alice");
}

/// Damage a data page of the live file, the header left sound, and hand back a
/// pool that has read nothing yet.
async fn damaged_under_a_running_app(root: &Path, pool: sqlx::SqlitePool) -> sqlx::SqlitePool {
    pool.close().await;
    let main = main_path(root);
    let mut bytes = std::fs::read(&main).unwrap();
    assert!(bytes.len() >= 8192, "the users table has its own page");
    bytes[4096..4096 + 64].iter_mut().for_each(|b| *b ^= 0xA5);
    std::fs::write(&main, &bytes).unwrap();
    sqlx::SqlitePool::connect_with(crate::providers::utils::quiet_connect_options().filename(main))
        .await
        .unwrap()
}

#[tokio::test]
async fn a_refresh_from_a_damaged_file_keeps_the_good_spare() {
    let (root, pool) = root_with("alice").await;
    refresh(&pool).await;
    let good = std::fs::read(spare_path(root.path())).unwrap();
    let pool = damaged_under_a_running_app(root.path(), pool).await;

    refresh(&pool).await;
    pool.close().await;
    assert_eq!(std::fs::read(spare_path(root.path())).unwrap(), good);
    assert_eq!(recover(root.path()).await.unwrap(), Outcome::Restored);
    assert_eq!(name_in(&main_path(root.path())).await, "alice");
}

/// A write that fails (here the new copy cannot be created, as on a full
/// disk) keeps the old spare; after a key change it does not.
#[tokio::test]
async fn a_failed_write_keeps_the_spare_except_after_a_key_change() {
    let (root, pool) = root_with("alice").await;
    refresh(&pool).await;
    let good = std::fs::read(spare_path(root.path())).unwrap();
    // A folder where the new copy would be written: it cannot be.
    std::fs::create_dir(root.path().join("instance/shared.spare.tmp")).unwrap();

    refresh(&pool).await;
    assert_eq!(std::fs::read(spare_path(root.path())).unwrap(), good);
    refresh_after_key_change(&pool).await;
    assert!(!spare_path(root.path()).exists());
}

/// What a change tightened is still tight after the spare takes the file's
/// place (items.id=1083): each change asks for a new copy itself.
#[tokio::test]
async fn a_tightened_setting_and_a_withdrawn_consent_survive_a_restore() {
    use crate::conductor::tokens::ExternalAccess;
    use crate::persistence::focus_provider_criteria_store as criteria;
    use crate::persistence::focus_settings_store as settings;
    use crate::persistence::focus_settings_store::CollectionConsent;

    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(root.path().join("users/u1")).unwrap();
    std::fs::write(root.path().join("users/u1/signed_in"), b"").unwrap();
    let main = main_path(root.path());
    std::fs::create_dir_all(main.parent().unwrap()).unwrap();
    crate::persistence::migrations::migrate_shared_db_at(&main)
        .await
        .unwrap();
    let pool =
        sqlx::SqlitePool::connect_with(crate::providers::utils::connect_options_unencrypted(&main))
            .await
            .unwrap();
    for sql in [
        "INSERT INTO users (id, display_name, created_at) VALUES ('u1', 'A', 'n')",
        "INSERT INTO personas (id, created_at) VALUES ('p1', 'n')",
    ] {
        sqlx::query(sql).execute(&pool).await.unwrap();
    }
    settings::create_focus_settings(
        &pool,
        "p1",
        "writing-assistant",
        "isolated",
        "shared",
        3,
        ExternalAccess::Unrestricted,
        "open",
        None,
    )
    .await
    .unwrap();
    settings::set_collection_consent(
        &pool,
        "p1",
        "writing-assistant",
        CollectionConsent::Granted,
        settings::current_text_version(),
    )
    .await
    .unwrap();
    let one = std::time::Instant::now();
    refresh(&pool).await;
    eprintln!(
        "one refresh: {:?}, {} bytes",
        one.elapsed(),
        std::fs::metadata(&main).unwrap().len()
    );

    // Each change asks for its own copy, so the spare is read after each.
    let spare = spare_path(root.path());
    // Tightened after that copy.
    settings::update_focus_settings(
        &pool,
        "p1",
        "writing-assistant",
        None,
        None,
        None,
        Some(ExternalAccess::LocalOnly),
        None,
        None,
    )
    .await
    .unwrap();
    settle().await;
    assert_eq!(
        in_file(&spare, "SELECT max_permitted_tier FROM focus_settings").await,
        "local_only"
    );
    settings::set_collection_consent(
        &pool,
        "p1",
        "writing-assistant",
        CollectionConsent::Withdrawn,
        settings::current_text_version(),
    )
    .await
    .unwrap();
    settle().await;
    assert_eq!(
        in_file(&spare, "SELECT collection_consent FROM focus_settings").await,
        "withdrawn"
    );
    criteria::set_criteria(&pool, "writing-assistant", true, true, true, &[], &[])
        .await
        .unwrap();
    settle().await;
    assert_eq!(
        in_file(
            &spare,
            "SELECT CAST(require_is_local AS TEXT) FROM focus_provider_criteria"
        )
        .await,
        "1"
    );
    pool.close().await;

    std::fs::remove_file(&main).unwrap();
    assert_eq!(recover(root.path()).await.unwrap(), Outcome::Restored);
    let pool =
        sqlx::SqlitePool::connect_with(crate::providers::utils::connect_options_unencrypted(&main))
            .await
            .unwrap();
    let now = settings::get_focus_settings(&pool, "p1", "writing-assistant")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(now.max_permitted_tier, ExternalAccess::LocalOnly);
    assert_eq!(now.collection_consent, CollectionConsent::Withdrawn);
    let allowed = criteria::get_criteria(&pool, "writing-assistant")
        .await
        .unwrap()
        .unwrap();
    assert!(allowed.require_is_local && allowed.require_not_trains_on_data);
}

/// The withdrawal of a view share is applied again over an older spare, also
/// when the copy after it could not be written.
#[tokio::test]
async fn a_withdrawn_view_share_stays_withdrawn_after_a_restore() {
    let (root, pool) = root_with("alice").await;
    for sql in [
        "CREATE TABLE pending_persona_shares (id TEXT, share_type TEXT, revoked_at TEXT, status TEXT)",
        "INSERT INTO pending_persona_shares VALUES ('s1', 'view_only', NULL, 'pending'), \
         ('s2', 'view_only', NULL, 'pending')",
    ] {
        sqlx::query(sql).execute(&pool).await.unwrap();
    }
    refresh(&pool).await;
    std::fs::create_dir(root.path().join("instance/shared.spare.tmp")).unwrap();
    record_withdrawal(&pool, "s1", "then").unwrap();
    refresh(&pool).await;
    pool.close().await;
    std::fs::remove_file(main_path(root.path())).unwrap();
    std::fs::remove_dir(root.path().join("instance/shared.spare.tmp")).unwrap();
    std::fs::create_dir_all(root.path().join("users/u1/personas")).unwrap();
    std::fs::write(root.path().join("users/u1/signed_in"), b"").unwrap();

    assert_eq!(recover(root.path()).await.unwrap(), Outcome::Restored);
    let mut conn = crate::providers::utils::quiet_connect_options()
        .filename(main_path(root.path()))
        .connect()
        .await
        .unwrap();
    let revoked: Vec<Option<String>> =
        sqlx::query_scalar("SELECT revoked_at FROM pending_persona_shares ORDER BY id")
            .fetch_all(&mut conn)
            .await
            .unwrap();
    assert_eq!(revoked, [Some("then".to_owned()), None]);
}

/// A burst of changes does not queue a copy each.
#[tokio::test]
async fn a_burst_of_requests_queues_one_copy() {
    let (root, pool) = root_with("alice").await;
    let held = WRITING.lock().await;
    let mine = || {
        queued()
            .iter()
            .filter(|p| p.starts_with(root.path()))
            .count()
    };
    // Nothing has been awaited since, so no task has ended in between.
    let tasks = || {
        tokio::runtime::Handle::current()
            .metrics()
            .num_alive_tasks()
    };
    let before = tasks();
    for _ in 0..20 {
        request(&pool);
    }
    assert_eq!(tasks() - before, 1);
    assert_eq!(mine(), 1);
    drop(held);
    settle().await;
    assert!(spare_path(root.path()).is_file());
}

async fn in_file(path: &Path, sql: &str) -> String {
    let mut conn = crate::providers::utils::quiet_connect_options()
        .filename(path)
        .connect()
        .await
        .unwrap();
    let value = sqlx::query_scalar(sql).fetch_one(&mut conn).await.unwrap();
    conn.close().await.unwrap();
    value
}

/// The other places that must ask for a copy, or remove it, pinned by text:
/// none of them is reached by a test that could read the spare afterwards.
#[test]
fn the_other_tightening_writes_keep_the_spare_current() {
    for (source, call, times) in [
        (
            include_str!("../auth/group_membership.rs"),
            "shared_spare::request(",
            2,
        ),
        (
            include_str!("../provider_catalog/flow.rs"),
            "shared_spare::request(",
            2,
        ),
        (
            include_str!("../auth/key_rotation.rs"),
            "shared_spare::refresh_after_key_change(",
            2,
        ),
        (
            include_str!("../persona_view_sync/engine.rs"),
            "shared_spare::record_withdrawal(",
            1,
        ),
    ] {
        assert_eq!(source.matches(call).count(), times, "{call}");
    }
}

/// VACUUM copies a row that breaks a CHECK without a word: the copy is judged
/// before it takes the good spare's place.
#[tokio::test]
async fn a_copy_that_fails_its_check_does_not_replace_the_spare() {
    let (root, pool) = root_with("alice").await;
    refresh(&pool).await;
    let good = std::fs::read(spare_path(root.path())).unwrap();
    // One connection: the pragma is its own.
    let mut one = pool.acquire().await.unwrap();
    for sql in [
        "CREATE TABLE t (n INTEGER CHECK (n > 0))",
        "PRAGMA ignore_check_constraints = ON",
        "INSERT INTO t VALUES (-1)",
    ] {
        sqlx::query(sql).execute(&mut *one).await.unwrap();
    }
    drop(one);

    refresh(&pool).await;
    assert_eq!(std::fs::read(spare_path(root.path())).unwrap(), good);
    assert!(!root.path().join("instance/shared.spare.tmp").exists());
}
