// src-tauri/src/conductor/extract.rs
//
// Extract-and-confirm: the store of extraction candidates and their confirm path.
//
// items.id=263 (decisions.id=1014 addendum 2026-12-26 (g)): the run-end extraction
// pass that wrote these candidates (extract_candidates, a fixed llama3.2:3b reading
// the model's own replies) is REMOVED, not corrected. Nothing writes a candidate
// now; the store and submit_extract_confirm stay for a row an older build parked.
// Facts are proposed by conductor::facts from the user's own words.
//
// Responsibilities:
//   classify_sensitivity()    -- pattern-match field_name to sensitivity tier
//   persist_candidates()      -- write Vec<ExtractCandidate> to extract_confirm_candidates
//   load_pending_candidates() -- load pending rows for a run (resume / re-emit)
//   load_unrecovered_rows()   -- load status='confirmed' AND persisted_at IS NULL (crash recovery)
//   persist_confirmed_field() -- write one confirmed candidate to personal.db + set persisted_at
//   mark_candidate_decided()  -- UPDATE status/confirmed_at/declined_at/updated_at
//   set_persisted_at()        -- mark crash-recovery complete after personal.db write
//   count_pending()           -- count pending rows for a run (resume routing)
//
// classify_sensitivity() starter ruleset (Release 1 -- expand post-testing):
//   medical:   field_name contains any of: health, medical, diagnosis, condition,
//              medication, allergy, doctor, symptom, prescription, illness
//   financial: field_name contains any of: income, salary, budget, bank, credit,
//              debt, investment, tax, financial, account
//   personal:  all other field_names (default)
//
// Cross-database write sequence (two SQLCipher DBs -- no shared transaction):
//   persist_confirmed_field() is called once per confirmed candidate by
//   submit_extract_confirm (commands/consent.rs). Sequence:
//     1. mark_candidate_decided() -> COMMIT outputs.db
//     2. persist_confirmed_field() -> save_personal_field() -> COMMIT personal.db
//     3. set_persisted_at() -> COMMIT outputs.db
//   Crash recovery: on resume, load_unrecovered_rows() finds
//   status='confirmed' AND persisted_at IS NULL -> replay step 2 only.
//   save_personal_field() is idempotent: uniqueness key is field_name within
//   (user_id, persona_id). Replay of the same field_name -> UPDATE, not INSERT.
//   No duplicate rows or audit events are produced.

use std::path::PathBuf;

use sqlx::ConnectOptions;
use sqlx::Row;
use sqlx::SqliteConnection;

use crate::persistence::personal_store::{save_personal_field, PersonalStoreError};

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

/// Confidence at or above this threshold -> normal (no warn flag).
const CONFIDENCE_WARN_CEILING: f64 = 0.8;

/// Provenance values for extract_confirm_candidates.source (decisions.id=623).
/// CHECK-constrained in schema to exactly these three (outputs_002.sql).
/// Historian's batch pass over Conductor-flagged turns at FocusRun-completion. Its
/// one caller, the run-end pass, is removed (items.id=263); rows an older build
/// wrote keep it.
pub const SOURCE_CONDUCTOR_BATCH: &str = "conductor_batch";
/// Document ingestion's Pathway A flow (decisions.id=487/488). No live caller
/// yet -- ingest.rs's extraction intent is explicitly unbuilt (items.id=383).
pub const SOURCE_INGEST_PATHWAY_A: &str = "ingest_pathway_a";
/// Quick Close's disclosure-history branch (decisions.id=614). No live caller
/// yet -- Historian/Quick Close have zero implementation (items.id=139, 263).
pub const SOURCE_QUICK_CLOSE: &str = "quick_close";

// ---------------------------------------------------------------------------
// Types
// ---------------------------------------------------------------------------

/// A single candidate, not yet persisted (persist_candidates).
#[derive(Debug, Clone)]
pub struct ExtractCandidate {
    pub field_name: String,
    pub extracted_value: String,
    pub sensitivity: String,
    pub reason: Option<String>,
    pub confidence: f64,
    /// True when confidence is in the 0.6-0.8 warn band.
    pub warn_flag: bool,
    /// Provenance: one of SOURCE_CONDUCTOR_BATCH/SOURCE_INGEST_PATHWAY_A/SOURCE_QUICK_CLOSE.
    pub source: String,
}

/// A persisted candidate row loaded from extract_confirm_candidates.
#[derive(Debug, Clone)]
pub struct PersistedCandidate {
    pub id: i64,
    pub field_name: String,
    pub extracted_value: String,
    pub sensitivity: String,
    pub reason: Option<String>,
    pub confidence: f64,
    pub warn_flag: bool,
    pub status: String,
    /// Nullable: rows persisted before outputs_002.sql added this column have no source.
    pub source: Option<String>,
}

// ---------------------------------------------------------------------------
// DB opener (module-local)
// ---------------------------------------------------------------------------

fn get_outputs_db_path(
    user_id: &str,
    persona_id: &str,
) -> Result<PathBuf, crate::persistence::path_segment::UnsafePathSegment> {
    Ok(crate::persistence::path_segment::persona_dir(user_id, persona_id)?.join("outputs.db"))
}

/// Open outputs.db with SQLCipher key.
/// Pattern mirrors output_store.rs -- each persistence module owns its opener.
async fn open_outputs_db(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
) -> Result<SqliteConnection, sqlx::Error> {
    crate::auth::epoch_guard::ensure_current(user_id)
        .await
        .map_err(|e| sqlx::Error::Protocol(e.to_string()))?;
    let db_path = get_outputs_db_path(user_id, persona_id)
        .map_err(|e| sqlx::Error::Protocol(e.to_string()))?;

    if !db_path.exists() {
        crate::persistence::migrations::migrate_outputs_db(user_id, persona_id, key_hex)
            .await
            .map_err(|e| {
                sqlx::Error::Io(std::io::Error::other(format!(
                    "outputs.db migration failed: {e}"
                )))
            })?;
    }

    let network_storage = std::env::var("QR_NETWORK_STORAGE")
        .map(|v| v.to_lowercase() == "true")
        .unwrap_or(false);
    let journal_mode = if network_storage { "DELETE" } else { "WAL" };

    let db_key = crate::auth::subkeys::db_key_hex(
        user_id,
        key_hex,
        crate::auth::subkeys::DbPurpose::Outputs,
        persona_id,
    )
    .map_err(|e| sqlx::Error::Protocol(e.to_string()))?;

    let options = crate::providers::utils::quiet_connect_options()
        .filename(&db_path)
        .create_if_missing(false);
    crate::persistence::sqlcipher_guard::keyed(options, db_key.as_str())
        .map_err(|e| sqlx::Error::Configuration(Box::new(e)))?
        .pragma("journal_mode", journal_mode)
        .pragma("busy_timeout", "5000")
        .connect()
        .await
}

// ---------------------------------------------------------------------------
// classify_sensitivity
// ---------------------------------------------------------------------------

/// Map a field_name to a sensitivity tier.
/// Pattern-match on lowercase field_name. Default: "personal".
/// Release 1 starter ruleset -- expand when Chat-TESTING surfaces real field names.
pub fn classify_sensitivity(field_name: &str) -> &'static str {
    let lower = field_name.to_lowercase();

    const MEDICAL_TERMS: &[&str] = &[
        "health",
        "medical",
        "diagnosis",
        "condition",
        "medication",
        "allergy",
        "doctor",
        "symptom",
        "prescription",
        "illness",
    ];
    if MEDICAL_TERMS.iter().any(|t| lower.contains(t)) {
        return "medical";
    }

    const FINANCIAL_TERMS: &[&str] = &[
        "income",
        "salary",
        "budget",
        "bank",
        "credit",
        "debt",
        "investment",
        "tax",
        "financial",
        "account",
    ];
    if FINANCIAL_TERMS.iter().any(|t| lower.contains(t)) {
        return "financial";
    }

    "personal"
}

// ---------------------------------------------------------------------------
// persist_candidates
// ---------------------------------------------------------------------------

/// Write a Vec<ExtractCandidate> to extract_confirm_candidates in outputs.db.
/// Returns the row ids of the inserted rows.
/// No production caller since the run-end pass was removed (items.id=263).
pub async fn persist_candidates(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    focus_run_id: &str,
    candidates: &[ExtractCandidate],
) -> Result<Vec<i64>, sqlx::Error> {
    if candidates.is_empty() {
        return Ok(vec![]);
    }

    let mut conn = open_outputs_db(user_id, persona_id, key_hex).await?;
    let now = crate::providers::utils::now();
    let mut ids = Vec::new();

    for c in candidates {
        let row = sqlx::query(
            "INSERT INTO extract_confirm_candidates
             (focus_run_id, field_name, extracted_value, sensitivity,
              reason, confidence, source, status, created_at, updated_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, 'pending', ?, ?)
             RETURNING id",
        )
        .bind(focus_run_id)
        .bind(&c.field_name)
        .bind(&c.extracted_value)
        .bind(&c.sensitivity)
        .bind(&c.reason)
        .bind(c.confidence)
        .bind(&c.source)
        .bind(&now)
        .bind(&now)
        .fetch_one(&mut conn)
        .await?;

        let id: i64 = row.try_get("id")?;
        ids.push(id);
    }

    Ok(ids)
}

// ---------------------------------------------------------------------------
// load_pending_candidates
// ---------------------------------------------------------------------------

/// Load all pending candidates for a focus run (for re-emit on resume).
pub async fn load_pending_candidates(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    focus_run_id: &str,
) -> Result<Vec<PersistedCandidate>, sqlx::Error> {
    let mut conn = open_outputs_db(user_id, persona_id, key_hex).await?;

    let rows = sqlx::query(
        "SELECT id, field_name, extracted_value, sensitivity, reason, confidence, source, status
         FROM extract_confirm_candidates
         WHERE focus_run_id = ? AND status = 'pending'
         ORDER BY id",
    )
    .bind(focus_run_id)
    .fetch_all(&mut conn)
    .await?;

    rows.into_iter()
        .map(|r| {
            let confidence: f64 = r.try_get("confidence")?;
            Ok(PersistedCandidate {
                id: r.try_get("id")?,
                field_name: r.try_get("field_name")?,
                extracted_value: r.try_get("extracted_value")?,
                sensitivity: r.try_get("sensitivity")?,
                reason: r.try_get("reason")?,
                confidence,
                warn_flag: confidence < CONFIDENCE_WARN_CEILING,
                status: r.try_get("status")?,
                source: r.try_get("source")?,
            })
        })
        .collect()
}

// ---------------------------------------------------------------------------
// load_unrecovered_rows
// ---------------------------------------------------------------------------

/// Load candidates with status='confirmed' AND persisted_at IS NULL.
/// These are crash-recovery targets -- personal.db write did not complete.
/// Returns Vec of (candidate_id, field_name, confirmed_value, sensitivity).
/// Sensitivity is read from persisted state -- never recomputed.
/// Recovery must replay exactly what was persisted; recomputing classify_sensitivity()
/// would silently apply any ruleset changes to records written under the old rules.
pub async fn load_unrecovered_rows(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    focus_run_id: &str,
) -> Result<Vec<(i64, String, String, String)>, sqlx::Error> {
    let mut conn = open_outputs_db(user_id, persona_id, key_hex).await?;

    let rows = sqlx::query(
        "SELECT id, field_name, confirmed_value, sensitivity
         FROM extract_confirm_candidates
         WHERE focus_run_id = ? AND status = 'confirmed' AND persisted_at IS NULL
         ORDER BY id",
    )
    .bind(focus_run_id)
    .fetch_all(&mut conn)
    .await?;

    rows.into_iter()
        .map(|r| {
            Ok((
                r.try_get::<i64, _>("id")?,
                r.try_get::<String, _>("field_name")?,
                r.try_get::<String, _>("confirmed_value")?,
                r.try_get::<String, _>("sensitivity")?,
            ))
        })
        .collect()
}

// ---------------------------------------------------------------------------
// mark_candidate_decided
// ---------------------------------------------------------------------------

/// Update a candidate row to confirmed or declined.
/// Sets confirmed_at or declined_at and updated_at.
/// Does NOT set persisted_at -- that is set only by set_persisted_at()
/// after personal.db write succeeds (step 3 of the cross-DB write sequence).
pub async fn mark_candidate_decided(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    candidate_id: i64,
    confirmed: bool,
    confirmed_value: Option<&str>,
) -> Result<(), sqlx::Error> {
    let mut conn = open_outputs_db(user_id, persona_id, key_hex).await?;
    let now = crate::providers::utils::now();

    if confirmed {
        sqlx::query(
            "UPDATE extract_confirm_candidates
             SET status = 'confirmed', confirmed_value = ?,
                 confirmed_at = ?, updated_at = ?
             WHERE id = ?",
        )
        .bind(confirmed_value)
        .bind(&now)
        .bind(&now)
        .bind(candidate_id)
        .execute(&mut conn)
        .await?;
    } else {
        sqlx::query(
            "UPDATE extract_confirm_candidates
             SET status = 'declined', declined_at = ?, updated_at = ?
             WHERE id = ?",
        )
        .bind(&now)
        .bind(&now)
        .bind(candidate_id)
        .execute(&mut conn)
        .await?;
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// set_persisted_at
// ---------------------------------------------------------------------------

/// Mark a candidate row as fully persisted (personal.db write complete).
/// Step 3 of the cross-database write sequence -- called after
/// save_personal_field() commits successfully.
pub async fn set_persisted_at(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    candidate_id: i64,
) -> Result<(), sqlx::Error> {
    let mut conn = open_outputs_db(user_id, persona_id, key_hex).await?;
    let now = crate::providers::utils::now();

    sqlx::query(
        "UPDATE extract_confirm_candidates
         SET persisted_at = ?, updated_at = ?
         WHERE id = ?",
    )
    .bind(&now)
    .bind(&now)
    .bind(candidate_id)
    .execute(&mut conn)
    .await?;

    Ok(())
}

// ---------------------------------------------------------------------------
// persist_confirmed_field
// ---------------------------------------------------------------------------

/// Write a confirmed candidate's value to personal.db via save_personal_field().
///
/// Idempotency guarantee: save_personal_field() uses field_name as the uniqueness
/// key within (user_id, persona_id). Replay of the same field_name produces an
/// UPDATE, not a duplicate INSERT. No duplicate rows or audit events result.
///
/// This is the idempotent personal.db step in the cross-database write sequence.
/// Crash recovery replays this function for any row with status='confirmed'
/// AND persisted_at IS NULL.
pub async fn persist_confirmed_field(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    field_name: &str,
    confirmed_value: &str,
    sensitivity: &str,
) -> Result<(), PersonalStoreError> {
    // items.id=930: the old values ("general", "redacted") violated the
    // entity_facts CHECK, so every write was rejected. Bind a valid policy.
    let abstraction = crate::persistence::personal_store::default_abstraction_for(sensitivity);
    let (abstraction_tier2, abstraction_tier3) = (abstraction, abstraction);

    save_personal_field(
        user_id,
        persona_id,
        key_hex,
        field_name,
        confirmed_value,
        sensitivity,
        /*source_id=*/ "extract_confirm",
        /*ownership_scope=*/ "self",
        abstraction_tier2,
        abstraction_tier3,
        /*source=*/ "extract_confirm",
        /*extra_metadata=*/ None,
    )
    .await?;

    Ok(())
}

// ---------------------------------------------------------------------------
// count_pending
// ---------------------------------------------------------------------------

/// Return the count of pending candidates for a focus run.
/// Used by resume_run() to decide whether to re-emit or proceed to output().
pub async fn count_pending(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    focus_run_id: &str,
) -> Result<i64, sqlx::Error> {
    let mut conn = open_outputs_db(user_id, persona_id, key_hex).await?;

    let row = sqlx::query(
        "SELECT COUNT(*) as cnt FROM extract_confirm_candidates
         WHERE focus_run_id = ? AND status = 'pending'",
    )
    .bind(focus_run_id)
    .fetch_one(&mut conn)
    .await?;

    row.try_get::<i64, _>("cnt")
}

// ---------------------------------------------------------------------------
// CandidateFields
// ---------------------------------------------------------------------------

/// Typed return from get_candidate_fields().
/// Avoids tuple field-order bugs at call sites in submit_extract_confirm.
pub struct CandidateFields {
    pub field_name: String,
    pub sensitivity: String,
}

// ---------------------------------------------------------------------------
// get_candidate_fields
// ---------------------------------------------------------------------------

/// Fetch field_name and sensitivity for a candidate by id.
/// Used by submit_extract_confirm to source these values from the DB rather
/// than trusting the frontend -- prevents a caller from substituting a
/// different field_name or downgrading the sensitivity classification.
/// Returns None if the candidate row does not exist.
pub async fn get_candidate_fields(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    candidate_id: i64,
) -> Result<Option<CandidateFields>, sqlx::Error> {
    let mut conn = open_outputs_db(user_id, persona_id, key_hex).await?;

    let row = sqlx::query(
        "SELECT field_name, sensitivity
         FROM extract_confirm_candidates
         WHERE id = ?",
    )
    .bind(candidate_id)
    .fetch_optional(&mut conn)
    .await?;

    match row {
        None => Ok(None),
        Some(r) => Ok(Some(CandidateFields {
            field_name: r.try_get("field_name")?,
            sensitivity: r.try_get("sensitivity")?,
        })),
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    const PF_KEY: &str = "deadbeef00112233445566778899aabbccddeeff00112233445566778899aabb";

    // items.id=930 stage 1: persist_confirmed_field against the real personal_001 CHECK.
    #[tokio::test]
    async fn persist_confirmed_field_succeeds_and_is_idempotent_against_the_real_schema() {
        use sqlx::Row;
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved = std::env::var("QR_DATA_ROOT").ok();
        let dir = tempfile::tempdir().unwrap();
        std::env::set_var("QR_DATA_ROOT", dir.path());
        let (u, p) = ("pcf-user", "pcf-persona");

        for (field, sens, want) in [
            ("home_city", "personal", "pass"),
            ("job_title", "general", "pass"),
            ("health_condition", "medical", "not_permitted"),
            ("annual_income", "financial", "not_permitted"),
        ] {
            persist_confirmed_field(u, p, PF_KEY, field, "first", sens)
                .await
                .unwrap_or_else(|e| panic!("{field}: {e}"));
            // Replay (crash recovery) supersedes, never duplicates.
            persist_confirmed_field(u, p, PF_KEY, field, "second", sens)
                .await
                .unwrap();
            let mut conn = crate::persistence::personal_store::open_personal_db(u, p, PF_KEY)
                .await
                .unwrap();
            let rows = sqlx::query(
                "SELECT field_value, abstraction_tier2, abstraction_tier3 FROM entity_facts
                 WHERE entity_id IS NULL AND field_name = ? AND valid_until IS NULL",
            )
            .bind(field)
            .fetch_all(&mut conn)
            .await
            .unwrap();
            assert_eq!(rows.len(), 1, "{field}");
            assert_eq!(rows[0].get::<String, _>(0), "second");
            assert_eq!(rows[0].get::<String, _>(1), want);
            assert_eq!(rows[0].get::<String, _>(2), want);
        }

        match saved {
            Some(v) => std::env::set_var("QR_DATA_ROOT", v),
            None => std::env::remove_var("QR_DATA_ROOT"),
        }
    }

    #[test]
    fn test_classify_sensitivity_medical() {
        assert_eq!(classify_sensitivity("health_condition"), "medical");
        assert_eq!(classify_sensitivity("current_medication"), "medical");
        assert_eq!(classify_sensitivity("known_allergy"), "medical");
    }

    #[test]
    fn test_classify_sensitivity_financial() {
        assert_eq!(classify_sensitivity("annual_income"), "financial");
        assert_eq!(classify_sensitivity("credit_score"), "financial");
        assert_eq!(classify_sensitivity("bank_name"), "financial");
    }

    #[test]
    fn test_classify_sensitivity_personal_default() {
        assert_eq!(classify_sensitivity("preferred_name"), "personal");
        assert_eq!(classify_sensitivity("home_city"), "personal");
        assert_eq!(classify_sensitivity("occupation"), "personal");
    }
}
