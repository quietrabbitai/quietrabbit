// src-tauri/src/persistence/user_local_model_store.rs
//
// The models a user added from Ollama's official library, and the speed of each
// model for this user (items.id=1061, decisions.id=1001; keys_008.sql), in the
// account's encrypted integration_keys.db.
//
// TRUST ON FIRST USE. The first verified pin of a name is the pin. A later,
// different one is refused and the row is left as it was. Removing the model is
// the only way to pin it again.
//
// WHO MAY USE IT. Only the account itself. There is no other way in than the
// account's data key, which a signed-in session holds: open with
// integration_keys_store::open_integration_keys_db (epoch-checked, migrated)
// and pass the connection here. A command that writes must take a writer lease
// (auth::writer_gate), so a write cannot run during a key change. Nothing calls
// this module yet.
//
// CASE. Names that differ only in case are one model (keys_008.sql): get, put,
// remove and speed all find it under any spelling, and what is returned is the
// spelling first stored.
//
// The pins are read into providers::pin_set at sign-in. A new caller that
// writes or removes a row must read them into it again.
//
// EVERY NAME is a LibraryModelName, on the way in and on the way out: a stored
// name the parser would not write is not returned.
//
// CONNECTION STYLE: the caller's open connection. Runtime sqlx::query() only.

use chrono::{DateTime, SecondsFormat, Utc};
use sqlx::sqlite::SqliteRow;
use sqlx::{Row, SqliteConnection};
use thiserror::Error;

use crate::providers::library_model_name::LibraryModelName;

#[derive(Debug, Error)]
pub enum UserLocalModelError {
    #[error("this model is already pinned to different content")]
    PinChanged,
    #[error("invalid value: {0}")]
    Invalid(&'static str),
    #[error("database error: {0}")]
    Database(#[from] sqlx::Error),
}

/// A model to record, after its pull was verified against `pin`.
#[derive(Debug, Clone)]
pub struct NewUserModel {
    pub name: LibraryModelName,
    /// The manifest sha256, bare hex or with a "sha256:" prefix.
    pub pin: String,
    pub size_bytes: u64,
    pub licence_sha256: Option<String>,
    pub context_length: Option<u32>,
    pub think_enabled: bool,
}

/// One added model as stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserLocalModel {
    pub name: LibraryModelName,
    /// 64 lower case hex characters.
    pub pin: String,
    pub size_bytes: u64,
    pub licence_sha256: Option<String>,
    pub context_length: Option<u32>,
    pub think_enabled: bool,
    pub added_at: String,
}

/// The stored speed of one model. The samples are the writer's JSON.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelSpeed {
    pub samples_json: String,
    pub updated_at: String,
}

/// What a put did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Put {
    Added,
    /// The same name and pin were there. The stored row is unchanged.
    AlreadyPinned,
}

fn stamp(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Millis, true)
}

const COLUMNS: &str =
    "name, pin, size_bytes, licence_sha256, context_length, think_enabled, added_at";

/// None for a row whose name is not one the parser writes.
fn row_to_model(row: &SqliteRow) -> Result<Option<UserLocalModel>, UserLocalModelError> {
    let stored: String = row.try_get("name")?;
    let Some(name) = LibraryModelName::parse(&stored)
        .ok()
        .filter(|n| n.as_str() == stored)
    else {
        log::warn!("user_local_model_store: skipped a stored row whose name is not accepted");
        return Ok(None);
    };
    Ok(Some(UserLocalModel {
        name,
        pin: row.try_get("pin")?,
        size_bytes: u64::try_from(row.try_get::<i64, _>("size_bytes")?)
            .map_err(|_| UserLocalModelError::Invalid("the stored size"))?,
        licence_sha256: row.try_get("licence_sha256")?,
        context_length: row
            .try_get::<Option<i64>, _>("context_length")?
            .and_then(|v| u32::try_from(v).ok()),
        think_enabled: row.try_get::<i64, _>("think_enabled")? != 0,
        added_at: row.try_get("added_at")?,
    }))
}

/// Every added model, by name.
pub async fn list_conn(
    conn: &mut SqliteConnection,
) -> Result<Vec<UserLocalModel>, UserLocalModelError> {
    let rows = sqlx::query(&format!(
        "SELECT {COLUMNS} FROM user_local_models ORDER BY name"
    ))
    .fetch_all(&mut *conn)
    .await?;
    let mut models = Vec::with_capacity(rows.len());
    for row in &rows {
        models.extend(row_to_model(row)?);
    }
    Ok(models)
}

pub async fn get_conn(
    conn: &mut SqliteConnection,
    name: &LibraryModelName,
) -> Result<Option<UserLocalModel>, UserLocalModelError> {
    let row = sqlx::query(&format!(
        "SELECT {COLUMNS} FROM user_local_models WHERE name = ?"
    ))
    .bind(name.as_str())
    .fetch_optional(&mut *conn)
    .await?;
    match row {
        Some(row) => row_to_model(&row),
        None => Ok(None),
    }
}

/// Record a model whose pull was verified. The first pin of a name stays: the
/// insert does nothing on a name already there, and the stored pin is then
/// compared, so there is no gap between a look and a write.
pub async fn put_after_verified_pull_conn(
    conn: &mut SqliteConnection,
    model: &NewUserModel,
    now: DateTime<Utc>,
) -> Result<Put, UserLocalModelError> {
    let pin = model.pin.strip_prefix("sha256:").unwrap_or(&model.pin);
    let size =
        i64::try_from(model.size_bytes).map_err(|_| UserLocalModelError::Invalid("the size"))?;
    let inserted = sqlx::query(
        "INSERT INTO user_local_models
            (name, pin, size_bytes, licence_sha256, context_length, think_enabled, added_at)
         VALUES (?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT (name) DO NOTHING",
    )
    .bind(model.name.as_str())
    .bind(pin)
    .bind(size)
    .bind(model.licence_sha256.as_deref())
    .bind(model.context_length.map(i64::from))
    .bind(i64::from(model.think_enabled))
    .bind(stamp(now))
    .execute(&mut *conn)
    .await?
    .rows_affected();
    if inserted == 1 {
        return Ok(Put::Added);
    }
    let stored: String = sqlx::query_scalar("SELECT pin FROM user_local_models WHERE name = ?")
        .bind(model.name.as_str())
        .fetch_one(&mut *conn)
        .await?;
    if stored == pin {
        Ok(Put::AlreadyPinned)
    } else {
        log::warn!("user_local_model_store: refused a different pin (decisions.id=1001)");
        Err(UserLocalModelError::PinChanged)
    }
}

/// Forget an added model and its speed. False when the name was not added: a
/// curated model's speed is then left alone. The speed goes first, so a failure
/// between the two leaves the model without a speed and never the reverse.
pub async fn remove_conn(
    conn: &mut SqliteConnection,
    name: &LibraryModelName,
) -> Result<bool, UserLocalModelError> {
    sqlx::query(
        "DELETE FROM model_speed
         WHERE model = ?1 AND EXISTS (SELECT 1 FROM user_local_models WHERE name = ?1)",
    )
    .bind(name.as_str())
    .execute(&mut *conn)
    .await?;
    let removed = sqlx::query("DELETE FROM user_local_models WHERE name = ?")
        .bind(name.as_str())
        .execute(&mut *conn)
        .await?
        .rows_affected();
    Ok(removed > 0)
}

pub async fn speed_get_conn(
    conn: &mut SqliteConnection,
    model: &LibraryModelName,
) -> Result<Option<ModelSpeed>, UserLocalModelError> {
    let row = sqlx::query("SELECT samples_json, updated_at FROM model_speed WHERE model = ?")
        .bind(model.as_str())
        .fetch_optional(&mut *conn)
        .await?;
    row.map(|row| {
        Ok(ModelSpeed {
            samples_json: row.try_get("samples_json")?,
            updated_at: row.try_get("updated_at")?,
        })
    })
    .transpose()
}

/// Replace a model's stored speed. Over 4096 characters is refused by the
/// table.
pub async fn speed_put_conn(
    conn: &mut SqliteConnection,
    model: &LibraryModelName,
    samples_json: &str,
    now: DateTime<Utc>,
) -> Result<(), UserLocalModelError> {
    sqlx::query(
        "INSERT INTO model_speed (model, samples_json, updated_at)
         VALUES (?, ?, ?)
         ON CONFLICT (model) DO UPDATE SET
            samples_json = excluded.samples_json,
            updated_at = excluded.updated_at",
    )
    .bind(model.as_str())
    .bind(samples_json)
    .bind(stamp(now))
    .execute(&mut *conn)
    .await?;
    Ok(())
}

#[cfg(test)]
#[path = "user_local_model_store_tests.rs"]
mod tests;
