//! items.id=823: the leftovers of a failed or interrupted import, swept at login.
//!
//! An import writes three things in order (persistence::ingested_document_store::
//! persist_ingested_document): the encrypted blob directory, the system-ingest
//! focus_runs row, the outputs row. A failure removes the directory
//! (items.id=664), but two leftovers can remain:
//! - ORPHAN BLOB: a crash or kill between the blob write and the outputs row
//!   leaves `ingested_documents/<output_id>/` with no row. Nothing references it,
//!   and output_store::sweep_deleted_blobs keeps it ("a save in progress has files
//!   and no row yet"). It is a decryptable copy of a user document with no record.
//! - STRAY INGEST RUN: a system-ingest focus_runs row that no outputs row
//!   references, left when the outputs insert fails after the run insert.
//!
//! RULES (PLAN_823, D1 to D3 as ruled 2026-12-19):
//! - An orphan is a real directory (not a symlink) named as a canonical UUID,
//!   for which THIS Persona's outputs.db has no row (deleted or not), and whose
//!   newest entry (the directory itself or anything directly in it) is at least
//!   LEFTOVER_MIN_AGE old. A stray run is a system-ingest row with no output that
//!   started at least LEFTOVER_MIN_AGE ago.
//! - An import in progress is never raced: nothing is swept while the account
//!   holds an Ingest lease (the caller passes `import_live`), and the age
//!   threshold covers a slow disk and a future background importer.
//! - A failed read deletes nothing: a listing, open or query error returns Err
//!   (the Persona is counted as not checked); an entry whose times can't be read
//!   is kept and counted.
//! - `keep_going` is asked before every removal (the login recovery's stop rule).
//! - The caller logs counts only: no path, id or name.

use std::path::Path;
use std::time::{Duration, SystemTime};

use crate::persistence::output_store::{open_outputs_db, OutputStoreError, INGEST_PSEUDO_FOCUS_ID};

/// How old a leftover must be before it is swept (PLAN_823 D2: one hour).
pub const LEFTOVER_MIN_AGE: Duration = Duration::from_secs(60 * 60);

/// What one Persona's leftover sweep did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct LeftoverSweep {
    /// Orphan blob directories removed.
    pub orphans_removed: u64,
    /// Orphan blob directories whose removal failed.
    pub orphans_failed: u64,
    /// Directories with no row kept because they are younger than
    /// LEFTOVER_MIN_AGE or their times could not be read.
    pub orphans_kept: u64,
    /// Stray system-ingest runs removed.
    pub stray_runs_removed: u64,
    /// Stray runs whose delete was refused (another row still references the
    /// run, so it is not removed).
    pub stray_runs_kept: u64,
    /// The Persona was skipped because an import was in progress.
    pub skipped_for_import: bool,
}

/// The newest modification time of `dir` and its direct entries, without
/// following links. None when any time can't be read.
async fn newest_time(dir: &Path) -> Option<SystemTime> {
    let mut newest = tokio::fs::symlink_metadata(dir)
        .await
        .ok()?
        .modified()
        .ok()?;
    let mut entries = tokio::fs::read_dir(dir).await.ok()?;
    while let Some(entry) = entries.next_entry().await.ok()? {
        let modified = tokio::fs::symlink_metadata(entry.path())
            .await
            .ok()?
            .modified()
            .ok()?;
        newest = newest.max(modified);
    }
    Some(newest)
}

/// Sweep this Persona's orphan blob directories and stray system-ingest runs.
/// `now` is the time the ages are measured against (the wall clock at login;
/// tests pass a later time). Err means nothing more was removed.
pub async fn sweep_ingest_leftovers(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    import_live: bool,
    now: SystemTime,
    keep_going: impl Fn() -> bool,
) -> Result<LeftoverSweep, OutputStoreError> {
    let mut sweep = LeftoverSweep::default();
    if import_live {
        sweep.skipped_for_import = true;
        return Ok(sweep);
    }
    let io = |e: std::io::Error| OutputStoreError::Validation(e.to_string());
    let dir = crate::persistence::ingest_blob::ingested_documents_dir(user_id, persona_id)?;
    let mut ids = Vec::new();
    match tokio::fs::read_dir(&dir).await {
        Ok(mut entries) => {
            while let Some(entry) = entries.next_entry().await.map_err(io)? {
                let is_dir = entry.file_type().await.map_err(io)?.is_dir();
                if let Ok(name) = entry.file_name().into_string() {
                    if is_dir && uuid::Uuid::parse_str(&name).is_ok_and(|u| u.to_string() == name) {
                        ids.push(name);
                    }
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(io(e)),
    }

    let mut conn = open_outputs_db(user_id, persona_id, key_hex).await?;

    // Orphan blobs: the ids with no row at all (a row, deleted or not, is
    // output_store::sweep_deleted_blobs's business).
    let mut no_row = Vec::new();
    for chunk in ids.chunks(500) {
        let placeholders = vec!["?"; chunk.len()].join(", ");
        let sql = format!("SELECT id FROM outputs WHERE id IN ({placeholders})");
        let mut query = sqlx::query_scalar::<_, String>(&sql);
        for id in chunk {
            query = query.bind(id);
        }
        let with_row: std::collections::HashSet<String> =
            query.fetch_all(&mut conn).await?.into_iter().collect();
        no_row.extend(chunk.iter().filter(|id| !with_row.contains(*id)).cloned());
    }
    for id in no_row {
        let old_enough = newest_time(&dir.join(&id))
            .await
            .and_then(|t| now.duration_since(t).ok())
            .is_some_and(|age| age >= LEFTOVER_MIN_AGE);
        if !old_enough {
            sweep.orphans_kept += 1;
            continue;
        }
        if !keep_going() {
            return Ok(sweep);
        }
        match crate::persistence::ingest_blob::remove_output_blobs(user_id, persona_id, &id).await {
            Ok(()) => sweep.orphans_removed += 1,
            Err(_) => sweep.orphans_failed += 1,
        }
    }

    // Stray runs. started_at is RFC 3339 (providers::utils::now); julianday of a
    // value it can't read is NULL, so such a row is never matched.
    let cutoff = chrono::DateTime::<chrono::Utc>::from(now)
        - chrono::Duration::from_std(LEFTOVER_MIN_AGE).unwrap_or_default();
    let stray: Vec<String> = sqlx::query_scalar(
        "SELECT r.id FROM focus_runs r
         WHERE r.focus_id = ? AND julianday(r.started_at) <= julianday(?)
           AND NOT EXISTS (SELECT 1 FROM outputs o WHERE o.focus_run_id = r.id)",
    )
    .bind(INGEST_PSEUDO_FOCUS_ID)
    .bind(cutoff.to_rfc3339())
    .fetch_all(&mut conn)
    .await?;
    for run_id in stray {
        if !keep_going() {
            break;
        }
        // The same conditions again in the DELETE, so a row an import has just
        // given an output is never removed. Any other table that still
        // references the run makes the foreign key refuse the delete: kept.
        let deleted = sqlx::query(
            "DELETE FROM focus_runs WHERE id = ? AND focus_id = ?
               AND NOT EXISTS (SELECT 1 FROM outputs o WHERE o.focus_run_id = focus_runs.id)",
        )
        .bind(&run_id)
        .bind(INGEST_PSEUDO_FOCUS_ID)
        .execute(&mut conn)
        .await;
        match deleted {
            Ok(r) if r.rows_affected() == 1 => sweep.stray_runs_removed += 1,
            _ => sweep.stray_runs_kept += 1,
        }
    }
    Ok(sweep)
}

#[cfg(test)]
#[path = "ingest_leftover_sweep_tests.rs"]
mod tests;
