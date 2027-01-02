// src-tauri/src/persistence/personal_store.rs
//
// Personal field and voice profile data access layer.
// Operates on personal.db — per-user, per-persona, SQLCipher encrypted.
// Path: /users/{user_id}/personas/{persona_id}/personal.db
//
// Field encryption note:
//   The entire DB is SQLCipher-encrypted at file level — no plaintext on disk.
//   HKDF per-field encryption (additional layer) activates in Layer 8.
//   The store API is encryption-agnostic — callers pass field_value as str.
//
// Ownership scopes:
//   self:     written and read by this user only (default)
//   group:    shared with a context group (Release 2 UX)
//   instance: instance-wide; general/personal sensitivity only.
//             Enforced at write time — medical/financial blocked here.
//
// Short-field warning:
//   Gate2 uses MIN_MATCH_LENGTH = 4 for substring scanning.
//   save_personal_field() warns (via log) when a medical/financial field
//   has a short value — Gate2 cannot detect it in model responses.
//
// Voice profile value validation (D5-151):
//   save_voice_profile_entry() validates values at write time.
//   Rejects values containing PII patterns or exceeding word-count ceiling.
//
// disclosure_log is NEVER deleted — permanent audit trail (D6-198).
// delete_disclosure_log does NOT exist in this module. Do not add it.
//
// QUERY STYLE: runtime sqlx::query() only — no query!() macros.
// PRAGMA key applied via SqliteConnectOptions (D6-346).
// Caller supplies bare hex; store wraps it in SQLCipher x'...' syntax,
// itself wrapped in an outer pair of double quotes -- SQLCipher's
// blob-literal PRAGMA key form requires it (items.id=206, 2026-08-02;
// proven against commands/auth.rs::verify_integration_keys_db, which
// isolated the exact failure via a standalone diagnostic test).

use crate::conductor::privacy::held_copy::FactMarkRow;
use crate::persistence::held_fact_store::{self, Typed};
use crate::persistence::savepoint::rollback_to_and_release;
use std::path::PathBuf;
use std::sync::OnceLock;

use regex::Regex;
#[cfg(test)]
use sqlx::sqlite::SqliteConnectOptions;
use sqlx::ConnectOptions;
use sqlx::Row;
use sqlx::SqliteConnection;
use thiserror::Error;

use crate::conductor::types::{
    resolve_voice_rows, EntityFact, PersonalDBDecryptionError, PersonalField, PersonalTrack,
    VoiceRow,
};

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

/// Gate2 minimum match length — fields shorter than this cannot be detected
/// in model responses by substring scan.
const MIN_MATCH_LENGTH: usize = 4;

/// Export sensitivity ceiling — fields above this severity are never exported.
/// general=1, personal=2, medical=3, financial=4.
const EXPORT_SENSITIVITY_CEILING: i32 = 2;

/// Export schema version string — matches Python oracle.
/// Kept as string per export contract; downstream consumers parse it as-is.
const EXPORT_SCHEMA_VERSION: &str = "1.0";

/// Instance-scope sensitivity ceiling (general and personal only).
const INSTANCE_SCOPE_MAX_SEVERITY: i32 = 2;

/// Voice profile word count ceiling (D5-151).
const VOICE_VALUE_MAX_WORDS: usize = 12;

/// Voice profile precedence levels (personal_001.sql: BETWEEN 1 AND 5).
/// Lower value = lower precedence. Higher value overwrites for same attribute.
const VOICE_PRECEDENCE_MODEL_BASELINE: i32 = 1;
#[allow(dead_code)]
const VOICE_PRECEDENCE_SPECIALIST_DEFAULTS: i32 = 2;
/// Global precedence — entries stored with persona_id = NULL.
const VOICE_PRECEDENCE_GLOBAL: i32 = 3;
#[allow(dead_code)]
const VOICE_PRECEDENCE_PERSONA: i32 = 4;
/// Writing context — applied at Step 8, not loaded at INITIALIZE.
const VOICE_PRECEDENCE_WRITING_CONTEXT: i32 = 5;

const VOICE_VALUE_REJECTION_MSG: &str =
    "We couldn't save that voice preference — it looks like it contains \
     personal details. Voice preferences describe how you communicate, \
     not who you are. Try something like 'professional and direct' instead.";

/// Phone-number PII pattern for voice profile writes (D5-151). Exact port
/// of the retired Python oracle's pattern (persistence/personal_store.py,
/// commit a27a2b1~1: `_VOICE_VALUE_PII_PATTERNS`) --
/// `r'\+?\d[\d\s\-(). ]{7,}\d'` -- an optional leading '+', a digit, 8+
/// digit/space/punctuation characters, then a closing digit. Compiled once
/// (OnceLock singleton, D6-349) rather than per call -- validate_voice_profile_value runs on
/// every voice profile write.
fn phone_pattern() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| {
        Regex::new(r"\+?\d[\d\s\-(). ]{7,}\d").expect("phone_pattern regex must compile")
    })
}

// ---------------------------------------------------------------------------
// Error type
// ---------------------------------------------------------------------------

#[derive(Debug, Error)]
pub enum PersonalStoreError {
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
    #[error("Decryption error: {0}")]
    Decryption(#[from] PersonalDBDecryptionError),
    #[error("Validation error: {0}")]
    Validation(String),
    /// decisions.id=1012 point 5: a secret or a card security code. The kind only.
    #[error("fact_not_saved:{0}")]
    NotSaved(&'static str),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Migration error: {0}")]
    Migration(#[from] crate::persistence::migrations::MigrationError),
}

// ---------------------------------------------------------------------------
// Path helper
// ---------------------------------------------------------------------------

fn get_personal_db_path(
    user_id: &str,
    persona_id: &str,
) -> Result<PathBuf, crate::persistence::path_segment::UnsafePathSegment> {
    Ok(crate::persistence::path_segment::persona_dir(user_id, persona_id)?.join("personal.db"))
}

// ---------------------------------------------------------------------------
// DB opener
// ---------------------------------------------------------------------------

/// Open personal.db with SQLCipher key.
/// Caller supplies bare hex; store wraps it in SQLCipher x'...' syntax,
/// itself wrapped in an outer pair of double quotes (items.id=206).
/// PRAGMA key fires before journal_mode via SqliteConnectOptions (D6-346).
///
/// key_hex boundary (items.id=268): this fn and every public fn in this file
/// keep taking key_hex: &str -- that hasn't changed, and shouldn't, since
/// these are plain library functions (not #[tauri::command]s), also called
/// directly by dedup_store.rs (which imports this fn) and by this file's own
/// tests. What changed is who calls them: every command-layer caller now
/// derives key_hex from auth::registry::KeyRegistry server-side (see
/// commands/qr_hosted.rs for the reference pattern) instead of accepting it as
/// a bare IPC parameter from the frontend.
pub(crate) async fn open_personal_db(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
) -> Result<SqliteConnection, PersonalStoreError> {
    crate::auth::epoch_guard::ensure_current(user_id).await?;
    let db_path = get_personal_db_path(user_id, persona_id)?;

    // BUG FOUND + FIXED (items.id=389, same class as items.id=384 slice 7's
    // message_store.rs fix): this used to be `if !db_path.exists()`, which
    // only ever ran migrations against a brand-new file. Any personal.db
    // created before its most recent schema version shipped stays stuck on
    // whatever version it was created at forever, no matter how many times
    // the app reopens it -- personal.db has genuinely shipped 7 schema
    // versions (personal_001 through personal_007), so this was a live risk
    // on real data, not a hypothetical one messages.db merely exposed first.
    //
    // Fix: always call migrate_personal_db, relying on run_migrations' own
    // idempotent/pending-only behavior (schema_version-tracked, already
    // exercised by migrate_personal_db_is_idempotent_on_real_file) rather
    // than a file-existence guess about whether anything is pending.
    crate::persistence::migrations::migrate_personal_db(user_id, persona_id, key_hex).await?;
    let db_key = crate::auth::subkeys::db_key_hex(
        user_id,
        key_hex,
        crate::auth::subkeys::DbPurpose::Personal,
        persona_id,
    )?;

    let network_storage = std::env::var("QR_NETWORK_STORAGE")
        .map(|v| v.to_lowercase() == "true")
        .unwrap_or(false);
    let journal_mode = if network_storage { "DELETE" } else { "WAL" };

    let options = crate::providers::utils::quiet_connect_options()
        .filename(&db_path)
        .create_if_missing(false);
    // SQLCipher's PRAGMA key blob-literal syntax requires the x'...'
    // form itself wrapped in an outer pair of double quotes -- see
    // commands/auth.rs::verify_integration_keys_db, which isolated
    // this exact failure via a standalone diagnostic test
    // (items.id=206, 2026-08-02).
    let conn = crate::persistence::sqlcipher_guard::keyed(options, db_key.as_str())?
        .pragma("journal_mode", journal_mode)
        .connect()
        .await
        .map_err(|e| {
            let msg = e.to_string().to_lowercase();
            if msg.contains("not a database") || msg.contains("file is not a database") {
                PersonalStoreError::Decryption(PersonalDBDecryptionError {
                    plain_language: "Quiet Rabbit couldn't open your personal information. \
                                     Your session may have expired. Please log in again."
                        .to_owned(),
                })
            } else {
                PersonalStoreError::Database(e)
            }
        })?;

    Ok(conn)
}

// ---------------------------------------------------------------------------
// Load (Phase 3 INITIALIZE)
// ---------------------------------------------------------------------------

/// Load all personal fields and voice profile for a user+persona.
/// Returns an unsealed PersonalTrack — caller (lifecycle) seals it.
/// Called during Phase 3 INITIALIZE.
pub async fn load_personal_track(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
) -> Result<PersonalTrack, PersonalStoreError> {
    if key_hex.is_empty() {
        return Err(PersonalStoreError::Decryption(PersonalDBDecryptionError {
            plain_language: "Your session has expired. Please log in again.".to_owned(),
        }));
    }

    let mut conn = open_personal_db(user_id, persona_id, key_hex).await?;
    let mut track = PersonalTrack::new();
    // items.id=170 fix (2026-07-26): personal_fields was dropped by the
    // entity-model migration; this function used to populate track.fields
    // by reading that dead table via track.add_field(). It does not populate
    // track.fields now either, and still does not:
    // PersonalTrack.entity_facts is filled by build_personal_track() via
    // load_entity_facts_for_context(), called separately right after this
    // function returns, and populating both from the same rows here would be
    // redundant duplication.
    //
    // items.id=931 (decisions.id=953): track.fields IS populated in
    // production now, by exactly one caller: lifecycle.rs build_personal_track
    // -> bridge_personal_facts -> conductor::personal_fact_bridge::bridge_fields,
    // which turns the catalogued, singleton, same-Persona entity facts that
    // passed the provenance check into PersonalField rows at the user's
    // effective disclosure policy (fact_disclosure_policy, items.id=930).
    // Nothing in this file adds a field, and the entity_facts
    // abstraction_tier2/tier3 columns are never read for it (a scan test in
    // personal_fact_bridge.rs pins both).

    let rows = load_voice_rows_conn(&mut conn, persona_id).await?;
    track
        .set_voice_rows(rows)
        .map_err(|e| PersonalStoreError::Validation(e.to_string()))?;

    // persona_context is empty at INITIALIZE.
    track
        .set_persona_context(indexmap::IndexMap::new())
        .map_err(|e| PersonalStoreError::Validation(e.to_string()))?;

    Ok(track)
}

// ---------------------------------------------------------------------------
// Voice profile (read)
// ---------------------------------------------------------------------------

async fn load_voice_rows_conn(
    conn: &mut SqliteConnection,
    persona_id: &str,
) -> Result<Vec<VoiceRow>, PersonalStoreError> {
    // Every document type: types::resolve_voice_rows chooses and orders.
    // VOICE_PRECEDENCE_WRITING_CONTEXT (5) applied at Step 8 — not loaded here.
    let rows = sqlx::query(
        "SELECT precedence, document_type, attribute, value FROM voice_profiles
         WHERE persona_id = ? OR persona_id IS NULL
         ORDER BY precedence ASC",
    )
    .bind(persona_id)
    .fetch_all(conn)
    .await?;

    let mut voice_rows = Vec::with_capacity(rows.len());
    for row in rows {
        voice_rows.push(VoiceRow {
            precedence: row.try_get("precedence")?,
            document_type: row.try_get("document_type")?,
            attribute: row.try_get("attribute")?,
            value: row.try_get("value")?,
        });
    }
    Ok(voice_rows)
}

/// The untyped layer only: a row for one document type is never part of it.
pub async fn load_voice_profile(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
) -> Result<indexmap::IndexMap<String, String>, PersonalStoreError> {
    let mut conn = open_personal_db(user_id, persona_id, key_hex).await?;
    let rows = load_voice_rows_conn(&mut conn, persona_id).await?;
    Ok(resolve_voice_rows(&rows, None))
}

// ---------------------------------------------------------------------------
// Personal fields (read)
// ---------------------------------------------------------------------------

/// Map one singleton entity_facts row (entity_id IS NULL) onto PersonalField.
/// Shared by every personal-field read path below (items.id=170 fix,
/// 2026-07-26) so the extra_metadata source_id recovery logic lives in one
/// place rather than being repeated per function.
///
/// source_id: entity_facts has no first-class source_id column (unlike the
/// retired personal_fields table). save_personal_field (below) writes it
/// into extra_metadata under the "source_id" key; this reads it back out.
/// Falls back to "" if absent/malformed rather than erroring -- source_id
/// was never validated as non-empty on the old table either, and a missing
/// value here should surface as an empty string to callers, not fail the
/// whole read.
fn row_to_personal_field(r: &sqlx::sqlite::SqliteRow) -> Result<PersonalField, PersonalStoreError> {
    let metadata_json: String = r.try_get("extra_metadata")?;
    let source_id = serde_json::from_str::<serde_json::Value>(&metadata_json)
        .ok()
        .and_then(|v| {
            v.get("source_id")
                .and_then(|s| s.as_str().map(str::to_owned))
        })
        .unwrap_or_default();

    Ok(PersonalField {
        field_name: r.try_get("field_name")?,
        field_value: r.try_get("field_value")?,
        sensitivity: r.try_get("sensitivity")?,
        sensitivity_severity: r.try_get::<i64, _>("sensitivity_severity")? as i32,
        source_id,
        abstraction_tier2: r.try_get("abstraction_tier2")?,
        abstraction_tier3: r.try_get("abstraction_tier3")?,
    })
}

/// items.id=170 fix (2026-07-26): personal_fields does not exist post-
/// entity-model migration. Reads the equivalent singleton entity_facts row
/// (entity_id IS NULL, one active row per field_name enforced by
/// idx_entity_facts_singleton_field) and maps it onto PersonalField.
///
/// source_id is recovered from extra_metadata (JSON key "source_id") --
/// entity_facts has no first-class source_id column. Falls back to "" if
/// absent (rows written before this fix, or written by a path that never
/// set it) rather than erroring, since source_id was never validated as
/// non-empty on the old table either.
pub async fn get_personal_field(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    field_name: &str,
) -> Result<Option<PersonalField>, PersonalStoreError> {
    let mut conn = open_personal_db(user_id, persona_id, key_hex).await?;

    let row = sqlx::query(
        "SELECT field_name, field_value, sensitivity, sensitivity_severity,
         abstraction_tier2, abstraction_tier3, extra_metadata
         FROM entity_facts
         WHERE entity_id IS NULL AND valid_until IS NULL AND field_name = ?",
    )
    .bind(field_name)
    .fetch_optional(&mut conn)
    .await?;

    match row {
        None => Ok(None),
        Some(r) => Ok(Some(row_to_personal_field(&r)?)),
    }
}

/// items.id=170 fix (2026-07-26): personal_fields does not exist post-
/// entity-model migration. Lists singleton entity_facts rows (entity_id IS
/// NULL, valid_until IS NULL) instead.
///
/// source_id filter matches against extra_metadata's "source_id" JSON key
/// via json_extract, since entity_facts has no first-class source_id
/// column -- see row_to_personal_field's doc comment for why that value
/// lives in extra_metadata rather than a dedicated column.
pub async fn list_personal_fields(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    source_id: Option<&str>,
    sensitivity: Option<&str>,
) -> Result<Vec<PersonalField>, PersonalStoreError> {
    let mut conn = open_personal_db(user_id, persona_id, key_hex).await?;

    let mut qb = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
        "SELECT field_name, field_value, sensitivity, sensitivity_severity,
         abstraction_tier2, abstraction_tier3, extra_metadata
         FROM entity_facts
         WHERE entity_id IS NULL AND valid_until IS NULL",
    );
    if let Some(sid) = source_id {
        qb.push(" AND json_extract(extra_metadata, '$.source_id') = ");
        qb.push_bind(sid);
    }
    if let Some(sens) = sensitivity {
        qb.push(" AND sensitivity = ");
        qb.push_bind(sens);
    }
    qb.push(" ORDER BY field_name");

    let rows = qb.build().fetch_all(&mut conn).await?;

    let mut fields = Vec::new();
    for r in &rows {
        fields.push(row_to_personal_field(r)?);
    }
    Ok(fields)
}

// ---------------------------------------------------------------------------
// Personal fields (write)
// ---------------------------------------------------------------------------

/// Insert a personal field as a singleton entity_facts row (entity_id IS NULL).
/// Returns the new row's id (UUID) -- always a fresh id, never the id of a
/// prior version, since entity_facts rows are immutable (items.id=170 fix,
/// 2026-07-26; see module note above and personal_001.sql's entity_facts
/// comment: "Facts are immutable — updates are new rows. No updated_at
/// column."). This is a real behavioral change from the retired
/// personal_fields table, which allowed true UPDATE-in-place and returned
/// the SAME id across repeated writes to the same field_name -- callers
/// that cached a field's id across writes expecting it to stay stable no
/// longer can. No live caller does this (checked commands/personal.rs,
/// conductor/extract.rs) but it is a real contract change worth flagging.
///
/// Atomic rollback protection: SAVEPOINT wraps the supersede-then-insert
/// sequence, mirroring create_entity_fact_with_provenance's pattern (same
/// table, same immutability rule) rather than reinventing it.
///
/// source_persona_id (required by entity_facts' NOT-NULL-on-insert trigger,
/// trg_entity_facts_provenance_required) is this function's own persona_id
/// parameter -- the Persona instance this fact is being written into, same
/// meaning create_entity_fact_with_provenance gives it. cross_persona_export
/// defaults to false / origin_persona_id to None: every save_personal_field
/// write is native to its own Persona, never a cross-Persona copy -- that
/// path (if one is ever needed here) would need its own function, matching
/// how create_entity_fact_with_provenance requires an explicit flag rather
/// than inferring cross-Persona status.
///
/// source_id and ownership_scope: entity_facts has no first-class columns
/// for either (unlike the retired personal_fields table). Both are written
/// into extra_metadata under "source_id" / "ownership_scope" keys instead --
/// preserved for audit/export, but no longer structurally queryable via a
/// dedicated column since nothing in the live codebase reads either back
/// out except this module's own export path (checked every caller before
/// making this call; see items.id=170 handoff for the full trail).
/// ownership_scope's write-time enforcement (below) is unaffected by this --
/// the validation runs against the caller-supplied parameter, not a stored
/// value, exactly as it always has.
#[allow(clippy::too_many_arguments)] // Explicit architecture boundary; see D6-342/D6-346.
pub async fn save_personal_field(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    field_name: &str,
    field_value: &str,
    sensitivity: &str,
    source_id: &str,
    ownership_scope: &str,
    abstraction_tier2: &str,
    abstraction_tier3: &str,
    source: &str,
    extra_metadata: Option<serde_json::Value>,
) -> Result<String, PersonalStoreError> {
    for policy in [abstraction_tier2, abstraction_tier3] {
        if !ABSTRACTION_POLICIES.contains(&policy) {
            return Err(PersonalStoreError::Validation(format!(
                "Unknown abstraction policy '{policy}'. Must be pass, omit, summarize, \
                 range_only, or not_permitted."
            )));
        }
    }

    let sensitivity_severity: i32 = match sensitivity {
        "general" => 1,
        "personal" => 2,
        "medical" => 3,
        "financial" => 4,
        other => {
            return Err(PersonalStoreError::Validation(format!(
                "Unknown sensitivity '{other}'. \
                 Must be general, personal, medical, or financial."
            )))
        }
    };

    if ownership_scope == "instance" && sensitivity_severity > INSTANCE_SCOPE_MAX_SEVERITY {
        return Err(PersonalStoreError::Validation(format!(
            "Instance-scoped fields may not have sensitivity '{sensitivity}'. \
             Only 'general' or 'personal' are permitted at instance scope."
        )));
    }

    if field_value.len() < MIN_MATCH_LENGTH && sensitivity_severity >= 3 {
        // Never the field name: a label the user typed or a fact the engine found
        // (items.id=263) is the user's own words (task 228).
        log::warn!(
            "short-field write: sensitivity='{}' len={}. \
             Gate2 cannot detect short values in model responses.",
            sensitivity,
            field_value.len()
        );
    }

    // source_id / ownership_scope preserved in extra_metadata -- see doc
    // comment above for why entity_facts carries these here rather than in
    // dedicated columns. Caller-supplied extra_metadata keys are preserved
    // alongside them; a caller that also sets "source_id"/"ownership_scope"
    // in extra_metadata directly would have those overwritten below, but no
    // live caller does (checked commands/personal.rs, conductor/extract.rs
    // -- both pass extra_metadata=None).
    let mut metadata = extra_metadata.unwrap_or_else(|| serde_json::json!({}));
    if let Some(obj) = metadata.as_object_mut() {
        obj.insert("source_id".to_owned(), serde_json::json!(source_id));
        obj.insert(
            "ownership_scope".to_owned(),
            serde_json::json!(ownership_scope),
        );
    }
    let metadata_json = serde_json::to_string(&metadata).unwrap_or_else(|_| "{}".to_owned());

    // items.id=973: what was typed decides before anything is written.
    let judged = held_fact_store::judge(field_name, field_value, false);
    if let Typed::NotSaved(kind) = judged {
        return Err(PersonalStoreError::NotSaved(kind.id()));
    }

    let timestamp = crate::providers::utils::now();
    let mut conn = open_personal_db(user_id, persona_id, key_hex).await?;

    sqlx::query("SAVEPOINT save_personal_field")
        .execute(&mut conn)
        .await?;

    let step: Result<String, sqlx::Error> = async {
        // Supersede any existing active singleton fact for this field_name --
        // mirrors create_entity_fact_with_provenance's supersede-then-insert
        // sequence. entity_facts rows are immutable; this is a new version,
        // not an in-place UPDATE.
        sqlx::query(
            "UPDATE entity_facts SET valid_until = ?
             WHERE entity_id IS NULL AND field_name = ? AND valid_until IS NULL",
        )
        .bind(&timestamp)
        .bind(field_name)
        .execute(&mut conn)
        .await?;

        let new_id = uuid::Uuid::new_v4().to_string();
        sqlx::query(
            "INSERT INTO entity_facts
             (id, entity_id, field_name, field_value, sensitivity, source,
              created_at, extra_metadata, abstraction_tier2, abstraction_tier3,
              source_persona_id, cross_persona_export, origin_persona_id)
             VALUES (?, NULL, ?, ?, ?, ?, ?, ?, ?, ?, ?, 0, NULL)",
        )
        .bind(&new_id)
        .bind(field_name)
        .bind(field_value)
        .bind(sensitivity)
        .bind(source)
        .bind(&timestamp)
        .bind(&metadata_json)
        .bind(abstraction_tier2)
        .bind(abstraction_tier3)
        .bind(persona_id)
        .execute(&mut conn)
        .await?;

        held_fact_store::apply_conn(&mut conn, &new_id, judged, held_fact_store::MY_FACTS_SLUG)
            .await
            .map_err(|e| sqlx::Error::Protocol(e.to_string()))?;

        Ok(new_id)
    }
    .await;

    match step {
        Ok(id) => {
            sqlx::query("RELEASE save_personal_field")
                .execute(&mut conn)
                .await?;
            Ok(id)
        }
        Err(e) => {
            rollback_to_and_release(&mut conn, "save_personal_field").await;
            Err(PersonalStoreError::Database(e))
        }
    }
}

/// Logical deletion of a personal field.
///
/// items.id=170 fix (2026-07-26): rewritten to supersede the active
/// singleton entity_facts row (set valid_until) rather than the retired
/// personal_fields table's blank-then-hard-DELETE sequence. This is a
/// deliberate behavior change, not a mechanical port: entity_facts rows are
/// immutable by design (personal_001.sql: "Facts are immutable — updates
/// are new rows"; every other writer in this module -- save_personal_field
/// above, create_entity_fact_with_provenance in this same file -- follows
/// supersede-then-insert, never a hard DELETE). A hard DELETE here would
/// contradict that design and destroy history the table exists to keep.
/// Checked before making this call: delete_personal_field has no live
/// caller anywhere in the codebase (no IPC command, not referenced by
/// commands/personal.rs or conductor/extract.rs), so no existing contract
/// requires the old hard-delete return semantics -- following the table's
/// own design intent is the correct default here, not a guess.
///
/// A superseded row (valid_until IS NOT NULL) is excluded from every read
/// path in this module (get_personal_field, list_personal_fields,
/// load_personal_track, export_personal_fields all filter on
/// valid_until IS NULL) -- functionally invisible to every caller, exactly
/// as a deleted personal_fields row was, but recoverable from history
/// rather than destroyed.
pub async fn delete_personal_field(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    field_name: &str,
) -> Result<bool, PersonalStoreError> {
    let mut conn = open_personal_db(user_id, persona_id, key_hex).await?;
    let timestamp = crate::providers::utils::now();

    let existing = sqlx::query(
        "SELECT id FROM entity_facts
         WHERE entity_id IS NULL AND field_name = ? AND valid_until IS NULL",
    )
    .bind(field_name)
    .fetch_optional(&mut conn)
    .await?;

    if existing.is_none() {
        return Ok(false);
    }

    sqlx::query(
        "UPDATE entity_facts SET valid_until = ?
         WHERE entity_id IS NULL AND field_name = ? AND valid_until IS NULL",
    )
    .bind(&timestamp)
    .bind(field_name)
    .execute(&mut conn)
    .await?;

    Ok(true)
}

// ---------------------------------------------------------------------------
// Entity facts (write) — Cross-Persona Data Provenance
// decisions.id=546, items.id=27. Schema: personal_001.sql (entity_facts,
// consolidated 2026-07-24 from the entity-model migration + provenance
// columns, items.id=169).
// ---------------------------------------------------------------------------

/// Insert a new entity_facts row with mandatory, immutable provenance.
///
/// Facts are immutable — this ALWAYS inserts a new row; it never updates an
/// existing one. If an active fact already exists for this (entity_id,
/// field_name) — or this singleton field_name when entity_id is None — the
/// prior active row is superseded by setting its valid_until to this write's
/// timestamp before the new row is inserted, preserving history rather than
/// overwriting it. This matches the partial-unique-index design in
/// personal_001.sql (one active row per entity+field, WHERE valid_until IS NULL)
/// and requires no schema change.
///
/// source_persona_id is REQUIRED — the DB-level trigger
/// trg_entity_facts_provenance_required rejects any insert where it's NULL,
/// but validation happens here first for a clean application-layer error
/// instead of a raw SQL trigger abort surfacing to the caller.
///
/// cross_persona_export / origin_persona_id: cross_persona_export defaults
/// to false (0) for native/forked facts. When true, origin_persona_id is
/// required (mirrors the DB CHECK constraint: origin_persona_id IS NULL OR
/// cross_persona_export = 1). This function does NOT implement the
/// per-session re-confirmation UI or the context-assembly enforcement in
/// decisions.id=424 — those are separate, not yet built (see items.id=27
/// remaining scope, flagged in the Chat-DEV handoff).
///
/// Immutability after insert (source_persona_id, cross_persona_export,
/// origin_persona_id) is enforced by trg_entity_facts_provenance_immutable
/// at the DB level — no application-layer UPDATE path for these three
/// fields exists or should be added.
///
/// Atomic: SAVEPOINT wraps the supersede-then-insert sequence.
///
/// Also flips the fact's owning entity (if any) to user_modified
/// (items.id=303) — see this function's own doc comment on why that lives
/// here rather than in create_entity_fact_with_provenance_conn.
#[allow(clippy::too_many_arguments)] // Explicit architecture boundary; see D6-342/D6-346.
pub async fn create_entity_fact_with_provenance(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    entity_id: Option<&str>,
    field_name: &str,
    field_value: &str,
    sensitivity: &str,
    source: &str,
    source_persona_id: &str,
    cross_persona_export: bool,
    origin_persona_id: Option<&str>,
    extra_metadata: Option<serde_json::Value>,
) -> Result<String, PersonalStoreError> {
    let mut conn = open_personal_db(user_id, persona_id, key_hex).await?;

    // Outer SAVEPOINT, nested around create_entity_fact_with_provenance_
    // conn's own inner one — keeps the fact write and the user_modified
    // flag atomic together, same guarantee entity_store::update_entity's
    // own wrapper gives its two statements.
    sqlx::query("SAVEPOINT create_entity_fact_with_provenance_outer")
        .execute(&mut conn)
        .await?;

    let step: Result<String, PersonalStoreError> = async {
        let new_id = create_entity_fact_with_provenance_conn(
            &mut conn,
            entity_id,
            field_name,
            field_value,
            sensitivity,
            source,
            source_persona_id,
            cross_persona_export,
            origin_persona_id,
            extra_metadata,
        )
        .await?;

        // A directly-written entity-linked fact is a genuine local edit —
        // same reasoning as entity_store::update_entity's own guard, and
        // the same deliberate split: the sync engine (items.id=303) applies
        // an incoming update's facts via
        // create_entity_fact_with_provenance_conn directly, on its own
        // connection, bypassing this wrapper — that path must never trip
        // this guard either, for the identical reason update_entity_conn's
        // caller (apply_source_update_conn) must not. Singleton facts
        // (entity_id None, e.g. save_personal_field's writes) have no
        // owning entity to flag and are skipped.
        if let Some(eid) = entity_id {
            crate::persistence::source_registry_store::mark_record_user_modified_conn(
                &mut conn, eid,
            )
            .await?;
        }

        Ok(new_id)
    }
    .await;

    match step {
        Ok(id) => {
            sqlx::query("RELEASE create_entity_fact_with_provenance_outer")
                .execute(&mut conn)
                .await?;
            Ok(id)
        }
        Err(e) => {
            rollback_to_and_release(&mut conn, "create_entity_fact_with_provenance_outer").await;
            Err(e)
        }
    }
}

/// Connection-level counterpart of create_entity_fact_with_provenance,
/// callable on an already-open connection/transaction without the outer
/// wrapper's user_modified side effect — see that function's own doc
/// comment for why the sync engine (items.id=303) must call this instead.
#[allow(clippy::too_many_arguments)] // Explicit architecture boundary; see D6-342/D6-346.
pub(crate) async fn create_entity_fact_with_provenance_conn(
    conn: &mut SqliteConnection,
    entity_id: Option<&str>,
    field_name: &str,
    field_value: &str,
    sensitivity: &str,
    source: &str,
    source_persona_id: &str,
    cross_persona_export: bool,
    origin_persona_id: Option<&str>,
    extra_metadata: Option<serde_json::Value>,
) -> Result<String, PersonalStoreError> {
    create_entity_fact_with_policy_conn(
        conn,
        entity_id,
        field_name,
        field_value,
        sensitivity,
        ABSTRACTION_PASS,
        ABSTRACTION_PASS,
        source,
        source_persona_id,
        cross_persona_export,
        origin_persona_id,
        extra_metadata,
    )
    .await
}

/// The abstraction policy every fact is written with unless the caller names
/// another (the entity_facts column default, personal_001.sql).
pub(crate) const ABSTRACTION_PASS: &str = "pass";

/// The abstraction policy a user-entered or confirmed singleton fact is written
/// with (items.id=930 stage 1). Always one of ABSTRACTION_POLICIES, so the
/// entity_facts CHECK accepts it: medical and financial values are
/// not_permitted at both external tiers, everything else takes the column
/// default. Nothing reads these columns for disclosure (decisions.id=953 ruling 2):
/// the disclosure policy lives in fact_disclosure_policy.
pub(crate) fn default_abstraction_for(sensitivity: &str) -> &'static str {
    match sensitivity {
        "medical" | "financial" => "not_permitted",
        _ => ABSTRACTION_PASS,
    }
}

/// Policies permitted by the entity_facts abstraction_tier2/3 CHECK constraints.
pub(crate) const ABSTRACTION_POLICIES: [&str; 5] =
    ["pass", "omit", "summarize", "range_only", "not_permitted"];

/// create_entity_fact_with_provenance_conn with the two abstraction policies
/// named by the caller (items.id=891). The older writer could only write the
/// column default, pass, for both tiers, which is wrong for a serial number or an
/// address: a Focus that writes a closed catalogue of facts (conductor::
/// device_fields) states each field's policy here. Everything else (supersede,
/// provenance, validation) is identical, and the older function is now a thin
/// call into this one with pass for both.
#[allow(clippy::too_many_arguments)] // Explicit architecture boundary; see D6-342/D6-346.
pub(crate) async fn create_entity_fact_with_policy_conn(
    conn: &mut SqliteConnection,
    entity_id: Option<&str>,
    field_name: &str,
    field_value: &str,
    sensitivity: &str,
    abstraction_tier2: &str,
    abstraction_tier3: &str,
    source: &str,
    source_persona_id: &str,
    cross_persona_export: bool,
    origin_persona_id: Option<&str>,
    extra_metadata: Option<serde_json::Value>,
) -> Result<String, PersonalStoreError> {
    for policy in [abstraction_tier2, abstraction_tier3] {
        if !ABSTRACTION_POLICIES.contains(&policy) {
            return Err(PersonalStoreError::Validation(format!(
                "Unknown abstraction policy '{policy}'. Must be pass, omit, summarize, \
                 range_only, or not_permitted."
            )));
        }
    }
    if !matches!(
        sensitivity,
        "general" | "personal" | "medical" | "financial"
    ) {
        return Err(PersonalStoreError::Validation(format!(
            "Unknown sensitivity '{sensitivity}'. \
             Must be general, personal, medical, or financial."
        )));
    }

    if source_persona_id.is_empty() {
        return Err(PersonalStoreError::Validation(
            "source_persona_id is required for every entity_facts write \
             (decisions.id=546)."
                .to_owned(),
        ));
    }

    if cross_persona_export && origin_persona_id.is_none() {
        return Err(PersonalStoreError::Validation(
            "origin_persona_id is required when cross_persona_export is true \
             (decisions.id=546)."
                .to_owned(),
        ));
    }
    if !cross_persona_export && origin_persona_id.is_some() {
        return Err(PersonalStoreError::Validation(
            "origin_persona_id must be omitted when cross_persona_export is false \
             (decisions.id=546)."
                .to_owned(),
        ));
    }

    let metadata_json = serde_json::to_string(&extra_metadata.unwrap_or_default())
        .unwrap_or_else(|_| "{}".to_owned());
    let timestamp = crate::providers::utils::now();
    let cross_persona_export_flag: i32 = if cross_persona_export { 1 } else { 0 };

    sqlx::query("SAVEPOINT create_entity_fact_with_provenance")
        .execute(&mut *conn)
        .await?;

    let step: Result<String, sqlx::Error> = async {
        // Supersede any existing active fact for this entity+field (or
        // singleton field_name when entity_id is None) — facts are
        // immutable, so history is preserved via valid_until rather than
        // overwritten.
        sqlx::query(
            "UPDATE entity_facts SET valid_until = ?
             WHERE field_name = ? AND valid_until IS NULL
             AND (entity_id = ? OR (entity_id IS NULL AND ? IS NULL))",
        )
        .bind(&timestamp)
        .bind(field_name)
        .bind(entity_id)
        .bind(entity_id)
        .execute(&mut *conn)
        .await?;

        let new_id = uuid::Uuid::new_v4().to_string();
        sqlx::query(
            "INSERT INTO entity_facts
             (id, entity_id, field_name, field_value, sensitivity,
              abstraction_tier2, abstraction_tier3, source,
              created_at, extra_metadata,
              source_persona_id, cross_persona_export, origin_persona_id)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&new_id)
        .bind(entity_id)
        .bind(field_name)
        .bind(field_value)
        .bind(sensitivity)
        .bind(abstraction_tier2)
        .bind(abstraction_tier3)
        .bind(source)
        .bind(&timestamp)
        .bind(&metadata_json)
        .bind(source_persona_id)
        .bind(cross_persona_export_flag)
        .bind(origin_persona_id)
        .execute(&mut *conn)
        .await?;

        Ok(new_id)
    }
    .await;

    match step {
        Ok(id) => {
            sqlx::query("RELEASE create_entity_fact_with_provenance")
                .execute(&mut *conn)
                .await?;
            Ok(id)
        }
        Err(e) => {
            rollback_to_and_release(&mut *conn, "create_entity_fact_with_provenance").await;
            Err(PersonalStoreError::Database(e))
        }
    }
}

// ---------------------------------------------------------------------------
// Entity facts (read) — Cross-Persona Data Provenance
// decisions.id=546, items.id=27. Read path for context assembly. This
// function loads EntityFact rows for PersonalTrack — it does NOT implement
// the decisions.id=424 enforcement check (same-Persona facts include
// normally, cross_persona_export=true facts require per-session
// confirmation, mismatched source_persona_id/cross_persona_export=false is
// a hard block flagged as a system integrity error). That check runs on
// the data this function returns; it is separate, not-yet-built scope.
// ---------------------------------------------------------------------------

/// Load all active entity_facts rows (valid_until IS NULL) for a
/// user+persona, EXCEPT the facts of a Focus-owned entity (items.id=891,
/// entities.owner_focus): this is the Persona-wide load that every Focus run
/// makes, and an owned entity's facts belong to its Focus alone (a Focus reads
/// them through its own derived text, never through PersonalTrack). Returns rows
/// in an unspecified order — caller (lifecycle,
/// via PersonalTrack::add_entity_fact) is responsible for ordering if
/// order-sensitive presentation is ever needed; none of R1's consumers are.
///
/// Called during Phase 3 INITIALIZE, alongside load_personal_track().
/// Mirrors load_personal_track()'s decryption-key and row-mapping pattern.
pub async fn load_entity_facts_for_context(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
) -> Result<Vec<EntityFact>, PersonalStoreError> {
    if key_hex.is_empty() {
        return Err(PersonalStoreError::Decryption(PersonalDBDecryptionError {
            plain_language: "Your session has expired. Please log in again.".to_owned(),
        }));
    }

    let mut conn = open_personal_db(user_id, persona_id, key_hex).await?;

    let rows = sqlx::query(
        "SELECT id, entity_id, field_name, field_value, sensitivity, sensitivity_severity,
         source_persona_id, cross_persona_export, origin_persona_id, restricted
         FROM entity_facts WHERE valid_until IS NULL
         AND (entity_id IS NULL
              OR entity_id NOT IN (SELECT id FROM entities WHERE owner_focus IS NOT NULL))
         ORDER BY field_name",
    )
    .fetch_all(&mut conn)
    .await?;

    let mut facts = Vec::with_capacity(rows.len());
    for row in rows {
        let cross_persona_export: i64 = row.try_get("cross_persona_export")?;
        facts.push(EntityFact {
            id: row.try_get("id")?,
            entity_id: row.try_get("entity_id")?,
            field_name: row.try_get("field_name")?,
            field_value: row.try_get("field_value")?,
            sensitivity: row.try_get("sensitivity")?,
            sensitivity_severity: row.try_get::<i64, _>("sensitivity_severity")? as i32,
            source_persona_id: row.try_get("source_persona_id")?,
            cross_persona_export: cross_persona_export != 0,
            origin_persona_id: row.try_get("origin_persona_id")?,
            restricted: row.try_get("restricted")?,
        });
    }

    Ok(facts)
}

/// items.id=1087: every entity_facts row of this Persona with its hold mark, ended
/// rows and Focus-owned entities' rows included. For the copy review only.
pub async fn list_fact_marks(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
) -> Result<Vec<FactMarkRow>, PersonalStoreError> {
    if key_hex.is_empty() {
        return Err(PersonalStoreError::Decryption(PersonalDBDecryptionError {
            plain_language: "Your session has expired. Please log in again.".to_owned(),
        }));
    }
    let mut conn = open_personal_db(user_id, persona_id, key_hex).await?;
    let rows = sqlx::query(
        "SELECT id, entity_id, field_name, CAST(field_value AS TEXT) AS field_value,
                restricted, valid_until IS NULL AS active, created_at
         FROM entity_facts",
    )
    .fetch_all(&mut conn)
    .await?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        out.push(FactMarkRow {
            id: row.try_get("id")?,
            entity_id: row.try_get("entity_id")?,
            field_name: row.try_get("field_name")?,
            value: row.try_get("field_value")?,
            restricted: row.try_get("restricted")?,
            active: row.try_get::<i64, _>("active")? != 0,
            created_at: row.try_get("created_at")?,
        });
    }
    Ok(out)
}

/// Every current fact value of this Persona (items.id=939): what a web search is
/// matched against before it is offered. Device facts included.
pub async fn list_active_fact_values(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
) -> Result<Vec<String>, PersonalStoreError> {
    let mut conn = open_personal_db(user_id, persona_id, key_hex).await?;
    let rows = sqlx::query(
        "SELECT CAST(field_value AS TEXT) AS field_value FROM entity_facts
         WHERE valid_until IS NULL",
    )
    .fetch_all(&mut conn)
    .await?;
    let mut values = Vec::with_capacity(rows.len());
    for row in rows {
        values.push(row.try_get("field_value")?);
    }
    Ok(values)
}

// ---------------------------------------------------------------------------
// items.id=406, items.id=1089 (decisions.id=1013) -- remembered privacy answers
// (pf_remembered_answers, personal_017.sql). In the encrypted personal.db, not
// personas.extra_metadata (shared.db, unencrypted): an answer can name a
// specific email, phone or person.
// ---------------------------------------------------------------------------

/// A remembered answer, as read back to be applied without asking.
#[derive(Debug, Clone)]
pub struct StandingPreference {
    pub decision: String,
    pub suggestion_text: Option<String>,
    pub user_modified_text: Option<String>,
}

/// Where the reviewed text is going (decisions.id=1013).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Destination<'a> {
    /// One online provider.
    Provider(&'a str),
    /// The clipboard: where it goes from there is unknown.
    Copy,
    /// A review that names no destination and sends nothing itself.
    Unnamed,
}

/// Who a remembered release is for. keep_private ignores it: it counts everywhere.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RememberScope<'a> {
    Provider(&'a str),
    /// All online services. Copies are not covered.
    Online,
    Copy,
}

/// The Persona's remembered answer for `fact_key` at `destination`, or None (ask,
/// or fall through to this conversation's answers). Keep private first; then the
/// provider's own answer; then the one for all online services. A copy uses only
/// keep private and copy answers. An empty `key_hex` is None, never a looser
/// default.
pub async fn find_remembered_answer(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    fact_key: &str,
    destination: Destination<'_>,
) -> Result<Option<StandingPreference>, PersonalStoreError> {
    if key_hex.is_empty() {
        return Ok(None);
    }
    let (first, provider_id, second) = match destination {
        Destination::Provider(id) => ("provider", id, "online"),
        Destination::Copy => ("copy", "", "copy"),
        Destination::Unnamed => ("online", "", "online"),
    };
    let mut conn = open_personal_db(user_id, persona_id, key_hex).await?;
    let row = sqlx::query(
        "SELECT decision, suggestion_text, user_modified_text
           FROM pf_remembered_answers
          WHERE persona_id = ?1 AND fact_key = ?2
            AND (scope = 'everywhere'
                 OR (scope = ?3 AND provider_id = ?4)
                 OR (scope = ?5 AND provider_id = ''))
          ORDER BY CASE scope WHEN 'everywhere' THEN 0 WHEN ?3 THEN 1 ELSE 2 END
          LIMIT 1",
    )
    .bind(persona_id)
    .bind(fact_key)
    .bind(first)
    .bind(provider_id)
    .bind(second)
    .fetch_optional(&mut conn)
    .await?;

    match row {
        None => Ok(None),
        Some(r) => Ok(Some(StandingPreference {
            decision: r.try_get("decision")?,
            suggestion_text: r.try_get("suggestion_text")?,
            user_modified_text: r.try_get("user_modified_text")?,
        })),
    }
}

/// Saves an answer the user chose to remember. Called only from that explicit,
/// off-by-default choice. keep_private replaces every other answer for the fact; a
/// release removes a keep_private; one for all online services also removes the
/// single-provider ones (the newest choice wins). One transaction.
#[allow(clippy::too_many_arguments)]
pub async fn remember_answer(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    fact_key: &str,
    category: &str,
    decision: &str,
    suggestion_text: Option<&str>,
    user_modified_text: Option<&str>,
    detail_text: Option<&str>,
    scope: RememberScope<'_>,
) -> Result<(), PersonalStoreError> {
    let (scope, provider_id) = match (decision, scope) {
        ("keep_private", _) => ("everywhere", ""),
        (_, RememberScope::Provider(id)) => ("provider", id),
        (_, RememberScope::Online) => ("online", ""),
        (_, RememberScope::Copy) => ("copy", ""),
    };
    let mut conn = open_personal_db(user_id, persona_id, key_hex).await?;
    let mut tx = sqlx::Connection::begin(&mut conn).await?;
    let superseded = match scope {
        "everywhere" => "scope <> 'everywhere'",
        "online" => "scope IN ('everywhere', 'provider')",
        _ => "scope = 'everywhere'",
    };
    sqlx::query(&format!(
        "DELETE FROM pf_remembered_answers
          WHERE persona_id = ? AND fact_key = ? AND {superseded}"
    ))
    .bind(persona_id)
    .bind(fact_key)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO pf_remembered_answers
             (id, persona_id, fact_key, category, scope, provider_id, decision,
              suggestion_text, user_modified_text, detail_text, created_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT(persona_id, fact_key, scope, provider_id) DO UPDATE SET
             category = excluded.category,
             decision = excluded.decision,
             suggestion_text = excluded.suggestion_text,
             user_modified_text = excluded.user_modified_text,
             detail_text = COALESCE(excluded.detail_text, detail_text),
             created_at = excluded.created_at",
    )
    .bind(uuid::Uuid::new_v4().to_string())
    .bind(persona_id)
    .bind(fact_key)
    .bind(category)
    .bind(scope)
    .bind(provider_id)
    .bind(decision)
    .bind(suggestion_text)
    .bind(user_modified_text)
    .bind(detail_text)
    .bind(crate::providers::utils::now())
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Test shorthand: remember for all online services.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub async fn write_standing_preference(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    fact_key: &str,
    category: &str,
    decision: &str,
    suggestion_text: Option<&str>,
    user_modified_text: Option<&str>,
) -> Result<(), PersonalStoreError> {
    remember_answer(
        user_id,
        persona_id,
        key_hex,
        fact_key,
        category,
        decision,
        suggestion_text,
        user_modified_text,
        None,
        RememberScope::Online,
    )
    .await
}

/// Test shorthand: what a review that names no destination would apply.
#[cfg(test)]
pub async fn find_standing_preference(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    fact_key: &str,
) -> Result<Option<StandingPreference>, PersonalStoreError> {
    find_remembered_answer(user_id, persona_id, key_hex, fact_key, Destination::Unnamed).await
}

/// Fills the text of a saved answer that has none (one carried over by
/// personal_017), the next time its detail is seen.
pub async fn note_answer_detail(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    fact_key: &str,
    detail_text: &str,
) -> Result<(), PersonalStoreError> {
    if key_hex.is_empty() {
        return Ok(());
    }
    let mut conn = open_personal_db(user_id, persona_id, key_hex).await?;
    sqlx::query(
        "UPDATE pf_remembered_answers SET detail_text = ?
          WHERE persona_id = ? AND fact_key = ? AND detail_text IS NULL",
    )
    .bind(detail_text)
    .bind(persona_id)
    .bind(fact_key)
    .execute(&mut conn)
    .await?;
    Ok(())
}

/// Removes the remembered answers about an owned entity's facts (`field` narrows
/// it to one), BEFORE the facts themselves are deleted: the answer holds the
/// fact's text.
pub async fn forget_answers_about_entity(
    conn: &mut sqlx::SqliteConnection,
    entity_id: &str,
    field: Option<&str>,
) -> Result<(), sqlx::Error> {
    let facts: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT id, field_name, CAST(field_value AS TEXT) FROM entity_facts
          WHERE entity_id = ?1 AND (?2 IS NULL OR field_name = ?2)",
    )
    .bind(entity_id)
    .bind(field)
    .fetch_all(&mut *conn)
    .await?;
    for (id, name, value) in facts {
        sqlx::query("DELETE FROM pf_remembered_answers WHERE fact_key IN (?, ?)")
            .bind(format!("entity_facts:{id}"))
            .bind(crate::conductor::device_seeding::device_fact_key(
                entity_id, &name, &value,
            ))
            .execute(&mut *conn)
            .await?;
    }
    Ok(())
}

/// Load active (valid_until IS NULL) entity_facts rows with
/// cross_persona_export = 1 for a user+persona — the set of facts that
/// require per-session user confirmation before a Focus run may include
/// them (decisions.id=546, decisions.id=639, items.id=27).
///
/// Called by the pre-Focus-start IPC query
/// (commands::consent::get_pending_cross_persona_confirmations), entirely
/// outside FocusRun — decisions.id=639's design keeps this check ahead of
/// FocusRun::new(), not inside Conductor's INITIALIZE phase. Mirrors
/// load_entity_facts_for_context()'s decryption-key and row-mapping
/// pattern; a strict subset of the same rows.
pub async fn list_pending_cross_persona_exports(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
) -> Result<Vec<EntityFact>, PersonalStoreError> {
    if key_hex.is_empty() {
        return Err(PersonalStoreError::Decryption(PersonalDBDecryptionError {
            plain_language: "Your session has expired. Please log in again.".to_owned(),
        }));
    }

    let mut conn = open_personal_db(user_id, persona_id, key_hex).await?;

    let rows = sqlx::query(
        "SELECT id, entity_id, field_name, field_value, sensitivity, sensitivity_severity,
         source_persona_id, cross_persona_export, origin_persona_id, restricted
         FROM entity_facts WHERE valid_until IS NULL AND cross_persona_export = 1
         AND (entity_id IS NULL
              OR entity_id NOT IN (SELECT id FROM entities WHERE owner_focus IS NOT NULL))
         ORDER BY field_name",
    )
    .fetch_all(&mut conn)
    .await?;

    let mut facts = Vec::with_capacity(rows.len());
    for row in rows {
        let cross_persona_export: i64 = row.try_get("cross_persona_export")?;
        facts.push(EntityFact {
            id: row.try_get("id")?,
            entity_id: row.try_get("entity_id")?,
            field_name: row.try_get("field_name")?,
            field_value: row.try_get("field_value")?,
            sensitivity: row.try_get("sensitivity")?,
            sensitivity_severity: row.try_get::<i64, _>("sensitivity_severity")? as i32,
            source_persona_id: row.try_get("source_persona_id")?,
            cross_persona_export: cross_persona_export != 0,
            origin_persona_id: row.try_get("origin_persona_id")?,
            restricted: row.try_get("restricted")?,
        });
    }

    Ok(facts)
}

// ---------------------------------------------------------------------------
// Export
// ---------------------------------------------------------------------------

/// items.id=170 fix (2026-07-26): personal_fields does not exist post-
/// entity-model migration. Exports active singleton entity_facts rows
/// (entity_id IS NULL, valid_until IS NULL) instead.
///
/// Checked before making this call: export_personal_fields has no live
/// caller anywhere in the codebase (no IPC command, not referenced
/// elsewhere) -- unlike the other five functions in this fix, no existing
/// contract constrains this rewrite. Field shape is kept identical to the
/// old export payload regardless, since a Moving Day / export consumer is
/// exactly the kind of caller that would arrive later expecting the
/// documented shape, not a caller that already exists to check.
///
/// source_id / ownership_scope: recovered from extra_metadata, same as
/// row_to_personal_field (see that function's doc comment) -- not read via
/// row_to_personal_field itself because the export payload also carries
/// ownership_scope, which PersonalField's struct shape does not have room
/// for and was never asked to.
///
/// updated_at: entity_facts has no updated_at column (immutable rows have
/// only created_at -- a "new version" is a new row with its own
/// created_at, per personal_001.sql's design). Exported as equal to
/// created_at rather than omitted, since that is the honest value for an
/// immutable row -- not a placeholder standing in for a missing column.
pub async fn export_personal_fields(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    source_id: Option<&str>,
) -> Result<Vec<serde_json::Value>, PersonalStoreError> {
    let mut conn = open_personal_db(user_id, persona_id, key_hex).await?;

    let mut qb = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
        "SELECT field_name, sensitivity, sensitivity_severity,
         abstraction_tier2, abstraction_tier3, source, created_at, extra_metadata
         FROM entity_facts
         WHERE entity_id IS NULL AND valid_until IS NULL AND sensitivity_severity <= ",
    );
    qb.push_bind(EXPORT_SENSITIVITY_CEILING);
    if let Some(sid) = source_id {
        qb.push(" AND json_extract(extra_metadata, '$.source_id') = ");
        qb.push_bind(sid);
    }
    qb.push(" ORDER BY field_name");

    let rows = qb.build().fetch_all(&mut conn).await?;

    let mut result = Vec::new();
    for r in rows {
        let metadata_json: String = r.try_get("extra_metadata")?;
        let metadata: serde_json::Value =
            serde_json::from_str(&metadata_json).unwrap_or(serde_json::json!({}));
        let source_id_out = metadata
            .get("source_id")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_owned();
        let ownership_scope_out = metadata
            .get("ownership_scope")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_owned();
        let created_at: String = r.try_get("created_at")?;

        result.push(serde_json::json!({
            "export_schema_version": EXPORT_SCHEMA_VERSION,
            "export_semantic": "metadata_only",
            "field_name": r.try_get::<String, _>("field_name")?,
            "sensitivity": r.try_get::<String, _>("sensitivity")?,
            "sensitivity_severity": r.try_get::<i64, _>("sensitivity_severity")? as i32,
            "source_id": source_id_out,
            "abstraction_tier2": r.try_get::<String, _>("abstraction_tier2")?,
            "abstraction_tier3": r.try_get::<String, _>("abstraction_tier3")?,
            "ownership_scope": ownership_scope_out,
            "source": r.try_get::<String, _>("source")?,
            "created_at": created_at.clone(),
            "updated_at": created_at,
        }));
    }
    Ok(result)
}

// ---------------------------------------------------------------------------
// Voice profile value validation (D5-151)
// ---------------------------------------------------------------------------

fn validate_voice_profile_value(attribute: &str, value: &str) -> Result<(), PersonalStoreError> {
    let normalized = value.trim();
    let word_count = normalized.split_whitespace().count();

    if word_count > VOICE_VALUE_MAX_WORDS {
        log::warn!(
            "voice_profile write rejected: value too long attribute='{}' word_count={}",
            attribute,
            word_count
        );
        return Err(PersonalStoreError::Validation(
            VOICE_VALUE_REJECTION_MSG.to_owned(),
        ));
    }

    let has_email = normalized.contains('@') && {
        let parts: Vec<&str> = normalized.splitn(2, '@').collect();
        parts.len() == 2 && parts[1].contains('.')
    };
    let has_url = normalized.contains("http://")
        || normalized.contains("https://")
        || normalized.contains("www.");
    // Phone detection: real pattern match, full Python parity (see
    // phone_pattern()'s own doc comment for the exact ported regex).
    let has_phone = phone_pattern().is_match(normalized);

    if has_email || has_url || has_phone {
        let reason = if has_email {
            "email address"
        } else if has_url {
            "URL"
        } else {
            "phone number"
        };
        log::warn!(
            "voice_profile write rejected: {} detected attribute='{}'",
            reason,
            attribute
        );
        return Err(PersonalStoreError::Validation(
            VOICE_VALUE_REJECTION_MSG.to_owned(),
        ));
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Voice profile (write)
// ---------------------------------------------------------------------------

/// Write a voice profile entry at the specified precedence level.
/// VOICE_PRECEDENCE_GLOBAL (3) entries store persona_id = NULL.
/// Upserts on composite key: (stored_persona_id, source_id, precedence, attribute,
/// document_type). document_type None is the row for every type (items.id=1059).
///
/// Atomic: SAVEPOINT wraps the upsert and the modification_state flip
/// together, same guarantee entity_store::update_entity's own wrapper gives
/// its two statements.
///
/// A new row is stamped 'user_created' (matches the column default —
/// this is a QR-native write, no sync/import origin). An edit of an
/// existing row flips it pristine -> user_modified (items.id=306) — a
/// direct call to this function is exactly what decisions.id=502's
/// modification_state machine means by "the user edited it", same
/// reasoning update_entity's own doc comment gives. persona_sync::engine's
/// own sync-applied writes go through raw SQL directly (bypassing this
/// function entirely) specifically so an incoming sync update never trips
/// this guard on itself.
#[allow(clippy::too_many_arguments)] // Explicit architecture boundary; see D6-342/D6-346.
pub async fn save_voice_profile_entry(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    attribute: &str,
    value: &str,
    precedence: i32,
    source_id: Option<&str>,
    document_type: Option<&str>,
    extra_metadata: Option<serde_json::Value>,
) -> Result<String, PersonalStoreError> {
    validate_voice_profile_value(attribute, value)?;

    if !(VOICE_PRECEDENCE_MODEL_BASELINE..=VOICE_PRECEDENCE_WRITING_CONTEXT).contains(&precedence) {
        return Err(PersonalStoreError::Validation(format!(
            "Voice profile precedence must be {}-{}, got {precedence}.",
            VOICE_PRECEDENCE_MODEL_BASELINE, VOICE_PRECEDENCE_WRITING_CONTEXT
        )));
    }

    let stored_persona_id: Option<&str> = if precedence == VOICE_PRECEDENCE_GLOBAL {
        None
    } else {
        Some(persona_id)
    };

    let metadata_json = serde_json::to_string(&extra_metadata.unwrap_or_default())
        .unwrap_or_else(|_| "{}".to_owned());
    let timestamp = crate::providers::utils::now();
    let mut conn = open_personal_db(user_id, persona_id, key_hex).await?;

    sqlx::query("SAVEPOINT save_voice_profile_entry")
        .execute(&mut conn)
        .await?;

    let step: Result<String, PersonalStoreError> = async {
        let existing = sqlx::query(
            "SELECT id FROM voice_profiles
             WHERE (persona_id = ? OR (persona_id IS NULL AND ? IS NULL))
             AND (source_id = ? OR (source_id IS NULL AND ? IS NULL))
             AND precedence = ? AND attribute = ? AND document_type IS ?",
        )
        .bind(stored_persona_id)
        .bind(stored_persona_id)
        .bind(source_id)
        .bind(source_id)
        .bind(precedence)
        .bind(attribute)
        .bind(document_type)
        .fetch_optional(&mut conn)
        .await?;

        let entry_id = if let Some(row) = existing {
            let id: String = row.try_get("id")?;
            sqlx::query(
                "UPDATE voice_profiles SET value = ?, updated_at = ?,
                 extra_metadata = ? WHERE id = ?",
            )
            .bind(value)
            .bind(&timestamp)
            .bind(&metadata_json)
            .bind(&id)
            .execute(&mut conn)
            .await?;

            crate::persistence::source_registry_store::mark_voice_profile_user_modified_conn(
                &mut conn, &id,
            )
            .await?;

            id
        } else {
            let new_id = uuid::Uuid::new_v4().to_string();
            sqlx::query(
                "INSERT INTO voice_profiles
                 (id, persona_id, source_id, precedence,
                  attribute, value, created_at, updated_at, extra_metadata,
                  modification_state, document_type)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, 'user_created', ?)",
            )
            .bind(&new_id)
            .bind(stored_persona_id)
            .bind(source_id)
            .bind(precedence)
            .bind(attribute)
            .bind(value)
            .bind(&timestamp)
            .bind(&timestamp)
            .bind(&metadata_json)
            .bind(document_type)
            .execute(&mut conn)
            .await?;
            new_id
        };

        Ok(entry_id)
    }
    .await;

    match step {
        Ok(id) => {
            sqlx::query("RELEASE save_voice_profile_entry")
                .execute(&mut conn)
                .await?;
            Ok(id)
        }
        Err(e) => {
            rollback_to_and_release(&mut conn, "save_voice_profile_entry").await;
            Err(e)
        }
    }
}

pub async fn delete_voice_profile_entry(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    attribute: &str,
    precedence: i32,
    source_id: Option<&str>,
    document_type: Option<&str>,
) -> Result<bool, PersonalStoreError> {
    let stored_persona_id: Option<&str> = if precedence == VOICE_PRECEDENCE_GLOBAL {
        None
    } else {
        Some(persona_id)
    };

    let mut conn = open_personal_db(user_id, persona_id, key_hex).await?;

    let existing = sqlx::query(
        "SELECT id FROM voice_profiles
         WHERE (persona_id = ? OR (persona_id IS NULL AND ? IS NULL))
         AND (source_id = ? OR (source_id IS NULL AND ? IS NULL))
         AND precedence = ? AND attribute = ? AND document_type IS ?",
    )
    .bind(stored_persona_id)
    .bind(stored_persona_id)
    .bind(source_id)
    .bind(source_id)
    .bind(precedence)
    .bind(attribute)
    .bind(document_type)
    .fetch_optional(&mut conn)
    .await?;

    match existing {
        None => Ok(false),
        Some(row) => {
            let id: String = row.try_get("id")?;
            sqlx::query("DELETE FROM voice_profiles WHERE id = ?")
                .bind(&id)
                .execute(&mut conn)
                .await?;
            Ok(true)
        }
    }
}

// ---------------------------------------------------------------------------
// Disclosure log (write-only — D6-198)
// ---------------------------------------------------------------------------

/// Read disclosure log entries for a focus run. Read-only — no delete (D6-198).
/// JSON TEXT columns deserialized to serde_json::Value on read.
pub async fn get_disclosure_log_for_run(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    focus_run_id: &str,
) -> Result<Vec<serde_json::Value>, PersonalStoreError> {
    let mut conn = open_personal_db(user_id, persona_id, key_hex).await?;

    let rows = sqlx::query(
        "SELECT id, user_id, persona_id, focus_run_id, action_id,
         routing_tier, provider, fields_shared, fields_abstracted,
         fields_withheld, override_declined, declined_at, created_at,
         extra_metadata, execution_tier, abstraction_tier
         FROM disclosure_log WHERE focus_run_id = ?
         ORDER BY created_at",
    )
    .bind(focus_run_id)
    .fetch_all(&mut conn)
    .await?;

    let mut entries = Vec::new();
    for r in rows {
        // Deserialize JSON TEXT columns to Value on read — callers receive
        // parsed structures, not raw JSON strings.
        let fields_shared: serde_json::Value =
            serde_json::from_str(&r.try_get::<String, _>("fields_shared")?)
                .unwrap_or(serde_json::json!([]));
        let fields_abstracted: serde_json::Value =
            serde_json::from_str(&r.try_get::<String, _>("fields_abstracted")?)
                .unwrap_or(serde_json::json!({}));
        let fields_withheld: serde_json::Value =
            serde_json::from_str(&r.try_get::<String, _>("fields_withheld")?)
                .unwrap_or(serde_json::json!([]));
        let extra_metadata: serde_json::Value =
            serde_json::from_str(&r.try_get::<String, _>("extra_metadata")?)
                .unwrap_or(serde_json::json!({}));

        entries.push(serde_json::json!({
            "id": r.try_get::<String, _>("id")?,
            "user_id": r.try_get::<String, _>("user_id")?,
            "persona_id": r.try_get::<String, _>("persona_id")?,
            "focus_run_id": r.try_get::<String, _>("focus_run_id")?,
            "action_id": r.try_get::<String, _>("action_id")?,
            "routing_tier": r.try_get::<i64, _>("routing_tier")? as i32,
            "provider": r.try_get::<Option<String>, _>("provider")?,
            "fields_shared": fields_shared,
            "fields_abstracted": fields_abstracted,
            "fields_withheld": fields_withheld,
            "override_declined": r.try_get::<i64, _>("override_declined")? != 0,
            "declined_at": r.try_get::<Option<String>, _>("declined_at")?,
            "created_at": r.try_get::<String, _>("created_at")?,
            "extra_metadata": extra_metadata,
            "execution_tier": r.try_get::<Option<i64>, _>("execution_tier")?.map(|v| v as i32),
            "abstraction_tier": r.try_get::<Option<i64>, _>("abstraction_tier")?.map(|v| v as i32),
        }));
    }
    Ok(entries)
}

// ---------------------------------------------------------------------------
// Floor consent preference (D5-152; items.id=661, decisions.id=862)
// ---------------------------------------------------------------------------
//
// The Persona's saved floor consent ("remember my abstraction choice") used to
// be personas.extra_metadata.floor_consent_preference in the unencrypted
// shared.db. It is one row in this Persona's encrypted personal.db
// (persona_floor_consent, personal_009.sql). Scoped to abstraction_tier and
// stamped with a consent timestamp and version, never a blanket consent.

/// The saved preference. `mode` is "modified" (consent up to
/// `abstraction_tier`) or "local" (keep it on this machine).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FloorConsentPreference {
    pub mode: String,
    pub abstraction_tier: Option<i64>,
    pub consent_timestamp: String,
    pub consent_version: String,
}

/// Write the preference on a connection the caller holds, replacing any
/// earlier one. Used by the "remember this" decision.
async fn set_floor_consent_preference_conn(
    conn: &mut SqliteConnection,
    pref: &FloorConsentPreference,
) -> Result<(), PersonalStoreError> {
    sqlx::query(
        "INSERT OR REPLACE INTO persona_floor_consent
         (id, mode, abstraction_tier, consent_timestamp, consent_version)
         VALUES (1, ?, ?, ?, ?)",
    )
    .bind(&pref.mode)
    .bind(pref.abstraction_tier)
    .bind(&pref.consent_timestamp)
    .bind(&pref.consent_version)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// The "remember this" write: mode "modified" at `abstraction_tier`, stamped
/// now, consent_version "1".
pub async fn write_floor_consent_preference(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    abstraction_tier: i32,
) -> Result<(), PersonalStoreError> {
    let mut conn = open_personal_db(user_id, persona_id, key_hex).await?;
    set_floor_consent_preference_conn(
        &mut conn,
        &FloorConsentPreference {
            mode: "modified".to_owned(),
            abstraction_tier: Some(i64::from(abstraction_tier)),
            consent_timestamp: crate::providers::utils::now(),
            consent_version: "1".to_owned(),
        },
    )
    .await
}

/// The saved preference, or None. An empty key (a run that outlived its
/// session) is None: the consent gate then fires normally, which is the
/// fail-closed direction.
pub async fn read_floor_consent_preference(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
) -> Result<Option<FloorConsentPreference>, PersonalStoreError> {
    if key_hex.is_empty() {
        return Ok(None);
    }
    let mut conn = open_personal_db(user_id, persona_id, key_hex).await?;
    read_floor_consent_preference_conn(&mut conn).await
}

pub(crate) async fn read_floor_consent_preference_conn(
    conn: &mut SqliteConnection,
) -> Result<Option<FloorConsentPreference>, PersonalStoreError> {
    let row = sqlx::query(
        "SELECT mode, abstraction_tier, consent_timestamp, consent_version
         FROM persona_floor_consent WHERE id = 1",
    )
    .fetch_optional(&mut *conn)
    .await?;
    match row {
        None => Ok(None),
        Some(r) => Ok(Some(FloorConsentPreference {
            mode: r.try_get("mode")?,
            abstraction_tier: r.try_get("abstraction_tier")?,
            consent_timestamp: r.try_get("consent_timestamp")?,
            consent_version: r.try_get("consent_version")?,
        })),
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    // items.id=930 stage 1: save_personal_field names a bad policy itself, and the
    // two values the old writers bound ("general", "") are exactly what it refuses.
    #[tokio::test]
    async fn save_personal_field_refuses_a_policy_the_check_would_reject() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved = std::env::var("QR_DATA_ROOT").ok();
        let dir = tempfile::tempdir().unwrap();
        std::env::set_var("QR_DATA_ROOT", dir.path());
        let key = "deadbeef00112233445566778899aabbccddeeff00112233445566778899aabb";
        for bad in ["", "general", "redacted"] {
            let r = save_personal_field(
                "sp-user",
                "sp-persona",
                key,
                "f",
                "v",
                "personal",
                "user",
                "self",
                bad,
                "pass",
                "ipc",
                None,
            )
            .await;
            assert!(matches!(r, Err(PersonalStoreError::Validation(_))), "{bad}");
        }
        for ok in ABSTRACTION_POLICIES {
            save_personal_field(
                "sp-user",
                "sp-persona",
                key,
                "f",
                "v",
                "personal",
                "user",
                "self",
                ok,
                ok,
                "ipc",
                None,
            )
            .await
            .unwrap();
        }
        assert_eq!(default_abstraction_for("medical"), "not_permitted");
        assert_eq!(default_abstraction_for("financial"), "not_permitted");
        assert_eq!(default_abstraction_for("general"), "pass");
        assert_eq!(default_abstraction_for("personal"), "pass");
        match saved {
            Some(v) => std::env::set_var("QR_DATA_ROOT", v),
            None => std::env::remove_var("QR_DATA_ROOT"),
        }
    }

    /// The subkey open_personal_db applies for `key_hex` (test fixtures that
    /// create the file themselves must use it, items.id=630).
    fn personal_db_key(user_id: &str, key_hex: &str, persona_id: &str) -> String {
        crate::auth::subkeys::test_key_hex(
            user_id,
            key_hex,
            crate::auth::subkeys::DbPurpose::Personal,
            persona_id,
        )
    }

    /// Regression test for items.id=206: open_personal_db's PRAGMA key
    /// blob-literal form was missing the outer double quotes SQLCipher
    /// requires, causing every real (non-mocked) connection attempt to
    /// fail with a PRAGMA syntax error. This module previously had zero
    /// test coverage on the connection path, which is why the bug was
    /// never caught. This test points QR_DATA_ROOT at a tempdir, creates
    /// a real SQLCipher-encrypted file at the exact path
    /// get_personal_db_path derives (bootstrap connect, establishing the
    /// key), then calls open_personal_db itself -- the actual function
    /// under test, not a stand-in -- proving the fix round-trips against
    /// a real encrypted file.
    #[tokio::test]
    async fn open_personal_db_opens_a_real_encrypted_file() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());
        let user_id = "test-user";
        let persona_id = "test-persona";
        let db_path = get_personal_db_path(user_id, persona_id).unwrap();
        std::fs::create_dir_all(db_path.parent().unwrap())
            .expect("failed to create parent dirs for test db");
        let key_hex = "deadbeef00112233445566778899aabbccddeeff00112233445566778899aabb";

        // Bootstrap: create the file under the key using the same
        // corrected PRAGMA form, matching how a real first-write would
        // establish the encrypted file.
        {
            let mut conn = SqliteConnectOptions::new()
                .filename(&db_path)
                .create_if_missing(true)
                .pragma(
                    "key",
                    format!("\"x'{}'\"", personal_db_key(user_id, key_hex, persona_id)),
                )
                .connect()
                .await
                .expect("bootstrap connect with corrected PRAGMA form must succeed");
            sqlx::query("CREATE TABLE t (id INTEGER)")
                .execute(&mut conn)
                .await
                .expect("must be able to write to a freshly-keyed encrypted db");
        }

        // Verification: open_personal_db itself (create_if_missing(false),
        // the production code path) must be able to open the same file
        // under the same key.
        let result = open_personal_db(user_id, persona_id, key_hex).await;

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }

        assert!(
            result.is_ok(),
            "open_personal_db must open a real encrypted file with the corrected PRAGMA form: {result:?}"
        );
    }

    /// items.id=630: the file open_personal_db creates is keyed by the
    /// per-database SUBKEY, never by the data key it was handed, and a
    /// different persona's subkey does not open it.
    #[tokio::test]
    async fn open_personal_db_is_keyed_by_a_subkey_not_the_data_key() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());
        let user_id = "subkey-user";
        let persona_id = "subkey-persona";
        let key_hex = "deadbeef00112233445566778899aabbccddeeff00112233445566778899aabb";

        let created = open_personal_db(user_id, persona_id, key_hex)
            .await
            .map(drop);
        let db_path = get_personal_db_path(user_id, persona_id).unwrap();

        async fn readable(path: &std::path::Path, key: &str) -> bool {
            let Ok(mut conn) = SqliteConnectOptions::new()
                .filename(path)
                .create_if_missing(false)
                .pragma("key", format!("\"x'{key}'\""))
                .connect()
                .await
            else {
                return false;
            };
            sqlx::query("SELECT count(*) FROM sqlite_master")
                .execute(&mut conn)
                .await
                .is_ok()
        }
        let under_subkey = readable(&db_path, &personal_db_key(user_id, key_hex, persona_id)).await;
        let under_dek = readable(&db_path, key_hex).await;
        let under_other_persona = readable(
            &db_path,
            &personal_db_key(user_id, key_hex, "other-persona"),
        )
        .await;

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }

        created.expect("open_personal_db must create the file");
        assert!(under_subkey, "the file must open under its own subkey");
        assert!(!under_dek, "the data key itself must not open the file");
        assert!(
            !under_other_persona,
            "another persona's subkey must not open the file"
        );
    }

    /// Regression test for items.id=278: open_personal_db must self-heal a
    /// never-yet-created personal.db by running migrate_personal_db()
    /// itself, rather than hard-failing with SQLITE_CANTOPEN -- the same
    /// bug class items.id=275 fixed for shared.db (a single eager call in
    /// main.rs's setup()), applied here at the connection layer instead
    /// since personal.db is per-user-per-persona, not a single app-wide
    /// file main.rs can migrate eagerly at boot. Deliberately does NOT
    /// pre-create the file or call migrate_personal_db() anywhere in this
    /// test -- that absence is exactly the fresh-persona, first-access
    /// case under test. Also proves the healed file has a real migrated
    /// schema (not just an empty file) by querying a real table.
    #[tokio::test]
    async fn open_personal_db_self_heals_a_never_created_file() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());
        let user_id = "self-heal-user";
        let persona_id = "self-heal-persona";
        let key_hex = "deadbeef00112233445566778899aabbccddeeff00112233445566778899aabb";

        let db_path = get_personal_db_path(user_id, persona_id).unwrap();
        assert!(
            !db_path.exists(),
            "test setup must start with no db file -- that's the fresh-persona case under test"
        );

        let result = open_personal_db(user_id, persona_id, key_hex).await;

        let verify = async {
            let mut conn = result.expect(
                "open_personal_db must self-heal a fresh persona's never-created \
                 personal.db, not hard-fail",
            );
            let row = sqlx::query("SELECT COUNT(*) AS n FROM entities")
                .fetch_one(&mut conn)
                .await
                .expect("entities table must exist after self-heal migration");
            let n: i64 = row.try_get("n").unwrap();
            assert_eq!(n, 0);
        };
        verify.await;

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }
    }

    /// Regression test for items.id=389 -- the same bug class items.id=384
    /// slice 7 found and fixed in message_store.rs's open_messages_db:
    /// open_personal_db used to call migrate_personal_db ONLY when the
    /// file didn't exist yet ("if !db_path.exists()"), so a personal.db
    /// created before a later schema version shipped stayed stuck on that
    /// old version forever, no matter how many times the app reopened it.
    /// Unlike messages.db (which had exactly one version until slice 6),
    /// personal.db has genuinely shipped 7 schema versions (personal_001
    /// through personal_007) -- a live risk on real data, not a
    /// hypothetical messages.db merely surfaced first. Hand-builds a stale
    /// v1-only shape directly against a real encrypted file (SCHEMA_FILES
    /// is a compile-time static that always includes every version now,
    /// so migrate_personal_db itself can't produce a deliberately-stale
    /// fixture -- same constraint migrations.rs's own
    /// run_pending_heals_content_drift_in_stale_v1_database and
    /// message_store.rs's own
    /// open_messages_db_heals_a_pre_existing_v1_only_database document).
    #[tokio::test]
    async fn open_personal_db_heals_a_pre_existing_v1_only_database() {
        const PERSONAL_001_SCHEMA: &str = include_str!("../../schema/personal_001.sql");

        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        let user_id = "stale-v1-user";
        let persona_id = "stale-v1-persona";
        let key_hex = "deadbeef00112233445566778899aabbccddeeff00112233445566778899aabb";
        let db_path = get_personal_db_path(user_id, persona_id).unwrap();
        std::fs::create_dir_all(db_path.parent().unwrap())
            .expect("failed to create parent dirs for test db");

        {
            let mut conn = SqliteConnectOptions::new()
                .filename(&db_path)
                .create_if_missing(true)
                .pragma(
                    "key",
                    format!("\"x'{}'\"", personal_db_key(user_id, key_hex, persona_id)),
                )
                .connect()
                .await
                .expect("stale fixture connect failed");
            for stmt in crate::persistence::migrations::parse_statements(PERSONAL_001_SCHEMA) {
                sqlx::query(&stmt)
                    .execute(&mut conn)
                    .await
                    .unwrap_or_else(|e| {
                        panic!("stale fixture schema statement failed: {e}\n{stmt}")
                    });
            }
        }
        assert!(db_path.exists(), "stale v1-only fixture file must exist");

        // The real function under test -- must heal the stale file, not
        // just successfully connect to it as-is.
        let heal_result = open_personal_db(user_id, persona_id, key_hex).await;
        assert!(
            heal_result.is_ok(),
            "open_personal_db must heal the stale v1 database, not error: {heal_result:?}"
        );

        let mut verify_conn = open_personal_db(user_id, persona_id, key_hex)
            .await
            .expect("re-open must succeed");
        let exists: Option<(String,)> = sqlx::query_as(
            "SELECT name FROM sqlite_master WHERE type='table' AND name='dedup_candidates'",
        )
        .fetch_optional(&mut verify_conn)
        .await
        .unwrap();

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }

        assert!(
            exists.is_some(),
            "dedup_candidates (added in personal_002.sql) must exist after opening a \
             pre-existing v1-only personal.db -- open_personal_db must run pending \
             migrations on every open, not only when the file doesn't exist yet"
        );
    }

    // D5-151 / items.id=229: phone_pattern() replaced a raw digit_count >= 8
    // heuristic with the exact ported Python regex. digit_count already
    // caught most real phone numbers (they have plenty of digits) -- the
    // gap this closes is numbers with FEWER than 8 total digits (e.g. a
    // 7-digit local number), which the old heuristic silently let through
    // as a false negative. This module had zero voice-profile-validation
    // test coverage before this session (see REAL GAP 1.8 in
    // CODEBASE_PLACEHOLDER_AUDIT_20260808.md) -- these are the first.

    #[test]
    fn seven_digit_number_with_separators_is_a_true_negative_under_the_old_digit_count_heuristic() {
        // digit_count("555-12-34") == 7, below the old >= 8 threshold --
        // the exact class of false negative the audit flagged. The
        // ported regex only requires 9 total characters (digit + 7 + digit),
        // not 8 digit characters specifically -- separators count toward
        // the middle run, so it still matches (verified against the regex
        // crate directly before writing this assertion).
        assert!(validate_voice_profile_value("tone", "call 555-12-34").is_err());
    }

    #[test]
    fn phone_number_with_spaces_is_detected() {
        assert!(validate_voice_profile_value("tone", "555 123 4567").is_err());
    }

    #[test]
    fn international_format_with_leading_plus_is_detected() {
        assert!(validate_voice_profile_value("tone", "+1 555-123-4567").is_err());
    }

    #[test]
    fn parenthesized_area_code_is_detected() {
        assert!(validate_voice_profile_value("tone", "(555) 123-4567").is_err());
    }

    #[test]
    fn a_short_year_like_number_is_not_flagged_as_a_phone() {
        // "1999" is 4 characters -- below the regex's 9-character minimum
        // (digit + 7 + digit) -- must not false-positive, same as the
        // Python oracle it's ported from.
        assert!(validate_voice_profile_value("tone", "born in 1999").is_ok());
    }

    #[test]
    fn eight_contiguous_digits_with_no_separators_is_a_true_positive_under_the_old_heuristic() {
        // digit_count("12345678") == 8 -- the old heuristic's threshold --
        // so it flagged this unconditionally. The 8-character run alone is
        // one short of the regex's 9-character minimum, so parity with the
        // Python oracle means this is correctly NOT flagged as a phone
        // number on its own (verified against the regex crate directly).
        assert!(validate_voice_profile_value("tone", "12345678").is_ok());
    }

    #[test]
    fn ordinary_behavioral_descriptor_is_accepted() {
        assert!(validate_voice_profile_value("tone", "professional and direct").is_ok());
    }

    // items.id=306: save_voice_profile_entry local-edit protection --
    // mirrors entity_store::update_entity's own modification_state
    // coverage for voice_profiles.

    async fn voice_profile_modification_state(
        user_id: &str,
        persona_id: &str,
        key_hex: &str,
        entry_id: &str,
    ) -> String {
        let mut conn = open_personal_db(user_id, persona_id, key_hex)
            .await
            .unwrap();
        sqlx::query_scalar("SELECT modification_state FROM voice_profiles WHERE id = ?")
            .bind(entry_id)
            .fetch_one(&mut conn)
            .await
            .unwrap()
    }

    /// items.id=1059: a typed row and the untyped row of one attribute are two
    /// rows, each saved and deleted on its own. get_voice_profile's read is the
    /// untyped layer, and the run's track can choose by type.
    #[tokio::test]
    async fn a_typed_voice_row_lives_beside_the_untyped_one() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        let (user, persona) = ("vp-type-user", "vp-type-persona");
        let key = "deadbeef00112233445566778899aabbccddeeff00112233445566778899aabb";
        let save = |value: &'static str, document_type: Option<&'static str>| {
            save_voice_profile_entry(
                user,
                persona,
                key,
                "tone",
                value,
                4,
                None,
                document_type,
                None,
            )
        };
        let plain = save("plain", None).await.unwrap();
        let typed = save("formal", Some("cover_letter")).await.unwrap();
        assert_ne!(plain, typed);
        assert_eq!(
            save("very formal", Some("cover_letter")).await.unwrap(),
            typed
        );

        let untyped = load_voice_profile(user, persona, key).await.unwrap();
        let track = load_personal_track(user, persona, key).await.unwrap();
        let for_letter = track.voice_profile_for(Some("cover_letter"));

        assert!(delete_voice_profile_entry(
            user,
            persona,
            key,
            "tone",
            4,
            None,
            Some("cover_letter")
        )
        .await
        .unwrap());
        let after = load_personal_track(user, persona, key).await.unwrap();

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }

        assert_eq!(untyped["tone"], "plain");
        assert_eq!(for_letter["tone"], "very formal");
        assert_eq!(
            after.voice_profile_for(Some("cover_letter"))["tone"],
            "plain"
        );
    }

    #[tokio::test]
    async fn save_voice_profile_entry_new_row_is_user_created() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        let user_id = "vp-test-user";
        let persona_id = "vp-test-persona";
        let key_hex = "deadbeef00112233445566778899aabbccddeeff00112233445566778899aabb";

        let entry_id = save_voice_profile_entry(
            user_id,
            persona_id,
            key_hex,
            "formality",
            "casual",
            4,
            None,
            None,
            None,
        )
        .await
        .expect("a fresh voice profile write must succeed");

        let state = voice_profile_modification_state(user_id, persona_id, key_hex, &entry_id).await;

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }

        assert_eq!(
            state, "user_created",
            "a QR-native voice profile write has no sync origin"
        );
    }

    #[tokio::test]
    async fn save_voice_profile_entry_edit_flips_pristine_to_user_modified() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        let user_id = "vp-test-user";
        let persona_id = "vp-test-persona";
        let key_hex = "deadbeef00112233445566778899aabbccddeeff00112233445566778899aabb";

        let entry_id = save_voice_profile_entry(
            user_id,
            persona_id,
            key_hex,
            "formality",
            "casual",
            4,
            None,
            None,
            None,
        )
        .await
        .unwrap();

        // Simulate this row having arrived via sync (items.id=306's own
        // gating stamps synced rows 'pristine', never 'user_created' --
        // see persona_sync::engine::apply_update).
        {
            let mut conn = open_personal_db(user_id, persona_id, key_hex)
                .await
                .unwrap();
            sqlx::query("UPDATE voice_profiles SET modification_state = 'pristine' WHERE id = ?")
                .bind(&entry_id)
                .execute(&mut conn)
                .await
                .unwrap();
        }

        save_voice_profile_entry(
            user_id,
            persona_id,
            key_hex,
            "formality",
            "recipient's own value",
            4,
            None,
            None,
            None,
        )
        .await
        .expect("editing an existing voice profile entry must succeed");

        let state = voice_profile_modification_state(user_id, persona_id, key_hex, &entry_id).await;

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }

        assert_eq!(
            state, "user_modified",
            "a direct edit through this path is exactly what decisions.id=502's \
             modification_state machine means by \"the user edited it\""
        );
    }

    #[tokio::test]
    async fn save_voice_profile_entry_edit_leaves_user_created_row_at_user_created() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        let user_id = "vp-test-user";
        let persona_id = "vp-test-persona";
        let key_hex = "deadbeef00112233445566778899aabbccddeeff00112233445566778899aabb";

        let entry_id = save_voice_profile_entry(
            user_id,
            persona_id,
            key_hex,
            "formality",
            "casual",
            4,
            None,
            None,
            None,
        )
        .await
        .unwrap();

        // Row is already 'user_created' (the default for a fresh write,
        // asserted separately above) -- editing it again must not flip it,
        // same as marking_record_user_modified_conn's own no-op-for-
        // user_created behavior.
        save_voice_profile_entry(
            user_id,
            persona_id,
            key_hex,
            "formality",
            "still not synced",
            4,
            None,
            None,
            None,
        )
        .await
        .unwrap();

        let state = voice_profile_modification_state(user_id, persona_id, key_hex, &entry_id).await;

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }

        assert_eq!(
            state, "user_created",
            "a row that was never sync-derived stays QR-authoritative"
        );
    }

    // -- items.id=406: Persona-scoped standing preference --------------------

    #[tokio::test]
    async fn standing_preference_round_trips_against_a_real_encrypted_file() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        let user_id = "standing-pref-user";
        let persona_id = "standing-pref-persona";
        let key_hex = "deadbeef00112233445566778899aabbccddeeff00112233445566778899aabb";

        let none_yet = find_standing_preference(user_id, persona_id, key_hex, "hash-abc")
            .await
            .expect("query must succeed against a self-healed fresh personal.db");
        assert!(none_yet.is_none());

        write_standing_preference(
            user_id,
            persona_id,
            key_hex,
            "hash-abc",
            "private_email",
            "generalize",
            Some("[email address]"),
            None,
        )
        .await
        .expect("write_standing_preference must succeed");

        let found = find_standing_preference(user_id, persona_id, key_hex, "hash-abc")
            .await
            .expect("query must succeed")
            .expect("standing preference must now be found");
        assert_eq!(found.decision, "generalize");
        assert_eq!(found.suggestion_text.as_deref(), Some("[email address]"));
        assert!(found.user_modified_text.is_none());

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }
    }

    // -- items.id=1089: scope, destination and what replaces what ------------

    const R_KEY: &str = "deadbeef00112233445566778899aabbccddeeff00112233445566778899aabb";

    async fn r_put(decision: &str, scope: RememberScope<'_>) {
        remember_answer(
            "r-user",
            "r-persona",
            R_KEY,
            "fact",
            "private_email",
            decision,
            None,
            None,
            Some("a@example.com"),
            scope,
        )
        .await
        .unwrap();
    }

    /// What applies at provider p1, provider p2, a copy and an unnamed review.
    async fn r_seen() -> [Option<String>; 4] {
        let mut out: [Option<String>; 4] = Default::default();
        for (slot, to) in out.iter_mut().zip([
            Destination::Provider("p1"),
            Destination::Provider("p2"),
            Destination::Copy,
            Destination::Unnamed,
        ]) {
            *slot = find_remembered_answer("r-user", "r-persona", R_KEY, "fact", to)
                .await
                .unwrap()
                .map(|p| p.decision);
        }
        out
    }

    fn want(v: [&str; 4]) -> [Option<String>; 4] {
        v.map(|d| (!d.is_empty()).then(|| d.to_owned()))
    }

    #[tokio::test]
    async fn a_remembered_answer_applies_only_where_it_was_given_for() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());
        const R: &str = "release_original";
        const G: &str = "generalize";
        const K: &str = "keep_private";

        r_put(R, RememberScope::Provider("p1")).await;
        assert_eq!(r_seen().await, want([R, "", "", ""]), "one provider");

        r_put(G, RememberScope::Copy).await;
        assert_eq!(r_seen().await, want([R, "", G, ""]), "copies apart");

        r_put(K, RememberScope::Provider("p2")).await;
        assert_eq!(
            r_seen().await,
            want([K, K, K, K]),
            "keep private everywhere"
        );

        r_put(R, RememberScope::Online).await;
        assert_eq!(
            r_seen().await,
            want([R, R, "", R]),
            "a release ends keep private; all online services is not copies"
        );

        r_put(G, RememberScope::Provider("p1")).await;
        assert_eq!(
            r_seen().await,
            want([G, R, "", R]),
            "the provider's own wins"
        );

        r_put(R, RememberScope::Online).await;
        assert_eq!(
            r_seen().await,
            want([R, R, "", R]),
            "all online services replaces the single-provider answers"
        );

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }
    }

    #[tokio::test]
    async fn standing_preference_write_replaces_not_duplicates() {
        // UNIQUE(persona_id, fact_key) + ON CONFLICT DO UPDATE -- matches
        // D5-152's own "reconfigure rather than error" precedent
        // (write_floor_consent_preference's own personas.extra_metadata
        // merge-not-append behavior).
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        let user_id = "standing-pref-user-2";
        let persona_id = "standing-pref-persona-2";
        let key_hex = "deadbeef00112233445566778899aabbccddeeff00112233445566778899aabb";

        write_standing_preference(
            user_id,
            persona_id,
            key_hex,
            "hash-xyz",
            "private_phone",
            "generalize",
            Some("[phone number]"),
            None,
        )
        .await
        .unwrap();

        // The user changes their mind later -- same fact_key, new decision.
        write_standing_preference(
            user_id,
            persona_id,
            key_hex,
            "hash-xyz",
            "private_phone",
            "keep_private",
            None,
            None,
        )
        .await
        .unwrap();

        let found = find_standing_preference(user_id, persona_id, key_hex, "hash-xyz")
            .await
            .unwrap()
            .expect("standing preference must exist");
        assert_eq!(
            found.decision, "keep_private",
            "second write must replace, not add a row"
        );

        let mut conn = open_personal_db(user_id, persona_id, key_hex)
            .await
            .unwrap();
        let count: (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM pf_remembered_answers WHERE persona_id = ? AND fact_key = ?",
        )
        .bind(persona_id)
        .bind("hash-xyz")
        .fetch_one(&mut conn)
        .await
        .unwrap();
        assert_eq!(
            count.0, 1,
            "exactly one row must exist per (persona_id, fact_key)"
        );

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }
    }

    // -- items.id=661: floor consent preference in personal.db ---------------

    #[tokio::test]
    async fn floor_consent_preference_round_trips_and_replaces() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());
        let key_hex = "deadbeef00112233445566778899aabbccddeeff00112233445566778899aabb";

        let outcome = async {
            assert_eq!(
                read_floor_consent_preference("u1", "p1", key_hex).await?,
                None,
                "nothing saved yet"
            );
            write_floor_consent_preference("u1", "p1", key_hex, 2).await?;
            let saved = read_floor_consent_preference("u1", "p1", key_hex)
                .await?
                .expect("a preference was just written");
            assert_eq!(saved.mode, "modified");
            assert_eq!(saved.abstraction_tier, Some(2));
            assert_eq!(saved.consent_version, "1");
            assert!(!saved.consent_timestamp.is_empty());

            write_floor_consent_preference("u1", "p1", key_hex, 1).await?;
            assert_eq!(
                read_floor_consent_preference("u1", "p1", key_hex)
                    .await?
                    .unwrap()
                    .abstraction_tier,
                Some(1),
                "a second write replaces the single row"
            );
            // Another Persona's file is separate.
            assert_eq!(
                read_floor_consent_preference("u1", "p2", key_hex).await?,
                None
            );
            // No key means no preference, never an error.
            assert_eq!(read_floor_consent_preference("u1", "p1", "").await?, None);
            Ok::<(), PersonalStoreError>(())
        }
        .await;

        match saved_root {
            Some(v) => std::env::set_var("QR_DATA_ROOT", v),
            None => std::env::remove_var("QR_DATA_ROOT"),
        }
        outcome.expect("floor consent assertions must pass");
    }

    /// items.id=891: the Persona-wide entity-fact load that every Focus run makes
    /// leaves out the facts of a Focus-owned entity (and so does the Privacy
    /// Guardian's entity-fact resolution, which reads through it), while an
    /// unowned entity's facts and the Persona's singleton facts are still loaded.
    #[tokio::test]
    async fn the_persona_wide_fact_load_leaves_out_a_focus_owned_entitys_facts() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());
        let key_hex = "deadbeef00112233445566778899aabbccddeeff00112233445566778899aabb";

        let outcome = async {
            crate::persistence::migrations::migrate_personal_db("u1", "p1", key_hex)
                .await
                .expect("migration");
            let mut conn = open_personal_db("u1", "p1", key_hex).await?;
            let plain = crate::persistence::entity_store::create_entity_conn(
                &mut conn,
                "person",
                "Contact",
                &[],
                None,
                None,
            )
            .await?;
            let owned = crate::persistence::entity_store::create_owned_entity_conn(
                &mut conn,
                "tech-support",
                "focus_subject",
                "Router",
                &[],
                None,
            )
            .await?;
            for (entity, field, value) in [
                (Some(plain.as_str()), "phone", "555-1234"),
                (Some(owned.as_str()), "serial_number", "SN-OWNED"),
                (None, "city", "Portland"),
            ] {
                create_entity_fact_with_provenance_conn(
                    &mut conn, entity, field, value, "personal", "test", "p1", false, None, None,
                )
                .await?;
            }
            drop(conn);

            let loaded = load_entity_facts_for_context("u1", "p1", key_hex).await?;
            let mut names: Vec<&str> = loaded.iter().map(|f| f.field_name.as_str()).collect();
            names.sort_unstable();
            assert_eq!(
                names,
                ["city", "phone"],
                "the owned entity's fact is not loaded"
            );
            assert!(loaded.iter().all(|f| f.field_value != "SN-OWNED"));
            Ok::<(), PersonalStoreError>(())
        }
        .await;

        match saved_root {
            Some(v) => std::env::set_var("QR_DATA_ROOT", v),
            None => std::env::remove_var("QR_DATA_ROOT"),
        }
        outcome.expect("owned-entity fact exclusion must hold");
    }

    /// items.id=891 (Chat-PM addition to stage 1): the pending cross-Persona
    /// confirmation list leaves out an owned entity's fact flagged for export,
    /// while an unowned entity's flagged fact is listed.
    #[tokio::test]
    async fn the_pending_cross_persona_list_leaves_out_a_focus_owned_entitys_facts() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());
        let key_hex = "deadbeef00112233445566778899aabbccddeeff00112233445566778899aabb";

        let outcome = async {
            crate::persistence::migrations::migrate_personal_db("u1", "p1", key_hex)
                .await
                .expect("migration");
            let mut conn = open_personal_db("u1", "p1", key_hex).await?;
            let plain = crate::persistence::entity_store::create_entity_conn(
                &mut conn,
                "person",
                "Contact",
                &[],
                None,
                None,
            )
            .await?;
            let owned = crate::persistence::entity_store::create_owned_entity_conn(
                &mut conn,
                "tech-support",
                "focus_subject",
                "Router",
                &[],
                None,
            )
            .await?;
            for (entity, field, value) in [
                (Some(plain.as_str()), "phone", "555-1234"),
                (Some(owned.as_str()), "serial_number", "SN-OWNED"),
            ] {
                create_entity_fact_with_provenance_conn(
                    &mut conn,
                    entity,
                    field,
                    value,
                    "personal",
                    "test",
                    "p1",
                    true,
                    Some("p0"),
                    None,
                )
                .await?;
            }
            drop(conn);

            let listed = list_pending_cross_persona_exports("u1", "p1", key_hex).await?;
            let names: Vec<&str> = listed.iter().map(|f| f.field_name.as_str()).collect();
            assert_eq!(names, ["phone"], "only the unowned entity's fact is listed");
            assert!(listed.iter().all(|f| f.field_value != "SN-OWNED"));
            Ok::<(), PersonalStoreError>(())
        }
        .await;

        match saved_root {
            Some(v) => std::env::set_var("QR_DATA_ROOT", v),
            None => std::env::remove_var("QR_DATA_ROOT"),
        }
        outcome.expect("owned-entity export exclusion must hold");
    }

    /// items.id=891 stage 2: the policy writer stores the abstraction policies it
    /// is given, refuses an unknown one without writing, and the older writer is
    /// unchanged (both policies pass).
    #[tokio::test]
    async fn the_policy_writer_stores_its_policies_and_the_older_writer_still_writes_pass() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());
        let key_hex = "deadbeef00112233445566778899aabbccddeeff00112233445566778899aabb";

        let outcome = async {
            crate::persistence::migrations::migrate_personal_db("u1", "p1", key_hex)
                .await
                .expect("migration");
            let mut conn = open_personal_db("u1", "p1", key_hex).await?;
            create_entity_fact_with_policy_conn(
                &mut conn,
                None,
                "a",
                "1",
                "personal",
                "omit",
                "not_permitted",
                "test",
                "p1",
                false,
                None,
                None,
            )
            .await?;
            create_entity_fact_with_provenance_conn(
                &mut conn, None, "b", "2", "general", "test", "p1", false, None, None,
            )
            .await?;
            let bad = create_entity_fact_with_policy_conn(
                &mut conn,
                None,
                "c",
                "3",
                "general",
                "pass",
                "sometimes",
                "test",
                "p1",
                false,
                None,
                None,
            )
            .await;
            assert!(matches!(bad, Err(PersonalStoreError::Validation(_))));

            let rows = sqlx::query(
                "SELECT field_name, abstraction_tier2, abstraction_tier3 FROM entity_facts
                 ORDER BY field_name",
            )
            .fetch_all(&mut conn)
            .await?;
            let got: Vec<(String, String, String)> = rows
                .iter()
                .map(|r| {
                    (
                        r.get("field_name"),
                        r.get("abstraction_tier2"),
                        r.get("abstraction_tier3"),
                    )
                })
                .collect();
            assert_eq!(
                got,
                [
                    (
                        "a".to_owned(),
                        "omit".to_owned(),
                        "not_permitted".to_owned()
                    ),
                    ("b".to_owned(), "pass".to_owned(), "pass".to_owned()),
                ],
                "the refused policy wrote nothing"
            );
            Ok::<(), PersonalStoreError>(())
        }
        .await;

        match saved_root {
            Some(v) => std::env::set_var("QR_DATA_ROOT", v),
            None => std::env::remove_var("QR_DATA_ROOT"),
        }
        outcome.expect("policy writer assertions must pass");
    }
}
