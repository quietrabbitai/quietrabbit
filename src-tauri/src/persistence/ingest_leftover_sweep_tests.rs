// items.id=823: persistence::ingest_leftover_sweep.

use super::*;
use crate::persistence::ingest_blob::{ingest_blob_path, ingested_documents_dir};
use crate::persistence::output_store::{create_ingest_focus_run, save_ingested_output};
use crate::test_support::ENV_MUTEX;
use std::path::PathBuf;

const USER: &str = "user-a";
const PERSONA: &str = "persona-a";
const OTHER: &str = "persona-b";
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

/// Two hours from now: every leftover written by the test is old enough.
fn later() -> SystemTime {
    SystemTime::now() + Duration::from_secs(2 * 60 * 60)
}

/// An import's blob directory with one version file, and no row.
fn blob(persona: &str, name: &str) -> PathBuf {
    let dir = ingested_documents_dir(USER, persona).unwrap().join(name);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("v1.enc"), b"x").unwrap();
    dir
}

/// A whole import: blob, run and row. Returns the directory and the run id.
async fn imported(persona: &str, set: &str) -> (PathBuf, String) {
    let id = new_id();
    let dir = blob(persona, &id);
    let run = create_ingest_focus_run(USER, persona, KEY).await.unwrap();
    save_ingested_output(
        USER,
        persona,
        KEY,
        &id,
        &run,
        "document",
        "personal",
        "writing-assistant",
        None,
        &ingest_blob_path(USER, persona, &id, 1)
            .unwrap()
            .to_string_lossy(),
        "a.txt",
        None,
    )
    .await
    .unwrap();
    if !set.is_empty() {
        let mut conn = open_outputs_db(USER, persona, KEY).await.unwrap();
        sqlx::query(&format!("UPDATE outputs SET {set} WHERE id = ?"))
            .bind(&id)
            .execute(&mut conn)
            .await
            .unwrap();
    }
    (dir, run)
}

async fn run_exists(persona: &str, run: &str) -> bool {
    let mut conn = open_outputs_db(USER, persona, KEY).await.unwrap();
    sqlx::query("SELECT 1 FROM focus_runs WHERE id = ?")
        .bind(run)
        .fetch_optional(&mut conn)
        .await
        .unwrap()
        .is_some()
}

async fn sweep_at(persona: &str, now: SystemTime) -> LeftoverSweep {
    sweep_ingest_leftovers(USER, persona, KEY, false, now, || true)
        .await
        .unwrap()
}

#[tokio::test]
async fn an_old_orphan_directory_is_removed_and_a_second_pass_does_nothing() {
    let _env = setup().await;
    let orphan = blob(PERSONA, &new_id());
    let s = sweep_at(PERSONA, later()).await;
    assert_eq!(s.orphans_removed, 1);
    assert!(!orphan.exists());
    assert_eq!(sweep_at(PERSONA, later()).await, LeftoverSweep::default());
}

#[tokio::test]
async fn a_young_orphan_is_kept() {
    let _env = setup().await;
    let orphan = blob(PERSONA, &new_id());
    let s = sweep_at(PERSONA, SystemTime::now()).await;
    assert_eq!((s.orphans_removed, s.orphans_kept), (0, 1));
    assert!(orphan.join("v1.enc").exists());
}

#[tokio::test]
async fn a_newer_file_inside_keeps_the_directory_young() {
    let _env = setup().await;
    let orphan = blob(PERSONA, &new_id());
    // Measured just after now: only an hour-old newest entry would be swept.
    let soon = SystemTime::now() + Duration::from_secs(30 * 60);
    assert_eq!(sweep_at(PERSONA, soon).await.orphans_kept, 1);
    assert!(orphan.exists());
}

#[tokio::test]
async fn a_directory_with_a_row_is_never_an_orphan() {
    let _env = setup().await;
    let (live, _) = imported(PERSONA, "").await;
    let (deleted, _) = imported(PERSONA, "deleted_at = updated_at").await;
    let (archived, _) = imported(PERSONA, "status = 'archived'").await;
    let s = sweep_at(PERSONA, later()).await;
    assert_eq!(s, LeftoverSweep::default());
    assert!(live.exists() && deleted.exists() && archived.exists());
}

#[tokio::test]
async fn a_non_uuid_name_a_file_and_a_symlink_are_left_alone() {
    let _env = setup().await;
    let notes = blob(PERSONA, "notes");
    let upper = blob(PERSONA, &new_id().to_uppercase());
    let docs = ingested_documents_dir(USER, PERSONA).unwrap();
    let file = docs.join(new_id());
    std::fs::write(&file, b"x").unwrap();
    let target = tempfile::tempdir().unwrap();
    let link = docs.join(new_id());
    #[cfg(unix)]
    std::os::unix::fs::symlink(target.path(), &link).unwrap();
    assert_eq!(sweep_at(PERSONA, later()).await, LeftoverSweep::default());
    assert!(notes.exists() && upper.exists() && file.exists());
    assert!(target.path().exists());
}

#[tokio::test]
async fn another_personas_rows_are_never_consulted() {
    let _env = setup().await;
    // The same id has a row in the OTHER Persona only: here it is an orphan.
    let (other_dir, _) = imported(OTHER, "").await;
    let id = other_dir.file_name().unwrap().to_str().unwrap().to_owned();
    let mine = blob(PERSONA, &id);
    assert_eq!(sweep_at(PERSONA, later()).await.orphans_removed, 1);
    assert!(!mine.exists());
    assert!(
        other_dir.exists(),
        "the other Persona's files are not touched"
    );
    assert_eq!(sweep_at(OTHER, later()).await, LeftoverSweep::default());
}

#[tokio::test]
async fn an_outputs_db_that_cannot_be_opened_removes_nothing() {
    let _env = setup().await;
    let orphan = blob(PERSONA, &new_id());
    imported(PERSONA, "").await; // creates outputs.db under KEY
    let wrong = "2222222222222222222222222222222222222222222222222222222222222222";
    let r = sweep_ingest_leftovers(USER, PERSONA, wrong, false, later(), || true).await;
    assert!(r.is_err());
    assert!(orphan.exists());
}

#[tokio::test]
async fn the_sweep_stops_when_keep_going_turns_false() {
    let _env = setup().await;
    let first = blob(PERSONA, &new_id());
    let second = blob(PERSONA, &new_id());
    let asked = std::sync::atomic::AtomicUsize::new(0);
    let s = sweep_ingest_leftovers(USER, PERSONA, KEY, false, later(), || {
        asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0
    })
    .await
    .unwrap();
    assert_eq!(s.orphans_removed, 1);
    assert_eq!(
        [first.exists(), second.exists()]
            .iter()
            .filter(|e| **e)
            .count(),
        1
    );
}

#[tokio::test]
async fn nothing_is_swept_while_an_import_is_live() {
    let _env = setup().await;
    let orphan = blob(PERSONA, &new_id());
    let run = create_ingest_focus_run(USER, PERSONA, KEY).await.unwrap();
    let s = sweep_ingest_leftovers(USER, PERSONA, KEY, true, later(), || true)
        .await
        .unwrap();
    assert!(s.skipped_for_import);
    assert!(orphan.exists());
    assert!(run_exists(PERSONA, &run).await);
}

#[tokio::test]
async fn an_old_stray_run_is_removed_one_with_an_output_or_young_stays() {
    let _env = setup().await;
    let stray = create_ingest_focus_run(USER, PERSONA, KEY).await.unwrap();
    let (_, with_output) = imported(PERSONA, "").await;
    // Young: measured at now, nothing is old enough.
    assert_eq!(
        sweep_at(PERSONA, SystemTime::now())
            .await
            .stray_runs_removed,
        0
    );
    assert!(run_exists(PERSONA, &stray).await);
    let s = sweep_at(PERSONA, later()).await;
    assert_eq!((s.stray_runs_removed, s.stray_runs_kept), (1, 0));
    assert!(!run_exists(PERSONA, &stray).await);
    assert!(run_exists(PERSONA, &with_output).await);
}

#[tokio::test]
async fn a_run_of_another_focus_is_never_a_stray_ingest_run() {
    let _env = setup().await;
    let mut conn = open_outputs_db(USER, PERSONA, KEY).await.unwrap();
    sqlx::query(
        "INSERT INTO focus_runs (id, focus_id, status, started_at) \
         VALUES ('r1', 'writing-assistant', 'complete', '2020-01-01T00:00:00+00:00')",
    )
    .execute(&mut conn)
    .await
    .unwrap();
    drop(conn);
    assert_eq!(sweep_at(PERSONA, later()).await.stray_runs_removed, 0);
    assert!(run_exists(PERSONA, "r1").await);
}

#[tokio::test]
async fn an_import_in_progress_survives_the_sweep() {
    // Blob written, run written, no row yet (the Ingest lease is live): neither
    // the age threshold nor the lease lets the sweep touch it.
    let _env = setup().await;
    let dir = blob(PERSONA, &new_id());
    let run = create_ingest_focus_run(USER, PERSONA, KEY).await.unwrap();
    sweep_at(PERSONA, SystemTime::now()).await;
    assert!(dir.exists() && run_exists(PERSONA, &run).await);
    sweep_ingest_leftovers(USER, PERSONA, KEY, true, later(), || true)
        .await
        .unwrap();
    assert!(dir.exists() && run_exists(PERSONA, &run).await);
}

/// The login pass runs this sweep after the deleted-documents sweep, in the
/// same loop, and skips while the account has a live Ingest lease.
#[test]
fn the_login_pass_sweeps_import_leftovers_after_deleted_documents() {
    let auth = include_str!("../commands/auth.rs");
    let deleted = auth
        .find("crate::persistence::output_store::sweep_deleted_blobs(")
        .expect("deleted-documents sweep");
    let leftovers = auth
        .find("crate::persistence::ingest_leftover_sweep::sweep_ingest_leftovers(")
        .expect("leftover sweep");
    assert!(deleted < leftovers);
    assert!(auth.contains("writer_gate::counts(user_id).ingests > 0"));
}
