// src-tauri/src/persistence/output_store.rs
//
// Output record persistence for outputs.db — per-user, per-persona, SQLCipher encrypted.
// Path: /users/{user_id}/personas/{persona_id}/outputs.db
//
// Responsibility boundary:
//   output_store  — output record persistence + read-only run status for UI polling
//   conductor/lifecycle  — all focus_run state transitions (create, promote, status updates)
//
// get_focus_run_status() is a documented exception to the output-only boundary:
// the UI polling endpoint needs run status without importing lifecycle machinery.
// Revisit when a service layer is introduced in Layer 8+.
//
// delete_output: soft-delete only (items.id=91 part 2, complete 2026-07-26).
// Architecture Section 3.4 deletion sequence:
//   1. Zero content:  UPDATE outputs SET content = '' WHERE id = ?
//   2. FTS5 update:   automatic via outputs_fts_update trigger (outputs_001.sql)
//   3. Mark deleted:  UPDATE outputs SET deleted_at = ?, updated_at = ? WHERE id = ?
// deleted_at (outputs_007.sql, items.id=559) is independent of the four-state
// status column (decisions.id=421) -- deletion is an audit/visibility fact
// layered on top of, not a value within, the lifecycle enum. See
// delete_output_conn's own doc comment for the full reasoning.
//   4. After the commit, remove the document's encrypted blob directory
//      (decisions.id=859). 1 and 3 are one transaction.
// Row is never hard-deleted — audit record preserved permanently.
// deep_purge parameter accepted but not implemented — Some(true) returns
// Err("deep_purge_not_implemented"). See delete_output's own doc comment.
//
// QUERY STYLE: runtime sqlx::query() only — no query!() macros.
// PRAGMA key applied via SqliteConnectOptions (D6-346).
// Caller supplies bare hex; store wraps it in SQLCipher x'...' syntax.

use crate::persistence::savepoint::rollback_to_and_release;
use std::path::PathBuf;

use sqlx::ConnectOptions;
use sqlx::Connection;
use sqlx::Row;
use sqlx::SqliteConnection;
use thiserror::Error;

use crate::conductor::privacy::output_scan::OutputScanResult;
use crate::conductor::privacy::types::{ElementDecision, ElementDecisionKind, RememberChoice};
use crate::persistence::personal_store::RememberScope;

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

/// Canonical sensitivity values — must match sensitivity_levels.yaml and
/// lifecycle output_sensitivity(). Reject anything outside this set at write time.
const VALID_SENSITIVITY: &[&str] = &["general", "personal", "medical", "financial"];

// ---------------------------------------------------------------------------
// OutputRecord
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct OutputRecord {
    pub id: String,
    pub focus_run_id: String,
    /// The owning focus_runs.focus_id -- present on every row via the
    /// NOT NULL REFERENCES focus_runs(id) FK, so this join can never drop a
    /// row. Needed by commands/library.rs to look up focus_settings.
    /// focus_profile for Library visibility enforcement (items.id=230).
    ///
    /// For an ingested row (source='external_ingested') this is the
    /// "system-ingest" pseudo-Focus sentinel (see create_ingest_focus_run),
    /// NOT the real Focus the document was filed under -- callers doing
    /// Focus-profile visibility checks must use `focus_slug` instead for
    /// those rows. See commands/library.rs's is_protected call sites.
    pub focus_id: String,
    pub output_type: String,
    /// NULL for an ingested document stored as opaque bytes (storage_path
    /// holds the real file) -- see items.id=383. Non-NULL for every
    /// qr_generated output (unchanged) and for ingested uploads whose
    /// content was plain-text-decodable (mirrored here for FTS5
    /// searchability).
    pub content: Option<String>,
    pub sensitivity: String,
    pub status: String,
    pub created_at: String,
    pub updated_at: String,
    /// 'qr_generated' (default, existing behavior) | 'external_ingested'
    /// (items.id=383, decisions.id=486).
    pub source: String,
    pub project_entity_id: Option<String>,
    /// The REAL Focus an ingested document was filed under -- see the
    /// `focus_id` doc comment above. NULL for qr_generated rows (the real
    /// Focus is already reachable via focus_id) and for an ingested
    /// document not filed under any specific Focus.
    pub focus_slug: Option<String>,
    /// Path to the current version's encrypted blob on disk
    /// (persistence/ingest_blob.rs). NULL for qr_generated rows.
    pub storage_path: Option<String>,
    pub storage_version: i32,
    pub original_filename: Option<String>,
    /// items.id=416 (decisions.id=767): the real Privacy Guardian
    /// (output_scan::scan_output, ScanIntensity::Full) result, cached at
    /// creation time -- distinct from `sensitivity` above, which is an
    /// earlier, separate in-run classification, left untouched. NULL/false
    /// defaults mean "never scanned" (a row created before this cache
    /// existed, or one that never went through lifecycle.rs::output(), e.g.
    /// an ingested document) -- see pg_scan_completed_at.
    pub pg_scan_blocked: bool,
    pub pg_scan_timed_out: bool,
    /// items.id=809: the scan failed (Privacy Filter error, or no usable
    /// filter in a release build, items.id=613/618) -- see
    /// OutputScanResult::pf_error. Like pg_scan_timed_out, a failed scan is
    /// not a trustworthy cache: callers re-scan it.
    pub pg_scan_pf_error: bool,
    pub pg_scan_plain_language: Option<String>,
    /// JSON array of OutputScanFinding, or NULL if never scanned.
    pub pg_scan_findings_json: Option<String>,
    /// NULL = never scanned (legacy row, or a creation path that doesn't
    /// call scan_output) -- the signal callers use to decide whether
    /// pg_scan_blocked is trustworthy cache or just an unset default. Set
    /// is necessary but not sufficient: a row whose scan failed
    /// (pg_scan_timed_out or pg_scan_pf_error) is also not trustworthy.
    pub pg_scan_completed_at: Option<String>,
    /// One of prime/update/fork/reference/continue_draft (decisions.id=422,
    /// outputs_007.sql). Defaults to 'prime' for qr_generated rows and
    /// 'reference' for external_ingested rows (see save_ingested_output) --
    /// both defaults, not hard restrictions; any of the five values is
    /// assignable regardless of `source` (decisions.id=826).
    pub document_relationship: String,
    /// Set for document_relationship='fork' rows. NULL otherwise.
    pub parent_output_id: Option<String>,
    /// Set on the prior/previously-active record when
    /// update_active_document() supersedes it with a newer one -- points at
    /// the new record's id. NULL until superseded.
    pub superseded_by: Option<String>,
    /// Set by mark_exported() on the finalized->potentially-stale
    /// transition (decisions.id=421/826), cleared by
    /// return_output_from_export() on the way back to finalized. NULL means
    /// never exported (or already returned).
    pub exported_at: Option<String>,
}

// ---------------------------------------------------------------------------
// Error type
// ---------------------------------------------------------------------------

#[derive(Debug, Error)]
pub enum OutputStoreError {
    #[error(transparent)]
    Sqlcipher(#[from] crate::persistence::sqlcipher_guard::SqlcipherUnavailable),
    /// items.id=636: an id that can't be a folder name; nothing was created.
    #[error(transparent)]
    UnsafePath(#[from] crate::persistence::path_segment::UnsafePathSegment),
    /// The account's key epoch changed since this session unlocked
    /// (auth::epoch_guard, items.id=629).
    #[error("{0}")]
    KeyEpoch(#[from] crate::auth::epoch_guard::KeyEpochError),
    /// A database key could not be derived from the data key
    /// (auth::subkeys, items.id=630).
    #[error("{0}")]
    Subkey(#[from] crate::auth::subkeys::SubkeyError),
    #[error("Database error: {0}")]
    Database(#[from] sqlx::Error),
    #[error("Validation error: {0}")]
    Validation(String),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Run not found: {0}")]
    RunNotFound(String),
    #[error("Migration error: {0}")]
    Migration(#[from] crate::persistence::migrations::MigrationError),
}

// ---------------------------------------------------------------------------
// Path helper
// ---------------------------------------------------------------------------

fn get_outputs_db_path(
    user_id: &str,
    persona_id: &str,
) -> Result<PathBuf, crate::persistence::path_segment::UnsafePathSegment> {
    Ok(crate::persistence::path_segment::persona_dir(user_id, persona_id)?.join("outputs.db"))
}

// ---------------------------------------------------------------------------
// DB opener
// ---------------------------------------------------------------------------

/// Open outputs.db with SQLCipher key.
/// Caller supplies bare hex; store wraps it in SQLCipher x'...' syntax.
/// PRAGMA key fires before journal_mode via SqliteConnectOptions (D6-346).
/// busy_timeout=5000ms guards against transient SQLITE_BUSY during concurrent
/// UI polling and Conductor writes.
///
/// key_hex boundary (items.id=268): this fn and every public fn in this file
/// keep taking key_hex: &str -- that hasn't changed, and shouldn't, since
/// these are plain library functions (not #[tauri::command]s) also called
/// directly from this file's own tests and from background tasks. What
/// changed is who calls them: every command-layer caller now derives
/// key_hex from auth::registry::KeyRegistry server-side (see
/// commands/qr_hosted.rs for the reference pattern) instead of accepting it as
/// a bare IPC parameter from the frontend.
// items.id=406: bumped from private to pub(crate) -- the fact-identity
// persistence cascade (conductor/privacy/gate3.rs) needs its own outputs.db
// connection for consent_decisions prior-decision lookups and
// pf_fact_mentions reads/writes, matching personal_store::open_personal_db's
// existing pub(crate) visibility (already cross-imported by 3+ modules).
/// items.id=884: every open re-runs the v1 schema (run_migrations: v1 files always
/// re-run), which is a WRITE inside a deferred transaction. In WAL mode a
/// transaction that read first and then tries to write fails AT ONCE with
/// "database is locked" when another connection committed in between, and the
/// 5 s busy_timeout never applies to that upgrade. A run holding the file and the
/// review host's pulls therefore collided: a pull failed, and in one case a
/// resume was blocked (record_unavailable). The migration applies nothing when it
/// loses that race, so it is simply tried again, a few times, with a short
/// back-off (about 1.5 s in all) and only for that error.
///
/// SCOPE: only `open_outputs_db_retrying`, which the review paths use (the review
/// commands and the step review itself) and the run-start read of a chat's launch
/// answers (persistence::launch_answer_store, items.id=897: a failed read there fails
/// the run start closed). `open_outputs_db` keeps failing at once,
/// because other callers rely on it: the login-time sweeps hold a writer-gate lease
/// for as long as their open takes, and a 1.5 s wait there is a behaviour change
/// (login_returns_before_the_interrupted_run_demote_finishes pins the lease count).
const MIGRATE_BUSY_RETRIES: u32 = 6;
const MIGRATE_BUSY_BASE_DELAY_MS: u64 = 50;
const MIGRATE_BUSY_MAX_DELAY_MS: u64 = 400;

async fn migrate_with_busy_retry<F, Fut>(
    base_delay_ms: u64,
    mut attempt: F,
) -> Result<u32, crate::persistence::migrations::MigrationError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<u32, crate::persistence::migrations::MigrationError>>,
{
    let mut delay = base_delay_ms;
    let mut tries = 0;
    loop {
        match attempt().await {
            Err(e) if e.is_lock_contention() && tries < MIGRATE_BUSY_RETRIES => {
                tries += 1;
                log::debug!("open_outputs_db: migration lost the write lock, retry {tries}");
                tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
                delay = (delay * 2).min(MIGRATE_BUSY_MAX_DELAY_MS);
            }
            other => return other,
        }
    }
}

pub(crate) async fn open_outputs_db(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
) -> Result<SqliteConnection, OutputStoreError> {
    open_outputs_db_with(user_id, persona_id, key_hex, false).await
}

/// `open_outputs_db` that waits out a migration which loses the write lock to
/// another connection (see MIGRATE_BUSY_RETRIES). For callers that open while a run
/// is writing and that must not fail on that race: the outbound review and its
/// commands (items.id=884).
pub(crate) async fn open_outputs_db_retrying(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
) -> Result<SqliteConnection, OutputStoreError> {
    open_outputs_db_with(user_id, persona_id, key_hex, true).await
}

async fn open_outputs_db_with(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    retry_on_lock: bool,
) -> Result<SqliteConnection, OutputStoreError> {
    crate::auth::epoch_guard::ensure_current(user_id).await?;
    let db_path = get_outputs_db_path(user_id, persona_id)?;

    // BUG FOUND + FIXED (items.id=412 live verification pass, same class as
    // items.id=384 slice 7's message_store.rs fix and items.id=389's
    // personal_store.rs fix): this used to be `if !db_path.exists()`, which
    // only ever ran migrations against a brand-new file. Any outputs.db
    // created before outputs_004.sql/outputs_005.sql shipped (source,
    // project_entity_id, focus_slug, storage_path, storage_version,
    // original_filename, plus the Privacy Guardian persistence-cascade
    // columns) stays stuck on whatever version it was created at forever,
    // no matter how many times the app reopens it -- confirmed live
    // (Jason, 2026-09-04) as "no such column: o.source" from
    // output_store::list_outputs against a real pre-existing dev account.
    //
    // Fix: always call migrate_outputs_db, relying on run_migrations' own
    // idempotent/pending-only behavior (schema_version-tracked) rather than
    // a file-existence guess about whether anything is pending.
    if retry_on_lock {
        migrate_with_busy_retry(MIGRATE_BUSY_BASE_DELAY_MS, || {
            crate::persistence::migrations::migrate_outputs_db(user_id, persona_id, key_hex)
        })
        .await?;
    } else {
        crate::persistence::migrations::migrate_outputs_db(user_id, persona_id, key_hex).await?;
    }
    let db_key = crate::auth::subkeys::db_key_hex(
        user_id,
        key_hex,
        crate::auth::subkeys::DbPurpose::Outputs,
        persona_id,
    )?;

    let conn = crate::providers::utils::connect_options_encrypted(&db_path, &db_key)?
        .create_if_missing(false)
        .pragma("busy_timeout", "5000")
        .connect()
        .await?;

    Ok(conn)
}

/// Test-only seed helper: inserts a minimal focus_runs row into the real
/// encrypted outputs.db at the given user/persona/key path (status=complete),
/// so commands::library's tests can seed a save_output()-referenceable
/// focus_run without duplicating this module's schema/path knowledge.
/// Not used by any non-test code path.
#[cfg(test)]
pub(crate) async fn test_seed_focus_run(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    focus_run_id: &str,
    focus_id: &str,
) -> Result<(), OutputStoreError> {
    let mut conn = open_outputs_db(user_id, persona_id, key_hex).await?;
    sqlx::query(
        "INSERT INTO focus_runs (id, focus_id, status, started_at)
         VALUES (?, ?, 'complete', ?)",
    )
    .bind(focus_run_id)
    .bind(focus_id)
    .bind(crate::providers::utils::now())
    .execute(&mut conn)
    .await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Row mapping helper
// ---------------------------------------------------------------------------

fn row_to_output_record(r: &sqlx::sqlite::SqliteRow) -> Result<OutputRecord, sqlx::Error> {
    Ok(OutputRecord {
        id: r.try_get("id")?,
        focus_run_id: r.try_get("focus_run_id")?,
        focus_id: r.try_get("focus_id")?,
        output_type: r.try_get("output_type")?,
        content: r.try_get("content")?,
        sensitivity: r.try_get("sensitivity")?,
        status: r.try_get("status")?,
        created_at: r.try_get("created_at")?,
        updated_at: r.try_get("updated_at")?,
        source: r.try_get("source")?,
        project_entity_id: r.try_get("project_entity_id")?,
        focus_slug: r.try_get("focus_slug")?,
        storage_path: r.try_get("storage_path")?,
        storage_version: r.try_get("storage_version")?,
        original_filename: r.try_get("original_filename")?,
        pg_scan_blocked: r.try_get::<i64, _>("pg_scan_blocked")? != 0,
        pg_scan_timed_out: r.try_get::<i64, _>("pg_scan_timed_out")? != 0,
        pg_scan_pf_error: r.try_get::<i64, _>("pg_scan_pf_error")? != 0,
        pg_scan_plain_language: r.try_get("pg_scan_plain_language")?,
        pg_scan_findings_json: r.try_get("pg_scan_findings_json")?,
        pg_scan_completed_at: r.try_get("pg_scan_completed_at")?,
        document_relationship: r.try_get("document_relationship")?,
        parent_output_id: r.try_get("parent_output_id")?,
        superseded_by: r.try_get("superseded_by")?,
        exported_at: r.try_get("exported_at")?,
    })
}

// ---------------------------------------------------------------------------
// Write
// ---------------------------------------------------------------------------

/// Write a completed output to outputs.db. Returns the output id.
/// FTS5 index updated automatically via schema trigger on insert.
/// sensitivity must be one of: general, personal, medical, financial.
///
/// sensitivity_severity is a GENERATED ALWAYS column in the outputs table —
/// omitted from INSERT; SQLite computes it automatically.
///
/// scan_result (items.id=416, decisions.id=767): the real Privacy Guardian
/// scan (output_scan::scan_output, ScanIntensity::Full) computed by the
/// caller at creation time and persisted alongside. Nothing reads it back to
/// decide anything since copying a document goes through the copy review
/// (items.id=498), and since items.id=1086 no production caller scans at
/// creation: lifecycle.rs::output() and fact_check_apply.rs save_version pass
/// None, which reads back as "never scanned" (pg_scan_completed_at NULL), not as
/// scan_result.blocked == false. The parameter and the pg_scan_* columns stay
/// (dropping columns is a migration, decisions.id=924).
#[allow(clippy::too_many_arguments)] // Explicit architecture boundary; see D6-342/D6-346.
pub async fn save_output(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    focus_run_id: &str,
    output_type: &str,
    content: &str,
    sensitivity: &str,
    output_id: Option<&str>,
    scan_result: Option<&OutputScanResult>,
) -> Result<String, OutputStoreError> {
    save_output_with_metadata(
        user_id,
        persona_id,
        key_hex,
        focus_run_id,
        output_type,
        content,
        sensitivity,
        output_id,
        scan_result,
        &OutputCreationMetadata::default(),
    )
    .await
}

/// items.id=592: facts about how an output was made, written once into
/// outputs.extra_metadata when the row is created (outputs are immutable after
/// creation, so nothing updates them). An empty value writes `{}`, the column's
/// default. Read by the nightly quality pass (items.id=593); an output saved
/// without them has no keys and is skipped there.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OutputCreationMetadata {
    /// items.id=1080: present for a streamed local reply only.
    pub timing: Option<crate::conductor::types::ReplyTiming>,
    /// The model that produced the content (key `producing_model_id`).
    pub producing_model_id: Option<String>,
    /// The hosted provider it was called at (key `producing_provider_id`,
    /// items.id=593); None, and no key, for a local model.
    pub producing_provider_id: Option<String>,
    /// That step's task type (key `producing_task_type`).
    pub producing_task_type: Option<String>,
    /// items.id=1078: the instruction pieces sent with it, names and versions only
    /// (key `instruction_pieces`); empty, and no key, when the step sent none.
    pub instruction_pieces: Vec<crate::conductor::instruction_pieces::PieceRef>,
}

/// The JSON key names, one place (items.id=592).
pub const PRODUCING_MODEL_ID_KEY: &str = "producing_model_id";
pub const PRODUCING_TASK_TYPE_KEY: &str = "producing_task_type";
pub const PRODUCING_PROVIDER_ID_KEY: &str = "producing_provider_id";
pub const INSTRUCTION_PIECES_KEY: &str = "instruction_pieces";

impl OutputCreationMetadata {
    /// The extra_metadata text: a JSON object with only the keys that are set.
    pub fn to_json(&self) -> String {
        let mut map = serde_json::Map::new();
        if let Some(m) = &self.producing_model_id {
            map.insert(PRODUCING_MODEL_ID_KEY.to_owned(), m.clone().into());
        }
        if let Some(t) = &self.producing_task_type {
            map.insert(PRODUCING_TASK_TYPE_KEY.to_owned(), t.clone().into());
        }
        if let Some(p) = &self.producing_provider_id {
            map.insert(PRODUCING_PROVIDER_ID_KEY.to_owned(), p.clone().into());
        }
        if !self.instruction_pieces.is_empty() {
            map.insert(
                INSTRUCTION_PIECES_KEY.to_owned(),
                serde_json::json!(self.instruction_pieces),
            );
        }
        if let Some(t) = &self.timing {
            for (key, value) in [
                ("first_words_ms", t.first_words_ms),
                ("model_first_words_ms", t.model_first_words_ms),
                ("load_ms", t.load_ms),
                ("output_tokens", t.output_tokens.map(u64::from)),
                ("generation_ms", t.generation_ms),
            ] {
                if let Some(v) = value {
                    map.insert(key.to_owned(), v.into());
                }
            }
        }
        serde_json::Value::Object(map).to_string()
    }
}

/// save_output, plus the creation facts written to outputs.extra_metadata
/// (items.id=592).
#[allow(clippy::too_many_arguments)] // save_output's own list plus the metadata.
pub async fn save_output_with_metadata(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    focus_run_id: &str,
    output_type: &str,
    content: &str,
    sensitivity: &str,
    output_id: Option<&str>,
    scan_result: Option<&OutputScanResult>,
    metadata: &OutputCreationMetadata,
) -> Result<String, OutputStoreError> {
    if !VALID_SENSITIVITY.contains(&sensitivity) {
        return Err(OutputStoreError::Validation(format!(
            "Invalid sensitivity '{}'. Must be one of: {}",
            sensitivity,
            VALID_SENSITIVITY.join(", ")
        )));
    }

    let oid = output_id
        .map(|s| s.to_owned())
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let timestamp = crate::providers::utils::now();
    let mut conn = open_outputs_db(user_id, persona_id, key_hex).await?;

    let (
        pg_scan_blocked,
        pg_scan_timed_out,
        pg_scan_pf_error,
        pg_scan_plain_language,
        pg_scan_findings_json,
        pg_scan_completed_at,
    ) = match scan_result {
        Some(r) => (
            r.blocked,
            r.timed_out,
            r.pf_error,
            r.plain_language.clone(),
            Some(
                serde_json::to_string(
                    &r.findings
                        .iter()
                        .map(|f| {
                            serde_json::json!({
                                "start_byte": f.start_byte,
                                "end_byte": f.end_byte,
                                "label": f.label,
                                "score": f.score,
                            })
                        })
                        .collect::<Vec<_>>(),
                )
                .unwrap_or_else(|_| "[]".to_string()),
            ),
            Some(timestamp.clone()),
        ),
        None => (false, false, false, None, None, None),
    };

    sqlx::query(
        "INSERT INTO outputs
         (id, focus_run_id, output_type, content, sensitivity,
          status, created_at, updated_at,
          pg_scan_blocked, pg_scan_timed_out, pg_scan_pf_error,
          pg_scan_plain_language, pg_scan_findings_json, pg_scan_completed_at,
          extra_metadata)
         VALUES (?, ?, ?, ?, ?, 'draft', ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&oid)
    .bind(focus_run_id)
    .bind(output_type)
    .bind(content)
    .bind(sensitivity)
    .bind(&timestamp)
    .bind(&timestamp)
    .bind(pg_scan_blocked)
    .bind(pg_scan_timed_out)
    .bind(pg_scan_pf_error)
    .bind(pg_scan_plain_language)
    .bind(pg_scan_findings_json)
    .bind(pg_scan_completed_at)
    .bind(metadata.to_json())
    .execute(&mut conn)
    .await?;

    Ok(oid)
}

// ---------------------------------------------------------------------------
// Read
// ---------------------------------------------------------------------------

/// Fetch a single output by id.
/// Returns None if not found or deleted.
pub async fn get_output(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    output_id: &str,
) -> Result<Option<OutputRecord>, OutputStoreError> {
    let mut conn = open_outputs_db(user_id, persona_id, key_hex).await?;

    let row = sqlx::query(
        "SELECT o.id, o.focus_run_id, r.focus_id, o.output_type, o.content,
                o.sensitivity, o.status, o.created_at, o.updated_at,
                o.source, o.project_entity_id, o.focus_slug, o.storage_path,
                o.storage_version, o.original_filename,
                o.pg_scan_blocked, o.pg_scan_timed_out, o.pg_scan_pf_error,
                o.pg_scan_plain_language, o.pg_scan_findings_json,
                o.pg_scan_completed_at,
                o.document_relationship, o.parent_output_id, o.superseded_by,
                o.exported_at
         FROM outputs o
         JOIN focus_runs r ON r.id = o.focus_run_id
         WHERE o.id = ? AND o.deleted_at IS NULL",
    )
    .bind(output_id)
    .fetch_optional(&mut conn)
    .await?;

    match row {
        None => Ok(None),
        Some(r) => Ok(Some(
            row_to_output_record(&r).map_err(OutputStoreError::Database)?,
        )),
    }
}

/// Fetch the most recent non-deleted output for a focus run.
/// Returns None if no such output exists.
/// Used by UI output display endpoint.
pub async fn get_output_for_run(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    focus_run_id: &str,
) -> Result<Option<OutputRecord>, OutputStoreError> {
    let mut conn = open_outputs_db(user_id, persona_id, key_hex).await?;

    let row = sqlx::query(
        "SELECT o.id, o.focus_run_id, r.focus_id, o.output_type, o.content,
                o.sensitivity, o.status, o.created_at, o.updated_at,
                o.source, o.project_entity_id, o.focus_slug, o.storage_path,
                o.storage_version, o.original_filename,
                o.pg_scan_blocked, o.pg_scan_timed_out, o.pg_scan_pf_error,
                o.pg_scan_plain_language, o.pg_scan_findings_json,
                o.pg_scan_completed_at,
                o.document_relationship, o.parent_output_id, o.superseded_by,
                o.exported_at
         FROM outputs o
         JOIN focus_runs r ON r.id = o.focus_run_id
         WHERE o.focus_run_id = ? AND o.deleted_at IS NULL
         ORDER BY o.created_at DESC
         LIMIT 1",
    )
    .bind(focus_run_id)
    .fetch_optional(&mut conn)
    .await?;

    match row {
        None => Ok(None),
        Some(r) => Ok(Some(
            row_to_output_record(&r).map_err(OutputStoreError::Database)?,
        )),
    }
}

/// The Focus of run `run_id` (items.id=902). None when no such run is stored.
pub async fn focus_of_run(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    run_id: &str,
) -> Result<Option<String>, OutputStoreError> {
    let mut conn = open_outputs_db(user_id, persona_id, key_hex).await?;
    Ok(
        sqlx::query_scalar("SELECT focus_id FROM focus_runs WHERE id = ?")
            .bind(run_id)
            .fetch_optional(&mut conn)
            .await?,
    )
}

/// The Focus of the first stored run of chat `context_key` (items.id=902): the
/// chat's own, while it has no `chats` row yet. None when no run is stored.
pub async fn focus_of_first_run(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    context_key: &str,
) -> Result<Option<String>, OutputStoreError> {
    let mut conn = open_outputs_db(user_id, persona_id, key_hex).await?;
    Ok(sqlx::query_scalar(
        "SELECT focus_id FROM focus_runs WHERE context_key = ?
         ORDER BY started_at, rowid LIMIT 1",
    )
    .bind(context_key)
    .fetch_optional(&mut conn)
    .await?)
}

/// The model and provider that wrote a run's newest output (items.id=939): the
/// `producing_*` keys of extra_metadata. None when the run has no output.
pub async fn get_producer_for_run(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    focus_run_id: &str,
) -> Result<Option<(Option<String>, Option<String>)>, OutputStoreError> {
    let mut conn = open_outputs_db(user_id, persona_id, key_hex).await?;
    let row = sqlx::query(
        "SELECT json_extract(extra_metadata, '$.producing_model_id') AS model_id,
                json_extract(extra_metadata, '$.producing_provider_id') AS provider_id
         FROM outputs WHERE focus_run_id = ? AND deleted_at IS NULL
         ORDER BY created_at DESC LIMIT 1",
    )
    .bind(focus_run_id)
    .fetch_optional(&mut conn)
    .await?;
    match row {
        None => Ok(None),
        Some(r) => Ok(Some((r.try_get("model_id")?, r.try_get("provider_id")?))),
    }
}

/// Fetch the current status of a focus run.
/// Returns status string or None if focus_run_id not found.
/// Used by UI polling endpoint.
///
/// Note: reads focus_runs, which is lifecycle state. This is a documented
/// exception — the UI polling endpoint needs run status without importing
/// lifecycle machinery. Revisit when a service layer is introduced in Layer 8+.
///
/// PERFORMANCE NOTE: Connection-per-call (Phase 1) causes SQLCipher key
/// derivation on every poll. Target for shared connection in Layer 8+
/// persistence performance pass.
pub async fn get_focus_run_status(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    focus_run_id: &str,
) -> Result<Option<String>, OutputStoreError> {
    let mut conn = open_outputs_db(user_id, persona_id, key_hex).await?;

    let row = sqlx::query("SELECT status FROM focus_runs WHERE id = ?")
        .bind(focus_run_id)
        .fetch_optional(&mut conn)
        .await?;

    match row {
        None => Ok(None),
        Some(r) => Ok(Some(
            r.try_get("status").map_err(OutputStoreError::Database)?,
        )),
    }
}

/// items.id=496: focus_run_id values whose live (non-discarded)
/// focus_run_steps row has a scheduled_for timestamp at or before `now` and
/// whose parent run is still parked at 'awaiting_schedule' --
/// conductor::scheduled_sweep's read side. Read-only, same "run status for
/// UI polling" carve-out get_focus_run_status above already documents for
/// this module living outside lifecycle.rs's own state-transition
/// boundary; the sweep itself calls back into lifecycle.rs
/// (rehydrate_focus_run + resume_execution) to actually act on what this
/// returns, same as every other resume_run caller.
pub async fn list_due_scheduled_focus_runs(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    now: &str,
) -> Result<Vec<String>, OutputStoreError> {
    let mut conn = open_outputs_db(user_id, persona_id, key_hex).await?;

    let rows = sqlx::query(
        "SELECT DISTINCT frs.focus_run_id
         FROM focus_run_steps frs
         JOIN focus_runs fr ON fr.id = frs.focus_run_id
         WHERE frs.scheduled_for IS NOT NULL
           AND frs.scheduled_for <= ?
           AND frs.status != 'discarded'
           AND fr.status = 'awaiting_schedule'",
    )
    .bind(now)
    .fetch_all(&mut conn)
    .await?;

    rows.iter()
        .map(|r| r.try_get::<String, _>("focus_run_id"))
        .collect::<Result<Vec<_>, _>>()
        .map_err(OutputStoreError::Database)
}

// ---------------------------------------------------------------------------
// Last-used (items.id=237)
// ---------------------------------------------------------------------------

/// Best-effort last-used timestamp for a single Focus (MAX(started_at) over
/// its focus_runs). Returns None on ANY failure -- missing outputs.db (a
/// persona that has never run this Focus, or ever been unlocked this
/// session), bad/empty key_hex, or a genuine query error -- because this is
/// a display value for commands::persona::get_focus_settings/
/// update_focus_settings, not something that should ever break the rest of
/// a Focus's settings from being returned.
///
/// Only logs (warn) when outputs.db exists on disk but still failed to open
/// or query -- a persona whose outputs.db was never created is the common,
/// expected case (empty key_hex pre-Layer-8, or a brand-new Focus) and is
/// not worth a log line every call.
pub async fn get_focus_last_used(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    focus_id: &str,
) -> Option<String> {
    if key_hex.is_empty() || !get_outputs_db_path(user_id, persona_id).is_ok_and(|p| p.exists()) {
        return None;
    }

    let mut conn = match open_outputs_db(user_id, persona_id, key_hex).await {
        Ok(c) => c,
        Err(e) => {
            log::warn!(
                "get_focus_last_used: could not open outputs.db for \
                 persona='{persona_id}' focus='{focus_id}': {e}"
            );
            return None;
        }
    };

    match sqlx::query("SELECT MAX(started_at) AS last_used FROM focus_runs WHERE focus_id = ?")
        .bind(focus_id)
        .fetch_one(&mut conn)
        .await
        .and_then(|r| r.try_get::<Option<String>, _>("last_used"))
    {
        Ok(v) => v,
        Err(e) => {
            log::warn!(
                "get_focus_last_used: query failed for persona='{persona_id}' \
                 focus='{focus_id}': {e}"
            );
            None
        }
    }
}

/// Batched form of get_focus_last_used for a whole persona's Focus list
/// (commands::persona::list_focuses) -- one connection covering every
/// focus_id via GROUP BY, instead of one connection per Focus. Same
/// best-effort/no-error-propagation contract: returns an empty map on any
/// failure rather than an error.
pub async fn get_last_used_map(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
) -> std::collections::HashMap<String, String> {
    if key_hex.is_empty() || !get_outputs_db_path(user_id, persona_id).is_ok_and(|p| p.exists()) {
        return std::collections::HashMap::new();
    }

    let mut conn = match open_outputs_db(user_id, persona_id, key_hex).await {
        Ok(c) => c,
        Err(e) => {
            log::warn!(
                "get_last_used_map: could not open outputs.db for persona='{persona_id}': {e}"
            );
            return std::collections::HashMap::new();
        }
    };

    let rows = match sqlx::query(
        "SELECT focus_id, MAX(started_at) AS last_used FROM focus_runs GROUP BY focus_id",
    )
    .fetch_all(&mut conn)
    .await
    {
        Ok(rows) => rows,
        Err(e) => {
            log::warn!("get_last_used_map: query failed for persona='{persona_id}': {e}");
            return std::collections::HashMap::new();
        }
    };

    let mut map = std::collections::HashMap::with_capacity(rows.len());
    for r in rows {
        let focus_id: String = match r.try_get("focus_id") {
            Ok(v) => v,
            Err(_) => continue,
        };
        let last_used: Option<String> = match r.try_get("last_used") {
            Ok(v) => v,
            Err(_) => continue,
        };
        if let Some(last_used) = last_used {
            map.insert(focus_id, last_used);
        }
    }
    map
}

// ---------------------------------------------------------------------------
// List
// ---------------------------------------------------------------------------

/// List library-visible outputs, optionally filtered by focus_id, topic_id,
/// and/or output_type. Joins through focus_runs for focus_id/topic_id since
/// those columns live there, not on outputs itself.
///
/// Excludes soft-deleted rows (deleted_at IS NOT NULL) and archived rows
/// (status = 'archived') -- decisions.id=421 defines archived as "excluded
/// from default library views," and this function is that default view.
///
/// Ordered most-recent-first (outputs.created_at DESC) — the Library's
/// natural browse order.
///
/// Does NOT enforce Focus profile visibility rules (Open/Organized/
/// Protected) — that's a separate field (focus_settings.focus_profile, a
/// shared.db lookup, not something this outputs.db query can join against)
/// and is enforced by the caller. See commands::library::list_outputs
/// (items.id=230), which applies it on top of this function's results.
///
/// `source`: None = no filter (matches focus_id/topic_id/output_type's own
/// convention). The "default to Library view only" business rule --
/// defaulting to source='qr_generated' when the frontend passes nothing --
/// is deliberately NOT this function's job; it lives in
/// commands::library::list_outputs (items.id=383), same layering as the
/// focus_profile visibility check above.
pub async fn list_outputs(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    focus_id: Option<&str>,
    topic_id: Option<&str>,
    output_type: Option<&str>,
    source: Option<&str>,
) -> Result<Vec<OutputRecord>, OutputStoreError> {
    let mut conn = open_outputs_db(user_id, persona_id, key_hex).await?;

    let mut qb = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
        "SELECT o.id, o.focus_run_id, r.focus_id, o.output_type, o.content,
                o.sensitivity, o.status, o.created_at, o.updated_at,
                o.source, o.project_entity_id, o.focus_slug, o.storage_path,
                o.storage_version, o.original_filename,
                o.pg_scan_blocked, o.pg_scan_timed_out, o.pg_scan_pf_error,
                o.pg_scan_plain_language, o.pg_scan_findings_json,
                o.pg_scan_completed_at,
                o.document_relationship, o.parent_output_id, o.superseded_by,
                o.exported_at
         FROM outputs o
         JOIN focus_runs r ON r.id = o.focus_run_id
         WHERE o.deleted_at IS NULL AND o.status != 'archived'",
    );
    if let Some(fid) = focus_id {
        qb.push(" AND r.focus_id = ");
        qb.push_bind(fid);
    }
    if let Some(tid) = topic_id {
        qb.push(" AND r.topic_id = ");
        qb.push_bind(tid);
    }
    if let Some(otype) = output_type {
        qb.push(" AND o.output_type = ");
        qb.push_bind(otype);
    }
    if let Some(src) = source {
        qb.push(" AND o.source = ");
        qb.push_bind(src);
    }
    qb.push(" ORDER BY o.created_at DESC");

    let rows = qb.build().fetch_all(&mut conn).await?;

    let mut out = Vec::with_capacity(rows.len());
    for r in &rows {
        out.push(row_to_output_record(r).map_err(OutputStoreError::Database)?);
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Lineage (items.id=572)
// ---------------------------------------------------------------------------

/// Forward set of `output_id` -- every row that names it as predecessor.
/// Two cases collapse into one query:
///   - fork children: rows whose `parent_output_id` = `output_id` (genuinely
///     one-to-many -- a resume forked into "Job A" and "Job B" both point
///     back to the original, per DOCUMENTROW_LINEAGE_DESIGN_20260924.md).
///   - update successor: `output_id`'s own `superseded_by`, if set -- already
///     the forward pointer, stored directly on this row (update_active_document
///     sets it on the *previous* row, pointing at the new one). Folded into
///     the same result so callers get one unified answer regardless of
///     relationship type, rather than special-casing update vs fork.
///
/// Uses `idx_outputs_parent` (outputs_007.sql) for the first branch; the
/// second is an indexed primary-key point lookup.
pub async fn list_forward_links(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    output_id: &str,
) -> Result<Vec<OutputRecord>, OutputStoreError> {
    let mut conn = open_outputs_db(user_id, persona_id, key_hex).await?;

    let rows = sqlx::query(
        "SELECT o.id, o.focus_run_id, r.focus_id, o.output_type, o.content,
                o.sensitivity, o.status, o.created_at, o.updated_at,
                o.source, o.project_entity_id, o.focus_slug, o.storage_path,
                o.storage_version, o.original_filename,
                o.pg_scan_blocked, o.pg_scan_timed_out, o.pg_scan_pf_error,
                o.pg_scan_plain_language, o.pg_scan_findings_json,
                o.pg_scan_completed_at,
                o.document_relationship, o.parent_output_id, o.superseded_by,
                o.exported_at
         FROM outputs o
         JOIN focus_runs r ON r.id = o.focus_run_id
         WHERE o.deleted_at IS NULL
           AND (
             o.parent_output_id = ?
             OR o.id = (SELECT superseded_by FROM outputs
                        WHERE id = ? AND deleted_at IS NULL)
           )
         ORDER BY o.created_at",
    )
    .bind(output_id)
    .bind(output_id)
    .fetch_all(&mut conn)
    .await?;

    let mut out = Vec::with_capacity(rows.len());
    for r in &rows {
        out.push(row_to_output_record(r).map_err(OutputStoreError::Database)?);
    }
    Ok(out)
}

/// Backward link for an `update`-type row -- the row (if any) whose
/// `superseded_by` points at `output_id`. Necessary because `update`
/// deliberately leaves `parent_output_id` untouched on the new row (see
/// update_active_document above -- that field belongs to fork, not update):
/// an `update`-type row carries no column of its own recording what it
/// superseded, only the *old* row's `superseded_by` records the link,
/// pointing forward. `LIMIT 1` makes the at-most-one-predecessor assumption
/// explicit rather than implicit -- update_active_document's current
/// single-caller contract never points two rows' `superseded_by` at the
/// same target, but nothing at the schema level forbids it.
pub async fn find_predecessor(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    output_id: &str,
) -> Result<Option<OutputRecord>, OutputStoreError> {
    let mut conn = open_outputs_db(user_id, persona_id, key_hex).await?;

    let row = sqlx::query(
        "SELECT o.id, o.focus_run_id, r.focus_id, o.output_type, o.content,
                o.sensitivity, o.status, o.created_at, o.updated_at,
                o.source, o.project_entity_id, o.focus_slug, o.storage_path,
                o.storage_version, o.original_filename,
                o.pg_scan_blocked, o.pg_scan_timed_out, o.pg_scan_pf_error,
                o.pg_scan_plain_language, o.pg_scan_findings_json,
                o.pg_scan_completed_at,
                o.document_relationship, o.parent_output_id, o.superseded_by,
                o.exported_at
         FROM outputs o
         JOIN focus_runs r ON r.id = o.focus_run_id
         WHERE o.deleted_at IS NULL AND o.superseded_by = ?
         LIMIT 1",
    )
    .bind(output_id)
    .fetch_optional(&mut conn)
    .await?;

    match row {
        None => Ok(None),
        Some(r) => Ok(Some(
            row_to_output_record(&r).map_err(OutputStoreError::Database)?,
        )),
    }
}

// ---------------------------------------------------------------------------
// Delete
// ---------------------------------------------------------------------------

/// Delete-sequence core, operating on an already-open connection.
/// Testable directly against an in-memory SQLite connection (see tests
/// module) without requiring a real SQLCipher-encrypted outputs.db file.
///
/// Deletion sequence (architecture Section 3.4):
///   1. Zero content:  UPDATE outputs SET content = '' WHERE id = ?
///   2. FTS5 update:   automatic — outputs_fts_update trigger (outputs_001.sql)
///      fires on this UPDATE and removes the old content from the FTS5 index
///      as part of the same statement. No separate step is issued here.
///   3. Mark deleted:  UPDATE outputs SET deleted_at = ?, updated_at = ?
///      WHERE id = ?
///
/// deleted_at (outputs_007.sql) is independent of status -- deletion is an
/// audit/visibility fact layered on top of the four-state document lifecycle
/// (decisions.id=421), not a lifecycle state itself, so this no longer
/// mutates status. The row's status at time of delete is left exactly as it
/// was.
///
/// 1 and 3 run in one transaction: both commit or neither does
/// (items.id=643). Returns whether a row with this id exists, which is what
/// permits delete_output to remove files for it.
///
/// Row is never hard-deleted — audit record preserved permanently. Both
/// UPDATEs are unconditional on id match; deleting an already-deleted or
/// nonexistent id is a no-op (0 rows affected), not an error — matches the
/// idempotent-delete convention used elsewhere in this file (e.g.
/// cancel_focus_run's no-op-on-terminal-state pattern).
async fn delete_output_conn(
    conn: &mut SqliteConnection,
    output_id: &str,
) -> Result<bool, OutputStoreError> {
    let timestamp = crate::providers::utils::now();
    // Dropped without commit on any error below, which rolls back.
    let mut tx = conn.begin().await?;

    sqlx::query("UPDATE outputs SET content = '' WHERE id = ?")
        .bind(output_id)
        .execute(&mut *tx)
        .await?;

    let marked = sqlx::query("UPDATE outputs SET deleted_at = ?, updated_at = ? WHERE id = ?")
        .bind(&timestamp)
        .bind(&timestamp)
        .bind(output_id)
        .execute(&mut *tx)
        .await?
        .rows_affected();

    tx.commit().await?;
    Ok(marked > 0)
}

/// Delete an output (items.id=91, part 2).
///
/// Delete is the irreversible stage (decisions.id=859): once the row change has
/// committed, the document's whole blob directory (every version) is removed.
/// A removal that fails is logged and does not fail the delete; deleting the
/// same id again retries it. Files are removed only for an id that has a row:
/// `output_id` comes from the caller and is joined into a path, so an empty or
/// made-up id must never reach the removal.
///
/// deep_purge: accepted for Tauri command-contract stability but NOT
/// implemented. Passing Some(true) returns Err("deep_purge_not_implemented")
/// rather than silently ignoring the flag or guessing at behavior. Deep
/// purge has no specification for outputs — the nearest analog,
/// decisions.id=242 ("Deep purge option at Plan deletion"), covers a
/// different object type (Plan → Domain Context provenance cleanup via an
/// interactive review flow) and does not transfer to a delete-call boolean
/// here. This is deliberately out of scope for R1, consistent with this
/// module's "row is never hard-deleted" architecture — a true purge would
/// mean actually removing the row, which the schema and this function do
/// not do. None or Some(false) proceed with the standard soft-delete
/// sequence below.
pub async fn delete_output(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    output_id: &str,
    deep_purge: Option<bool>,
) -> Result<(), OutputStoreError> {
    if deep_purge == Some(true) {
        return Err(OutputStoreError::Validation(
            "deep_purge_not_implemented".to_string(),
        ));
    }

    let mut conn = open_outputs_db(user_id, persona_id, key_hex).await?;
    if delete_output_conn(&mut conn, output_id).await?
        && crate::persistence::ingest_blob::remove_output_blobs(user_id, persona_id, output_id)
            .await
            .is_err()
    {
        log::warn!("output_store: a deleted document's stored files were not removed");
    }
    Ok(())
}

/// What one persona's sweep of deleted documents' files did (items.id=1015).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct BlobSweep {
    /// Directories of deleted documents removed.
    pub removed: u64,
    /// Directories of deleted documents whose removal failed.
    pub failed: u64,
    /// Entries kept because nothing shows they belong to a deleted document: no
    /// row, a name that is not an output id, or not a directory.
    pub left_alone: u64,
}

/// Remove the stored files of this persona's deleted documents (items.id=1015,
/// decisions.id=859): those deleted before delete removed files, and those whose
/// removal failed or was cut off.
///
/// A directory is removed only if a row with its id EXISTS and has deleted_at
/// set. Nothing clears deleted_at, so the answer cannot go stale; a restore of a
/// deleted document would have to change this. A save in progress has files and
/// no row yet, so it is left alone. Only a real directory (a symlink is not
/// followed) named as a canonical UUID is considered. An Err means nothing was
/// removed. `keep_going` is asked before every removal.
pub async fn sweep_deleted_blobs(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    keep_going: impl Fn() -> bool,
) -> Result<BlobSweep, OutputStoreError> {
    let io = |e: std::io::Error| OutputStoreError::Validation(e.to_string());
    let mut sweep = BlobSweep::default();
    let dir = crate::persistence::ingest_blob::ingested_documents_dir(user_id, persona_id)?;
    let mut entries = match tokio::fs::read_dir(&dir).await {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(sweep),
        Err(e) => return Err(io(e)),
    };
    let mut ids = Vec::new();
    while let Some(entry) = entries.next_entry().await.map_err(io)? {
        let is_dir = entry.file_type().await.map_err(io)?.is_dir();
        match entry.file_name().into_string() {
            Ok(name)
                if is_dir && uuid::Uuid::parse_str(&name).is_ok_and(|u| u.to_string() == name) =>
            {
                ids.push(name)
            }
            _ => sweep.left_alone += 1,
        }
    }
    if ids.is_empty() {
        return Ok(sweep);
    }

    let mut conn = open_outputs_db(user_id, persona_id, key_hex).await?;
    let mut deleted = Vec::new();
    for chunk in ids.chunks(500) {
        let placeholders = vec!["?"; chunk.len()].join(", ");
        let sql =
            format!("SELECT id, deleted_at IS NOT NULL FROM outputs WHERE id IN ({placeholders})");
        let mut query = sqlx::query_as::<_, (String, bool)>(&sql);
        for id in chunk {
            query = query.bind(id);
        }
        let rows = query.fetch_all(&mut conn).await?;
        sweep.left_alone += (chunk.len() - rows.len()) as u64;
        deleted.extend(
            rows.into_iter()
                .filter_map(|(id, is_deleted)| is_deleted.then_some(id)),
        );
    }

    for id in deleted {
        if !keep_going() {
            break;
        }
        match crate::persistence::ingest_blob::remove_output_blobs(user_id, persona_id, &id).await {
            Ok(()) => sweep.removed += 1,
            Err(_) => sweep.failed += 1,
        }
    }
    Ok(sweep)
}

// ---------------------------------------------------------------------------
// Consent decisions (D6-352)
// ---------------------------------------------------------------------------

/// items.id=901 stage 7: remove the run's park reason when the run moves on. BEST EFFORT: a
/// failing clear never fails the cancel or the status write it rides on (the run's own state
/// is the truth, the park a hint for a screen). One fixed log line, no parameter.
async fn clear_park_best_effort(conn: &mut SqliteConnection, run_id: &str) {
    if crate::persistence::run_park_store::clear_park(conn, run_id)
        .await
        .is_err()
    {
        log::warn!("output_store: the run's park reason was not cleared");
    }
}

/// Mark a focus run as cancelled and delete its snapshots (decisions.id=865:
/// cancelled purges at once).
/// No-op if the run is already in a terminal state (complete/cancelled/failed).
/// Returns RunNotFound if run_id does not exist in this outputs.db.
pub async fn cancel_focus_run(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    run_id: &str,
) -> Result<(), OutputStoreError> {
    let mut conn = open_outputs_db(user_id, persona_id, key_hex).await?;
    // items.id=1030 DB1-5: the status change, the snapshot purge, the park clear
    // and the step-review supersede are one write transaction, so a failure
    // part-way leaves the run as it was instead of cancelled with snapshots or a
    // pending review left behind (decisions.id=865).
    crate::persistence::session_store::begin_write(&mut conn).await?;
    let result = cancel_focus_run_in_tx(&mut conn, run_id).await;
    crate::persistence::session_store::finish_write(&mut conn, result).await
}

async fn cancel_focus_run_in_tx(
    conn: &mut SqliteConnection,
    run_id: &str,
) -> Result<(), OutputStoreError> {
    // Check whether the run exists at all.
    let exists: bool = sqlx::query("SELECT 1 FROM focus_runs WHERE id = ? LIMIT 1")
        .bind(run_id)
        .fetch_optional(&mut *conn)
        .await?
        .is_some();

    if !exists {
        return Err(OutputStoreError::RunNotFound(run_id.to_string()));
    }

    // Update only if not already terminal — no-op on complete/cancelled/failed.
    // items.id=894 B0: a cancelled run can no longer resume, so it keeps no copy
    // of its input (USER_INPUT_CLEARED_STATUSES).
    let changed = sqlx::query(
        "UPDATE focus_runs SET status = 'cancelled', user_input = NULL, external_input = NULL
         WHERE id = ? AND status NOT IN ('complete','cancelled','failed')",
    )
    .bind(run_id)
    .execute(&mut *conn)
    .await?
    .rows_affected();

    // items.id=816 (decisions.id=865): a cancelled run keeps no snapshot. A
    // live run's own cleanup purges them too; a run parked in awaiting_user or
    // awaiting_schedule has no run to do it. Only when this call changed the
    // row, so a repeat or a finished run touches nothing.
    if changed > 0 {
        sqlx::query("DELETE FROM focus_run_snapshots WHERE focus_run_id = ?")
            .bind(run_id)
            .execute(&mut *conn)
            .await?;
        // items.id=901 stage 7: a cancelled run is not parked any more.
        clear_park_best_effort(conn, run_id).await;
        // items.id=884: a cancelled run is not waiting for an answer, so a step
        // review it was parked on is superseded (decisions.id=943 point 4).
        crate::persistence::step_review_store::supersede_pending_for_run(conn, run_id)
            .await
            .map_err(|e| match e {
                crate::persistence::step_review_store::StepReviewStoreError::Database(d) => {
                    OutputStoreError::from(d)
                }
                other => OutputStoreError::Validation(other.to_string()),
            })?;
    }

    Ok(())
}

/// What `expire_parked_run` did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExpireOutcome {
    /// The run was cancelled and its snapshots, input and park reason removed.
    Expired,
    /// The run's latest snapshot has not expired (or, with no snapshot, the run
    /// has not outlived its retention).
    NotExpired,
    /// The run is no longer in a parked status (it resumed, finished, or does
    /// not exist), so nothing was changed.
    NotParked,
}

/// items.id=681: the guarded cancel of a PARKED run, INSIDE a write transaction
/// the caller holds. Shared by the expiry sweep and the stale-resume helper:
///   UPDATE focus_runs SET status='cancelled', user_input and external_input NULL,
///   the reason in notes WHERE id=? AND status IN (the parked set);
/// only if exactly ONE row changed are the run's snapshots, its park reason and a
/// pending step review removed. Returns whether it cancelled. A run that is not
/// parked any more (it resumed, or finished) is left alone. This is a fourth site
/// that clears focus_runs.user_input, beside the three writers: the purge
/// items.id=894 named, because this cancel does not go through them.
pub(crate) async fn cancel_parked_in_tx(
    conn: &mut SqliteConnection,
    run_id: &str,
    reason: &str,
) -> Result<bool, OutputStoreError> {
    let sql = format!(
        "UPDATE focus_runs SET status = 'cancelled', user_input = NULL, external_input = NULL,
         notes = CASE WHEN json_valid(notes) THEN json_set(notes, '$.cancel_reason', ?)
                      ELSE json_object('cancel_reason', ?) END
         WHERE id = ? AND status IN ({})",
        crate::conductor::run_retention::parked_status_list_sql()
    );
    let changed = sqlx::query(&sql)
        .bind(reason)
        .bind(reason)
        .bind(run_id)
        .execute(&mut *conn)
        .await?
        .rows_affected();
    if changed != 1 {
        return Ok(false);
    }
    sqlx::query("DELETE FROM focus_run_snapshots WHERE focus_run_id = ?")
        .bind(run_id)
        .execute(&mut *conn)
        .await?;
    clear_park_best_effort(conn, run_id).await;
    crate::persistence::step_review_store::supersede_pending_for_run(conn, run_id)
        .await
        .map_err(|e| match e {
            crate::persistence::step_review_store::StepReviewStoreError::Database(d) => {
                OutputStoreError::from(d)
            }
            other => OutputStoreError::Validation(other.to_string()),
        })?;
    Ok(true)
}

/// items.id=888 (F7): the guarded claim of a run that is not live, ONE statement (so
/// atomic: SQLite holds the write lock for the whole UPDATE, subquery included):
///   UPDATE focus_runs SET status = `to_status`
///    WHERE id = ? AND status = `expected_status` AND status IN (`allowed`)
///      AND the id of the run's latest snapshot (created_at DESC, rowid DESC, '' when
///          there is none) = `expected_snapshot` ('' for None).
/// Returns whether exactly one row changed. `expected_status` and `expected_snapshot`
/// are what the caller's rehydrate read, so a second resume of the same run, a resume
/// of a run that re-parked with a new checkpoint meanwhile, and a resume of a live or
/// finished run all lose. It changes the status and nothing else: no input, no
/// snapshot, no park, no review. A loser has written nothing.
pub async fn claim_run(
    conn: &mut SqliteConnection,
    run_id: &str,
    to_status: &str,
    expected_status: &str,
    allowed: &[&str],
    expected_snapshot: Option<&str>,
) -> Result<bool, OutputStoreError> {
    if allowed.is_empty() {
        return Ok(false);
    }
    let placeholders = vec!["?"; allowed.len()].join(", ");
    let sql = format!(
        "UPDATE focus_runs SET status = ?
         WHERE id = ? AND status = ? AND status IN ({placeholders})
           AND COALESCE((SELECT s.id FROM focus_run_snapshots s
                         WHERE s.focus_run_id = focus_runs.id
                         ORDER BY s.created_at DESC, s.rowid DESC LIMIT 1), '') = ?"
    );
    let mut q = sqlx::query(&sql)
        .bind(to_status)
        .bind(run_id)
        .bind(expected_status);
    for status in allowed {
        q = q.bind(*status);
    }
    let changed = q
        .bind(expected_snapshot.unwrap_or(""))
        .execute(&mut *conn)
        .await?
        .rows_affected();
    Ok(changed == 1)
}

/// items.id=1056 (Jason 2026-12-19): how many 'discarded' focus_run_steps attempts
/// of one step (focus_run_id, action_id) are kept. A compiled constant, not a
/// setting. Only reenter_step creates discarded rows, one per re-entry, so without
/// this cap they grow with every revisit (outputs_009.sql RETENTION).
pub const DISCARDED_STEP_ATTEMPTS_KEPT: i64 = 10;

/// items.id=1056: delete one step's discarded attempts older than its newest
/// DISCARDED_STEP_ATTEMPTS_KEPT discarded ones. The subquery finds the attempt of
/// the Nth newest discarded row (NULL when there are N or fewer, so nothing is
/// deleted); both halves are range scans of idx_focus_run_steps_retention. Only
/// rows with status 'discarded' match, so the live row is never deleted, and the
/// highest attempt of the step is never deleted either (it is the live row or one
/// of the N newest), so MAX(attempt)+1 never hands out a number again. Binds:
/// run, action, run, action, N - 1.
pub(crate) const TRIM_DISCARDED_STEP_ATTEMPTS_SQL: &str = "DELETE FROM focus_run_steps
     WHERE focus_run_id = ? AND action_id = ? AND status = 'discarded'
       AND attempt < (SELECT attempt FROM focus_run_steps
                      WHERE focus_run_id = ? AND action_id = ? AND status = 'discarded'
                      ORDER BY attempt DESC LIMIT 1 OFFSET ?)";

/// items.id=1056: run TRIM_DISCARDED_STEP_ATTEMPTS_SQL for one step on `conn`.
/// reenter_step calls it inside its BEGIN IMMEDIATE transaction, after the insert.
/// Returns the number of rows deleted.
pub async fn trim_discarded_step_attempts(
    conn: &mut SqliteConnection,
    focus_run_id: &str,
    action_id: &str,
) -> Result<u64, sqlx::Error> {
    let deleted = sqlx::query(TRIM_DISCARDED_STEP_ATTEMPTS_SQL)
        .bind(focus_run_id)
        .bind(action_id)
        .bind(focus_run_id)
        .bind(action_id)
        .bind(DISCARDED_STEP_ATTEMPTS_KEPT - 1)
        .execute(&mut *conn)
        .await?
        .rows_affected();
    Ok(deleted)
}

/// items.id=681 stage 3: cancel one run with `reason` if it is still parked, in its
/// own BEGIN IMMEDIATE transaction. Used when a resume found the run stale
/// (conductor::resume_staleness). Returns whether it cancelled.
pub async fn cancel_parked_run(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    run_id: &str,
    reason: &str,
) -> Result<bool, OutputStoreError> {
    let mut conn = open_outputs_db(user_id, persona_id, key_hex).await?;
    crate::persistence::session_store::begin_write(&mut conn).await?;
    let result = cancel_parked_in_tx(&mut conn, run_id, reason).await;
    crate::persistence::session_store::finish_write(&mut conn, result).await
}

/// items.id=681 (decisions.id=865): expire ONE parked run that is past its
/// retention. Everything happens in one BEGIN IMMEDIATE transaction, so it is
/// atomic against a concurrent resume or re-park (the write lock is taken before
/// anything is read):
///   1. decide expiry: the run's latest snapshot (run_retention::snapshot_expired:
///      its purge_after, else created_at + the awaiting_user period for a periodic
///      one a crash left behind), or, for a run with NO snapshot, started_at + the
///      same period (run_expired_without_snapshot);
///   2. the guarded cancel (cancel_parked_in_tx).
pub async fn expire_parked_run(
    conn: &mut SqliteConnection,
    run_id: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<ExpireOutcome, OutputStoreError> {
    use crate::conductor::run_retention::{
        run_expired_without_snapshot, snapshot_expired, EXPIRED_WHILE_WAITING,
    };
    crate::persistence::session_store::begin_write(conn).await?;
    let result: Result<ExpireOutcome, OutputStoreError> = async {
        let latest = sqlx::query(
            "SELECT purge_after, created_at FROM focus_run_snapshots
             WHERE focus_run_id = ? ORDER BY created_at DESC, rowid DESC LIMIT 1",
        )
        .bind(run_id)
        .fetch_optional(&mut *conn)
        .await?;
        let expired = match latest {
            Some(latest) => {
                let purge_after: Option<String> = latest.try_get("purge_after")?;
                let created_at: String = latest.try_get("created_at")?;
                snapshot_expired(purge_after.as_deref(), &created_at, now)
            }
            None => {
                let started: Option<String> =
                    sqlx::query_scalar("SELECT started_at FROM focus_runs WHERE id = ?")
                        .bind(run_id)
                        .fetch_optional(&mut *conn)
                        .await?;
                started.is_some_and(|s| run_expired_without_snapshot(&s, now))
            }
        };
        if !expired {
            return Ok(ExpireOutcome::NotExpired);
        }
        if cancel_parked_in_tx(conn, run_id, EXPIRED_WHILE_WAITING).await? {
            Ok(ExpireOutcome::Expired)
        } else {
            Ok(ExpireOutcome::NotParked)
        }
    }
    .await;
    crate::persistence::session_store::finish_write(conn, result).await
}

/// items.id=681: expire every parked run of one persona that is past its
/// retention at `now`. Returns the ids it expired. One failing run does not stop
/// the others (it is logged and left for the next pass).
pub async fn expire_parked_runs(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<Vec<String>, OutputStoreError> {
    let mut conn = open_outputs_db(user_id, persona_id, key_hex).await?;
    let sql = format!(
        "SELECT id FROM focus_runs WHERE status IN ({}) ORDER BY started_at, id",
        crate::conductor::run_retention::parked_status_list_sql()
    );
    let ids: Vec<String> = sqlx::query_scalar(&sql).fetch_all(&mut conn).await?;
    let mut expired = Vec::new();
    for id in ids {
        match expire_parked_run(&mut conn, &id, now).await {
            Ok(ExpireOutcome::Expired) => expired.push(id),
            Ok(_) => {}
            Err(e) => log::warn!("output_store: could not expire a parked run: {e}"),
        }
    }
    Ok(expired)
}

/// What sweep_post_output_runs did for one persona (items.id=888, F8).
#[derive(Debug, Default)]
pub struct PostOutputSweep {
    /// awaiting_extract_confirm rows whose user_input and external_input were cleared.
    pub inputs_cleared: u64,
    /// Runs settled as complete.
    pub settled: Vec<String>,
}

/// items.id=888 (F8): the sweep of runs whose reply was saved and that wait for
/// nothing that can arrive (run_retention::POST_OUTPUT_STATUSES), run by the hourly
/// tick and the login pass, only while the owner's key is resident.
///   1. Every pass, whatever the run's age: user_input and external_input of every
///      awaiting_extract_confirm row become NULL. Nothing reads them: such a run cannot
///      resume (resume_run only replays its confirmed candidates) and the confirm
///      screen does not exist (items.id=38).
///   2. At started_at + POST_OUTPUT_RETENTION_DAYS a run in the set is settled as
///      `complete` (settle_post_output_in_tx), with every candidate row of the run
///      deleted, whatever its status.
///
/// One failing run does not stop the others.
pub async fn sweep_post_output_runs(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<PostOutputSweep, OutputStoreError> {
    use crate::conductor::run_retention::{post_output_run_expired, POST_OUTPUT_STATUSES};
    let mut conn = open_outputs_db(user_id, persona_id, key_hex).await?;
    let inputs_cleared = sqlx::query(
        "UPDATE focus_runs SET user_input = NULL, external_input = NULL
         WHERE status = 'awaiting_extract_confirm'
           AND (user_input IS NOT NULL OR external_input IS NOT NULL)",
    )
    .execute(&mut conn)
    .await?
    .rows_affected();

    let placeholders = vec!["?"; POST_OUTPUT_STATUSES.len()].join(", ");
    let sql = format!(
        "SELECT id, started_at FROM focus_runs WHERE status IN ({placeholders})
         ORDER BY started_at, id"
    );
    let mut q = sqlx::query_as::<_, (String, String)>(&sql);
    for status in POST_OUTPUT_STATUSES {
        q = q.bind(*status);
    }
    let rows = q.fetch_all(&mut conn).await?;
    let mut settled = Vec::new();
    for (id, started_at) in rows {
        if !post_output_run_expired(&started_at, now) {
            continue;
        }
        crate::persistence::session_store::begin_write(&mut conn).await?;
        let result = settle_post_output_in_tx(&mut conn, &id).await;
        match crate::persistence::session_store::finish_write(&mut conn, result).await {
            Ok(true) => settled.push(id),
            Ok(false) => {}
            Err(e) => log::warn!("output_store: could not settle a post-output run: {e}"),
        }
    }
    Ok(PostOutputSweep {
        inputs_cleared,
        settled,
    })
}

/// items.id=888 (F8): settle ONE post-output run inside a write transaction the caller
/// holds:
///   UPDATE focus_runs SET status='complete', user_input and external_input NULL, the
///   reason in notes WHERE id=? AND status IN (POST_OUTPUT_STATUSES);
/// only if exactly one row changed are ALL its extraction candidates (pending,
/// declined and confirmed alike: each holds an extracted value), any snapshot, its park
/// reason and a pending step review removed. The status guard is what keeps the settle
/// and the resume or re-entry claim apart: the two sets are disjoint, so whichever
/// UPDATE runs first moves the run out of the other's set.
async fn settle_post_output_in_tx(
    conn: &mut SqliteConnection,
    run_id: &str,
) -> Result<bool, OutputStoreError> {
    use crate::conductor::run_retention::{EXPIRED_WHILE_WAITING, POST_OUTPUT_STATUSES};
    let placeholders = vec!["?"; POST_OUTPUT_STATUSES.len()].join(", ");
    let sql = format!(
        "UPDATE focus_runs SET status = 'complete', user_input = NULL, external_input = NULL,
         notes = CASE WHEN json_valid(notes) THEN json_set(notes, '$.cancel_reason', ?)
                      ELSE json_object('cancel_reason', ?) END
         WHERE id = ? AND status IN ({})",
        placeholders
    );
    let mut q = sqlx::query(&sql)
        .bind(EXPIRED_WHILE_WAITING)
        .bind(EXPIRED_WHILE_WAITING)
        .bind(run_id);
    for status in POST_OUTPUT_STATUSES {
        q = q.bind(*status);
    }
    let changed = q.execute(&mut *conn).await?.rows_affected();
    if changed != 1 {
        return Ok(false);
    }
    sqlx::query("DELETE FROM extract_confirm_candidates WHERE focus_run_id = ?")
        .bind(run_id)
        .execute(&mut *conn)
        .await?;
    sqlx::query("DELETE FROM focus_run_snapshots WHERE focus_run_id = ?")
        .bind(run_id)
        .execute(&mut *conn)
        .await?;
    clear_park_best_effort(conn, run_id).await;
    crate::persistence::step_review_store::supersede_pending_for_run(conn, run_id)
        .await
        .map_err(|e| match e {
            crate::persistence::step_review_store::StepReviewStoreError::Database(d) => {
                OutputStoreError::from(d)
            }
            other => OutputStoreError::Validation(other.to_string()),
        })?;
    Ok(true)
}

/// items.id=651: finish as failed a run whose task died (a panic in a detached
/// run task) while its row still says it is live. Only a row at 'running' or
/// 'initializing' changes, so a run that had already ended, parked or been
/// cancelled keeps its status (a cancel is never overwritten). Like a run that
/// fails normally (lifecycle.rs fail_run): the input columns are cleared
/// (USER_INPUT_CLEARED_STATUSES), the snapshots are purged and the park is
/// cleared, in one write transaction. Returns whether the row changed.
pub async fn fail_run_left_live(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    run_id: &str,
) -> Result<bool, OutputStoreError> {
    let mut conn = open_outputs_db(user_id, persona_id, key_hex).await?;
    crate::persistence::session_store::begin_write(&mut conn).await?;
    let result = fail_run_left_live_in_tx(&mut conn, run_id).await;
    crate::persistence::session_store::finish_write(&mut conn, result).await
}

async fn fail_run_left_live_in_tx(
    conn: &mut SqliteConnection,
    run_id: &str,
) -> Result<bool, OutputStoreError> {
    let changed = sqlx::query(
        "UPDATE focus_runs SET status = 'failed', user_input = NULL, external_input = NULL
         WHERE id = ? AND status IN ('running', 'initializing')",
    )
    .bind(run_id)
    .execute(&mut *conn)
    .await?
    .rows_affected();
    if changed == 0 {
        return Ok(false);
    }
    sqlx::query("DELETE FROM focus_run_snapshots WHERE focus_run_id = ?")
        .bind(run_id)
        .execute(&mut *conn)
        .await?;
    clear_park_best_effort(conn, run_id).await;
    Ok(true)
}

/// Update focus_runs.status to an arbitrary value.
/// Used by submit_extract_confirm to set status='complete' after all
/// candidate decisions are written and verified.
pub async fn set_focus_run_status(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    focus_run_id: &str,
    status: &str,
) -> Result<(), OutputStoreError> {
    let mut conn = open_outputs_db(user_id, persona_id, key_hex).await?;

    // items.id=894 B0: a terminal status clears the run's input in the same
    // statement (see USER_INPUT_CLEARED_STATUSES).
    if USER_INPUT_CLEARED_STATUSES.contains(&status) {
        sqlx::query(
            "UPDATE focus_runs SET status = ?, user_input = NULL, external_input = NULL
             WHERE id = ?",
        )
        .bind(status)
        .bind(focus_run_id)
        .execute(&mut conn)
        .await?;
    } else {
        sqlx::query("UPDATE focus_runs SET status = ? WHERE id = ?")
            .bind(status)
            .bind(focus_run_id)
            .execute(&mut conn)
            .await?;
    }
    // items.id=901 stage 7: any status but the parked one means the run moved on.
    if status != "awaiting_user" {
        clear_park_best_effort(&mut conn, focus_run_id).await;
    }

    Ok(())
}

/// items.id=894 B0: the statuses at which focus_runs.user_input is set to NULL.
/// The column holds the blended chat window a run was started with, kept only so
/// a parked or interrupted run can resume (rehydrate_focus_run). A run in one of
/// these statuses can no longer resume. A run parked and never finished keeps its
/// copy until items.id=681's retention sweep (expire_parked_run clears both input
/// columns) or items.id=888's archive hook clears it.
/// items.id=888 (F8): awaiting_extract_confirm too. It is not terminal, but it never
/// resumes through rehydrate (resume_run only replays its confirmed candidates) and
/// reenter_step refuses it, so the copy had no reader.
pub const USER_INPUT_CLEARED_STATUSES: &[&str] = &[
    "complete",
    "cancelled",
    "failed",
    "awaiting_extract_confirm",
];

/// Record a Gate 3 consent decision for a paused focus run (D6-352).
/// decision: "approved" | "declined"
/// Validated by consent_decisions CHECK constraint in outputs_006.sql.
pub async fn write_consent_decision(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    run_id: &str,
    decision: &str,
) -> Result<(), OutputStoreError> {
    let mut conn = open_outputs_db(user_id, persona_id, key_hex).await?;
    let id = uuid::Uuid::new_v4().to_string();
    let now = crate::providers::utils::now();

    sqlx::query(
        "INSERT INTO consent_decisions
             (id, focus_run_id, decision_type, decision,
              abstraction_tier, save_preference, created_at)
         VALUES (?, ?, 'gate3', ?, NULL, NULL, ?)",
    )
    .bind(&id)
    .bind(run_id)
    .bind(decision)
    .bind(&now)
    .execute(&mut conn)
    .await?;

    Ok(())
}

/// Record a floor consent decision for a paused focus run (D6-352).
/// decision: "proceed" | "cancel"
/// save_preference: if true, caller writes floor_consent_preference to
///   personas.extra_metadata in shared.db (D5-152) — not done here.
/// Validated by consent_decisions CHECK constraint in outputs_006.sql.
pub async fn write_floor_consent_decision(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    run_id: &str,
    abstraction_tier: i32,
    decision: &str,
    save_preference: bool,
) -> Result<(), OutputStoreError> {
    let mut conn = open_outputs_db(user_id, persona_id, key_hex).await?;
    let id = uuid::Uuid::new_v4().to_string();
    let now = crate::providers::utils::now();
    let save_pref_val = if save_preference { 1i32 } else { 0i32 };

    sqlx::query(
        "INSERT INTO consent_decisions
             (id, focus_run_id, decision_type, decision,
              abstraction_tier, save_preference, created_at)
         VALUES (?, ?, 'floor', ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(run_id)
    .bind(decision)
    .bind(abstraction_tier)
    .bind(save_pref_val)
    .bind(&now)
    .execute(&mut conn)
    .await?;

    Ok(())
}

/// Record per-element Privacy Guardian consent decisions for a paused focus run
/// (D6-362, items.id=37). One row per ElementDecision -- see outputs_001.sql's
/// consent_decisions header for why this is a fan-out, not a single row
/// holding a JSON blob.
///
/// decisions_json: JSON-serialized Vec<ElementDecision> from the Privacy Guardian
///   modal. The caller (consent.rs) is responsible for serialization; this
///   function deserializes it (D6-362 IPC boundary rule keeps consent.rs's
///   command layer from importing conductor types).
///   Expected JSON shape per element:
///     { "span_id": string, "decision": "generalize"|"keep_private"|"release_original",
///       "suggestion_text": string|null, "user_modified_text": string|null }
///
/// All rows in one call share a single created_at timestamp (one user
/// submission -> N rows, same instant) and are written inside a SAVEPOINT --
/// a mid-batch failure leaves no partial rows.
///
/// Returns how many "remember this" writes failed (items.id=952, rider G3-6): the
/// decisions themselves are recorded and used, and the caller tells the user that
/// those answers were not remembered for next time instead of only logging it.
pub async fn write_element_consent_decisions(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    run_id: &str,
    decisions_json: &str,
) -> Result<u32, OutputStoreError> {
    write_consent_decisions_asked_of(user_id, persona_id, key_hex, run_id, decisions_json, None)
        .await
}

/// `asked_of` names the provider of a review that keeps no step_reviews row (API
/// Chat). A step review's provider comes from its own row.
async fn write_consent_decisions_asked_of(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    run_id: &str,
    decisions_json: &str,
    asked_of: Option<&str>,
) -> Result<u32, OutputStoreError> {
    let mut conn = open_outputs_db(user_id, persona_id, key_hex).await?;
    let decisions = write_element_consent_decisions_conn(&mut conn, run_id, decisions_json).await?;
    // items.id=1089: who a remembered release is for comes from the review's own
    // record on this side, never from the webview.
    let asked_for = crate::persistence::step_review_store::asked_span_providers(&mut conn, run_id)
        .await
        .map_err(|e| OutputStoreError::Validation(format!("step reviews unreadable: {e}")))?;
    let mentions: Vec<(String, String)> = sqlx::query_as(
        "SELECT fact_key, original_text FROM pf_fact_mentions WHERE focus_run_id = ?",
    )
    .bind(run_id)
    .fetch_all(&mut conn)
    .await?;

    // items.id=406 (decisions.id=756): "remember this for [Persona]" --
    // explicit, off-by-default opt-in (D5-152 pattern reuse). Written here,
    // after the primary consent_decisions rows are safely committed, same
    // ordering `submit_floor_consent_decision` already uses for its own
    // secondary write. Silently skipped (not an error) when fact_key is
    // None -- there is nothing stable to key a standing preference on for a
    // fact none of the three deterministic layers resolved.
    let mut remember_failed: u32 = 0;
    for d in &decisions {
        if d.remember == RememberChoice::No {
            continue;
        }
        let Some(fact_key) = &d.fact_key else {
            continue;
        };
        // items.id=1089: a span joined from overlapping details is never remembered.
        if fact_key.starts_with(crate::conductor::privacy::gate3::JOINED_KEY_PREFIX) {
            continue;
        }
        let decision_str = match d.decision {
            ElementDecisionKind::Generalize => "generalize",
            ElementDecisionKind::KeepPrivate => "keep_private",
            ElementDecisionKind::ReleaseOriginal => "release_original",
        };
        let scope = if run_id.starts_with(COPY_REVIEW_RUN_ID_PREFIX) {
            Some(RememberScope::Copy)
        } else {
            asked_for
                .get(&d.span_id)
                .map(String::as_str)
                .or(asked_of)
                .map(|p| match d.remember {
                    RememberChoice::All => RememberScope::Online,
                    _ => RememberScope::Provider(p),
                })
        };
        // With no provider on record a release has nobody to be for: it is not
        // saved, and the user is told. Keep private counts everywhere.
        let Some(scope) = scope.or_else(|| {
            matches!(d.decision, ElementDecisionKind::KeepPrivate).then_some(RememberScope::Online)
        }) else {
            remember_failed = remember_failed.saturating_add(1);
            continue;
        };
        let detail = mentions
            .iter()
            .find(|(k, _)| k == fact_key)
            .map(|(_, text)| text.as_str());
        if let Err(e) = crate::persistence::personal_store::remember_answer(
            user_id,
            persona_id,
            key_hex,
            fact_key,
            &d.category,
            decision_str,
            d.suggestion_text.as_deref(),
            d.user_modified_text.as_deref(),
            detail,
            scope,
        )
        .await
        {
            log::warn!("failed to remember an answer for fact_key={fact_key}: {e}");
            remember_failed = remember_failed.saturating_add(1);
        }
    }

    Ok(remember_failed)
}

/// focus_id and run-id prefix of the stub `focus_runs` rows that anchor a
/// copy-time Privacy Guardian review's consent_decisions (items.id=501
/// slice 2). The copy review's synthetic key (`clipboard-copy-chat-...`)
/// has no real FocusRun behind it, but `consent_decisions.focus_run_id`
/// REFERENCES `focus_runs(id)`, so a decision row cannot be written until a
/// row exists. One stub per copy (the key embeds a timestamp): a shared id
/// would make decisions carry across copies like a standing preference.
pub const COPY_REVIEW_FOCUS_ID: &str = "chat-copy";
pub const COPY_REVIEW_RUN_ID_PREFIX: &str = "clipboard-copy-chat-";

/// items.id=716: the same kind of synthetic key and stub run, for the Privacy
/// Guardian review of one outbound API Chat message. One key per send, so a
/// decision on one message never carries to another (a standing preference,
/// which the user opts into, is the only thing that does).
pub const API_SEND_REVIEW_FOCUS_ID: &str = "api-chat-send";
pub const API_SEND_REVIEW_RUN_ID_PREFIX: &str = "api-chat-send-";

async fn ensure_copy_review_run_conn(
    conn: &mut SqliteConnection,
    run_id: &str,
) -> Result<(), OutputStoreError> {
    let focus_id = if run_id.starts_with(COPY_REVIEW_RUN_ID_PREFIX) {
        COPY_REVIEW_FOCUS_ID
    } else if run_id.starts_with(API_SEND_REVIEW_RUN_ID_PREFIX) {
        API_SEND_REVIEW_FOCUS_ID
    } else {
        return Err(OutputStoreError::Validation(format!(
            "run_id must start with '{COPY_REVIEW_RUN_ID_PREFIX}' or \
             '{API_SEND_REVIEW_RUN_ID_PREFIX}', got '{run_id}'"
        )));
    };
    sqlx::query(
        "INSERT OR IGNORE INTO focus_runs (id, focus_id, status, started_at)
         VALUES (?, ?, 'complete', ?)",
    )
    .bind(run_id)
    .bind(focus_id)
    .bind(crate::providers::utils::now())
    .execute(conn)
    .await?;
    Ok(())
}

/// One recorded answer to a Privacy Guardian span, as read back by the API
/// Chat send (items.id=716) to apply to the outbound text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedSpanDecision {
    pub span_id: String,
    /// "generalize" | "keep_private" | "release_original"
    pub decision: String,
    pub suggestion_text: Option<String>,
    pub user_modified_text: Option<String>,
}

/// The element-consent decisions recorded under `run_id`, latest per span_id.
/// A span with no row here was not answered.
pub async fn list_element_decisions_for_run(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    run_id: &str,
) -> Result<Vec<RecordedSpanDecision>, OutputStoreError> {
    if key_hex.is_empty() {
        return Ok(Vec::new());
    }
    let mut conn = open_outputs_db(user_id, persona_id, key_hex).await?;
    list_element_decisions_on_conn(&mut conn, run_id).await
}

/// The body of `list_element_decisions_for_run` on a connection the caller
/// already holds (items.id=884: the step review reads its answers on the same
/// connection as its review record). One query, one meaning.
pub async fn list_element_decisions_on_conn(
    conn: &mut SqliteConnection,
    run_id: &str,
) -> Result<Vec<RecordedSpanDecision>, OutputStoreError> {
    let rows = sqlx::query(
        "SELECT span_id, decision, suggestion_text, user_modified_text
         FROM consent_decisions
         WHERE focus_run_id = ? AND decision_type = 'element_consent' AND span_id IS NOT NULL
         ORDER BY created_at DESC, rowid DESC",
    )
    .bind(run_id)
    .fetch_all(conn)
    .await?;

    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for r in &rows {
        let span_id: String = r.try_get("span_id")?;
        if seen.insert(span_id.clone()) {
            out.push(RecordedSpanDecision {
                span_id,
                decision: r.try_get("decision")?,
                suggestion_text: r.try_get("suggestion_text")?,
                user_modified_text: r.try_get("user_modified_text")?,
            });
        }
    }
    Ok(out)
}

/// Record the Privacy Guardian decisions for a copy-time review (items.id=501
/// slice 2): creates the stub focus_runs row for `run_id` (see
/// COPY_REVIEW_FOCUS_ID), then writes the decisions exactly as
/// write_element_consent_decisions does. `run_id` must be a copy review's
/// synthetic key, so this cannot be used to mint arbitrary focus_runs rows.
pub async fn write_chat_copy_consent_decisions(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    run_id: &str,
    decisions_json: &str,
    asked_of: Option<&str>,
) -> Result<u32, OutputStoreError> {
    {
        let mut conn = open_outputs_db(user_id, persona_id, key_hex).await?;
        ensure_copy_review_run_conn(&mut conn, run_id).await?;
    }
    write_consent_decisions_asked_of(
        user_id,
        persona_id,
        key_hex,
        run_id,
        decisions_json,
        asked_of,
    )
    .await
}

async fn write_element_consent_decisions_conn(
    conn: &mut SqliteConnection,
    run_id: &str,
    decisions_json: &str,
) -> Result<Vec<ElementDecision>, OutputStoreError> {
    let decisions: Vec<ElementDecision> = serde_json::from_str(decisions_json)
        .map_err(|e| OutputStoreError::Validation(format!("decisions_json parse error: {e}")))?;

    if decisions.is_empty() {
        return Err(OutputStoreError::Validation(
            "decisions_json must contain at least one element decision".to_owned(),
        ));
    }

    let now = crate::providers::utils::now();

    sqlx::query("SAVEPOINT write_element_consent_sp")
        .execute(&mut *conn)
        .await?;

    for d in &decisions {
        let decision_str = match d.decision {
            ElementDecisionKind::Generalize => "generalize",
            ElementDecisionKind::KeepPrivate => "keep_private",
            ElementDecisionKind::ReleaseOriginal => "release_original",
        };
        let id = uuid::Uuid::new_v4().to_string();

        let result = sqlx::query(
            "INSERT INTO consent_decisions
                 (id, focus_run_id, decision_type, decision, abstraction_tier,
                  save_preference, span_id, suggestion_text, user_modified_text, created_at,
                  category, fact_key)
             VALUES (?, ?, 'element_consent', ?, NULL, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&id)
        .bind(run_id)
        .bind(decision_str)
        // items.id=406: save_preference now carries ElementDecision's own
        // remember flag for element_consent rows (previously always
        // NULL here -- 'floor' rows are the only other user of this column
        // and are unaffected). The actual standing-preference write happens
        // in write_element_consent_decisions (the caller of this function),
        // after this SAVEPOINT commits -- this bound value is audit-trail
        // parity, not the write path itself.
        .bind((d.remember != RememberChoice::No) as i64)
        .bind(&d.span_id)
        .bind(&d.suggestion_text)
        .bind(&d.user_modified_text)
        .bind(&now)
        .bind(&d.category)
        .bind(&d.fact_key)
        .execute(&mut *conn)
        .await;

        if let Err(e) = result {
            rollback_to_and_release(&mut *conn, "write_element_consent_sp").await;
            return Err(OutputStoreError::Database(e));
        }
    }

    sqlx::query("RELEASE write_element_consent_sp")
        .execute(&mut *conn)
        .await?;

    Ok(decisions)
}

// ---------------------------------------------------------------------------
// items.id=406 (decisions.id=756/757) -- Privacy Guardian persistence
// cascade: conversation-scoped prior-decision lookup, auto-reapplication
// audit rows, and within-conversation coreference state. All outputs.db --
// consent_decisions/pf_fact_mentions live here, not personal.db.
// ---------------------------------------------------------------------------

/// A previously-recorded decision for a resolved fact, as read back for
/// silent reapplication. Deliberately narrower than the full
/// `consent_decisions` row -- only what gate3 needs to reapply a decision
/// without a frontend round-trip.
#[derive(Debug, Clone)]
pub struct PriorFactDecision {
    /// "generalize" | "keep_private" | "release_original"
    pub decision: String,
    pub suggestion_text: Option<String>,
    pub user_modified_text: Option<String>,
    /// items.id=924: the user wrote this row (save_preference set, original_text
    /// NULL), as opposed to an auto-reapplied one. A row the user did not write is
    /// treated as a standing decision by allowed_answers.
    pub user_written: bool,
}

/// Conversation-scoped prior-decision query (decisions.id=756's default,
/// no-opt-in-required tier): has `fact_key` already been decided earlier in
/// THIS `focus_run_id`? Latest decision wins if (implausibly) more than one
/// exists for the same fact_key within a run. `None` -- including on a
/// gracefully-degraded empty `key_hex` -- means "ask the user", the safe
/// fallback (this is an optimization layer, not a privacy control).
pub async fn find_consent_decision_for_fact(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    focus_run_id: &str,
    fact_key: &str,
) -> Result<Option<PriorFactDecision>, OutputStoreError> {
    if key_hex.is_empty() {
        return Ok(None);
    }
    let mut conn = open_outputs_db(user_id, persona_id, key_hex).await?;

    let row = sqlx::query(
        "SELECT decision, suggestion_text, user_modified_text,
                (save_preference IS NOT NULL AND original_text IS NULL) AS user_written
         FROM consent_decisions
         WHERE focus_run_id = ? AND fact_key = ? AND decision_type = 'element_consent'
         ORDER BY created_at DESC, rowid DESC LIMIT 1",
    )
    .bind(focus_run_id)
    .bind(fact_key)
    .fetch_optional(&mut conn)
    .await?;

    match row {
        None => Ok(None),
        Some(r) => Ok(Some(PriorFactDecision {
            decision: r.try_get("decision")?,
            suggestion_text: r.try_get("suggestion_text")?,
            user_modified_text: r.try_get("user_modified_text")?,
            user_written: r.try_get::<i64, _>("user_written")? != 0,
        })),
    }
}

/// items.id=1035: every answer the USER gave for `fact_key` in this run, newest
/// first, each with the provider of the step review that asked its span (None
/// when no review row names one). An auto-reapplied row is not an answer (it
/// has no save_preference and carries the span text).
pub async fn list_user_answers_for_fact(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    focus_run_id: &str,
    fact_key: &str,
) -> Result<Vec<(Option<String>, PriorFactDecision)>, OutputStoreError> {
    if key_hex.is_empty() {
        return Ok(Vec::new());
    }
    let mut conn = open_outputs_db(user_id, persona_id, key_hex).await?;
    let asked_for =
        crate::persistence::step_review_store::asked_span_providers(&mut conn, focus_run_id)
            .await
            .map_err(|e| OutputStoreError::Validation(format!("step reviews unreadable: {e}")))?;

    let rows = sqlx::query(
        "SELECT decision, suggestion_text, user_modified_text, span_id
         FROM consent_decisions
         WHERE focus_run_id = ? AND fact_key = ? AND decision_type = 'element_consent'
           AND save_preference IS NOT NULL AND original_text IS NULL
         ORDER BY created_at DESC, rowid DESC",
    )
    .bind(focus_run_id)
    .bind(fact_key)
    .fetch_all(&mut conn)
    .await?;

    let mut out = Vec::with_capacity(rows.len());
    for r in rows {
        let span_id: Option<String> = r.try_get("span_id")?;
        let provider = span_id.and_then(|s| asked_for.get(&s).cloned());
        out.push((
            provider,
            PriorFactDecision {
                decision: r.try_get("decision")?,
                suggestion_text: r.try_get("suggestion_text")?,
                user_modified_text: r.try_get("user_modified_text")?,
                user_written: true,
            },
        ));
    }
    Ok(out)
}

/// items.id=923 (F1): the decision the USER gave for `fact_key` at the review
/// this step is answering, for content Gate 3 forces to the High review. Three
/// conditions, all from data that exists today (no schema change):
///   1. the user wrote it: write_element_consent_decisions_conn always binds
///      save_preference (0 or 1) and never writes original_text, while
///      write_auto_reapplied_consent_decision writes save_preference NULL and the
///      span text, so an auto-reapplied row never counts;
///   2. it was given at THIS step's park: written after the latest PARKING
///      checkpoint of this action (a parking checkpoint carries purge_after, a
///      periodic one does not), so an answer from earlier in the run does not
///      count. No parking checkpoint for this step: nothing counts (the first pass
///      always asks);
///   3. it is not an answer to this step's OUTBOUND review: a span id that a
///      step_reviews row of this action asked about is excluded.
///
/// A standing preference is never read here. The newest qualifying row wins.
/// Any time that does not parse is not "after" (the span is asked again).
pub async fn find_review_answer_for_fact(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    focus_run_id: &str,
    action_id: &str,
    fact_key: &str,
) -> Result<Option<PriorFactDecision>, OutputStoreError> {
    if key_hex.is_empty() {
        return Ok(None);
    }
    let mut conn = open_outputs_db(user_id, persona_id, key_hex).await?;

    let parked_at: Option<String> = sqlx::query_scalar(
        "SELECT created_at FROM focus_run_snapshots
         WHERE focus_run_id = ? AND action_id = ? AND purge_after IS NOT NULL
         ORDER BY created_at DESC, rowid DESC LIMIT 1",
    )
    .bind(focus_run_id)
    .bind(action_id)
    .fetch_optional(&mut conn)
    .await?;
    let Some(parked_at) = parked_at
        .as_deref()
        .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
    else {
        return Ok(None);
    };

    let outbound_asked: std::collections::HashSet<String> =
        crate::persistence::step_review_store::list_reviews(&mut conn, focus_run_id, action_id)
            .await
            .map_err(|e| OutputStoreError::Validation(format!("step reviews unreadable: {e}")))?
            .into_iter()
            .flat_map(|r| r.spans.asked.into_iter().map(|a| a.span_id))
            .collect();

    let rows = sqlx::query(
        "SELECT decision, suggestion_text, user_modified_text, span_id, created_at
         FROM consent_decisions
         WHERE focus_run_id = ? AND fact_key = ? AND decision_type = 'element_consent'
           AND save_preference IS NOT NULL AND original_text IS NULL
         ORDER BY created_at DESC, rowid DESC",
    )
    .bind(focus_run_id)
    .bind(fact_key)
    .fetch_all(&mut conn)
    .await?;

    for r in rows {
        let span_id: Option<String> = r.try_get("span_id")?;
        if span_id
            .as_deref()
            .is_some_and(|s| outbound_asked.contains(s))
        {
            continue;
        }
        let created_at: String = r.try_get("created_at")?;
        let after_park =
            chrono::DateTime::parse_from_rfc3339(&created_at).is_ok_and(|t| t > parked_at);
        if !after_park {
            continue;
        }
        return Ok(Some(PriorFactDecision {
            decision: r.try_get("decision")?,
            suggestion_text: r.try_get("suggestion_text")?,
            user_modified_text: r.try_get("user_modified_text")?,
            user_written: true,
        }));
    }
    Ok(None)
}

/// Writes the audit-trail row for a fact silently reapplied without a
/// frontend round-trip (gate3.rs's partition_by_prior_decision). Mirrors
/// write_element_consent_decisions_conn's INSERT shape but for exactly one
/// row, with a freshly-generated span_id (this invocation's own ephemeral
/// id, same convention as an interactively-reviewed row) and a real
/// original_text -- available here because gate3 already has the entity in
/// hand, unlike the interactive path where the frontend doesn't echo it back.
#[allow(clippy::too_many_arguments)]
pub async fn write_auto_reapplied_consent_decision(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    focus_run_id: &str,
    decision: &str,
    suggestion_text: Option<&str>,
    user_modified_text: Option<&str>,
    category: &str,
    fact_key: &str,
    original_text: &str,
) -> Result<(), OutputStoreError> {
    let mut conn = open_outputs_db(user_id, persona_id, key_hex).await?;
    let id = uuid::Uuid::new_v4().to_string();
    let span_id = uuid::Uuid::new_v4().to_string();
    let now = crate::providers::utils::now();

    sqlx::query(
        "INSERT INTO consent_decisions
             (id, focus_run_id, decision_type, decision, abstraction_tier,
              save_preference, span_id, suggestion_text, user_modified_text, created_at,
              category, fact_key, original_text)
         VALUES (?, ?, 'element_consent', ?, NULL, NULL, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(focus_run_id)
    .bind(decision)
    .bind(&span_id)
    .bind(suggestion_text)
    .bind(user_modified_text)
    .bind(&now)
    .bind(category)
    .bind(fact_key)
    .bind(original_text)
    .execute(&mut conn)
    .await?;

    Ok(())
}

/// Records one span mention for Layer 2 (within-conversation coreference,
/// coref.rs) -- inserted regardless of whether this span ended up needing
/// interactive review, so a LATER span in the same conversation can coref
/// against it even before this one has a decision. Only called when a
/// `fact_key` was actually resolved (Layer 1 or Layer 2 itself) -- an
/// unresolved span contributes nothing for a future span to match against.
pub async fn insert_fact_mention(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    focus_run_id: &str,
    category: &str,
    fact_key: &str,
    original_text: &str,
) -> Result<(), OutputStoreError> {
    if key_hex.is_empty() {
        return Ok(());
    }
    let mut conn = open_outputs_db(user_id, persona_id, key_hex).await?;
    let id = uuid::Uuid::new_v4().to_string();
    let now = crate::providers::utils::now();

    sqlx::query(
        "INSERT INTO pf_fact_mentions (id, focus_run_id, category, fact_key, original_text, created_at)
         VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(focus_run_id)
    .bind(category)
    .bind(fact_key)
    .bind(original_text)
    .bind(&now)
    .execute(&mut conn)
    .await?;

    Ok(())
}

/// Loads every span mention recorded so far in this conversation, for Layer
/// 2's coreference resolution (coref.rs::resolve_within_conversation).
/// Empty (including on a gracefully-degraded empty `key_hex`) simply means
/// Layer 2 has nothing to resolve against yet -- not an error.
pub async fn load_fact_mentions_for_run(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    focus_run_id: &str,
) -> Result<Vec<crate::conductor::privacy::coref::PfFactMention>, OutputStoreError> {
    if key_hex.is_empty() {
        return Ok(vec![]);
    }
    let mut conn = open_outputs_db(user_id, persona_id, key_hex).await?;

    let rows = sqlx::query(
        "SELECT category, fact_key, original_text FROM pf_fact_mentions
         WHERE focus_run_id = ? ORDER BY created_at ASC",
    )
    .bind(focus_run_id)
    .fetch_all(&mut conn)
    .await?;

    let mut mentions = Vec::with_capacity(rows.len());
    for r in rows {
        mentions.push(crate::conductor::privacy::coref::PfFactMention {
            category: r.try_get("category")?,
            fact_key: r.try_get("fact_key")?,
            original_text: r.try_get("original_text")?,
        });
    }
    Ok(mentions)
}

// ---------------------------------------------------------------------------
// Ingestion (items.id=383, decisions.id=486)
// ---------------------------------------------------------------------------

/// Fixed system pseudo-Focus id for ingest-only focus_runs. There is no
/// "active Focus" concept anywhere in this codebase (confirmed: no
/// current_focus/active_focus tracking exists -- Active Board is a list of
/// topic-cards, not a single-selection pointer) and focus_runs.focus_id has
/// no FK, so this sentinel is both the only workable attachment point and
/// free to invent. Real Focus association for an ingested document is
/// carried separately on outputs.focus_slug, not through this run's
/// focus_id -- see OutputRecord's own doc comment.
pub const INGEST_PSEUDO_FOCUS_ID: &str = "system-ingest";

/// Create a lightweight ingest-only focus_run to satisfy outputs.
/// focus_run_id's NOT NULL REFERENCES focus_runs(id) constraint for a
/// document that didn't come from running a Focus. One new row per upload
/// (not a shared singleton) -- keeps a clean 1:1 audit trail between an
/// ingest event and its resulting output row.
///
/// Deliberately bypasses conductor::lifecycle::FocusRun::authorize()
/// entirely -- that path loads a .focus file and requires a matching
/// focus_settings row for (persona_id, focus_id), neither of which exists
/// for INGEST_PSEUDO_FOCUS_ID. Direct INSERT instead, same shape as this
/// file's own test-only test_seed_focus_run helper. status='complete'
/// immediately -- an ingest-only run never actually executes.
pub async fn create_ingest_focus_run(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
) -> Result<String, OutputStoreError> {
    let mut conn = open_outputs_db(user_id, persona_id, key_hex).await?;
    let run_id = uuid::Uuid::new_v4().to_string();

    sqlx::query(
        "INSERT INTO focus_runs (id, focus_id, status, started_at)
         VALUES (?, ?, 'complete', ?)",
    )
    .bind(&run_id)
    .bind(INGEST_PSEUDO_FOCUS_ID)
    .bind(crate::providers::utils::now())
    .execute(&mut conn)
    .await?;

    Ok(run_id)
}

/// Write an ingested document's row to outputs.db. source='external_ingested',
/// storage_version=1. `content` is the plain-text mirror for FTS5
/// searchability when the upload was text-decodable -- NULL for opaque
/// binary formats whose real bytes live only at `storage_path`.
///
/// `output_id` is caller-supplied (unlike save_output's optional id) --
/// the caller (commands/ingest.rs) needs the id before this call, to derive
/// `storage_path` via ingest_blob::ingest_blob_path() and write the
/// encrypted blob before the DB row referencing that path exists.
#[allow(clippy::too_many_arguments)] // Explicit architecture boundary; see D6-342/D6-346.
pub async fn save_ingested_output(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    output_id: &str,
    focus_run_id: &str,
    output_type: &str,
    sensitivity: &str,
    focus_slug: &str,
    project_entity_id: Option<&str>,
    storage_path: &str,
    original_filename: &str,
    content: Option<&str>,
) -> Result<String, OutputStoreError> {
    save_ingested_output_with_metadata(
        user_id,
        persona_id,
        key_hex,
        output_id,
        focus_run_id,
        output_type,
        sensitivity,
        focus_slug,
        project_entity_id,
        storage_path,
        original_filename,
        content,
        "{}",
    )
    .await
}

/// items.id=596: the key under which an imported document's plaintext SHA-256
/// (lowercase hex) is kept in outputs.extra_metadata, written once at import.
pub const CONTENT_SHA256_KEY: &str = "content_sha256";

/// save_ingested_output, with the row's extra_metadata JSON (items.id=596: the
/// import's content hash). `extra_metadata` must be a JSON object.
#[allow(clippy::too_many_arguments)] // save_ingested_output's own list plus the metadata.
pub async fn save_ingested_output_with_metadata(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    output_id: &str,
    focus_run_id: &str,
    output_type: &str,
    sensitivity: &str,
    focus_slug: &str,
    project_entity_id: Option<&str>,
    storage_path: &str,
    original_filename: &str,
    content: Option<&str>,
    extra_metadata: &str,
) -> Result<String, OutputStoreError> {
    if !VALID_SENSITIVITY.contains(&sensitivity) {
        return Err(OutputStoreError::Validation(format!(
            "Invalid sensitivity '{}'. Must be one of: {}",
            sensitivity,
            VALID_SENSITIVITY.join(", ")
        )));
    }

    let timestamp = crate::providers::utils::now();
    let mut conn = open_outputs_db(user_id, persona_id, key_hex).await?;

    // document_relationship explicitly 'reference' (decisions.id=826), not
    // left to the schema's own DEFAULT 'prime' -- 'reference' is the
    // intended default for an ingested document (decisions.id=422: "inspired
    // by existing document, fully independent content"), while remaining
    // reassignable to any of the five types afterward (e.g. via
    // update_active_document below) regardless of `source`.
    sqlx::query(
        "INSERT INTO outputs
         (id, focus_run_id, output_type, content, sensitivity,
          status, created_at, updated_at, source, focus_slug,
          project_entity_id, storage_path, storage_version, original_filename,
          document_relationship, extra_metadata)
         VALUES (?, ?, ?, ?, ?, 'finalized', ?, ?, 'external_ingested', ?, ?, ?, 1, ?, 'reference', ?)",
    )
    .bind(output_id)
    .bind(focus_run_id)
    .bind(output_type)
    .bind(content)
    .bind(sensitivity)
    .bind(&timestamp)
    .bind(&timestamp)
    .bind(focus_slug)
    .bind(project_entity_id)
    .bind(storage_path)
    .bind(original_filename)
    .bind(extra_metadata)
    .execute(&mut conn)
    .await?;

    Ok(output_id.to_string())
}

/// items.id=596: an earlier import with the same content, found by
/// [`find_ingested_duplicate`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IngestedDuplicate {
    pub output_id: String,
    pub original_filename: Option<String>,
}

/// items.id=596: the newest imported document of this Persona whose stored
/// content hash equals `content_sha256_hex`, or None. outputs.db is per Persona,
/// so only the same Persona's imports are ever compared (contextual
/// separation). Only documents the Library shows count: a deleted or archived
/// one, or an import made before hashes were stored (no key), is never a match.
/// Read only: nothing is merged or removed.
pub async fn find_ingested_duplicate(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    content_sha256_hex: &str,
) -> Result<Option<IngestedDuplicate>, OutputStoreError> {
    let mut conn = open_outputs_db(user_id, persona_id, key_hex).await?;
    let row = sqlx::query(
        "SELECT id, original_filename FROM outputs
         WHERE source = 'external_ingested'
           AND output_type = ?
           AND deleted_at IS NULL
           AND status != 'archived'
           AND json_extract(extra_metadata, '$.content_sha256') = ?
         ORDER BY created_at DESC, rowid DESC
         LIMIT 1",
    )
    .bind(crate::persistence::ingested_document_store::INGESTED_DOCUMENT_OUTPUT_TYPE)
    .bind(content_sha256_hex)
    .fetch_optional(&mut conn)
    .await?;
    Ok(row.map(|r| IngestedDuplicate {
        output_id: r.get("id"),
        original_filename: r.get("original_filename"),
    }))
}

/// items.id=1090: the key under which an imported document says why it has no
/// searchable text. Absent when nothing is outstanding.
pub const TEXT_STATE_KEY: &str = "text_state";
/// An image the image reader has not read yet (image_text.rs).
pub const TEXT_STATE_IMAGE_PENDING: &str = "image_pending";
/// An image the image reader could not read.
pub const TEXT_STATE_IMAGE_FAILED: &str = "image_failed";
/// A text file in an encoding that is not read.
/// A PDF with no readable text in it, which may be a scan.
pub const TEXT_STATE_PDF_NO_TEXT: &str = "pdf_no_text";
pub const TEXT_STATE_ENCODING: &str = "encoding";

/// items.id=1090: an imported image waiting to be read.
#[derive(Debug, Clone)]
pub struct PendingImage {
    pub id: String,
    pub storage_path: String,
    pub storage_version: i32,
    /// Reads that have failed so far.
    pub tries: i64,
}

/// items.id=1090: the Persona's images waiting to be read, oldest first.
pub async fn pending_images(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
) -> Result<Vec<PendingImage>, OutputStoreError> {
    let mut conn = open_outputs_db(user_id, persona_id, key_hex).await?;
    let rows = sqlx::query(
        "SELECT id, storage_path, storage_version,
                COALESCE(json_extract(extra_metadata, '$.text_tries'), 0) AS tries
         FROM outputs
         WHERE source = 'external_ingested'
           AND deleted_at IS NULL
           AND storage_path IS NOT NULL
           AND json_extract(extra_metadata, '$.text_state') = ?
         ORDER BY created_at, rowid",
    )
    .bind(TEXT_STATE_IMAGE_PENDING)
    .fetch_all(&mut conn)
    .await?;
    rows.iter()
        .map(|r| {
            Ok(PendingImage {
                id: r.try_get("id")?,
                storage_path: r.try_get("storage_path")?,
                storage_version: r.try_get("storage_version")?,
                tries: r.try_get("tries")?,
            })
        })
        .collect()
}

/// items.id=1090: why a document has no searchable text, or None.
pub async fn text_state(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    output_id: &str,
) -> Result<Option<String>, OutputStoreError> {
    let mut conn = open_outputs_db(user_id, persona_id, key_hex).await?;
    let row = sqlx::query(
        "SELECT json_extract(extra_metadata, '$.text_state') AS state
         FROM outputs WHERE id = ?",
    )
    .bind(output_id)
    .fetch_optional(&mut conn)
    .await?;
    Ok(match row {
        Some(r) => r.try_get("state")?,
        None => None,
    })
}

/// items.id=1090: counts a failed read of an image; `give_up` also stops it
/// being tried again.
pub async fn note_failed_image_read(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    output_id: &str,
    give_up: bool,
) -> Result<(), OutputStoreError> {
    let state = if give_up {
        TEXT_STATE_IMAGE_FAILED
    } else {
        TEXT_STATE_IMAGE_PENDING
    };
    let mut conn = open_outputs_db(user_id, persona_id, key_hex).await?;
    sqlx::query(
        "UPDATE outputs
         SET extra_metadata = json_set(extra_metadata,
                 '$.text_state', ?,
                 '$.text_tries', COALESCE(json_extract(extra_metadata, '$.text_tries'), 0) + 1),
             updated_at = ?
         WHERE id = ? AND source = 'external_ingested' AND deleted_at IS NULL",
    )
    .bind(state)
    .bind(crate::providers::utils::now())
    .bind(output_id)
    .execute(&mut conn)
    .await?;
    Ok(())
}

/// Stores the text the image reader found in an imported image (items.id=150
/// Part 2) and clears its waiting mark in the same write (items.id=1090);
/// `None` is an image with no text. The outputs_fts trigger fires on this
/// UPDATE, so the row becomes searchable. The `source` guard mirrors
/// bump_ingested_document_version's own guard below.
///
/// A deleted row is left alone (items.id=643, decisions.id=859): the read can
/// finish after the user deleted the document, and its text must not come
/// back. Matching no row is Ok.
pub async fn backfill_ingested_content(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    output_id: &str,
    content: Option<&str>,
) -> Result<(), OutputStoreError> {
    let timestamp = crate::providers::utils::now();
    let mut conn = open_outputs_db(user_id, persona_id, key_hex).await?;

    sqlx::query(
        "UPDATE outputs
         SET content = COALESCE(?, content),
             extra_metadata = json_remove(extra_metadata, '$.text_state', '$.text_tries'),
             updated_at = ?
         WHERE id = ? AND source = 'external_ingested' AND deleted_at IS NULL",
    )
    .bind(content)
    .bind(&timestamp)
    .bind(output_id)
    .execute(&mut conn)
    .await?;

    Ok(())
}

/// Record an edited version of an ingested document: bumps storage_version
/// and repoints storage_path at the new file. Prior version files are NOT
/// deleted here -- the caller writes the new encrypted blob to its own
/// v{n}.enc path before calling this; old version files stay on disk as
/// history. Returns the new storage_version. (No production caller exists
/// yet; commands/ingest.rs only writes version 1.)
///
/// Contract for that caller (items.id=640): the blob is encrypted with
/// ingest_blob::write_encrypted_blob at version (current storage_version
/// plus one), which must equal the value this returns. The version is bound into
/// the blob's AAD and get_ingested_document_bytes reads with the row's
/// storage_version, so a mismatch fails decryption rather than serving the
/// wrong bytes.
pub async fn bump_ingested_document_version(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    output_id: &str,
    new_storage_path: &str,
) -> Result<i32, OutputStoreError> {
    let mut conn = open_outputs_db(user_id, persona_id, key_hex).await?;
    let timestamp = crate::providers::utils::now();

    let row = sqlx::query(
        // items.id=596: the stored content hash describes version 1 only, so a new
        // version drops it (a later import is never matched against content the
        // document no longer has).
        "UPDATE outputs
         SET storage_version = storage_version + 1,
             storage_path = ?,
             updated_at = ?,
             extra_metadata = json_remove(extra_metadata, '$.content_sha256')
         WHERE id = ? AND source = 'external_ingested'
         RETURNING storage_version",
    )
    .bind(new_storage_path)
    .bind(&timestamp)
    .bind(output_id)
    .fetch_optional(&mut conn)
    .await?;

    match row {
        Some(r) => Ok(r.try_get::<i64, _>("storage_version")? as i32),
        None => Err(OutputStoreError::Validation(format!(
            "no ingested document with id '{output_id}' to version"
        ))),
    }
}

// ---------------------------------------------------------------------------
// Document relationship + export lifecycle (items.id=556, decisions.id=826)
// ---------------------------------------------------------------------------

/// Wires the Library "Update active document" action (items.id=557):
/// `new_output_id` becomes the canonical version, `previous_output_id` is
/// the record it supersedes. Sets `document_relationship='update'` on
/// `new_output_id` and `superseded_by=new_output_id` on `previous_output_id`
/// -- exactly decisions.id=422's own definition of the `update` relationship
/// type ("prior version remains finalized but gets superseded_by set; new
/// version becomes canonical"). `parent_output_id` is untouched -- that
/// field belongs to `fork`, not `update` (decisions.id=422).
///
/// No `source` check anywhere here: works in either direction (an ingested
/// document can supersede a qr_generated one and vice versa), the
/// decoupling decisions.id=826 asked for.
pub async fn update_active_document(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    new_output_id: &str,
    previous_output_id: &str,
) -> Result<(), OutputStoreError> {
    if new_output_id == previous_output_id {
        return Err(OutputStoreError::Validation(
            "new_output_id and previous_output_id must differ".to_string(),
        ));
    }

    let mut conn = open_outputs_db(user_id, persona_id, key_hex).await?;
    update_active_document_conn(&mut conn, new_output_id, previous_output_id).await
}

/// items.id=908: takes back a version that the chat could not show: the previous
/// document is current again and the new row is removed. Removing a row that was
/// never written is not an error.
pub async fn retract_version(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    new_output_id: &str,
    previous_output_id: &str,
) -> Result<(), OutputStoreError> {
    let mut conn = open_outputs_db(user_id, persona_id, key_hex).await?;
    sqlx::query("UPDATE outputs SET superseded_by = NULL WHERE id = ? AND superseded_by = ?")
        .bind(previous_output_id)
        .bind(new_output_id)
        .execute(&mut conn)
        .await?;
    sqlx::query("DELETE FROM outputs WHERE id = ?")
        .bind(new_output_id)
        .execute(&mut conn)
        .await?;
    Ok(())
}

/// The savepoint body of `update_active_document`, on a caller-supplied
/// connection (its only production caller passes the one-shot outputs.db
/// connection) so a test can see what state the connection is left in.
async fn update_active_document_conn(
    conn: &mut SqliteConnection,
    new_output_id: &str,
    previous_output_id: &str,
) -> Result<(), OutputStoreError> {
    let timestamp = crate::providers::utils::now();

    sqlx::query("SAVEPOINT update_active_document_sp")
        .execute(&mut *conn)
        .await?;

    // Everything after the SAVEPOINT, RELEASE included, runs in one block so
    // that an error from any statement (not only the validation returns)
    // reaches the rollback below instead of leaving the savepoint open
    // (items.id=822).
    let step: Result<(), OutputStoreError> = async {
        let new_row = sqlx::query(
            "UPDATE outputs SET document_relationship = 'update', updated_at = ?
             WHERE id = ? RETURNING id",
        )
        .bind(&timestamp)
        .bind(new_output_id)
        .fetch_optional(&mut *conn)
        .await?;

        if new_row.is_none() {
            return Err(OutputStoreError::Validation(format!(
                "no such output: '{new_output_id}'"
            )));
        }

        let prev_row = sqlx::query(
            "UPDATE outputs SET superseded_by = ?, updated_at = ?
             WHERE id = ? RETURNING id",
        )
        .bind(new_output_id)
        .bind(&timestamp)
        .bind(previous_output_id)
        .fetch_optional(&mut *conn)
        .await?;

        if prev_row.is_none() {
            return Err(OutputStoreError::Validation(format!(
                "no such output: '{previous_output_id}'"
            )));
        }

        sqlx::query("RELEASE update_active_document_sp")
            .execute(&mut *conn)
            .await?;

        Ok(())
    }
    .await;

    if let Err(e) = step {
        rollback_to_and_release(&mut *conn, "update_active_document_sp").await;
        return Err(e);
    }
    Ok(())
}

/// Stamps a saved export (decisions.id=421/826, items.id=1051): sets
/// `exported_at`. A finalized document becomes potentially-stale; a draft and
/// every other status stay as they are.
pub async fn mark_exported(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    output_id: &str,
) -> Result<(), OutputStoreError> {
    let mut conn = open_outputs_db(user_id, persona_id, key_hex).await?;
    let timestamp = crate::providers::utils::now();
    let done = sqlx::query(
        "UPDATE outputs
         SET status = CASE status WHEN 'finalized' THEN 'potentially-stale' ELSE status END,
             exported_at = ?, updated_at = ?
         WHERE id = ? AND deleted_at IS NULL",
    )
    .bind(&timestamp)
    .bind(&timestamp)
    .bind(output_id)
    .execute(&mut conn)
    .await?;
    if done.rows_affected() == 0 {
        return Err(OutputStoreError::Validation(format!(
            "no such output: '{output_id}'"
        )));
    }
    Ok(())
}

/// Reverse of mark_exported (decisions.id=421/826): fires the
/// potentially-stale -> finalized transition on return/re-import and clears
/// `exported_at`. Standalone primitive -- this codebase has no
/// `import_external_draft` flow yet to wire it into (out of this item's
/// scope; see items.id=559), but the column-clearing contract holds
/// regardless of what eventually calls it.
pub async fn return_output_from_export(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    output_id: &str,
) -> Result<(), OutputStoreError> {
    let mut conn = open_outputs_db(user_id, persona_id, key_hex).await?;
    let timestamp = crate::providers::utils::now();

    let status: Option<String> = sqlx::query("SELECT status FROM outputs WHERE id = ?")
        .bind(output_id)
        .fetch_optional(&mut conn)
        .await?
        .map(|r| r.try_get("status"))
        .transpose()?;

    match status.as_deref() {
        None => {
            return Err(OutputStoreError::Validation(format!(
                "no such output: '{output_id}'"
            )))
        }
        Some("potentially-stale") => {}
        Some(other) => {
            return Err(OutputStoreError::Validation(format!(
                "cannot return output in status '{other}': must be potentially-stale"
            )))
        }
    }

    sqlx::query(
        "UPDATE outputs SET status = 'finalized', exported_at = NULL, updated_at = ?
         WHERE id = ?",
    )
    .bind(&timestamp)
    .bind(output_id)
    .execute(&mut conn)
    .await?;

    Ok(())
}

// ---------------------------------------------------------------------------
// Archive and restore (items.id=560)
// ---------------------------------------------------------------------------

/// items.id=560: the extra_metadata key that holds the status an output had when
/// it was archived, so restore can put it back. No schema change: the four-state
/// status column (outputs_007.sql) cannot hold it, extra_metadata (a JSON object
/// on every row) can. Removed again on restore.
pub const ARCHIVED_FROM_KEY: &str = "archived_from";

/// The statuses archive may record and restore may put back: every status but
/// 'archived' itself (outputs_007.sql CHECK).
pub const RESTORABLE_STATUSES: &[&str] = &["draft", "finalized", "potentially-stale"];

/// What archive_output / restore_output did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArchiveChange {
    /// The status changed; restore names the status it put back.
    Changed { status: String },
    /// Nothing to do: already archived (archive) or not archived (restore).
    Unchanged,
}

/// items.id=560: user-initiated any -> archived (decisions.id=421: excluded from
/// the default Library view, reversible only by an explicit restore). Records
/// the current status under ARCHIVED_FROM_KEY in the same statement (SQLite
/// evaluates every SET expression against the row as it was). A deleted row is
/// not archived. Err(Validation) for an id with no row; Unchanged when already
/// archived, so a repeated press records nothing over the first status.
pub(crate) async fn archive_output_conn(
    conn: &mut SqliteConnection,
    output_id: &str,
) -> Result<ArchiveChange, OutputStoreError> {
    let timestamp = crate::providers::utils::now();
    let changed = sqlx::query(
        "UPDATE outputs
         SET status = 'archived',
             extra_metadata = json_set(extra_metadata, '$.archived_from', status),
             updated_at = ?
         WHERE id = ? AND status != 'archived' AND deleted_at IS NULL",
    )
    .bind(&timestamp)
    .bind(output_id)
    .execute(&mut *conn)
    .await?
    .rows_affected();
    if changed > 0 {
        return Ok(ArchiveChange::Changed {
            status: "archived".to_owned(),
        });
    }
    archive_noop_or_missing(conn, output_id).await
}

/// items.id=560: archived -> the status it had when archived (ARCHIVED_FROM_KEY,
/// then removed). A row archived without a recorded status (the outputs_007
/// backfill of old deleted rows, which are also deleted and so never restored
/// here, or any other writer) goes back to the status its source starts in:
/// 'finalized' for an import (save_ingested_output), 'draft' for a generated
/// output (save_output). A recorded value outside RESTORABLE_STATUSES is
/// treated the same way. A deleted row is not restored. Err(Validation) for an
/// id with no row; Unchanged when it is not archived.
pub(crate) async fn restore_output_conn(
    conn: &mut SqliteConnection,
    output_id: &str,
) -> Result<ArchiveChange, OutputStoreError> {
    let timestamp = crate::providers::utils::now();
    let restored: Option<String> = sqlx::query_scalar(
        "UPDATE outputs
         SET status = CASE
                 WHEN json_extract(extra_metadata, '$.archived_from')
                      IN ('draft', 'finalized', 'potentially-stale')
                     THEN json_extract(extra_metadata, '$.archived_from')
                 WHEN source = 'external_ingested' THEN 'finalized'
                 ELSE 'draft'
             END,
             extra_metadata = json_remove(extra_metadata, '$.archived_from'),
             updated_at = ?
         WHERE id = ? AND status = 'archived' AND deleted_at IS NULL
         RETURNING status",
    )
    .bind(&timestamp)
    .bind(output_id)
    .fetch_optional(&mut *conn)
    .await?;
    match restored {
        Some(status) => Ok(ArchiveChange::Changed { status }),
        None => archive_noop_or_missing(conn, output_id).await,
    }
}

/// Unchanged for a row that exists, Err(Validation) for one that does not.
async fn archive_noop_or_missing(
    conn: &mut SqliteConnection,
    output_id: &str,
) -> Result<ArchiveChange, OutputStoreError> {
    let exists = sqlx::query("SELECT 1 FROM outputs WHERE id = ?")
        .bind(output_id)
        .fetch_optional(&mut *conn)
        .await?
        .is_some();
    if exists {
        Ok(ArchiveChange::Unchanged)
    } else {
        Err(OutputStoreError::Validation(format!(
            "no such output: '{output_id}'"
        )))
    }
}

/// items.id=560: archive_output_conn on this Persona's outputs.db.
pub async fn archive_output(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    output_id: &str,
) -> Result<ArchiveChange, OutputStoreError> {
    let mut conn = open_outputs_db(user_id, persona_id, key_hex).await?;
    archive_output_conn(&mut conn, output_id).await
}

/// items.id=560: restore_output_conn on this Persona's outputs.db.
pub async fn restore_output(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    output_id: &str,
) -> Result<ArchiveChange, OutputStoreError> {
    let mut conn = open_outputs_db(user_id, persona_id, key_hex).await?;
    restore_output_conn(&mut conn, output_id).await
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::persistence::migrations::parse_statements;
    use sqlx::sqlite::SqliteConnectOptions;

    const OUTPUTS_SCHEMA: &str = include_str!("../../schema/outputs_001.sql");
    // items.id=406: consent_decisions.category/fact_key/original_text and
    // pf_fact_mentions are added in outputs_005.sql, not outputs_001.sql --
    // this in-memory test DB must apply both (005 only touches tables 001
    // already defines, so no need for 002/003 in between).
    const OUTPUTS_SCHEMA_V5: &str = include_str!("../../schema/outputs_005.sql");
    // items.id=559: outputs_007.sql's table rebuild (INSERT INTO outputs_new
    // ... SELECT ... FROM outputs) selects source/project_entity_id/
    // focus_slug/storage_path/storage_version/original_filename (004) and
    // pg_scan_* (006) unconditionally -- unlike 005, these are hard
    // prerequisites for 007 to apply cleanly here, not just tables it
    // happens to also touch. 002/003 remain unnecessary (extract_confirm_
    // candidates.source and a focus_runs index, neither read by 007).
    const OUTPUTS_SCHEMA_V4: &str = include_str!("../../schema/outputs_004.sql");
    const OUTPUTS_SCHEMA_V6: &str = include_str!("../../schema/outputs_006.sql");
    const OUTPUTS_SCHEMA_V7: &str = include_str!("../../schema/outputs_007.sql");
    // items.id=556: exported_at is a plain additive column on top of 007's
    // rebuilt table -- no new hard prerequisite beyond 007 itself.
    const OUTPUTS_SCHEMA_V8: &str = include_str!("../../schema/outputs_008.sql");

    async fn test_db() -> SqliteConnection {
        let mut conn = SqliteConnectOptions::new()
            .filename(":memory:")
            .connect()
            .await
            .expect("in-memory connection failed");
        for stmt in parse_statements(OUTPUTS_SCHEMA)
            .into_iter()
            .chain(parse_statements(OUTPUTS_SCHEMA_V4))
            .chain(parse_statements(OUTPUTS_SCHEMA_V5))
            .chain(parse_statements(OUTPUTS_SCHEMA_V6))
            .chain(parse_statements(OUTPUTS_SCHEMA_V7))
            .chain(parse_statements(OUTPUTS_SCHEMA_V8))
        {
            sqlx::query(&stmt)
                .execute(&mut conn)
                .await
                .unwrap_or_else(|e| panic!("schema statement failed: {e}\n{stmt}"));
        }
        conn
    }

    /// Insert a focus_run and one output row directly, bypassing
    /// save_output (which requires a real outputs.db path). Returns the
    /// output id.
    async fn seed_output(conn: &mut SqliteConnection, content: &str) -> String {
        let run_id = uuid::Uuid::new_v4().to_string();
        let output_id = uuid::Uuid::new_v4().to_string();
        let now = "2026-07-26T00:00:00Z";

        sqlx::query(
            "INSERT INTO focus_runs (id, focus_id, status, started_at)
             VALUES (?, 'focus-1', 'complete', ?)",
        )
        .bind(&run_id)
        .bind(now)
        .execute(&mut *conn)
        .await
        .expect("focus_runs insert failed");

        sqlx::query(
            "INSERT INTO outputs
             (id, focus_run_id, output_type, content, sensitivity,
              status, created_at, updated_at)
             VALUES (?, ?, 'note', ?, 'general', 'draft', ?, ?)",
        )
        .bind(&output_id)
        .bind(&run_id)
        .bind(content)
        .bind(now)
        .bind(now)
        .execute(&mut *conn)
        .await
        .expect("outputs insert failed");

        output_id
    }

    /// Insert a bare focus_run row directly. Returns the run id.
    async fn seed_focus_run(conn: &mut SqliteConnection) -> String {
        let run_id = uuid::Uuid::new_v4().to_string();
        sqlx::query(
            "INSERT INTO focus_runs (id, focus_id, status, started_at)
             VALUES (?, 'focus-1', 'complete', '2026-08-03T00:00:00Z')",
        )
        .bind(&run_id)
        .execute(&mut *conn)
        .await
        .expect("focus_runs insert failed");
        run_id
    }

    // -- items.id=560: archive and restore ------------------------------------

    async fn status_and_meta(conn: &mut SqliteConnection, id: &str) -> (String, serde_json::Value) {
        let row = sqlx::query("SELECT status, extra_metadata FROM outputs WHERE id = ?")
            .bind(id)
            .fetch_one(&mut *conn)
            .await
            .unwrap();
        let meta: String = row.get("extra_metadata");
        (row.get("status"), serde_json::from_str(&meta).unwrap())
    }

    async fn set_status(conn: &mut SqliteConnection, id: &str, status: &str) {
        sqlx::query("UPDATE outputs SET status = ? WHERE id = ?")
            .bind(status)
            .bind(id)
            .execute(&mut *conn)
            .await
            .unwrap();
    }

    /// Each of the three statuses comes back after archive then restore, and the
    /// recorded status is removed again.
    #[tokio::test]
    async fn restore_puts_back_the_status_the_output_had_when_archived() {
        let mut conn = test_db().await;
        for status in RESTORABLE_STATUSES {
            let id = seed_output(&mut conn, "text").await;
            set_status(&mut conn, &id, status).await;
            assert_eq!(
                archive_output_conn(&mut conn, &id).await.unwrap(),
                ArchiveChange::Changed {
                    status: "archived".to_owned()
                }
            );
            let (now, meta) = status_and_meta(&mut conn, &id).await;
            assert_eq!(now, "archived");
            assert_eq!(meta["archived_from"], *status);
            assert_eq!(
                restore_output_conn(&mut conn, &id).await.unwrap(),
                ArchiveChange::Changed {
                    status: (*status).to_owned()
                }
            );
            let (back, meta) = status_and_meta(&mut conn, &id).await;
            assert_eq!(back, *status);
            assert!(meta.get("archived_from").is_none(), "{meta}");
        }
    }

    /// Other extra_metadata keys survive both changes.
    #[tokio::test]
    async fn archive_and_restore_keep_the_other_metadata() {
        let mut conn = test_db().await;
        let id = seed_output(&mut conn, "text").await;
        sqlx::query(
            "UPDATE outputs SET extra_metadata = '{\"producing_model_id\":\"m\"}' WHERE id = ?",
        )
        .bind(&id)
        .execute(&mut conn)
        .await
        .unwrap();
        archive_output_conn(&mut conn, &id).await.unwrap();
        restore_output_conn(&mut conn, &id).await.unwrap();
        let (_, meta) = status_and_meta(&mut conn, &id).await;
        assert_eq!(meta, serde_json::json!({"producing_model_id": "m"}));
    }

    /// A second archive records nothing over the first status; restoring a row
    /// that is not archived changes nothing.
    #[tokio::test]
    async fn repeats_change_nothing() {
        let mut conn = test_db().await;
        let id = seed_output(&mut conn, "text").await;
        set_status(&mut conn, &id, "finalized").await;
        archive_output_conn(&mut conn, &id).await.unwrap();
        assert_eq!(
            archive_output_conn(&mut conn, &id).await.unwrap(),
            ArchiveChange::Unchanged
        );
        assert_eq!(
            status_and_meta(&mut conn, &id).await.1["archived_from"],
            "finalized"
        );
        restore_output_conn(&mut conn, &id).await.unwrap();
        assert_eq!(
            restore_output_conn(&mut conn, &id).await.unwrap(),
            ArchiveChange::Unchanged
        );
        assert_eq!(status_and_meta(&mut conn, &id).await.0, "finalized");
    }

    /// With no recorded status (or a bad one), a row goes back to its source's
    /// first status: 'draft' for a generated output, 'finalized' for an import.
    #[tokio::test]
    async fn an_archive_with_no_recorded_status_restores_to_the_sources_first_status() {
        let mut conn = test_db().await;
        let generated = seed_output(&mut conn, "text").await;
        let imported = seed_output(&mut conn, "text").await;
        let bad = seed_output(&mut conn, "text").await;
        sqlx::query("UPDATE outputs SET source = 'external_ingested' WHERE id = ?")
            .bind(&imported)
            .execute(&mut conn)
            .await
            .unwrap();
        for id in [&generated, &imported] {
            set_status(&mut conn, id, "archived").await;
        }
        set_status(&mut conn, &bad, "archived").await;
        sqlx::query(
            "UPDATE outputs SET extra_metadata = '{\"archived_from\":\"deleted\"}' WHERE id = ?",
        )
        .bind(&bad)
        .execute(&mut conn)
        .await
        .unwrap();
        for (id, want) in [
            (&generated, "draft"),
            (&imported, "finalized"),
            (&bad, "draft"),
        ] {
            assert_eq!(
                restore_output_conn(&mut conn, id).await.unwrap(),
                ArchiveChange::Changed {
                    status: want.to_owned()
                }
            );
        }
    }

    /// A deleted row is neither archived nor restored; an unknown id is an error.
    #[tokio::test]
    async fn a_deleted_or_unknown_output_is_not_archived_or_restored() {
        let mut conn = test_db().await;
        let id = seed_output(&mut conn, "text").await;
        delete_output_conn(&mut conn, &id).await.unwrap();
        assert_eq!(
            archive_output_conn(&mut conn, &id).await.unwrap(),
            ArchiveChange::Unchanged
        );
        assert_ne!(status_and_meta(&mut conn, &id).await.0, "archived");
        set_status(&mut conn, &id, "archived").await;
        assert_eq!(
            restore_output_conn(&mut conn, &id).await.unwrap(),
            ArchiveChange::Unchanged
        );
        assert!(matches!(
            archive_output_conn(&mut conn, "no-such-id").await,
            Err(OutputStoreError::Validation(_))
        ));
        assert!(matches!(
            restore_output_conn(&mut conn, "no-such-id").await,
            Err(OutputStoreError::Validation(_))
        ));
    }

    /// The Library's default list leaves an archived output out and shows it
    /// again once restored (decisions.id=421).
    #[tokio::test]
    async fn the_default_library_list_follows_archive_and_restore() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());
        let (user, persona) = ("archive-user", "archive-persona");
        let verify = async {
            test_seed_focus_run(user, persona, INGEST_KEY_HEX, "run-a", "f")
                .await
                .unwrap();
            save_output(
                user,
                persona,
                INGEST_KEY_HEX,
                "run-a",
                "note",
                "text",
                "general",
                Some("o-a"),
                None,
            )
            .await
            .unwrap();
            let listed = |rows: Vec<OutputRecord>| rows.iter().any(|r| r.id == "o-a");
            let rows = list_outputs(user, persona, INGEST_KEY_HEX, None, None, None, None)
                .await
                .unwrap();
            assert!(listed(rows));
            archive_output(user, persona, INGEST_KEY_HEX, "o-a")
                .await
                .unwrap();
            let rows = list_outputs(user, persona, INGEST_KEY_HEX, None, None, None, None)
                .await
                .unwrap();
            assert!(!listed(rows), "archived is left out of the default list");
            assert_eq!(
                restore_output(user, persona, INGEST_KEY_HEX, "o-a")
                    .await
                    .unwrap(),
                ArchiveChange::Changed {
                    status: "draft".to_owned()
                }
            );
            let rows = list_outputs(user, persona, INGEST_KEY_HEX, None, None, None, None)
                .await
                .unwrap();
            assert!(listed(rows));
        };
        verify.await;
        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }
    }

    #[tokio::test]
    async fn delete_output_conn_zeroes_content_and_marks_deleted_without_removing_row() {
        let mut conn = test_db().await;
        let output_id = seed_output(&mut conn, "sensitive output text").await;

        delete_output_conn(&mut conn, &output_id)
            .await
            .expect("delete_output_conn failed");

        let row = sqlx::query("SELECT content, deleted_at FROM outputs WHERE id = ?")
            .bind(&output_id)
            .fetch_optional(&mut conn)
            .await
            .expect("query failed")
            .expect("row must still exist — never hard-deleted");

        let content: String = row.try_get("content").unwrap();
        let deleted_at: Option<String> = row.try_get("deleted_at").unwrap();
        assert_eq!(content, "", "content must be zeroed");
        assert!(deleted_at.is_some(), "deleted_at must be set");
    }

    #[tokio::test]
    async fn delete_output_conn_changes_nothing_when_the_second_update_fails() {
        let mut conn = test_db().await;
        let output_id = seed_output(&mut conn, "sensitive output text").await;
        sqlx::query(
            "CREATE TRIGGER refuse_delete_mark BEFORE UPDATE OF deleted_at ON outputs
             BEGIN SELECT RAISE(ABORT, 'refused'); END",
        )
        .execute(&mut conn)
        .await
        .unwrap();

        assert!(delete_output_conn(&mut conn, &output_id).await.is_err());

        let (content, deleted_at): (String, Option<String>) =
            sqlx::query_as("SELECT content, deleted_at FROM outputs WHERE id = ?")
                .bind(&output_id)
                .fetch_one(&mut conn)
                .await
                .unwrap();
        assert_eq!(content, "sensitive output text");
        assert!(deleted_at.is_none());
    }

    #[tokio::test]
    async fn delete_output_conn_removes_row_from_fts_index() {
        let mut conn = test_db().await;
        let output_id = seed_output(&mut conn, "findable via fts search term").await;

        // Sanity check: findable before delete.
        let before =
            sqlx::query("SELECT rowid FROM outputs_fts WHERE outputs_fts MATCH 'findable'")
                .fetch_all(&mut conn)
                .await
                .expect("fts query failed");
        assert!(
            !before.is_empty(),
            "seeded output must be findable before delete"
        );

        delete_output_conn(&mut conn, &output_id)
            .await
            .expect("delete_output_conn failed");

        let after = sqlx::query("SELECT rowid FROM outputs_fts WHERE outputs_fts MATCH 'findable'")
            .fetch_all(&mut conn)
            .await
            .expect("fts query failed");
        assert!(
            after.is_empty(),
            "deleted output's content must no longer be searchable"
        );
    }

    #[tokio::test]
    async fn delete_output_conn_on_nonexistent_id_is_a_noop_not_an_error() {
        let mut conn = test_db().await;
        let result = delete_output_conn(&mut conn, "does-not-exist").await;
        assert!(result.is_ok(), "deleting a nonexistent id must not error");
    }

    #[tokio::test]
    async fn outputs_007_migration_preserves_fts_and_backfills_status_correctly() {
        // Builds the outputs.db schema as it existed immediately before
        // outputs_007.sql (001+004+005+006 -- the two-state active/deleted
        // status world), seeds one 'active' row and one 'deleted' row
        // directly against that schema, then applies 007 on top. This is
        // the only way to exercise the table rebuild's rowid reassignment
        // against the outputs_fts external-content index -- test_db() above
        // builds the fully-migrated schema fresh, so it never has a
        // pre-existing row at migration time and would not catch a rowid
        // desync regression, nor the value-mapped backfill.
        let mut conn = SqliteConnectOptions::new()
            .filename(":memory:")
            .connect()
            .await
            .expect("in-memory connection failed");
        for stmt in parse_statements(OUTPUTS_SCHEMA)
            .into_iter()
            .chain(parse_statements(OUTPUTS_SCHEMA_V4))
            .chain(parse_statements(OUTPUTS_SCHEMA_V5))
            .chain(parse_statements(OUTPUTS_SCHEMA_V6))
        {
            sqlx::query(&stmt)
                .execute(&mut conn)
                .await
                .unwrap_or_else(|e| panic!("pre-007 schema statement failed: {e}\n{stmt}"));
        }

        let run_id = uuid::Uuid::new_v4().to_string();
        let now = "2026-07-26T00:00:00Z";
        sqlx::query(
            "INSERT INTO focus_runs (id, focus_id, status, started_at)
             VALUES (?, 'focus-1', 'complete', ?)",
        )
        .bind(&run_id)
        .bind(now)
        .execute(&mut conn)
        .await
        .expect("focus_runs insert failed");

        let active_id = uuid::Uuid::new_v4().to_string();
        sqlx::query(
            "INSERT INTO outputs
             (id, focus_run_id, output_type, content, sensitivity,
              status, created_at, updated_at)
             VALUES (?, ?, 'note', 'findable pre-migration content', 'general',
                     'active', ?, ?)",
        )
        .bind(&active_id)
        .bind(&run_id)
        .bind(now)
        .bind(now)
        .execute(&mut conn)
        .await
        .expect("active-row outputs insert failed");

        let deleted_id = uuid::Uuid::new_v4().to_string();
        let deleted_at_ts = "2026-08-01T00:00:00Z";
        sqlx::query(
            "INSERT INTO outputs
             (id, focus_run_id, output_type, content, sensitivity,
              status, created_at, updated_at)
             VALUES (?, ?, 'note', '', 'general', 'deleted', ?, ?)",
        )
        .bind(&deleted_id)
        .bind(&run_id)
        .bind(now)
        .bind(deleted_at_ts)
        .execute(&mut conn)
        .await
        .expect("deleted-row outputs insert failed");

        for stmt in parse_statements(OUTPUTS_SCHEMA_V7) {
            sqlx::query(&stmt)
                .execute(&mut conn)
                .await
                .unwrap_or_else(|e| panic!("outputs_007.sql statement failed: {e}\n{stmt}"));
        }

        let found = sqlx::query("SELECT rowid FROM outputs_fts WHERE outputs_fts MATCH 'findable'")
            .fetch_all(&mut conn)
            .await
            .expect("fts query failed");
        assert!(
            !found.is_empty(),
            "pre-existing row's content must remain findable via FTS after the outputs_007 rebuild"
        );

        let active_row = sqlx::query("SELECT status, deleted_at FROM outputs WHERE id = ?")
            .bind(&active_id)
            .fetch_one(&mut conn)
            .await
            .expect("active row must survive the migration");
        let active_status: String = active_row.try_get("status").unwrap();
        let active_deleted_at: Option<String> = active_row.try_get("deleted_at").unwrap();
        assert_eq!(
            active_status, "finalized",
            "pre-existing 'active' row must be backfilled to 'finalized'"
        );
        assert!(
            active_deleted_at.is_none(),
            "pre-existing 'active' row must not gain a deleted_at"
        );

        let deleted_row = sqlx::query("SELECT status, deleted_at FROM outputs WHERE id = ?")
            .bind(&deleted_id)
            .fetch_one(&mut conn)
            .await
            .expect("deleted row must survive the migration");
        let deleted_status: String = deleted_row.try_get("status").unwrap();
        let deleted_deleted_at: Option<String> = deleted_row.try_get("deleted_at").unwrap();
        assert_eq!(
            deleted_status, "archived",
            "pre-existing 'deleted' row must be backfilled to 'archived'"
        );
        assert_eq!(
            deleted_deleted_at.as_deref(),
            Some(deleted_at_ts),
            "pre-existing 'deleted' row's deleted_at must be backfilled from its updated_at"
        );
    }

    /// items.id=822: an error from the first UPDATE must not leave the
    /// connection inside the savepoint's transaction.
    #[tokio::test]
    async fn a_failed_update_active_document_leaves_the_connection_outside_a_transaction() {
        let mut conn = test_db().await;
        let old_id = seed_output(&mut conn, "old").await;
        let new_id = seed_output(&mut conn, "new").await;
        sqlx::query(
            "CREATE TRIGGER fail_first_update BEFORE UPDATE ON outputs
             BEGIN SELECT RAISE(ABORT, 'injected'); END",
        )
        .execute(&mut conn)
        .await
        .unwrap();

        let result = update_active_document_conn(&mut conn, &new_id, &old_id).await;
        assert!(
            matches!(result, Err(OutputStoreError::Database(_))),
            "{result:?}"
        );

        // BEGIN fails inside a transaction, so this proves none is open.
        sqlx::query("BEGIN")
            .execute(&mut conn)
            .await
            .expect("the connection must be outside any transaction");
        sqlx::query("ROLLBACK").execute(&mut conn).await.unwrap();
    }

    const ONE_DECISION: &str = r#"[
        {"span_id": "s1", "decision": "generalize", "category": "private_email",
         "suggestion_text": "[email]", "user_modified_text": null, "fact_key": null}
    ]"#;

    #[tokio::test]
    async fn copy_review_decisions_fail_fk_without_stub_run_and_succeed_with_it() {
        let mut conn = test_db().await;
        let run_id = format!("{COPY_REVIEW_RUN_ID_PREFIX}persona-1-2026-10-04T00:00:00Z");

        // The reason ensure_copy_review_run_conn exists: no focus_runs row for
        // the synthetic key -> consent_decisions FK rejects the write.
        assert!(
            write_element_consent_decisions_conn(&mut conn, &run_id, ONE_DECISION)
                .await
                .is_err(),
            "decisions for a synthetic copy key must fail the focus_runs FK without a stub row"
        );

        ensure_copy_review_run_conn(&mut conn, &run_id)
            .await
            .expect("stub run insert failed");
        // Idempotent for the same key.
        ensure_copy_review_run_conn(&mut conn, &run_id)
            .await
            .expect("second stub insert must be a no-op");
        write_element_consent_decisions_conn(&mut conn, &run_id, ONE_DECISION)
            .await
            .expect("decisions must write once the stub run exists");

        let row = sqlx::query("SELECT focus_id, status FROM focus_runs WHERE id = ?")
            .bind(&run_id)
            .fetch_one(&mut conn)
            .await
            .expect("stub run must exist");
        assert_eq!(
            row.try_get::<String, _>("focus_id").unwrap(),
            COPY_REVIEW_FOCUS_ID
        );
        assert_eq!(row.try_get::<String, _>("status").unwrap(), "complete");
    }

    #[tokio::test]
    async fn copy_review_stub_run_rejects_non_copy_keys() {
        let mut conn = test_db().await;
        let result = ensure_copy_review_run_conn(&mut conn, "some-real-focus-run-id").await;
        assert!(matches!(result, Err(OutputStoreError::Validation(_))));
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM focus_runs")
            .fetch_one(&mut conn)
            .await
            .unwrap();
        assert_eq!(count, 0, "a rejected key must not create a focus_runs row");
    }

    #[tokio::test]
    async fn copy_review_decisions_are_per_copy_not_shared() {
        let mut conn = test_db().await;
        let run_a = format!("{COPY_REVIEW_RUN_ID_PREFIX}p-2026-10-04T00:00:01Z");
        let run_b = format!("{COPY_REVIEW_RUN_ID_PREFIX}p-2026-10-04T00:00:02Z");
        for run in [&run_a, &run_b] {
            ensure_copy_review_run_conn(&mut conn, run).await.unwrap();
        }
        write_element_consent_decisions_conn(&mut conn, &run_a, ONE_DECISION)
            .await
            .unwrap();
        let count_b: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM consent_decisions WHERE focus_run_id = ?")
                .bind(&run_b)
                .fetch_one(&mut conn)
                .await
                .unwrap();
        assert_eq!(
            count_b, 0,
            "a decision on one copy must not appear under another copy's run"
        );
    }

    #[tokio::test]
    async fn write_element_consent_decisions_conn_inserts_one_row_per_element() {
        let mut conn = test_db().await;
        let run_id = seed_focus_run(&mut conn).await;

        // Third element deliberately omits suggestion_text/user_modified_text/
        // fact_key -- the fully-NULL-optionals shape must be accepted, not
        // just the all-fields-populated case. remember relies on its
        // #[serde(default)] (false) when omitted, same reasoning.
        let decisions_json = r#"[
            {"span_id": "span-1", "decision": "generalize", "category": "private_person",
             "suggestion_text": "[person]", "user_modified_text": null, "fact_key": null},
            {"span_id": "span-2", "decision": "release_original", "category": "private_email",
             "suggestion_text": null, "user_modified_text": "edited value",
             "fact_key": "abc123", "remember": "this"},
            {"span_id": "span-3", "decision": "keep_private", "category": "secret",
             "suggestion_text": null, "user_modified_text": null}
        ]"#;

        write_element_consent_decisions_conn(&mut conn, &run_id, decisions_json)
            .await
            .expect("write_element_consent_decisions_conn failed");

        let rows = sqlx::query(
            "SELECT decision, span_id, suggestion_text, user_modified_text,
                    abstraction_tier, save_preference, category, fact_key
             FROM consent_decisions WHERE focus_run_id = ? ORDER BY span_id",
        )
        .bind(&run_id)
        .fetch_all(&mut conn)
        .await
        .expect("query failed");

        assert_eq!(rows.len(), 3, "must insert one row per element");

        let decision: String = rows[0].try_get("decision").unwrap();
        let span_id: String = rows[0].try_get("span_id").unwrap();
        let suggestion_text: Option<String> = rows[0].try_get("suggestion_text").unwrap();
        let category_1: String = rows[0].try_get("category").unwrap();
        let fact_key_1: Option<String> = rows[0].try_get("fact_key").unwrap();
        assert_eq!(decision, "generalize");
        assert_eq!(span_id, "span-1");
        assert_eq!(suggestion_text.as_deref(), Some("[person]"));
        assert_eq!(category_1, "private_person");
        assert!(
            fact_key_1.is_none(),
            "span-1 omitted fact_key -- must persist as NULL"
        );

        // items.id=406: save_preference now carries ElementDecision's own
        // remember flag for element_consent rows (previously always
        // NULL) -- span-2 opted in, span-3 didn't specify (defaults false).
        let save_preference_2: Option<i64> = rows[1].try_get("save_preference").unwrap();
        let fact_key_2: Option<String> = rows[1].try_get("fact_key").unwrap();
        assert_eq!(save_preference_2, Some(1), "span-2 set remember: this");
        assert_eq!(fact_key_2.as_deref(), Some("abc123"));

        let abstraction_tier: Option<i64> = rows[2].try_get("abstraction_tier").unwrap();
        let save_preference: Option<i64> = rows[2].try_get("save_preference").unwrap();
        let suggestion_text_3: Option<String> = rows[2].try_get("suggestion_text").unwrap();
        let user_modified_text_3: Option<String> = rows[2].try_get("user_modified_text").unwrap();
        assert!(abstraction_tier.is_none(), "abstraction_tier must be NULL");
        assert_eq!(
            save_preference,
            Some(0),
            "span-3 omitted remember -- defaults false, not NULL"
        );
        assert!(
            suggestion_text_3.is_none() && user_modified_text_3.is_none(),
            "fully-NULL optional fields must be accepted"
        );
    }

    #[tokio::test]
    async fn write_element_consent_decisions_conn_rejects_empty_array() {
        let mut conn = test_db().await;
        let run_id = seed_focus_run(&mut conn).await;

        let result = write_element_consent_decisions_conn(&mut conn, &run_id, "[]").await;

        match result.unwrap_err() {
            OutputStoreError::Validation(msg) => {
                assert!(msg.contains("at least one"), "unexpected message: {msg}")
            }
            other => panic!("expected Validation variant, got: {other:?}"),
        }

        let count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM consent_decisions")
            .fetch_one(&mut conn)
            .await
            .unwrap();
        assert_eq!(count.0, 0, "no rows may be written on rejection");
    }

    #[tokio::test]
    async fn write_element_consent_decisions_conn_rejects_malformed_json() {
        let mut conn = test_db().await;
        let run_id = seed_focus_run(&mut conn).await;

        let result =
            write_element_consent_decisions_conn(&mut conn, &run_id, "not valid json").await;

        assert!(matches!(result, Err(OutputStoreError::Validation(_))));
    }

    #[tokio::test]
    async fn consent_decisions_check_rejects_element_consent_row_with_invalid_decision() {
        let mut conn = test_db().await;
        let run_id = seed_focus_run(&mut conn).await;

        let result = sqlx::query(
            "INSERT INTO consent_decisions
                 (id, focus_run_id, decision_type, decision, span_id, created_at)
             VALUES ('id-1', ?, 'element_consent', 'not_a_real_decision', 'span-1', 'now')",
        )
        .bind(&run_id)
        .execute(&mut conn)
        .await;

        assert!(
            result.is_err(),
            "CHECK constraint must reject an unrecognized element_consent decision value"
        );
    }

    #[tokio::test]
    async fn consent_decisions_check_rejects_element_consent_row_with_null_span_id() {
        let mut conn = test_db().await;
        let run_id = seed_focus_run(&mut conn).await;

        let result = sqlx::query(
            "INSERT INTO consent_decisions
                 (id, focus_run_id, decision_type, decision, span_id, created_at)
             VALUES ('id-1', ?, 'element_consent', 'generalize', NULL, 'now')",
        )
        .bind(&run_id)
        .execute(&mut conn)
        .await;

        assert!(
            result.is_err(),
            "CHECK constraint must require span_id for element_consent rows"
        );
    }

    #[tokio::test]
    async fn consent_decisions_check_still_accepts_valid_gate3_and_floor_rows() {
        let mut conn = test_db().await;
        let run_id = seed_focus_run(&mut conn).await;

        sqlx::query(
            "INSERT INTO consent_decisions (id, focus_run_id, decision_type, decision, created_at)
             VALUES ('id-gate3', ?, 'gate3', 'approved', 'now')",
        )
        .bind(&run_id)
        .execute(&mut conn)
        .await
        .expect("gate3 row must still satisfy the updated 3-branch CHECK");

        sqlx::query(
            "INSERT INTO consent_decisions
                 (id, focus_run_id, decision_type, decision, abstraction_tier, created_at)
             VALUES ('id-floor', ?, 'floor', 'proceed', 2, 'now')",
        )
        .bind(&run_id)
        .execute(&mut conn)
        .await
        .expect("floor row must still satisfy the updated 3-branch CHECK");
    }

    /// Regression test for items.id=278: open_outputs_db must self-heal a
    /// never-yet-created outputs.db by running migrate_outputs_db() itself,
    /// rather than hard-failing with SQLITE_CANTOPEN -- the same bug class
    /// items.id=275 fixed for shared.db (a single eager call in main.rs's
    /// setup()), applied here at the connection layer instead since
    /// outputs.db is per-user-per-persona, not a single app-wide file
    /// main.rs can migrate eagerly at boot. Deliberately does NOT
    /// pre-create the file or call migrate_outputs_db() anywhere in this
    /// test -- that absence is exactly the fresh-persona, first-access
    /// case under test. Also proves the healed file has a real migrated
    /// schema (not just an empty file) by querying a real table.
    #[tokio::test]
    async fn open_outputs_db_self_heals_a_never_created_file() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());
        let user_id = "self-heal-user";
        let persona_id = "self-heal-persona";
        let key_hex = "deadbeef00112233445566778899aabbccddeeff00112233445566778899aabb";

        let db_path = get_outputs_db_path(user_id, persona_id).unwrap();
        assert!(
            !db_path.exists(),
            "test setup must start with no db file -- that's the fresh-persona case under test"
        );

        let result = open_outputs_db(user_id, persona_id, key_hex).await;

        {
            let mut conn = result.expect(
                "open_outputs_db must self-heal a fresh persona's never-created \
                 outputs.db, not hard-fail",
            );
            let row = sqlx::query("SELECT COUNT(*) AS n FROM outputs")
                .fetch_one(&mut conn)
                .await
                .expect("outputs table must exist after self-heal migration");
            let n: i64 = row.try_get("n").unwrap();
            assert_eq!(n, 0);
        }

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }
    }

    /// Regression test for items.id=412 (live verification pass, same bug
    /// class as message_store.rs's open_messages_db_heals_a_pre_existing_v1_
    /// only_database and personal_store.rs's open_personal_db_heals_a_pre_
    /// existing_v1_only_database): open_outputs_db used to call
    /// migrate_outputs_db ONLY when the file didn't exist yet
    /// ("if !db_path.exists()"), so an outputs.db created before
    /// outputs_004.sql's `source` column landed stayed stuck on its
    /// original schema forever, no matter how many times the app reopened
    /// it -- confirmed live against a real pre-existing dev account
    /// ("no such column: o.source" from list_outputs). Hand-builds that
    /// stale pre-outputs_004 shape directly against a real encrypted file
    /// (SCHEMA_FILES is a compile-time static that always includes v4+ now,
    /// so migrate_outputs_db itself can't produce a deliberately-stale
    /// fixture).
    #[tokio::test]
    async fn open_outputs_db_heals_a_pre_existing_database_missing_the_source_column() {
        const OUTPUTS_001_SCHEMA: &str = include_str!("../../schema/outputs_001.sql");

        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        let user_id = "stale-pre-source-user";
        let persona_id = "stale-pre-source-persona";
        let key_hex = "deadbeef00112233445566778899aabbccddeeff00112233445566778899aabb";
        let db_path = get_outputs_db_path(user_id, persona_id).unwrap();
        std::fs::create_dir_all(db_path.parent().unwrap())
            .expect("failed to create parent dirs for test db");

        {
            let mut conn = SqliteConnectOptions::new()
                .filename(&db_path)
                .create_if_missing(true)
                .pragma(
                    "key",
                    format!(
                        "\"x'{}'\"",
                        crate::auth::subkeys::test_key_hex(
                            user_id,
                            key_hex,
                            crate::auth::subkeys::DbPurpose::Outputs,
                            persona_id,
                        )
                    ),
                )
                .connect()
                .await
                .expect("stale fixture connect failed");
            for stmt in crate::persistence::migrations::parse_statements(OUTPUTS_001_SCHEMA) {
                sqlx::query(&stmt)
                    .execute(&mut conn)
                    .await
                    .unwrap_or_else(|e| {
                        panic!("stale fixture schema statement failed: {e}\n{stmt}")
                    });
            }
        }
        assert!(db_path.exists(), "stale pre-source fixture file must exist");

        // The real function under test -- must heal the stale file, not
        // just successfully connect to it as-is.
        let heal_result = open_outputs_db(user_id, persona_id, key_hex).await;
        assert!(
            heal_result.is_ok(),
            "open_outputs_db must heal the stale pre-outputs_004 database, not error: {heal_result:?}"
        );

        let mut verify_conn = open_outputs_db(user_id, persona_id, key_hex)
            .await
            .expect("re-open must succeed");
        let row_err = sqlx::query("SELECT source FROM outputs LIMIT 0")
            .fetch_optional(&mut verify_conn)
            .await
            .err()
            .map(|e| e.to_string());

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }

        assert!(
            row_err.is_none(),
            "outputs.source (added in outputs_004.sql) must be queryable after opening a \
             pre-existing pre-outputs_004 outputs.db -- open_outputs_db must run pending \
             migrations on every open, not only when the file doesn't exist yet: {row_err:?}"
        );
    }

    // -- Ingestion (items.id=383, decisions.id=486) -------------------------

    const INGEST_KEY_HEX: &str = "deadbeef00112233445566778899aabbccddeeff00112233445566778899aabb";

    /// Real on-disk outputs.db via the actual migration path (matches
    /// open_outputs_db_self_heals_a_never_created_file's own real-file
    /// pattern) -- create_ingest_focus_run/save_ingested_output both
    /// self-heal via open_outputs_db exactly like every other public fn in
    /// this file, so no separate schema bootstrap is needed here.
    #[tokio::test]
    async fn create_ingest_focus_run_then_save_ingested_output_round_trips() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        let user_id = "ingest-user";
        let persona_id = "ingest-persona";

        let verify = async {
            let focus_run_id = create_ingest_focus_run(user_id, persona_id, INGEST_KEY_HEX)
                .await
                .expect("create_ingest_focus_run must satisfy outputs.focus_run_id's FK");

            let status = get_focus_run_status(user_id, persona_id, INGEST_KEY_HEX, &focus_run_id)
                .await
                .expect("query must succeed")
                .expect("the ingest-only run must exist");
            assert_eq!(
                status, "complete",
                "an ingest-only run never executes -- it starts and stays complete"
            );

            let output_id = save_ingested_output(
                user_id,
                persona_id,
                INGEST_KEY_HEX,
                "output-1",
                &focus_run_id,
                "ingested_document",
                "general",
                "travel",
                Some("entity-1"),
                "/fake/storage/path/v1.enc",
                "ryanair-confirmation.pdf",
                None, // opaque binary upload -- no text mirror
            )
            .await
            .expect("save_ingested_output must succeed with a real focus_run_id");
            assert_eq!(output_id, "output-1");

            let record = get_output(user_id, persona_id, INGEST_KEY_HEX, "output-1")
                .await
                .expect("query must succeed")
                .expect("the ingested row must be readable back via get_output");

            assert_eq!(record.source, "external_ingested");
            assert_eq!(record.focus_id, INGEST_PSEUDO_FOCUS_ID);
            assert_eq!(record.focus_slug.as_deref(), Some("travel"));
            assert_eq!(record.project_entity_id.as_deref(), Some("entity-1"));
            assert_eq!(
                record.storage_path.as_deref(),
                Some("/fake/storage/path/v1.enc")
            );
            assert_eq!(record.storage_version, 1);
            assert_eq!(
                record.original_filename.as_deref(),
                Some("ryanair-confirmation.pdf")
            );
            assert_eq!(
                record.content, None,
                "opaque binary uploads have no text mirror"
            );
        };
        verify.await;

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }
    }

    #[tokio::test]
    async fn each_ingest_upload_gets_its_own_focus_run_not_a_shared_singleton() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        let user_id = "ingest-user-2";
        let persona_id = "ingest-persona-2";

        let verify = async {
            let run_a = create_ingest_focus_run(user_id, persona_id, INGEST_KEY_HEX)
                .await
                .unwrap();
            let run_b = create_ingest_focus_run(user_id, persona_id, INGEST_KEY_HEX)
                .await
                .unwrap();
            assert_ne!(
                run_a, run_b,
                "one new ingest-only focus_run per upload, not a shared singleton"
            );
        };
        verify.await;

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }
    }

    // -- get_focus_run_status (items.id=587) --------------------------------
    //
    // commands::execution::get_run_status is a thin wrapper with no logic of
    // its own beyond key_hex derivation + error-stringification (the same
    // "verified live, not re-unit-tested" convention messages.rs's own test
    // module documents for its own thin command wrappers) -- the real
    // behavior to pin down is this store function's own status round-trip,
    // since ChatPane's late-reply recovery (frontend/src/chat/
    // lateReplyRecovery.ts) branches on the exact string values this
    // returns.

    #[tokio::test]
    async fn get_focus_run_status_round_trips_every_focus_runs_status_value() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        let user_id = "status-user";
        let persona_id = "status-persona";

        let verify = async {
            // open_outputs_db self-heals a fresh file/schema on first open,
            // same as every other public fn in this module -- no separate
            // bootstrap needed before inserting directly.
            let mut conn = open_outputs_db(user_id, persona_id, INGEST_KEY_HEX)
                .await
                .expect("open_outputs_db must self-heal a fresh file");

            // The full outputs_001.sql CHECK constraint set (extended by
            // outputs_011.sql), per resume_run's own routing doc comment
            // (commands/execution.rs).
            for status in [
                "initializing",
                "running",
                "paused",
                "awaiting_user",
                "awaiting_feedback",
                "awaiting_extract_confirm",
                "awaiting_schedule",
                "complete",
                "cancelled",
                "failed",
            ] {
                let run_id = format!("run-{status}");
                sqlx::query(
                    "INSERT INTO focus_runs (id, focus_id, status, started_at)
                     VALUES (?, 'focus-1', ?, '2026-08-03T00:00:00Z')",
                )
                .bind(&run_id)
                .bind(status)
                .execute(&mut conn)
                .await
                .expect("focus_runs insert failed");

                let read_status =
                    get_focus_run_status(user_id, persona_id, INGEST_KEY_HEX, &run_id)
                        .await
                        .expect("query must succeed")
                        .expect("the just-inserted row must be found");
                assert_eq!(read_status, status);
            }
        };
        verify.await;

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }
    }

    #[tokio::test]
    async fn get_focus_run_status_is_none_for_an_unknown_run_id() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        let user_id = "status-user-2";
        let persona_id = "status-persona-2";

        let verify = async {
            let status =
                get_focus_run_status(user_id, persona_id, INGEST_KEY_HEX, "nonexistent-run-id")
                    .await
                    .expect("querying an unknown run_id must not itself error");
            assert_eq!(
                status, None,
                "an unknown run_id is a normal 'not found' answer, not an error"
            );
        };
        verify.await;

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }
    }

    #[tokio::test]
    async fn bump_ingested_document_version_increments_and_repoints_storage_path() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        let user_id = "ingest-user-3";
        let persona_id = "ingest-persona-3";

        let verify = async {
            let focus_run_id = create_ingest_focus_run(user_id, persona_id, INGEST_KEY_HEX)
                .await
                .unwrap();
            save_ingested_output(
                user_id,
                persona_id,
                INGEST_KEY_HEX,
                "output-v",
                &focus_run_id,
                "ingested_document",
                "general",
                "travel",
                None,
                "/fake/v1.enc",
                "doc.txt",
                Some("v1 text"),
            )
            .await
            .unwrap();

            let new_version = bump_ingested_document_version(
                user_id,
                persona_id,
                INGEST_KEY_HEX,
                "output-v",
                "/fake/v2.enc",
            )
            .await
            .expect("bump must succeed for an existing ingested row");
            assert_eq!(new_version, 2);

            let record = get_output(user_id, persona_id, INGEST_KEY_HEX, "output-v")
                .await
                .unwrap()
                .unwrap();
            assert_eq!(record.storage_version, 2);
            assert_eq!(record.storage_path.as_deref(), Some("/fake/v2.enc"));
        };
        verify.await;

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }
    }

    /// items.id=1080: the reply's times are numbers under their own keys; an
    /// unknown one writes no key.
    #[test]
    fn a_streamed_replys_times_are_written_as_numbers() {
        let meta = OutputCreationMetadata {
            timing: Some(crate::conductor::types::ReplyTiming {
                first_words_ms: Some(900),
                model_first_words_ms: Some(700),
                load_ms: Some(30),
                output_tokens: Some(12),
                generation_ms: None,
            }),
            ..OutputCreationMetadata::default()
        };
        let json: serde_json::Value = serde_json::from_str(&meta.to_json()).unwrap();
        assert_eq!(
            json,
            serde_json::json!({"first_words_ms": 900, "model_first_words_ms": 700,
                               "load_ms": 30, "output_tokens": 12})
        );
    }

    /// items.id=592: the creation facts are written once, into extra_metadata, with
    /// only the keys that are set; plain save_output keeps the column's `{}`.
    #[tokio::test]
    async fn the_creation_metadata_is_written_once_at_creation() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());
        let (user_id, persona_id) = ("meta-user", "meta-persona");
        let verify = async {
            test_seed_focus_run(user_id, persona_id, INGEST_KEY_HEX, "run-m", "f")
                .await
                .unwrap();
            let full = OutputCreationMetadata {
                producing_model_id: Some("model-one".to_owned()),
                producing_task_type: Some("generate".to_owned()),
                ..Default::default()
            };
            let model_only = OutputCreationMetadata {
                producing_model_id: Some("model-two".to_owned()),
                ..Default::default()
            };
            for (id, meta) in [
                ("o-full", Some(&full)),
                ("o-model", Some(&model_only)),
                ("o-plain", None),
            ] {
                match meta {
                    Some(m) => {
                        save_output_with_metadata(
                            user_id,
                            persona_id,
                            INGEST_KEY_HEX,
                            "run-m",
                            "draft",
                            "text",
                            "general",
                            Some(id),
                            None,
                            m,
                        )
                        .await
                        .unwrap();
                    }
                    None => {
                        save_output(
                            user_id,
                            persona_id,
                            INGEST_KEY_HEX,
                            "run-m",
                            "draft",
                            "text",
                            "general",
                            Some(id),
                            None,
                        )
                        .await
                        .unwrap();
                    }
                }
            }
            let mut conn = open_outputs_db(user_id, persona_id, INGEST_KEY_HEX)
                .await
                .unwrap();
            async fn meta_of(conn: &mut SqliteConnection, id: &str) -> serde_json::Value {
                let raw: String =
                    sqlx::query_scalar("SELECT extra_metadata FROM outputs WHERE id = ?")
                        .bind(id)
                        .fetch_one(conn)
                        .await
                        .unwrap();
                serde_json::from_str(&raw).unwrap()
            }
            assert_eq!(
                meta_of(&mut conn, "o-full").await,
                serde_json::json!({"producing_model_id": "model-one", "producing_task_type": "generate"})
            );
            assert_eq!(
                meta_of(&mut conn, "o-model").await,
                serde_json::json!({"producing_model_id": "model-two"})
            );
            assert_eq!(meta_of(&mut conn, "o-plain").await, serde_json::json!({}));
        };
        verify.await;
        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }
    }

    #[tokio::test]
    async fn bump_ingested_document_version_rejects_a_nonexistent_id() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        let user_id = "ingest-user-4";
        let persona_id = "ingest-persona-4";

        let verify = async {
            let result = bump_ingested_document_version(
                user_id,
                persona_id,
                INGEST_KEY_HEX,
                "does-not-exist",
                "/fake/v2.enc",
            )
            .await;
            assert!(matches!(result, Err(OutputStoreError::Validation(_))));
        };
        verify.await;

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }
    }

    #[tokio::test]
    async fn list_outputs_source_filter_isolates_ingested_from_qr_generated() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        let user_id = "ingest-user-5";
        let persona_id = "ingest-persona-5";

        let verify = async {
            let qr_run_id = "run-qr";
            test_seed_focus_run(user_id, persona_id, INGEST_KEY_HEX, qr_run_id, "focus-1")
                .await
                .unwrap();
            save_output(
                user_id,
                persona_id,
                INGEST_KEY_HEX,
                qr_run_id,
                "note",
                "a qr-generated note",
                "general",
                None,
                None,
            )
            .await
            .unwrap();

            let ingest_run_id = create_ingest_focus_run(user_id, persona_id, INGEST_KEY_HEX)
                .await
                .unwrap();
            save_ingested_output(
                user_id,
                persona_id,
                INGEST_KEY_HEX,
                "output-ingested",
                &ingest_run_id,
                "ingested_document",
                "general",
                "focus-1",
                None,
                "/fake/v1.enc",
                "doc.txt",
                Some("ingested text"),
            )
            .await
            .unwrap();

            let qr_only = list_outputs(
                user_id,
                persona_id,
                INGEST_KEY_HEX,
                None,
                None,
                None,
                Some("qr_generated"),
            )
            .await
            .unwrap();
            assert_eq!(qr_only.len(), 1);
            assert_eq!(qr_only[0].source, "qr_generated");

            let ingested_only = list_outputs(
                user_id,
                persona_id,
                INGEST_KEY_HEX,
                None,
                None,
                None,
                Some("external_ingested"),
            )
            .await
            .unwrap();
            assert_eq!(ingested_only.len(), 1);
            assert_eq!(ingested_only[0].source, "external_ingested");

            let all = list_outputs(user_id, persona_id, INGEST_KEY_HEX, None, None, None, None)
                .await
                .unwrap();
            assert_eq!(
                all.len(),
                2,
                "source: None must mean no filter, same convention as focus_id/topic_id/output_type"
            );
        };
        verify.await;

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }
    }

    // -- items.id=572: DocumentRow lineage forward/backward lookup -----------

    #[tokio::test]
    async fn list_forward_links_returns_fork_children_and_update_successor() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        let user_id = "lineage-user-1";
        let persona_id = "lineage-persona-1";

        let verify = async {
            let run_id = "run-lineage-1";
            test_seed_focus_run(user_id, persona_id, INGEST_KEY_HEX, run_id, "focus-1")
                .await
                .unwrap();

            for (id, content) in [
                ("prime-1", "original"),
                ("fork-a", "job a"),
                ("fork-b", "job b"),
                ("updated-1", "revised"),
            ] {
                save_output(
                    user_id,
                    persona_id,
                    INGEST_KEY_HEX,
                    run_id,
                    "note",
                    content,
                    "general",
                    Some(id),
                    None,
                )
                .await
                .unwrap();
            }

            // No fork-creation write path exists yet (design doc's Open
            // Question 1) -- set parent_output_id directly, same as a real
            // fork writer eventually would.
            let mut conn = open_outputs_db(user_id, persona_id, INGEST_KEY_HEX)
                .await
                .unwrap();
            for child in ["fork-a", "fork-b"] {
                sqlx::query(
                    "UPDATE outputs SET document_relationship = 'fork',
                     parent_output_id = 'prime-1' WHERE id = ?",
                )
                .bind(child)
                .execute(&mut conn)
                .await
                .unwrap();
            }
            drop(conn);

            update_active_document(user_id, persona_id, INGEST_KEY_HEX, "updated-1", "prime-1")
                .await
                .unwrap();

            let forward = list_forward_links(user_id, persona_id, INGEST_KEY_HEX, "prime-1")
                .await
                .unwrap();
            let mut ids: Vec<&str> = forward.iter().map(|r| r.id.as_str()).collect();
            ids.sort();
            assert_eq!(ids, vec!["fork-a", "fork-b", "updated-1"]);
        };
        verify.await;

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }
    }

    #[tokio::test]
    async fn list_forward_links_returns_empty_for_row_with_no_children_or_successor() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        let user_id = "lineage-user-2";
        let persona_id = "lineage-persona-2";

        let verify = async {
            let run_id = "run-lineage-2";
            test_seed_focus_run(user_id, persona_id, INGEST_KEY_HEX, run_id, "focus-1")
                .await
                .unwrap();
            save_output(
                user_id,
                persona_id,
                INGEST_KEY_HEX,
                run_id,
                "note",
                "lonely",
                "general",
                Some("solo-1"),
                None,
            )
            .await
            .unwrap();

            let forward = list_forward_links(user_id, persona_id, INGEST_KEY_HEX, "solo-1")
                .await
                .unwrap();
            assert!(forward.is_empty());
        };
        verify.await;

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }
    }

    #[tokio::test]
    async fn list_forward_links_excludes_soft_deleted_fork_child() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        let user_id = "lineage-user-3";
        let persona_id = "lineage-persona-3";

        let verify = async {
            let run_id = "run-lineage-3";
            test_seed_focus_run(user_id, persona_id, INGEST_KEY_HEX, run_id, "focus-1")
                .await
                .unwrap();
            save_output(
                user_id,
                persona_id,
                INGEST_KEY_HEX,
                run_id,
                "note",
                "original",
                "general",
                Some("prime-3"),
                None,
            )
            .await
            .unwrap();
            save_output(
                user_id,
                persona_id,
                INGEST_KEY_HEX,
                run_id,
                "note",
                "deleted fork",
                "general",
                Some("fork-3"),
                None,
            )
            .await
            .unwrap();

            let mut conn = open_outputs_db(user_id, persona_id, INGEST_KEY_HEX)
                .await
                .unwrap();
            sqlx::query(
                "UPDATE outputs SET document_relationship = 'fork',
                 parent_output_id = 'prime-3' WHERE id = 'fork-3'",
            )
            .execute(&mut conn)
            .await
            .unwrap();
            delete_output_conn(&mut conn, "fork-3").await.unwrap();
            drop(conn);

            let forward = list_forward_links(user_id, persona_id, INGEST_KEY_HEX, "prime-3")
                .await
                .unwrap();
            assert!(
                forward.is_empty(),
                "soft-deleted fork child must not appear in the forward set"
            );
        };
        verify.await;

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }
    }

    #[tokio::test]
    async fn find_predecessor_returns_the_row_it_superseded() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        let user_id = "lineage-user-4";
        let persona_id = "lineage-persona-4";

        let verify = async {
            let run_id = "run-lineage-4";
            test_seed_focus_run(user_id, persona_id, INGEST_KEY_HEX, run_id, "focus-1")
                .await
                .unwrap();
            save_output(
                user_id,
                persona_id,
                INGEST_KEY_HEX,
                run_id,
                "note",
                "old",
                "general",
                Some("old-4"),
                None,
            )
            .await
            .unwrap();
            save_output(
                user_id,
                persona_id,
                INGEST_KEY_HEX,
                run_id,
                "note",
                "new",
                "general",
                Some("new-4"),
                None,
            )
            .await
            .unwrap();

            update_active_document(user_id, persona_id, INGEST_KEY_HEX, "new-4", "old-4")
                .await
                .unwrap();

            let predecessor = find_predecessor(user_id, persona_id, INGEST_KEY_HEX, "new-4")
                .await
                .unwrap()
                .expect("new-4 must have a predecessor");
            assert_eq!(predecessor.id, "old-4");
        };
        verify.await;

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }
    }

    #[tokio::test]
    async fn find_predecessor_returns_none_when_nothing_points_at_the_row() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        let user_id = "lineage-user-5";
        let persona_id = "lineage-persona-5";

        let verify = async {
            let run_id = "run-lineage-5";
            test_seed_focus_run(user_id, persona_id, INGEST_KEY_HEX, run_id, "focus-1")
                .await
                .unwrap();
            save_output(
                user_id,
                persona_id,
                INGEST_KEY_HEX,
                run_id,
                "note",
                "lonely",
                "general",
                Some("solo-5"),
                None,
            )
            .await
            .unwrap();

            let predecessor = find_predecessor(user_id, persona_id, INGEST_KEY_HEX, "solo-5")
                .await
                .unwrap();
            assert!(predecessor.is_none());
        };
        verify.await;

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }
    }

    // -- items.id=406: fact-identity persistence cascade ---------------------

    #[tokio::test]
    async fn fact_mentions_and_prior_decision_round_trip_against_a_real_encrypted_file() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        let user_id = "fact-cascade-user";
        let persona_id = "fact-cascade-persona";
        let key_hex = "deadbeef00112233445566778899aabbccddeeff00112233445566778899aabb";
        let focus_run_id = "run-fact-cascade-1";

        test_seed_focus_run(
            user_id,
            persona_id,
            key_hex,
            focus_run_id,
            "quiet-rabbit-chat",
        )
        .await
        .expect("seed focus_run must succeed");

        // load_fact_mentions_for_run on an empty conversation: no mentions yet.
        let empty = load_fact_mentions_for_run(user_id, persona_id, key_hex, focus_run_id)
            .await
            .expect("query must succeed even with zero rows");
        assert!(empty.is_empty());

        // Record one mention, then read it back.
        insert_fact_mention(
            user_id,
            persona_id,
            key_hex,
            focus_run_id,
            "private_email",
            "hash-abc",
            "jane@example.com",
        )
        .await
        .expect("insert_fact_mention must succeed");

        let mentions = load_fact_mentions_for_run(user_id, persona_id, key_hex, focus_run_id)
            .await
            .expect("query must succeed");
        assert_eq!(mentions.len(), 1);
        assert_eq!(mentions[0].category, "private_email");
        assert_eq!(mentions[0].fact_key, "hash-abc");
        assert_eq!(mentions[0].original_text, "jane@example.com");

        // No decision exists yet for this fact_key.
        let none_yet =
            find_consent_decision_for_fact(user_id, persona_id, key_hex, focus_run_id, "hash-abc")
                .await
                .expect("query must succeed");
        assert!(none_yet.is_none());

        // Auto-reapply writes a consent_decisions row keyed by the SAME
        // fact_key -- a later call in this same conversation must find it.
        write_auto_reapplied_consent_decision(
            user_id,
            persona_id,
            key_hex,
            focus_run_id,
            "generalize",
            Some("[email address]"),
            None,
            "private_email",
            "hash-abc",
            "jane@example.com",
        )
        .await
        .expect("write_auto_reapplied_consent_decision must succeed");

        let found =
            find_consent_decision_for_fact(user_id, persona_id, key_hex, focus_run_id, "hash-abc")
                .await
                .expect("query must succeed")
                .expect("prior decision must now be found");
        assert_eq!(found.decision, "generalize");
        assert_eq!(found.suggestion_text.as_deref(), Some("[email address]"));
        assert!(found.user_modified_text.is_none());

        // A DIFFERENT fact_key in the same run must not match.
        let different = find_consent_decision_for_fact(
            user_id,
            persona_id,
            key_hex,
            focus_run_id,
            "hash-unrelated",
        )
        .await
        .expect("query must succeed");
        assert!(different.is_none());

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }
    }

    #[tokio::test]
    async fn find_consent_decision_for_fact_is_scoped_to_focus_run_id() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        let user_id = "fact-scope-user";
        let persona_id = "fact-scope-persona";
        let key_hex = "deadbeef00112233445566778899aabbccddeeff00112233445566778899aabb";

        test_seed_focus_run(user_id, persona_id, key_hex, "run-a", "quiet-rabbit-chat")
            .await
            .unwrap();
        test_seed_focus_run(user_id, persona_id, key_hex, "run-b", "quiet-rabbit-chat")
            .await
            .unwrap();

        write_auto_reapplied_consent_decision(
            user_id,
            persona_id,
            key_hex,
            "run-a",
            "keep_private",
            None,
            None,
            "private_person",
            "hash-person-1",
            "Jane Doe",
        )
        .await
        .unwrap();

        // Same fact_key, but a DIFFERENT conversation -- conversation-scoped
        // persistence must not leak across focus_run_id (decisions.id=756:
        // cross-conversation reuse requires the explicit Persona-scoped
        // opt-in, a separate table entirely -- never this one).
        let cross_run =
            find_consent_decision_for_fact(user_id, persona_id, key_hex, "run-b", "hash-person-1")
                .await
                .unwrap();
        assert!(
            cross_run.is_none(),
            "consent_decisions lookup must be scoped to focus_run_id, not leak across conversations"
        );

        let same_run =
            find_consent_decision_for_fact(user_id, persona_id, key_hex, "run-a", "hash-person-1")
                .await
                .unwrap();
        assert!(same_run.is_some());

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }
    }

    /// items.id=1030 G3-7: two decisions on one fact with the same created_at
    /// (same second, or a clock step back) resolve to the one written last.
    #[tokio::test]
    async fn the_latest_decision_for_a_fact_wins_a_created_at_tie() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());
        let (user_id, persona_id) = ("tie-user", "tie-persona");
        let key_hex = "deadbeef00112233445566778899aabbccddeeff00112233445566778899aabb";
        test_seed_focus_run(user_id, persona_id, key_hex, "run-a", "quiet-rabbit-chat")
            .await
            .unwrap();
        for decision in ["keep_private", "release_original"] {
            write_auto_reapplied_consent_decision(
                user_id,
                persona_id,
                key_hex,
                "run-a",
                decision,
                None,
                None,
                "private_person",
                "hash-person-1",
                "Jane Doe",
            )
            .await
            .unwrap();
        }
        let mut conn = open_outputs_db(user_id, persona_id, key_hex).await.unwrap();
        sqlx::query("UPDATE consent_decisions SET created_at = '2026-12-13T00:00:00Z'")
            .execute(&mut conn)
            .await
            .unwrap();
        drop(conn);
        let found =
            find_consent_decision_for_fact(user_id, persona_id, key_hex, "run-a", "hash-person-1")
                .await
                .unwrap()
                .unwrap();
        assert_eq!(found.decision, "release_original");
        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }
    }

    // -----------------------------------------------------------------
    // items.id=556 -- document relationship + export lifecycle
    // -----------------------------------------------------------------

    /// Test-only: flips an output's status directly (bypassing the
    /// lifecycle state machine, which is out of this item's scope) so
    /// mark_exported/return_output_from_export have a row in the right
    /// starting state to act on.
    async fn set_status_for_test(
        user_id: &str,
        persona_id: &str,
        key_hex: &str,
        output_id: &str,
        status: &str,
    ) {
        let mut conn = open_outputs_db(user_id, persona_id, key_hex).await.unwrap();
        sqlx::query("UPDATE outputs SET status = ? WHERE id = ?")
            .bind(status)
            .bind(output_id)
            .execute(&mut conn)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn save_ingested_output_defaults_document_relationship_to_reference() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        let user_id = "docrel-user-1";
        let persona_id = "docrel-persona-1";

        let verify = async {
            let focus_run_id = create_ingest_focus_run(user_id, persona_id, INGEST_KEY_HEX)
                .await
                .unwrap();
            save_ingested_output(
                user_id,
                persona_id,
                INGEST_KEY_HEX,
                "ingested-1",
                &focus_run_id,
                "ingested_document",
                "general",
                "travel",
                None,
                "/fake/v1.enc",
                "doc.txt",
                Some("v1 text"),
            )
            .await
            .unwrap();

            let record = get_output(user_id, persona_id, INGEST_KEY_HEX, "ingested-1")
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                record.document_relationship, "reference",
                "an ingested document must default to 'reference', not the \
                 schema's own 'prime' default -- decisions.id=826"
            );
        };
        verify.await;

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }
    }

    #[tokio::test]
    async fn update_active_document_lets_an_ingested_document_supersede_a_qr_generated_one() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        let user_id = "docrel-user-2";
        let persona_id = "docrel-persona-2";

        let verify = async {
            let qr_run_id = "run-qr";
            test_seed_focus_run(user_id, persona_id, INGEST_KEY_HEX, qr_run_id, "focus-1")
                .await
                .unwrap();
            save_output(
                user_id,
                persona_id,
                INGEST_KEY_HEX,
                qr_run_id,
                "note",
                "the original qr-generated note",
                "general",
                Some("qr-doc"),
                None,
            )
            .await
            .unwrap();

            let ingest_run_id = create_ingest_focus_run(user_id, persona_id, INGEST_KEY_HEX)
                .await
                .unwrap();
            save_ingested_output(
                user_id,
                persona_id,
                INGEST_KEY_HEX,
                "ingested-doc",
                &ingest_run_id,
                "ingested_document",
                "general",
                "focus-1",
                None,
                "/fake/v1.enc",
                "doc.txt",
                Some("newer text"),
            )
            .await
            .unwrap();

            // An ingested document (source=external_ingested) supersedes a
            // qr_generated one -- the decoupled direction decisions.id=826
            // specifically calls out.
            update_active_document(
                user_id,
                persona_id,
                INGEST_KEY_HEX,
                "ingested-doc",
                "qr-doc",
            )
            .await
            .expect("update_active_document must succeed across source types");

            let new_record = get_output(user_id, persona_id, INGEST_KEY_HEX, "ingested-doc")
                .await
                .unwrap()
                .unwrap();
            assert_eq!(new_record.document_relationship, "update");

            let prev_record = get_output(user_id, persona_id, INGEST_KEY_HEX, "qr-doc")
                .await
                .unwrap()
                .unwrap();
            assert_eq!(prev_record.superseded_by.as_deref(), Some("ingested-doc"));
            assert!(
                prev_record.parent_output_id.is_none(),
                "parent_output_id belongs to 'fork', not 'update' -- must stay untouched"
            );
        };
        verify.await;

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }
    }

    #[tokio::test]
    async fn update_active_document_rejects_matching_ids() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        let user_id = "docrel-user-3";
        let persona_id = "docrel-persona-3";

        let verify = async {
            let result =
                update_active_document(user_id, persona_id, INGEST_KEY_HEX, "same-id", "same-id")
                    .await;
            assert!(matches!(result, Err(OutputStoreError::Validation(_))));
        };
        verify.await;

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }
    }

    #[tokio::test]
    async fn update_active_document_rolls_back_when_previous_output_id_does_not_exist() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        let user_id = "docrel-user-4";
        let persona_id = "docrel-persona-4";

        let verify = async {
            let run_id = "run-qr";
            test_seed_focus_run(user_id, persona_id, INGEST_KEY_HEX, run_id, "focus-1")
                .await
                .unwrap();
            save_output(
                user_id,
                persona_id,
                INGEST_KEY_HEX,
                run_id,
                "note",
                "a lone qr-generated note",
                "general",
                Some("qr-doc-2"),
                None,
            )
            .await
            .unwrap();

            let result = update_active_document(
                user_id,
                persona_id,
                INGEST_KEY_HEX,
                "qr-doc-2",
                "does-not-exist",
            )
            .await;
            assert!(matches!(result, Err(OutputStoreError::Validation(_))));

            // Rolled back -- the first UPDATE must not have stuck.
            let record = get_output(user_id, persona_id, INGEST_KEY_HEX, "qr-doc-2")
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                record.document_relationship, "prime",
                "a failed update_active_document call must leave document_relationship untouched"
            );
        };
        verify.await;

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }
    }

    #[tokio::test]
    async fn mark_exported_transitions_finalized_to_potentially_stale_and_stamps_exported_at() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        let user_id = "export-user-1";
        let persona_id = "export-persona-1";

        let verify = async {
            let run_id = "run-1";
            test_seed_focus_run(user_id, persona_id, INGEST_KEY_HEX, run_id, "focus-1")
                .await
                .unwrap();
            save_output(
                user_id,
                persona_id,
                INGEST_KEY_HEX,
                run_id,
                "note",
                "a finished note",
                "general",
                Some("exp-doc"),
                None,
            )
            .await
            .unwrap();
            set_status_for_test(user_id, persona_id, INGEST_KEY_HEX, "exp-doc", "finalized").await;

            mark_exported(user_id, persona_id, INGEST_KEY_HEX, "exp-doc")
                .await
                .expect("export must succeed from finalized");

            let record = get_output(user_id, persona_id, INGEST_KEY_HEX, "exp-doc")
                .await
                .unwrap()
                .unwrap();
            assert_eq!(record.status, "potentially-stale");
            assert!(record.exported_at.is_some());
        };
        verify.await;

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }
    }

    #[tokio::test]
    async fn mark_exported_leaves_a_draft_a_draft() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        let user_id = "export-user-2";
        let persona_id = "export-persona-2";

        let verify = async {
            let run_id = "run-1";
            test_seed_focus_run(user_id, persona_id, INGEST_KEY_HEX, run_id, "focus-1")
                .await
                .unwrap();
            // save_output leaves the row in status='draft'.
            save_output(
                user_id,
                persona_id,
                INGEST_KEY_HEX,
                run_id,
                "note",
                "still a draft",
                "general",
                Some("draft-doc"),
                None,
            )
            .await
            .unwrap();

            mark_exported(user_id, persona_id, INGEST_KEY_HEX, "draft-doc")
                .await
                .unwrap();
            let record = get_output(user_id, persona_id, INGEST_KEY_HEX, "draft-doc")
                .await
                .unwrap()
                .unwrap();
            assert_eq!(record.status, "draft");
            assert!(record.exported_at.is_some());
            let missing = mark_exported(user_id, persona_id, INGEST_KEY_HEX, "gone").await;
            assert!(matches!(missing, Err(OutputStoreError::Validation(_))));
        };
        verify.await;

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }
    }

    #[tokio::test]
    async fn return_output_from_export_transitions_back_and_clears_exported_at() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        let user_id = "export-user-3";
        let persona_id = "export-persona-3";

        let verify = async {
            let run_id = "run-1";
            test_seed_focus_run(user_id, persona_id, INGEST_KEY_HEX, run_id, "focus-1")
                .await
                .unwrap();
            save_output(
                user_id,
                persona_id,
                INGEST_KEY_HEX,
                run_id,
                "note",
                "a finished note",
                "general",
                Some("return-doc"),
                None,
            )
            .await
            .unwrap();
            set_status_for_test(
                user_id,
                persona_id,
                INGEST_KEY_HEX,
                "return-doc",
                "finalized",
            )
            .await;
            mark_exported(user_id, persona_id, INGEST_KEY_HEX, "return-doc")
                .await
                .unwrap();

            return_output_from_export(user_id, persona_id, INGEST_KEY_HEX, "return-doc")
                .await
                .expect("return must succeed from potentially-stale");

            let record = get_output(user_id, persona_id, INGEST_KEY_HEX, "return-doc")
                .await
                .unwrap()
                .unwrap();
            assert_eq!(record.status, "finalized");
            assert!(record.exported_at.is_none());
        };
        verify.await;

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }
    }

    #[tokio::test]
    async fn return_output_from_export_rejects_a_non_potentially_stale_status() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        let user_id = "export-user-4";
        let persona_id = "export-persona-4";

        let verify = async {
            let run_id = "run-1";
            test_seed_focus_run(user_id, persona_id, INGEST_KEY_HEX, run_id, "focus-1")
                .await
                .unwrap();
            save_output(
                user_id,
                persona_id,
                INGEST_KEY_HEX,
                run_id,
                "note",
                "already finalized, never exported",
                "general",
                Some("never-exported-doc"),
                None,
            )
            .await
            .unwrap();
            set_status_for_test(
                user_id,
                persona_id,
                INGEST_KEY_HEX,
                "never-exported-doc",
                "finalized",
            )
            .await;

            let result = return_output_from_export(
                user_id,
                persona_id,
                INGEST_KEY_HEX,
                "never-exported-doc",
            )
            .await;
            assert!(matches!(result, Err(OutputStoreError::Validation(_))));
        };
        verify.await;

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }
    }

    // -- items.id=884: the migration on open loses a race for the write lock -------

    fn busy() -> crate::persistence::migrations::MigrationError {
        crate::persistence::migrations::MigrationError::Failed {
            db_path: "outputs".to_owned(),
            plain_language: "Quiet Rabbit couldn't finish setting up.".to_owned(),
            diagnostic: Some(
                "error returned from database: (code: 5) database is locked".to_owned(),
            ),
        }
    }

    #[test]
    fn only_a_held_write_lock_counts_as_contention() {
        use crate::persistence::migrations::MigrationError;
        assert!(busy().is_lock_contention());
        assert!(MigrationError::Locked.is_lock_contention());
        let other = MigrationError::Failed {
            db_path: "outputs".to_owned(),
            plain_language: "x".to_owned(),
            diagnostic: Some("no such table: focus_runs".to_owned()),
        };
        assert!(!other.is_lock_contention());
        let no_diag = MigrationError::Failed {
            db_path: "outputs".to_owned(),
            plain_language: "x".to_owned(),
            diagnostic: None,
        };
        assert!(!no_diag.is_lock_contention());
        assert!(!MigrationError::Io(std::io::Error::other("disk")).is_lock_contention());
    }

    #[tokio::test]
    async fn a_migration_that_loses_the_lock_is_retried_until_it_wins() {
        let calls = std::cell::Cell::new(0u32);
        let out = migrate_with_busy_retry(0, || {
            calls.set(calls.get() + 1);
            let n = calls.get();
            async move {
                if n <= 3 {
                    Err(busy())
                } else {
                    Ok(7)
                }
            }
        })
        .await;
        assert_eq!(out.unwrap(), 7);
        assert_eq!(calls.get(), 4, "three losses, then the win");
    }

    #[tokio::test]
    async fn a_migration_error_that_is_not_contention_is_not_retried() {
        let calls = std::cell::Cell::new(0u32);
        let out = migrate_with_busy_retry(0, || {
            calls.set(calls.get() + 1);
            async {
                Err(crate::persistence::migrations::MigrationError::Failed {
                    db_path: "outputs".to_owned(),
                    plain_language: "x".to_owned(),
                    diagnostic: Some("no such table: focus_runs".to_owned()),
                })
            }
        })
        .await;
        assert!(out.is_err());
        assert_eq!(calls.get(), 1, "a real fault is reported at once");
    }

    #[tokio::test]
    async fn the_retry_is_bounded_and_returns_the_last_contention_error() {
        let calls = std::cell::Cell::new(0u32);
        let out = migrate_with_busy_retry(0, || {
            calls.set(calls.get() + 1);
            async { Err(busy()) }
        })
        .await;
        assert!(out.unwrap_err().is_lock_contention());
        assert_eq!(
            calls.get(),
            MIGRATE_BUSY_RETRIES + 1,
            "one try, then the retries, then stop"
        );
        // About 1.5 s of waiting in all at the production base delay.
        let mut total = 0;
        let mut d = MIGRATE_BUSY_BASE_DELAY_MS;
        for _ in 0..MIGRATE_BUSY_RETRIES {
            total += d;
            d = (d * 2).min(MIGRATE_BUSY_MAX_DELAY_MS);
        }
        assert!((1000..=2000).contains(&total), "{total} ms");
    }

    /// Only the retrying open waits out the lock: the plain open migrates once, and
    /// the review paths (commands::step_review and conductor::step_review) and the
    /// launch-answer store use the retrying one.
    #[test]
    fn only_the_review_paths_open_with_the_retry() {
        let src = include_str!("output_store.rs");
        let prod = src.split("#[cfg(test)]\nmod tests {").next().unwrap();
        assert_eq!(
            prod.matches("migrate_with_busy_retry(MIGRATE_BUSY_BASE_DELAY_MS")
                .count(),
            1
        );
        let plain = prod
            .split("pub(crate) async fn open_outputs_db(")
            .nth(1)
            .and_then(|r| r.split("\n}\n").next())
            .unwrap();
        assert!(plain.contains("open_outputs_db_with(user_id, persona_id, key_hex, false)"));
        for (file, text) in [
            (
                "commands/step_review.rs",
                include_str!("../commands/step_review.rs"),
            ),
            (
                "conductor/step_review.rs",
                include_str!("../conductor/step_review.rs"),
            ),
            // items.id=897: the run-start read of the chat's launch answers.
            (
                "persistence/launch_answer_store.rs",
                include_str!("launch_answer_store.rs"),
            ),
        ] {
            let code = text
                .split("// Test support: an injectable scanner")
                .next()
                .unwrap()
                .split("#[cfg(test)]\nmod tests {")
                .next()
                .unwrap();
            assert!(code.contains("open_outputs_db_retrying("), "{file}");
            assert!(
                !code.contains("output_store::open_outputs_db("),
                "{file} opens without the retry"
            );
        }
    }
}

#[cfg(test)]
#[path = "blob_sweep_tests.rs"]
mod blob_sweep_tests;
