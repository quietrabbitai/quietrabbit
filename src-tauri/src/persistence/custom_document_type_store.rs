//! The user's custom document types, per Persona (items.id=905 series B,
//! personal_021.sql custom_document_types, decisions.id=946 point 7).
//!
//! A custom type is a copy of a SHIPPED type that can only leave out what a draft
//! reads about the user (context fields, sender fields) and move the visible
//! settings; its wording and model settings stay the base's (decision D3). Every
//! row is checked with validate_document_type against its base when it is written
//! AND when it is read: a row that does not read or does not check is an error,
//! never silently skipped, so the caller fails closed. On read the base's fixed
//! parts come from the base as this version ships it, and the kept fields are
//! narrowed to what the base receives now (task 200 F1, on_base), so an app update
//! that rewords a shipped type does not lock its custom types.
//!
//! The id is "c_" and twelve lower-case hex characters (the table's CHECK), so it
//! is never a shipped id (shipped ids hold no "c_" prefix: pinned by test). Names
//! are unique per Persona (the unique index).
//!
//! Not built in this series: feeding custom types to runs (resolve_type, the
//! launch answer check and the run's profile) and creating one from a finished
//! document. Until then nothing reads a custom type but these commands.
//! It never leaves this computer: only this file names the table (pinned by test).

use sqlx::Row;

use crate::conductor::model_block::document_type::{
    validate_document_type, DocumentType, Registry, SenderField, Settings,
};
use crate::persistence::personal_store::{open_personal_db, PersonalStoreError};

/// The most characters a custom type's name may hold (the table's CHECK).
pub const MAX_NAME_CHARS: usize = 80;
/// The most custom types one Persona may keep.
pub const MAX_CUSTOM_TYPES: usize = 50;

#[derive(Debug, thiserror::Error)]
pub enum CustomTypeError {
    #[error(transparent)]
    Store(#[from] PersonalStoreError),
    #[error("database: {0}")]
    Database(#[from] sqlx::Error),
    /// No shipped type with that id (as a base), or no custom type with that id.
    #[error("not found")]
    NotFound,
    /// Another custom type of this Persona has the name.
    #[error("name taken")]
    NameTaken,
    /// The request would add a field its base does not receive.
    #[error("widens its base: {0}")]
    WidensBase(String),
    /// A name or a setting that does not check.
    #[error("invalid: {0}")]
    Invalid(String),
    /// The Persona already keeps MAX_CUSTOM_TYPES custom types (task 200 F2).
    #[error("too many custom types")]
    TooMany,
    /// A stored row that does not read or does not check against its base.
    #[error("a custom document type cannot be read: {0}")]
    Unreadable(String),
}

/// Every custom id starts with this, and no shipped id does (pinned by test).
pub const CUSTOM_ID_PREFIX: &str = "c_";

fn new_id() -> String {
    let hex = uuid::Uuid::new_v4().simple().to_string();
    format!("{CUSTOM_ID_PREFIX}{}", &hex[..12])
}

/// A trimmed name of 1 to MAX_NAME_CHARS characters with no control character,
/// that the type rule takes as authored text (no braces, no % marker): a name the
/// rule refuses would make the row unreadable on every later read (task 200 F2).
fn clean_name(name: &str) -> Result<String, CustomTypeError> {
    let n = name.trim();
    if n.is_empty()
        || n.chars().count() > MAX_NAME_CHARS
        || n.chars().any(char::is_control)
        || crate::conductor::model_block::document_type::check_text("name", n, &[]).is_err()
    {
        return Err(CustomTypeError::Invalid("name".to_owned()));
    }
    Ok(n.to_owned())
}

/// What the user chose when making a custom type from a shipped one.
#[derive(Debug, Clone)]
pub struct NewCustomType<'a> {
    pub base_id: &'a str,
    pub name: &'a str,
    pub settings: Settings,
    /// The context fields to KEEP: a subset of the base's.
    pub context_fields: Vec<String>,
    /// The sender fields to KEEP: a subset of the base's.
    pub sender: Vec<SenderField>,
}

/// The definition a request makes, checked against its base. No I/O.
pub fn build(
    reg: &Registry,
    req: &NewCustomType<'_>,
    id: &str,
) -> Result<DocumentType, CustomTypeError> {
    let base = reg
        .document_type(req.base_id)
        .ok_or(CustomTypeError::NotFound)?;
    if let Some(f) = req
        .context_fields
        .iter()
        .find(|f| !base.context_fields.contains(f))
    {
        return Err(CustomTypeError::WidensBase(format!("context field '{f}'")));
    }
    if let Some(f) = req.sender.iter().find(|f| !base.sender.contains(f)) {
        return Err(CustomTypeError::WidensBase(format!("sender field {f:?}")));
    }
    let t = on_base(
        base,
        id,
        clean_name(req.name)?,
        req.settings.clone(),
        &req.context_fields,
        &req.sender,
    );
    validate_document_type(&t, &reg.scales, Some(base)).map_err(CustomTypeError::Invalid)?;
    Ok(t)
}

/// A custom type as its base has it NOW, with the user's own parts: the name, the
/// settings, and which of the base's context and sender fields it keeps (in the
/// base's order, so a type made twice from the same choice is equal). Everything
/// else (form, format_note, params, lengths, flags) is the base's (decision D3),
/// so an app update that rewords a shipped type carries its custom types with it
/// (task 200 F1). A kept field the base no longer receives is left out, and a
/// field the base gains is not added: a custom type never receives more than its
/// base does now.
fn on_base(
    base: &DocumentType,
    id: &str,
    name: String,
    settings: Settings,
    context_fields: &[String],
    sender: &[SenderField],
) -> DocumentType {
    let mut t = base.clone();
    t.id = id.to_owned();
    t.name = name;
    t.based_on = Some(base.id.clone());
    t.settings = settings;
    t.context_fields = base
        .context_fields
        .iter()
        .filter(|f| context_fields.contains(f))
        .cloned()
        .collect();
    t.sender = base
        .sender
        .iter()
        .filter(|f| sender.contains(f))
        .copied()
        .collect();
    t
}

/// One stored row, read and checked against its base.
fn read_row(
    reg: &Registry,
    row: &sqlx::sqlite::SqliteRow,
) -> Result<DocumentType, CustomTypeError> {
    let id: String = row.try_get("id")?;
    let based_on: String = row.try_get("based_on")?;
    let text: String = row.try_get("definition_json")?;
    let t: DocumentType =
        serde_json::from_str(&text).map_err(|e| CustomTypeError::Unreadable(e.to_string()))?;
    if t.id != id || t.based_on.as_deref() != Some(based_on.as_str()) {
        return Err(CustomTypeError::Unreadable(
            "the row and its definition disagree".to_owned(),
        ));
    }
    let base = reg
        .document_type(&based_on)
        .ok_or_else(|| CustomTypeError::Unreadable("its base is not a shipped type".to_owned()))?;
    // Task 200 F1: the stored copy of the base's fixed parts is not read; they
    // come from the base as this version ships it.
    let t = on_base(base, &id, t.name, t.settings, &t.context_fields, &t.sender);
    validate_document_type(&t, &reg.scales, Some(base)).map_err(CustomTypeError::Unreadable)?;
    Ok(t)
}

/// Every custom type of the Persona, by name. One that does not read is an error.
pub async fn list_custom_types(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    reg: &Registry,
) -> Result<Vec<DocumentType>, CustomTypeError> {
    let mut conn = open_personal_db(user_id, persona_id, key_hex).await?;
    let rows = sqlx::query(
        "SELECT id, based_on, definition_json FROM custom_document_types ORDER BY name, id",
    )
    .fetch_all(&mut conn)
    .await?;
    rows.iter().map(|r| read_row(reg, r)).collect()
}

/// One custom type, or NotFound.
pub async fn get_custom_type(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    reg: &Registry,
    id: &str,
) -> Result<DocumentType, CustomTypeError> {
    let mut conn = open_personal_db(user_id, persona_id, key_hex).await?;
    let row =
        sqlx::query("SELECT id, based_on, definition_json FROM custom_document_types WHERE id = ?")
            .bind(id)
            .fetch_optional(&mut conn)
            .await?
            .ok_or(CustomTypeError::NotFound)?;
    read_row(reg, &row)
}

fn write_error(e: sqlx::Error) -> CustomTypeError {
    match &e {
        sqlx::Error::Database(db) if db.is_unique_violation() => CustomTypeError::NameTaken,
        _ => CustomTypeError::Database(e),
    }
}

/// Make a custom type from a shipped one (checked first) and store it.
pub async fn create_custom_type(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    reg: &Registry,
    req: &NewCustomType<'_>,
) -> Result<DocumentType, CustomTypeError> {
    let t = build(reg, req, &new_id())?;
    let text = serde_json::to_string(&t).map_err(|e| CustomTypeError::Invalid(e.to_string()))?;
    let mut conn = open_personal_db(user_id, persona_id, key_hex).await?;
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM custom_document_types")
        .fetch_one(&mut conn)
        .await?;
    if usize::try_from(count).unwrap_or(usize::MAX) >= MAX_CUSTOM_TYPES {
        return Err(CustomTypeError::TooMany);
    }
    let now = crate::providers::utils::now();
    sqlx::query(
        "INSERT INTO custom_document_types
             (id, based_on, name, definition_json, created_at, updated_at)
         VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(&t.id)
    .bind(t.based_on.as_deref())
    .bind(&t.name)
    .bind(&text)
    .bind(&now)
    .bind(&now)
    .execute(&mut conn)
    .await
    .map_err(write_error)?;
    Ok(t)
}

/// Rename a custom type. A shipped id is NotFound: shipped types are not renamed.
pub async fn rename_custom_type(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    reg: &Registry,
    id: &str,
    name: &str,
) -> Result<DocumentType, CustomTypeError> {
    let mut t = get_custom_type(user_id, persona_id, key_hex, reg, id).await?;
    t.name = clean_name(name)?;
    let text = serde_json::to_string(&t).map_err(|e| CustomTypeError::Invalid(e.to_string()))?;
    let mut conn = open_personal_db(user_id, persona_id, key_hex).await?;
    sqlx::query(
        "UPDATE custom_document_types SET name = ?, definition_json = ?, updated_at = ? WHERE id = ?",
    )
    .bind(&t.name)
    .bind(&text)
    .bind(crate::providers::utils::now())
    .bind(id)
    .execute(&mut conn)
    .await
    .map_err(write_error)?;
    Ok(t)
}

/// Delete a custom type. A shipped id, or none, is NotFound.
pub async fn delete_custom_type(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    id: &str,
) -> Result<(), CustomTypeError> {
    let mut conn = open_personal_db(user_id, persona_id, key_hex).await?;
    let done = sqlx::query("DELETE FROM custom_document_types WHERE id = ?")
        .bind(id)
        .execute(&mut conn)
        .await?;
    if done.rows_affected() == 0 {
        return Err(CustomTypeError::NotFound);
    }
    Ok(())
}

#[cfg(test)]
#[path = "custom_document_type_store_tests.rs"]
mod tests;
