// items.id=1083 (180-F1): a file damaged badly enough that its first reads fail
// (the journal pragma, the lock table) is the damaged-file answer and is
// recorded, on every prefix. A wrong key is not. On real files; the encrypted
// prefixes under a real key.

use super::*;

const KEY: &str = "5555555555555555555555555555555555555555555555555555555555555555";
const WRONG: &str = "6666666666666666666666666666666666666666666666666666666666666666";
const PREFIXES: [&str; 5] = ["keys", "personal", "messages", "outputs", "shared"];

fn key_for(prefix: &str) -> Option<&'static str> {
    (prefix != "shared").then_some(KEY)
}

/// A file of `prefix` one version behind, with many pages, closed.
async fn older_file(dir: &Path, prefix: &str) -> PathBuf {
    let path = dir.join(format!("{prefix}.db"));
    let steps = get_migration_steps(prefix);
    let older = &steps[..steps.len() - 1];
    let mut conn = open_raw(&path).await.unwrap();
    run_migrations_with_steps(&mut conn, prefix, key_for(prefix), None, older)
        .await
        .unwrap();
    sqlx::query("CREATE TABLE filler (v TEXT)")
        .execute(&mut conn)
        .await
        .unwrap();
    for i in 0..400 {
        sqlx::query("INSERT INTO filler VALUES (?)")
            .bind(format!("{i:0>200}"))
            .execute(&mut conn)
            .await
            .unwrap();
    }
    sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)")
        .execute(&mut conn)
        .await
        .unwrap();
    conn.close().await.unwrap();
    path
}

/// The file opened as migrate_db_file opens it, with `key`.
async fn open_as_the_app(
    path: &Path,
    prefix: &str,
    key: Option<&str>,
) -> Result<u32, MigrationError> {
    let mut conn = open_raw(path).await.unwrap();
    let r = run_migrations_at(&mut conn, prefix, key, Some(path)).await;
    let _ = conn.close().await;
    r
}

fn is_damaged_answer(e: &MigrationError) -> bool {
    matches!(
        e,
        MigrationError::Failed {
            diagnostic: None,
            ..
        }
    ) && e.to_string().contains("found a problem with its database")
}

#[tokio::test]
async fn a_file_cut_in_half_is_reported_as_damaged_and_recorded_on_every_prefix() {
    let mut wrong = Vec::new();
    for prefix in PREFIXES {
        let dir = tempfile::tempdir().unwrap();
        let path = older_file(dir.path(), prefix).await;
        let len = std::fs::metadata(&path).unwrap().len();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(len / 2)
            .unwrap();
        let before = std::fs::read(&path).unwrap();
        let e = open_as_the_app(&path, prefix, key_for(prefix))
            .await
            .expect_err(prefix);
        if !is_damaged_answer(&e) || !failed_this_run(&path) {
            wrong.push(format!(
                "{prefix}: {e:?}, recorded {}",
                failed_this_run(&path)
            ));
        }
        assert_eq!(
            std::fs::read(&path).unwrap(),
            before,
            "{prefix}: left as it was"
        );
    }
    assert!(wrong.is_empty(), "not the damaged-file answer: {wrong:#?}");
}

/// A sound file under the wrong key fails on its first read too, with
/// SQLITE_NOTADB: that is never called damage, and nothing is recorded.
#[tokio::test]
async fn a_wrong_key_is_never_reported_as_damage() {
    for prefix in ["keys", "personal", "messages", "outputs"] {
        let dir = tempfile::tempdir().unwrap();
        let path = older_file(dir.path(), prefix).await;
        let e = open_as_the_app(&path, prefix, Some(WRONG))
            .await
            .expect_err(prefix);
        assert_eq!(sqlite_primary_code(&e), Some(26), "{prefix}: {e:?}");
        assert!(!is_damaged_answer(&e), "{prefix}: {e:?}");
        assert!(!failed_this_run(&path), "{prefix}: recorded as failed");
        assert_eq!(
            open_as_the_app(&path, prefix, Some(KEY)).await.unwrap(),
            1,
            "{prefix}"
        );
    }
}
