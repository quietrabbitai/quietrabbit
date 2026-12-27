//! The user's saved adjustments per document type, per Persona (items.id=905
//! series A, personal_021.sql, decision D1: in the Persona's encrypted
//! personal.db, never in shared.db). They are layer 2 of every run's settings
//! (conductor::run_settings::saved_settings_patch).
//!
//! A stored patch is read as a SettingsPatch (deny_unknown_fields, so it cannot
//! carry a tier, a destination or anything else) and checked against the scales
//! on its document type's shipped default. A row that cannot be read or does not
//! check is an ERROR, never "no adjustment": the run fails closed (the seam's
//! contract) and the user can clear the row.
//!
//! An empty patch is not stored: saving one clears the row.
//! It never leaves this computer: only this file names the table (pinned by test).

use sqlx::Row;

use crate::conductor::model_block::document_type::{resolve_settings, Registry, SettingsPatch};
use crate::persistence::personal_store::{open_personal_db, PersonalStoreError};

/// The most bytes a stored patch may take (the table's CHECK holds the same).
pub const MAX_PATCH_BYTES: usize = 2048;

#[derive(Debug, thiserror::Error)]
pub enum DocumentTypeSettingsError {
    #[error(transparent)]
    Store(#[from] PersonalStoreError),
    #[error("database: {0}")]
    Database(#[from] sqlx::Error),
    /// The document type is not one this Persona can adjust.
    #[error("unknown document type")]
    UnknownType,
    /// A patch names a step that is not on its scale, or is too long.
    #[error("invalid settings: {0}")]
    Invalid(String),
    /// A stored row that cannot be read or does not check. The run fails closed.
    #[error("the saved adjustment for this document type cannot be read: {0}")]
    Unreadable(String),
}

fn is_empty(p: &SettingsPatch) -> bool {
    *p == SettingsPatch::default()
}

/// The patch checked against `document_type`'s shipped default and the scales.
fn check(
    reg: &Registry,
    document_type: &str,
    patch: &SettingsPatch,
) -> Result<(), DocumentTypeSettingsError> {
    let t = reg
        .document_type(document_type)
        .ok_or(DocumentTypeSettingsError::UnknownType)?;
    resolve_settings(&t.settings, Some(patch), None, &reg.scales)
        .map(|_| ())
        .map_err(DocumentTypeSettingsError::Invalid)
}

/// The saved adjustment for `document_type`, or None. An unreadable or
/// unchecked row is an error.
pub async fn get_adjustment(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    reg: &Registry,
    document_type: &str,
) -> Result<Option<SettingsPatch>, DocumentTypeSettingsError> {
    let mut conn = open_personal_db(user_id, persona_id, key_hex).await?;
    let row =
        sqlx::query("SELECT patch_json FROM document_type_adjustments WHERE document_type = ?")
            .bind(document_type)
            .fetch_optional(&mut conn)
            .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let text: String = row.try_get("patch_json")?;
    let patch: SettingsPatch = serde_json::from_str(&text)
        .map_err(|e| DocumentTypeSettingsError::Unreadable(e.to_string()))?;
    check(reg, document_type, &patch).map_err(|e| match e {
        DocumentTypeSettingsError::UnknownType => {
            DocumentTypeSettingsError::Unreadable("unknown document type".to_owned())
        }
        DocumentTypeSettingsError::Invalid(m) => DocumentTypeSettingsError::Unreadable(m),
        other => other,
    })?;
    Ok(Some(patch))
}

/// Save `patch` for `document_type` (checked first); an empty patch clears.
pub async fn put_adjustment(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    reg: &Registry,
    document_type: &str,
    patch: &SettingsPatch,
) -> Result<(), DocumentTypeSettingsError> {
    check(reg, document_type, patch)?;
    if is_empty(patch) {
        return clear_adjustment(user_id, persona_id, key_hex, document_type).await;
    }
    let text = serde_json::to_string(patch)
        .map_err(|e| DocumentTypeSettingsError::Invalid(e.to_string()))?;
    if text.len() > MAX_PATCH_BYTES {
        return Err(DocumentTypeSettingsError::Invalid("too long".to_owned()));
    }
    let mut conn = open_personal_db(user_id, persona_id, key_hex).await?;
    sqlx::query(
        "INSERT INTO document_type_adjustments (document_type, patch_json, updated_at)
         VALUES (?, ?, ?)
         ON CONFLICT(document_type) DO UPDATE SET
             patch_json = excluded.patch_json, updated_at = excluded.updated_at",
    )
    .bind(document_type)
    .bind(&text)
    .bind(crate::providers::utils::now())
    .execute(&mut conn)
    .await?;
    Ok(())
}

/// When the saved adjustment for `document_type` was last written, or None
/// (items.id=905 task 202: a custom type made from a finished document is refused
/// when the settings changed after it).
pub async fn adjustment_updated_at(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    document_type: &str,
) -> Result<Option<String>, DocumentTypeSettingsError> {
    let mut conn = open_personal_db(user_id, persona_id, key_hex).await?;
    Ok(sqlx::query_scalar(
        "SELECT updated_at FROM document_type_adjustments WHERE document_type = ?",
    )
    .bind(document_type)
    .fetch_optional(&mut conn)
    .await?)
}

/// Remove the saved adjustment for `document_type`. Clearing none is not an error.
pub async fn clear_adjustment(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    document_type: &str,
) -> Result<(), DocumentTypeSettingsError> {
    let mut conn = open_personal_db(user_id, persona_id, key_hex).await?;
    sqlx::query("DELETE FROM document_type_adjustments WHERE document_type = ?")
        .bind(document_type)
        .execute(&mut conn)
        .await?;
    Ok(())
}

#[cfg(test)]
#[path = "document_type_settings_store_tests.rs"]
mod tests;
