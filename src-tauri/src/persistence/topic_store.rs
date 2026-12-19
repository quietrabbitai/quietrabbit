// src-tauri/src/persistence/topic_store.rs
//
// Topic CRUD, run history, classification preferences, and topic storage
// location registry. All backed by outputs.db (per-user, per-persona, encrypted)
// (items.id=661: nothing about a topic is kept in the unencrypted shared.db any
// more. The old topic_index mirror held topic names there in plaintext and
// nothing read it back; the dashboard reads the topics table below.)
//
// Responsibility boundary:
//   topic_store    -- topic lifecycle state, run history, classification prefs,
//                     storage location registry
//   lifecycle      -- focus_run state transitions (create, promote, status)
//   domain_context_store -- domain_context.db reads and writes
//   plan_state_store     -- plan_state.db reads and writes
//
// topic_storage_locations is a DISCOVERY INDEX -- not the authoritative source
// of truth for filesystem state. Boot Check uses it as primary lookup.
// Filesystem existence takes precedence on backup restore or manual recovery.
//
// Path helpers ensure_focus_dirs and get_plan_state_path are exported as pub
// from this module as the canonical source; their former private duplicates
// in plan_state_store.rs and migrations.rs were unified onto these exports
// (items.id=222). get_domain_context_path is NOT one of this module's
// exports -- items.id=94 found it dead here (zero callers) and removed it;
// the canonical (still-private) copy lives in domain_context_store.rs, which
// owns the concept. migrations.rs's own domain_context.db path construction
// remains a separate, not-yet-unified duplicate of that private copy.
//
// QUERY STYLE: runtime sqlx::query() only -- no query!() macros.
// PRAGMA key applied via SqliteConnectOptions (D6-346).
// Caller supplies bare hex; store wraps it in SQLCipher x'...' syntax.

use crate::persistence::savepoint::rollback_to_and_release;
use std::path::PathBuf;

use chrono::{Duration, Utc};
use sqlx::ConnectOptions;
use sqlx::Row;
use sqlx::SqliteConnection;
use thiserror::Error;

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

fn run_history_retention_days() -> i64 {
    std::env::var("QR_RUN_HISTORY_RETENTION_DAYS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(90)
}

// ---------------------------------------------------------------------------
// Structs
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct Topic {
    pub id: String,
    pub focus_id: String,
    pub user_id: String,
    pub persona_id: String,
    pub lifecycle_state: String,
    pub placeholder_name: String,
    pub created_at: String,
    pub updated_at: String,
    pub name: Option<String>,
    pub dormant_since: Option<String>,
    pub closed_at: Option<String>,
    pub extra_metadata: serde_json::Value,
}

impl Topic {
    pub fn display_name(&self) -> &str {
        self.name.as_deref().unwrap_or(&self.placeholder_name)
    }
}

#[derive(Debug, Clone)]
pub struct ClassificationPreference {
    pub id: String,
    pub focus_id: String,
    pub persona_id: String,
    pub content_type: String,
    pub visibility_scope: String,
    pub transformation: String,
    pub user_calibrated: bool,
    pub confidence: f64,
    pub created_at: String,
    pub updated_at: String,
    pub sensitivity_preset: Option<String>,
    pub last_applied_at: Option<String>,
}

#[derive(Debug, Clone)]
pub struct PromotableRun {
    pub id: String,
    pub focus_run_id: String,
    pub focus_id: String,
    pub output_id: Option<String>,
    pub output_type: Option<String>,
    pub created_at: String,
    pub promote_window_expires_at: Option<String>,
}

// ---------------------------------------------------------------------------
// Error type
// ---------------------------------------------------------------------------

#[derive(Debug, Error)]
pub enum TopicStoreError {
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
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Migration error: {0}")]
    Migration(#[from] crate::persistence::migrations::MigrationError),
}

// ---------------------------------------------------------------------------
// Path helpers (public -- canonical source for focus/topic directory structure)
// ---------------------------------------------------------------------------

/// Lazily create the directory structure for a focus and optionally a topic.
/// Called at Phase 3 INITIALIZE before opening domain_context.db or plan_state.db.
/// Returns (focus_dir, topic_dir). topic_dir is None if topic_id is not provided.
pub fn ensure_focus_dirs(
    user_id: &str,
    persona_id: &str,
    focus_id: &str,
    topic_id: Option<&str>,
) -> Result<(PathBuf, Option<PathBuf>), TopicStoreError> {
    let focus_dir = crate::persistence::path_segment::persona_dir(user_id, persona_id)?
        .join("focuses")
        .join(crate::persistence::path_segment::check_loose(
            crate::persistence::path_segment::SegmentKind::Focus,
            focus_id,
        )?);
    // items.id=636: the topic id is checked before the focus folder is made.
    if let Some(tid) = topic_id {
        crate::persistence::path_segment::check_loose(
            crate::persistence::path_segment::SegmentKind::Topic,
            tid,
        )?;
    }
    std::fs::create_dir_all(&focus_dir)?;

    let topic_dir = if let Some(tid) = topic_id {
        let td = focus_dir.join("topics").join(tid);
        std::fs::create_dir_all(&td)?;
        Some(td)
    } else {
        None
    };

    Ok((focus_dir, topic_dir))
}

/// Return the canonical path for a topic's plan_state.db.
pub fn get_plan_state_path(
    user_id: &str,
    persona_id: &str,
    focus_id: &str,
    topic_id: &str,
) -> Result<PathBuf, crate::persistence::path_segment::UnsafePathSegment> {
    Ok(
        crate::persistence::path_segment::persona_dir(user_id, persona_id)?
            .join("focuses")
            .join(crate::persistence::path_segment::check_loose(
                crate::persistence::path_segment::SegmentKind::Focus,
                focus_id,
            )?)
            .join("topics")
            .join(crate::persistence::path_segment::check_loose(
                crate::persistence::path_segment::SegmentKind::Topic,
                topic_id,
            )?)
            .join("plan_state.db"),
    )
}

// ---------------------------------------------------------------------------
// Row mapping helpers
// ---------------------------------------------------------------------------

fn row_to_topic(r: &sqlx::sqlite::SqliteRow) -> Result<Topic, sqlx::Error> {
    // JSON parse fallback: returns json!({}) on malformed extra_metadata.
    // Intentional resilience -- a crashed read is worse than missing metadata.
    // If diagnostic tests surface unexpected empty metadata, check DB integrity.
    let extra_metadata: serde_json::Value = serde_json::from_str(
        &r.try_get::<String, _>("extra_metadata")
            .unwrap_or_else(|_| "{}".to_owned()),
    )
    .unwrap_or_else(|_| serde_json::json!({}));

    Ok(Topic {
        id: r.try_get("id")?,
        focus_id: r.try_get("focus_id")?,
        user_id: r.try_get("user_id")?,
        persona_id: r.try_get("persona_id")?,
        lifecycle_state: r.try_get("lifecycle_state")?,
        placeholder_name: r.try_get("placeholder_name")?,
        created_at: r.try_get("created_at")?,
        updated_at: r.try_get("updated_at")?,
        name: r.try_get("name")?,
        dormant_since: r.try_get("dormant_since")?,
        closed_at: r.try_get("closed_at")?,
        extra_metadata,
    })
}

fn row_to_classification_preference(
    r: &sqlx::sqlite::SqliteRow,
) -> Result<ClassificationPreference, sqlx::Error> {
    Ok(ClassificationPreference {
        id: r.try_get("id")?,
        focus_id: r.try_get("focus_id")?,
        persona_id: r.try_get("persona_id")?,
        content_type: r.try_get("content_type")?,
        visibility_scope: r.try_get("visibility_scope")?,
        transformation: r.try_get("transformation")?,
        sensitivity_preset: r.try_get("sensitivity_preset")?,
        user_calibrated: r.try_get::<i64, _>("user_calibrated")? != 0,
        confidence: r.try_get("confidence")?,
        last_applied_at: r.try_get("last_applied_at")?,
        created_at: r.try_get("created_at")?,
        updated_at: r.try_get("updated_at")?,
    })
}

// ---------------------------------------------------------------------------
// DB openers
// ---------------------------------------------------------------------------

/// Open outputs.db (encrypted, per-user per-persona).
///
/// key_hex boundary (items.id=268): this fn and every public fn in this file
/// keep taking key_hex: &str -- that hasn't changed, and shouldn't, since
/// these are plain library functions (not #[tauri::command]s). What changed
/// is who calls them: every command-layer caller now derives key_hex from
/// auth::registry::KeyRegistry server-side (see commands/qr_hosted.rs for the
/// reference pattern) instead of accepting it as a bare IPC parameter from
/// the frontend.
async fn open_outputs_db(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
) -> Result<SqliteConnection, TopicStoreError> {
    crate::auth::epoch_guard::ensure_current(user_id).await?;
    let db_path =
        crate::persistence::path_segment::persona_dir(user_id, persona_id)?.join("outputs.db");

    if !db_path.exists() {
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

// ---------------------------------------------------------------------------
// Topic CRUD
// ---------------------------------------------------------------------------

/// Create a new topic in outputs.db.
/// Also registers plan_state.db path in topic_storage_locations.
/// placeholder_name generated from focus_id + timestamp if not provided.
/// name: user-assigned. None = unnamed (naming offered on resume).
pub async fn create_topic(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    focus_id: &str,
    name: Option<&str>,
    placeholder_name: Option<&str>,
) -> Result<Topic, TopicStoreError> {
    let topic_id = uuid::Uuid::new_v4().to_string();
    let timestamp = crate::providers::utils::now();
    // Placeholder format: "focus_id -- YYYY-MM-DD HH:MM"
    // Uses chrono format directly -- avoids brittle string-slice indexing.
    let ph_name = placeholder_name.map(|s| s.to_owned()).unwrap_or_else(|| {
        let formatted = Utc::now().format("%Y-%m-%d %H:%M").to_string();
        format!("{} \u{2014} {}", focus_id, formatted)
    });
    let plan_state_path = get_plan_state_path(user_id, persona_id, focus_id, &topic_id)?
        .to_string_lossy()
        .to_string();

    let mut conn = open_outputs_db(user_id, persona_id, key_hex).await?;

    // SAVEPOINT: topics INSERT and topic_storage_locations INSERT are a logical unit.
    // If the storage location INSERT fails, the topic row must not persist orphaned.
    // Failures go through savepoint::rollback_to_and_release, as in migrations.rs.
    sqlx::query("SAVEPOINT create_topic_sp")
        .execute(&mut conn)
        .await?;

    let topic_result = sqlx::query(
        "INSERT INTO topics
         (id, focus_id, user_id, persona_id, name, placeholder_name,
          lifecycle_state, created_at, updated_at, extra_metadata)
         VALUES (?, ?, ?, ?, ?, ?, 'active', ?, ?, '{}')",
    )
    .bind(&topic_id)
    .bind(focus_id)
    .bind(user_id)
    .bind(persona_id)
    .bind(name)
    .bind(&ph_name)
    .bind(&timestamp)
    .bind(&timestamp)
    .execute(&mut conn)
    .await;

    if let Err(e) = topic_result {
        rollback_to_and_release(&mut conn, "create_topic_sp").await;
        return Err(TopicStoreError::Database(e));
    }

    let storage_result = sqlx::query(
        "INSERT INTO topic_storage_locations (topic_id, db_path, created_at)
         VALUES (?, ?, ?)",
    )
    .bind(&topic_id)
    .bind(&plan_state_path)
    .bind(&timestamp)
    .execute(&mut conn)
    .await;

    if let Err(e) = storage_result {
        rollback_to_and_release(&mut conn, "create_topic_sp").await;
        return Err(TopicStoreError::Database(e));
    }

    sqlx::query("RELEASE create_topic_sp")
        .execute(&mut conn)
        .await?;

    Ok(Topic {
        id: topic_id,
        focus_id: focus_id.to_owned(),
        user_id: user_id.to_owned(),
        persona_id: persona_id.to_owned(),
        name: name.map(|s| s.to_owned()),
        placeholder_name: ph_name,
        lifecycle_state: "active".to_owned(),
        created_at: timestamp.clone(),
        updated_at: timestamp,
        dormant_since: None,
        closed_at: None,
        extra_metadata: serde_json::json!({}),
    })
}

/// Fetch a topic by id. Returns None if not found.
/// Filters on user_id and persona_id for defensive tenant isolation.
pub async fn get_topic(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    topic_id: &str,
) -> Result<Option<Topic>, TopicStoreError> {
    let mut conn = open_outputs_db(user_id, persona_id, key_hex).await?;

    let row = sqlx::query(
        "SELECT id, focus_id, user_id, persona_id, name, placeholder_name,
                lifecycle_state, dormant_since, created_at, updated_at,
                closed_at, extra_metadata
         FROM topics WHERE id = ? AND user_id = ? AND persona_id = ?",
    )
    .bind(topic_id)
    .bind(user_id)
    .bind(persona_id)
    .fetch_optional(&mut conn)
    .await?;

    match row {
        None => Ok(None),
        Some(r) => Ok(Some(row_to_topic(&r).map_err(TopicStoreError::Database)?)),
    }
}

/// List topics with optional filters. Ordered by updated_at DESC.
/// Always filters on user_id and persona_id for tenant isolation.
pub async fn list_topics(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    focus_id: Option<&str>,
    lifecycle_state: Option<&str>,
) -> Result<Vec<Topic>, TopicStoreError> {
    let mut conn = open_outputs_db(user_id, persona_id, key_hex).await?;

    let mut qb = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
        "SELECT id, focus_id, user_id, persona_id, name, placeholder_name,
                lifecycle_state, dormant_since, created_at, updated_at,
                closed_at, extra_metadata FROM topics WHERE user_id = ",
    );
    qb.push_bind(user_id);
    qb.push(" AND persona_id = ");
    qb.push_bind(persona_id);

    if let Some(fid) = focus_id {
        qb.push(" AND focus_id = ");
        qb.push_bind(fid);
    }
    if let Some(state) = lifecycle_state {
        qb.push(" AND lifecycle_state = ");
        qb.push_bind(state);
    }
    qb.push(" ORDER BY updated_at DESC");

    let rows = qb.build().fetch_all(&mut conn).await?;

    rows.iter()
        .map(|r| row_to_topic(r).map_err(TopicStoreError::Database))
        .collect()
}

/// Update topic lifecycle state. Returns true if found and updated.
/// Automatically sets closed_at when transitioning to complete or closed.
///
/// Completion authority invariant (ADR-013 Section 8.9):
/// topics.lifecycle_state NEVER set to 'complete' by system autonomously.
/// This function does not enforce that -- callers must not pass 'complete'
/// from system code. Only user-initiated calls may pass 'complete'.
pub async fn update_topic_state(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    topic_id: &str,
    lifecycle_state: &str,
    dormant_since: Option<&str>,
) -> Result<bool, TopicStoreError> {
    let timestamp = crate::providers::utils::now();
    let closed_at: Option<&str> = if lifecycle_state == "complete" || lifecycle_state == "closed" {
        Some(&timestamp)
    } else {
        None
    };

    let mut conn = open_outputs_db(user_id, persona_id, key_hex).await?;

    let result = sqlx::query(
        "UPDATE topics SET lifecycle_state = ?, dormant_since = ?,
         closed_at = ?, updated_at = ? WHERE id = ?",
    )
    .bind(lifecycle_state)
    .bind(dormant_since)
    .bind(closed_at)
    .bind(&timestamp)
    .bind(topic_id)
    .execute(&mut conn)
    .await?;

    Ok(result.rows_affected() > 0)
}

/// Set or update the user-assigned name for a topic.
/// Returns true if found and updated.
pub async fn name_topic(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    topic_id: &str,
    name: &str,
) -> Result<bool, TopicStoreError> {
    let timestamp = crate::providers::utils::now();
    let mut conn = open_outputs_db(user_id, persona_id, key_hex).await?;

    let result = sqlx::query("UPDATE topics SET name = ?, updated_at = ? WHERE id = ?")
        .bind(name)
        .bind(&timestamp)
        .bind(topic_id)
        .execute(&mut conn)
        .await?;

    Ok(result.rows_affected() > 0)
}

// ---------------------------------------------------------------------------
// Topic storage location registry
// ---------------------------------------------------------------------------

/// Retrieve the registered plan_state.db path from the discovery index.
/// Returns None if not registered.
/// Boot Check uses this as primary lookup -- filesystem scan is orphan fallback only.
pub async fn get_plan_state_db_path(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    topic_id: &str,
) -> Result<Option<String>, TopicStoreError> {
    let mut conn = open_outputs_db(user_id, persona_id, key_hex).await?;

    let row = sqlx::query("SELECT db_path FROM topic_storage_locations WHERE topic_id = ?")
        .bind(topic_id)
        .fetch_optional(&mut conn)
        .await?;

    match row {
        None => Ok(None),
        Some(r) => Ok(Some(r.try_get("db_path")?)),
    }
}

/// Mark a topic's plan_state.db as verified at current time.
pub async fn mark_storage_location_verified(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    topic_id: &str,
) -> Result<(), TopicStoreError> {
    let mut conn = open_outputs_db(user_id, persona_id, key_hex).await?;
    sqlx::query(
        "UPDATE topic_storage_locations SET verified_at = ?, orphaned = 0
         WHERE topic_id = ?",
    )
    .bind(crate::providers::utils::now())
    .bind(topic_id)
    .execute(&mut conn)
    .await?;
    Ok(())
}

/// Mark a topic's plan_state.db as orphaned (file missing at Boot Check).
/// Boot Check never auto-deletes -- surfaces as dashboard notification.
pub async fn mark_storage_location_orphaned(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    topic_id: &str,
) -> Result<(), TopicStoreError> {
    let mut conn = open_outputs_db(user_id, persona_id, key_hex).await?;
    sqlx::query(
        "UPDATE topic_storage_locations SET orphaned = 1, verified_at = ?
         WHERE topic_id = ?",
    )
    .bind(crate::providers::utils::now())
    .bind(topic_id)
    .execute(&mut conn)
    .await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Run history
// ---------------------------------------------------------------------------

/// Create a run_history entry for a focus run.
///
/// Quick Ask invariant: promote_window_expires_at is always NULL for Quick Ask.
/// Named runs (topic_id non-null) also have no promote window.
/// 90-day promote window applies only to unnamed non-Quick Ask runs.
///
/// Returns the run_history entry id.
#[allow(clippy::too_many_arguments)] // Explicit architecture boundary; see D6-342/D6-346.
pub async fn create_run_history_entry(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    focus_run_id: &str,
    focus_id: &str,
    is_quick_ask: bool,
    topic_id: Option<&str>,
    output_id: Option<&str>,
    output_type: Option<&str>,
) -> Result<String, TopicStoreError> {
    let entry_id = uuid::Uuid::new_v4().to_string();
    let timestamp = crate::providers::utils::now();

    let promote_expires: Option<String> = if !is_quick_ask && topic_id.is_none() {
        let expiry = Utc::now() + Duration::days(run_history_retention_days());
        Some(expiry.to_rfc3339())
    } else {
        None
    };

    let mut conn = open_outputs_db(user_id, persona_id, key_hex).await?;

    sqlx::query(
        "INSERT INTO run_history
         (id, focus_run_id, focus_id, persona_id, topic_id,
          output_id, output_type, is_quick_ask,
          promote_window_expires_at, created_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&entry_id)
    .bind(focus_run_id)
    .bind(focus_id)
    .bind(persona_id)
    .bind(topic_id)
    .bind(output_id)
    .bind(output_type)
    .bind(if is_quick_ask { 1i64 } else { 0i64 })
    .bind(promote_expires.as_deref())
    .bind(&timestamp)
    .execute(&mut conn)
    .await?;

    Ok(entry_id)
}

/// Set output_id to NULL in run_history when a Library output is deleted.
/// Entry retained for audit unless user explicitly purges.
pub async fn nullify_run_history_output(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    output_id: &str,
) -> Result<(), TopicStoreError> {
    let mut conn = open_outputs_db(user_id, persona_id, key_hex).await?;
    sqlx::query("UPDATE run_history SET output_id = NULL WHERE output_id = ?")
        .bind(output_id)
        .execute(&mut conn)
        .await?;
    Ok(())
}

/// List unnamed non-Quick Ask runs within their promote window.
/// Used for "Promote to topic" UI (90-day window).
pub async fn list_promotable_runs(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    focus_id: Option<&str>,
) -> Result<Vec<PromotableRun>, TopicStoreError> {
    let current_time = crate::providers::utils::now();
    let mut conn = open_outputs_db(user_id, persona_id, key_hex).await?;

    let mut qb = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
        "SELECT id, focus_run_id, focus_id, output_id, output_type,
                created_at, promote_window_expires_at
         FROM run_history
         WHERE topic_id IS NULL AND is_quick_ask = 0
         AND promote_window_expires_at > ",
    );
    qb.push_bind(&current_time);

    if let Some(fid) = focus_id {
        qb.push(" AND focus_id = ");
        qb.push_bind(fid);
    }
    qb.push(" ORDER BY created_at DESC");

    let rows = qb.build().fetch_all(&mut conn).await?;

    let mut result = Vec::new();
    for r in rows {
        result.push(PromotableRun {
            id: r.try_get("id")?,
            focus_run_id: r.try_get("focus_run_id")?,
            focus_id: r.try_get("focus_id")?,
            output_id: r.try_get("output_id")?,
            output_type: r.try_get("output_type")?,
            created_at: r.try_get("created_at")?,
            promote_window_expires_at: r.try_get("promote_window_expires_at")?,
        });
    }
    Ok(result)
}

// ---------------------------------------------------------------------------
// Classification preferences
// ---------------------------------------------------------------------------

/// Fetch the classification preference for a content type within a focus.
/// Returns None if no preference established -- Mode 2 should fire.
pub async fn get_classification_preference(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    focus_id: &str,
    content_type: &str,
) -> Result<Option<ClassificationPreference>, TopicStoreError> {
    let mut conn = open_outputs_db(user_id, persona_id, key_hex).await?;

    let row = sqlx::query(
        "SELECT id, focus_id, persona_id, content_type, visibility_scope,
                transformation, sensitivity_preset, user_calibrated,
                confidence, last_applied_at, created_at, updated_at
         FROM classification_preferences
         WHERE focus_id = ? AND persona_id = ? AND content_type = ?",
    )
    .bind(focus_id)
    .bind(persona_id)
    .bind(content_type)
    .fetch_optional(&mut conn)
    .await?;

    match row {
        None => Ok(None),
        Some(r) => Ok(Some(
            row_to_classification_preference(&r).map_err(TopicStoreError::Database)?,
        )),
    }
}

/// Insert or update a classification preference. Returns the preference id.
/// Mode 2 response: user_calibrated=true. Mode 1 inference: user_calibrated=false.
///
/// Preset-to-dimensions mapping:
///   standard  = tier2_permitted  + generalize_ok
///   sensitive = anonymous_tier2  + anonymize_ok
///   private   = tier_1_only      + generalize_ok
///   locked    = tier_1_only      + no_generalize
#[allow(clippy::too_many_arguments)] // Explicit architecture boundary; see D6-342/D6-346.
pub async fn upsert_classification_preference(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    focus_id: &str,
    content_type: &str,
    visibility_scope: &str,
    transformation: &str,
    sensitivity_preset: Option<&str>,
    user_calibrated: bool,
    confidence: f64,
) -> Result<String, TopicStoreError> {
    let timestamp = crate::providers::utils::now();
    let mut conn = open_outputs_db(user_id, persona_id, key_hex).await?;

    let existing_id: Option<String> = sqlx::query(
        "SELECT id FROM classification_preferences
         WHERE focus_id = ? AND persona_id = ? AND content_type = ?",
    )
    .bind(focus_id)
    .bind(persona_id)
    .bind(content_type)
    .fetch_optional(&mut conn)
    .await?
    .map(|r| r.try_get("id"))
    .transpose()
    .map_err(TopicStoreError::Database)?;

    if let Some(ref eid) = existing_id {
        sqlx::query(
            "UPDATE classification_preferences SET
             visibility_scope = ?, transformation = ?,
             sensitivity_preset = ?, user_calibrated = ?,
             confidence = ?, updated_at = ?
             WHERE id = ?",
        )
        .bind(visibility_scope)
        .bind(transformation)
        .bind(sensitivity_preset)
        .bind(if user_calibrated { 1i64 } else { 0i64 })
        .bind(confidence)
        .bind(&timestamp)
        .bind(eid)
        .execute(&mut conn)
        .await?;

        Ok(eid.clone())
    } else {
        let pref_id = uuid::Uuid::new_v4().to_string();
        sqlx::query(
            "INSERT INTO classification_preferences
             (id, focus_id, persona_id, content_type, visibility_scope,
              transformation, sensitivity_preset, user_calibrated,
              confidence, created_at, updated_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&pref_id)
        .bind(focus_id)
        .bind(persona_id)
        .bind(content_type)
        .bind(visibility_scope)
        .bind(transformation)
        .bind(sensitivity_preset)
        .bind(if user_calibrated { 1i64 } else { 0i64 })
        .bind(confidence)
        .bind(&timestamp)
        .bind(&timestamp)
        .execute(&mut conn)
        .await?;

        Ok(pref_id)
    }
}

/// Update last_applied_at timestamp when a Mode 1 preference is used.
pub async fn record_preference_applied(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    focus_id: &str,
    content_type: &str,
) -> Result<(), TopicStoreError> {
    let mut conn = open_outputs_db(user_id, persona_id, key_hex).await?;
    sqlx::query(
        "UPDATE classification_preferences SET last_applied_at = ?
         WHERE focus_id = ? AND persona_id = ? AND content_type = ?",
    )
    .bind(crate::providers::utils::now())
    .bind(focus_id)
    .bind(persona_id)
    .bind(content_type)
    .execute(&mut conn)
    .await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Tests (items.id=214): every call below opens the real encrypted outputs.db
// file through open_outputs_db (connect_options_encrypted on a per-database
// subkey), on its own connection, so each read proves the write reached disk.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    const USER: &str = "topic-214-user";
    const PERSONA: &str = "topic-214-persona";
    const KEY: &str = "2142142142142142142142142142142142142142142142142142142142142142";
    const OTHER_KEY: &str = "9999999999999999999999999999999999999999999999999999999999999999";

    /// Points QR_DATA_ROOT at a fresh directory for one test and restores it.
    struct DataRoot {
        _lock: tokio::sync::MutexGuard<'static, ()>,
        saved: Option<String>,
        _dir: tempfile::TempDir,
    }

    impl DataRoot {
        async fn new() -> Self {
            let lock = crate::test_support::ENV_MUTEX.lock().await;
            let saved = std::env::var("QR_DATA_ROOT").ok();
            let dir = tempfile::tempdir().unwrap();
            std::env::set_var("QR_DATA_ROOT", dir.path());
            Self {
                _lock: lock,
                saved,
                _dir: dir,
            }
        }
    }

    impl Drop for DataRoot {
        fn drop(&mut self) {
            match self.saved.take() {
                Some(v) => std::env::set_var("QR_DATA_ROOT", v),
                None => std::env::remove_var("QR_DATA_ROOT"),
            }
        }
    }

    fn outputs_db_path() -> PathBuf {
        crate::persistence::path_segment::persona_dir(USER, PERSONA)
            .unwrap()
            .join("outputs.db")
    }

    #[tokio::test]
    async fn a_topic_round_trips_through_the_encrypted_file() {
        let _root = DataRoot::new().await;
        let created = create_topic(USER, PERSONA, KEY, "writing-assistant", None, None)
            .await
            .unwrap();
        assert!(
            outputs_db_path().exists(),
            "the first call creates outputs.db"
        );
        assert_eq!(created.lifecycle_state, "active");
        assert_eq!(created.name, None);

        let read = get_topic(USER, PERSONA, KEY, &created.id)
            .await
            .unwrap()
            .expect("the topic is on disk");
        assert_eq!(read.id, created.id);
        assert_eq!(read.focus_id, "writing-assistant");
        assert_eq!(read.placeholder_name, created.placeholder_name);
        assert_eq!(read.display_name(), created.placeholder_name);

        assert!(name_topic(USER, PERSONA, KEY, &created.id, "Garden plans")
            .await
            .unwrap());
        let named = get_topic(USER, PERSONA, KEY, &created.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(named.display_name(), "Garden plans");
        assert!(!name_topic(USER, PERSONA, KEY, "no-such-topic", "x")
            .await
            .unwrap());
    }

    #[tokio::test]
    async fn the_list_filters_by_focus_and_state() {
        let _root = DataRoot::new().await;
        let a = create_topic(USER, PERSONA, KEY, "focus-a", Some("A"), None)
            .await
            .unwrap();
        let b = create_topic(USER, PERSONA, KEY, "focus-b", Some("B"), None)
            .await
            .unwrap();
        assert!(update_topic_state(
            USER,
            PERSONA,
            KEY,
            &b.id,
            "paused",
            Some("2026-12-01T00:00:00Z")
        )
        .await
        .unwrap());
        let all = list_topics(USER, PERSONA, KEY, None, None).await.unwrap();
        assert_eq!(all.len(), 2);
        let only_a = list_topics(USER, PERSONA, KEY, Some("focus-a"), None)
            .await
            .unwrap();
        assert_eq!(
            only_a.iter().map(|t| &t.id).collect::<Vec<_>>(),
            vec![&a.id]
        );
        let dormant = list_topics(USER, PERSONA, KEY, None, Some("paused"))
            .await
            .unwrap();
        assert_eq!(dormant.len(), 1);
        assert_eq!(dormant[0].id, b.id);
        assert_eq!(
            dormant[0].dormant_since.as_deref(),
            Some("2026-12-01T00:00:00Z")
        );
    }

    #[tokio::test]
    async fn a_topic_registers_its_plan_state_location_and_it_can_be_marked() {
        let _root = DataRoot::new().await;
        let t = create_topic(USER, PERSONA, KEY, "focus-p", None, None)
            .await
            .unwrap();
        let registered = get_plan_state_db_path(USER, PERSONA, KEY, &t.id)
            .await
            .unwrap()
            .expect("create_topic registers the plan_state.db path");
        assert_eq!(
            PathBuf::from(&registered),
            get_plan_state_path(USER, PERSONA, "focus-p", &t.id).unwrap()
        );
        mark_storage_location_orphaned(USER, PERSONA, KEY, &t.id)
            .await
            .unwrap();
        mark_storage_location_verified(USER, PERSONA, KEY, &t.id)
            .await
            .unwrap();
        assert_eq!(
            get_plan_state_db_path(USER, PERSONA, KEY, "no-such-topic")
                .await
                .unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn run_history_and_its_promote_window() {
        let _root = DataRoot::new().await;
        // run_history.focus_run_id references focus_runs(id), so the runs exist first.
        for id in ["run-1", "run-2"] {
            crate::persistence::output_store::test_seed_focus_run(
                USER, PERSONA, KEY, id, "focus-r",
            )
            .await
            .unwrap();
        }
        // A Focus run outside a topic gets a promote window; a Quick Ask never does.
        create_run_history_entry(
            USER,
            PERSONA,
            KEY,
            "run-1",
            "focus-r",
            false,
            None,
            Some("out-1"),
            Some("draft"),
        )
        .await
        .unwrap();
        create_run_history_entry(
            USER,
            PERSONA,
            KEY,
            "run-2",
            "focus-r",
            true,
            None,
            Some("out-2"),
            Some("draft"),
        )
        .await
        .unwrap();
        let promotable = list_promotable_runs(USER, PERSONA, KEY, Some("focus-r"))
            .await
            .unwrap();
        assert_eq!(promotable.len(), 1);
        assert_eq!(promotable[0].focus_run_id, "run-1");
        assert_eq!(promotable[0].output_id.as_deref(), Some("out-1"));

        nullify_run_history_output(USER, PERSONA, KEY, "out-1")
            .await
            .unwrap();
        let after = list_promotable_runs(USER, PERSONA, KEY, None)
            .await
            .unwrap();
        assert_eq!(after[0].output_id, None, "a deleted output is unlinked");
    }

    #[tokio::test]
    async fn a_classification_preference_is_upserted_and_stamped() {
        let _root = DataRoot::new().await;
        assert!(
            get_classification_preference(USER, PERSONA, KEY, "focus-c", "notes")
                .await
                .unwrap()
                .is_none()
        );
        let first = upsert_classification_preference(
            USER,
            PERSONA,
            KEY,
            "focus-c",
            "notes",
            "tier_1_only",
            "no_transform",
            None,
            false,
            0.5,
        )
        .await
        .unwrap();
        let second = upsert_classification_preference(
            USER,
            PERSONA,
            KEY,
            "focus-c",
            "notes",
            "tier2_permitted",
            "anonymize_ok",
            Some("sensitive"),
            true,
            0.9,
        )
        .await
        .unwrap();
        assert_eq!(first, second, "one row per Focus, Persona and content type");
        record_preference_applied(USER, PERSONA, KEY, "focus-c", "notes")
            .await
            .unwrap();
        let p = get_classification_preference(USER, PERSONA, KEY, "focus-c", "notes")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(p.visibility_scope, "tier2_permitted");
        assert_eq!(p.transformation, "anonymize_ok");
        assert_eq!(p.sensitivity_preset.as_deref(), Some("sensitive"));
        assert!(p.user_calibrated);
        assert!(p.last_applied_at.is_some());
    }

    /// The file is encrypted: another key opens nothing, and the plaintext of a
    /// topic name is not in the bytes on disk.
    #[tokio::test]
    async fn another_key_cannot_read_the_file_and_the_name_is_not_on_disk_in_clear() {
        let _root = DataRoot::new().await;
        let t = create_topic(
            USER,
            PERSONA,
            KEY,
            "focus-k",
            Some("QR-PLAINTEXT-TOPIC-MARKER"),
            None,
        )
        .await
        .unwrap();
        assert!(get_topic(USER, PERSONA, OTHER_KEY, &t.id).await.is_err());
        let dir = outputs_db_path().parent().unwrap().to_path_buf();
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_file() {
                let bytes = std::fs::read(&path).unwrap();
                assert!(
                    !bytes
                        .windows(b"QR-PLAINTEXT-TOPIC-MARKER".len())
                        .any(|w| w == b"QR-PLAINTEXT-TOPIC-MARKER"),
                    "{path:?} holds the topic name in clear"
                );
            }
        }
    }

    /// A corrupt outputs.db is an error, never a panic, and it is left as it was:
    /// the opener does not migrate over it (it migrates only a missing file).
    #[tokio::test]
    async fn a_corrupt_outputs_db_is_an_error_and_is_left_untouched() {
        let root = DataRoot::new().await;
        let path = outputs_db_path();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let garbage = b"this is not an SQLite or SQLCipher database, just bytes".repeat(100);
        std::fs::write(&path, &garbage).unwrap();
        assert!(get_topic(USER, PERSONA, KEY, "any").await.is_err());
        assert!(list_topics(USER, PERSONA, KEY, None, None).await.is_err());
        assert!(create_topic(USER, PERSONA, KEY, "focus-x", None, None)
            .await
            .is_err());
        assert_eq!(
            std::fs::read(&path).unwrap(),
            garbage,
            "the file is not rewritten"
        );
        drop(root);
    }
}
