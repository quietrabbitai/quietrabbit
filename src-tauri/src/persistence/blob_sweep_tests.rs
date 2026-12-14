// items.id=1015: output_store::sweep_deleted_blobs.

use super::*;
use crate::persistence::ingest_blob::{ingest_blob_path, ingested_documents_dir};
use crate::test_support::ENV_MUTEX;
use std::path::PathBuf;

const USER: &str = "user-a";
const PERSONA: &str = "persona-a";
const KEY: &str = "1111111111111111111111111111111111111111111111111111111111111111";

struct Env {
    _tempdir: tempfile::TempDir,
    _lock: tokio::sync::MutexGuard<'static, ()>,
    saved_root: Option<String>,
}

impl Drop for Env {
    fn drop(&mut self) {
        match &self.saved_root {
            Some(v) => std::env::set_var("QR_DATA_ROOT", v),
            None => std::env::remove_var("QR_DATA_ROOT"),
        }
    }
}

async fn setup() -> Env {
    let lock = ENV_MUTEX.lock().await;
    let saved_root = std::env::var("QR_DATA_ROOT").ok();
    let tempdir = tempfile::tempdir().unwrap();
    std::env::set_var("QR_DATA_ROOT", tempdir.path());
    Env {
        _tempdir: tempdir,
        _lock: lock,
        saved_root,
    }
}

fn new_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// A directory under ingested_documents with two version files.
fn files(name: &str) -> PathBuf {
    let dir = ingested_documents_dir(USER, PERSONA).unwrap().join(name);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("v1.enc"), b"x").unwrap();
    std::fs::write(dir.join("v2.enc"), b"x").unwrap();
    dir
}

/// A document row with files; `set` is applied to the row afterwards.
async fn document(set: &str) -> PathBuf {
    let id = new_id();
    let dir = files(&id);
    let run = create_ingest_focus_run(USER, PERSONA, KEY).await.unwrap();
    save_ingested_output(
        USER,
        PERSONA,
        KEY,
        &id,
        &run,
        "document",
        "personal",
        "writing-assistant",
        None,
        &ingest_blob_path(USER, PERSONA, &id, 1)
            .unwrap()
            .to_string_lossy(),
        "a.txt",
        None,
    )
    .await
    .unwrap();
    let mut conn = open_outputs_db(USER, PERSONA, KEY).await.unwrap();
    let sql = format!("UPDATE outputs SET {set} WHERE id = ?");
    sqlx::query(&sql)
        .bind(&id)
        .execute(&mut conn)
        .await
        .unwrap();
    dir
}

async fn deleted() -> PathBuf {
    document("deleted_at = updated_at").await
}

async fn sweep() -> BlobSweep {
    sweep_deleted_blobs(USER, PERSONA, KEY, || true)
        .await
        .unwrap()
}

fn counts(removed: u64, failed: u64, left_alone: u64) -> BlobSweep {
    BlobSweep {
        removed,
        failed,
        left_alone,
    }
}

#[tokio::test]
async fn removes_a_deleted_documents_directory_and_a_second_pass_does_nothing() {
    let _env = setup().await;
    let gone = deleted().await;
    assert_eq!(sweep().await, counts(1, 0, 0));
    assert!(!gone.exists());
    assert_eq!(sweep().await, counts(0, 0, 0));
}

#[tokio::test]
async fn keeps_live_and_archived_documents() {
    let _env = setup().await;
    let live = document("deleted_at = NULL").await;
    let archived = document("status = 'archived'").await;
    let gone = deleted().await;
    assert_eq!(sweep().await, counts(1, 0, 0));
    assert!(live.join("v1.enc").exists());
    assert!(archived.join("v1.enc").exists());
    assert!(!gone.exists());
}

#[tokio::test]
async fn leaves_alone_and_counts_what_no_row_shows_deleted() {
    let _env = setup().await;
    deleted().await;
    let unknown = files(&new_id());
    let not_an_id = files("notes");
    let uppercase = files(&new_id().to_uppercase());
    let stray = ingested_documents_dir(USER, PERSONA)
        .unwrap()
        .join(new_id());
    std::fs::write(&stray, b"x").unwrap();
    assert_eq!(sweep().await, counts(1, 0, 4));
    for path in [&unknown, &not_an_id, &uppercase, &stray] {
        assert!(path.exists());
    }
}

/// A symlink named as a deleted document is neither followed nor removed.
#[cfg(unix)]
#[tokio::test]
async fn leaves_a_symlink_alone() {
    let _env = setup().await;
    let link = deleted().await;
    let target = files("elsewhere");
    std::fs::remove_dir_all(&link).unwrap();
    std::os::unix::fs::symlink(&target, &link).unwrap();
    assert_eq!(sweep().await, counts(0, 0, 2));
    assert!(link.is_symlink());
    assert!(target.join("v1.enc").exists());
}

#[cfg(unix)]
#[tokio::test]
async fn a_failed_removal_is_counted_and_the_others_still_happen() {
    use std::os::unix::fs::PermissionsExt;
    let _env = setup().await;
    let stuck = deleted().await;
    let first = deleted().await;
    let second = deleted().await;
    std::fs::set_permissions(&stuck, std::fs::Permissions::from_mode(0o500)).unwrap();
    let result = sweep().await;
    std::fs::set_permissions(&stuck, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(result, counts(2, 1, 0));
    assert!(stuck.exists() && !first.exists() && !second.exists());
}

#[tokio::test]
async fn stops_before_a_removal_when_told_to() {
    let _env = setup().await;
    let first = deleted().await;
    let second = deleted().await;
    let asked = std::cell::Cell::new(0);
    let result = sweep_deleted_blobs(USER, PERSONA, KEY, || {
        asked.set(asked.get() + 1);
        asked.get() == 1
    })
    .await
    .unwrap();
    assert_eq!(result, counts(1, 0, 0));
    assert_eq!(
        usize::from(first.exists()) + usize::from(second.exists()),
        1
    );
}

#[tokio::test]
async fn a_database_that_does_not_open_removes_nothing() {
    let _env = setup().await;
    let dir = deleted().await;
    let wrong = "2".repeat(64);
    assert!(sweep_deleted_blobs(USER, PERSONA, &wrong, || true)
        .await
        .is_err());
    assert!(dir.exists());
}
