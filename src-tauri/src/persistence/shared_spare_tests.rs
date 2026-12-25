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
    write_spare(&pool, root.path()).await.unwrap();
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
        write_spare(&pool, root.path()).await.unwrap();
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
    write_spare(&pool, root.path()).await.unwrap();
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
    write_spare(&pool, root.path()).await.unwrap();
    sqlx::query("DELETE FROM users")
        .execute(&pool)
        .await
        .unwrap();
    write_spare(&pool, root.path()).await.unwrap();
    assert_eq!(name_in(&spare_path(root.path())).await, "alice");
}
