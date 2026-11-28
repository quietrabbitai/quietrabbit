// src-tauri/src/persistence/persona_import_alias_store.rs
//
// Which local Persona stands for a Persona id found in an imported file
// (items.id=966, decisions.id=971 J7, 974; keys_007.sql), in the account's
// encrypted integration_keys.db.
//
// Import never reuses a file's Persona id: it creates a new one and records the
// file's id here, so the same file finds the same Persona next time. One local
// target for each source id, so "found" has one answer. Setting it again points
// it somewhere else (the old target is gone, or the user chose another).
//
// A LOOKUP IS NOT PROOF. This module cannot know whether the target still exists
// or whether the user is a member of it: those live in shared.db. The caller
// (items.id=974) checks both, and shows the user which Persona was found. A
// local Persona whose own id equals the file's id is found without an alias.
//
// CLEANUP: persona_registry_store::delete_conn removes the aliases that point at
// the Persona it removes.
//
// CONNECTION STYLE: the caller's open integration_keys.db connection
// (persona_registry_store::open). Runtime sqlx::query() only.

use sqlx::SqliteConnection;
use thiserror::Error;

use crate::moving_day::payload::narrow_id;
use crate::persistence::export_event_store::fixed_width_utc;

#[derive(Debug, Error)]
pub enum PersonaImportAliasError {
    /// Which part is unusable. Never a value.
    #[error("the alias is not usable: {0}")]
    Invalid(&'static str),
    #[error("database error: {0}")]
    Database(#[from] sqlx::Error),
}

/// Remember that the local Persona `persona_id` stands for the imported
/// `source_persona_id`, replacing any earlier answer. `created_at` is RFC 3339.
pub async fn set_conn(
    conn: &mut SqliteConnection,
    source_persona_id: &str,
    persona_id: &str,
    created_at: &str,
) -> Result<(), PersonaImportAliasError> {
    if !narrow_id(source_persona_id) {
        return Err(PersonaImportAliasError::Invalid("the source Persona id"));
    }
    if !narrow_id(persona_id) {
        return Err(PersonaImportAliasError::Invalid("the Persona id"));
    }
    if source_persona_id == persona_id {
        return Err(PersonaImportAliasError::Invalid(
            "a Persona needs no alias for itself",
        ));
    }
    let created_at =
        fixed_width_utc(created_at).ok_or(PersonaImportAliasError::Invalid("the time"))?;
    sqlx::query(
        "INSERT INTO persona_import_aliases (source_persona_id, persona_id, created_at)
         VALUES (?, ?, ?)
         ON CONFLICT (source_persona_id)
         DO UPDATE SET persona_id = excluded.persona_id, created_at = excluded.created_at",
    )
    .bind(source_persona_id)
    .bind(persona_id)
    .bind(created_at)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// The local Persona recorded for `source_persona_id`, if any. See the module
/// note: the caller checks that it still exists and is the user's.
pub async fn lookup_conn(
    conn: &mut SqliteConnection,
    source_persona_id: &str,
) -> Result<Option<String>, PersonaImportAliasError> {
    Ok(sqlx::query_scalar(
        "SELECT persona_id FROM persona_import_aliases WHERE source_persona_id = ?",
    )
    .bind(source_persona_id)
    .fetch_optional(&mut *conn)
    .await?)
}

/// Remove every alias that points at `persona_id`. For
/// persona_registry_store::delete_conn only.
pub(crate) async fn remove_for_target_conn(
    conn: &mut SqliteConnection,
    persona_id: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM persona_import_aliases WHERE persona_id = ?")
        .bind(persona_id)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

#[cfg(test)]
#[path = "persona_import_alias_store_tests.rs"]
mod tests;
