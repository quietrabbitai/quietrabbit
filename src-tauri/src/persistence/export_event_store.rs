// src-tauri/src/persistence/export_event_store.rs
//
// The record of each export file that was made (items.id=966, decisions.id=971,
// 974; keys_007.sql), in the account's encrypted integration_keys.db. The
// account deletion gate (decisions.id=970) reads it to ask whether a recent
// export exists; what "recent" means is the gate's rule, not this module's.
//
// WHAT A RECORD HOLDS: the export id, the time, and for each Persona its id and
// how many sections and facts it gave. No medical or financial count, no name,
// no value, no password. NewExportEvent can only be built from a payload model,
// and takes ids and counts out of it, so nothing else can arrive.
//
// WHEN ONE IS WRITTEN is the caller's rule (items.id=971): only after the file
// was reopened and checked and is in its place.
//
// APPEND-ONLY. There is no function that changes or removes a record, and a
// source scan below pins that. A record stays when its Persona is deleted (it
// says what was exported) and goes with the account.
//
// CONNECTION STYLE: the caller's open integration_keys.db connection
// (persona_registry_store::open). Runtime sqlx::query() only.

use chrono::{DateTime, Datelike, Utc};
use sqlx::{Row, SqliteConnection};
use thiserror::Error;

use crate::moving_day::payload::{narrow_id, Export};
use crate::persistence::savepoint::rollback_to_and_release;

/// A time as the Moving Day tables hold it: UTC, always to the millisecond, so
/// that text order is time order. None when `rfc3339` is not a time, or its UTC
/// year does not fit in four digits.
pub(crate) fn fixed_width_utc(rfc3339: &str) -> Option<String> {
    let utc = DateTime::parse_from_rfc3339(rfc3339)
        .ok()?
        .with_timezone(&Utc);
    if !(0..=9999).contains(&utc.year()) {
        return None;
    }
    Some(utc.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string())
}

/// How much one Persona gave to one export.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PersonaExportCount {
    pub persona_id: String,
    pub section_count: u32,
    /// Every fact, General ones included.
    pub fact_count: u32,
}

/// A record about to be written. Built only by [`NewExportEvent::from_export`].
#[derive(Debug, Clone)]
pub struct NewExportEvent {
    export_id: String,
    exported_at: String,
    personas: Vec<PersonaExportCount>,
}

impl NewExportEvent {
    /// Ids and counts from `export`, and nothing else. `exported_at` is when the
    /// file was completed (RFC 3339); [`record_conn`] checks and normalises it.
    pub fn from_export(export: &Export, exported_at: &str) -> Self {
        let count = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
        Self {
            export_id: export.export_id.clone(),
            exported_at: exported_at.to_owned(),
            personas: export
                .personas
                .iter()
                .map(|p| PersonaExportCount {
                    persona_id: p.id.clone(),
                    section_count: count(p.sections.len()),
                    fact_count: count(
                        p.general.len() + p.sections.iter().map(|s| s.facts.len()).sum::<usize>(),
                    ),
                })
                .collect(),
        }
    }
}

/// A record as stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportEvent {
    pub export_id: String,
    /// Fixed-width UTC.
    pub exported_at: String,
    /// In the order they were recorded.
    pub personas: Vec<PersonaExportCount>,
}

#[derive(Debug, Error)]
pub enum ExportEventError {
    /// Which part is unusable. Never a value.
    #[error("the export record is not usable: {0}")]
    Invalid(&'static str),
    #[error("this export is already recorded")]
    AlreadyRecorded,
    #[error("database error: {0}")]
    Database(#[from] sqlx::Error),
}

/// Write one record: the event and its Personas, all or nothing.
pub async fn record_conn(
    conn: &mut SqliteConnection,
    event: &NewExportEvent,
) -> Result<(), ExportEventError> {
    if !narrow_id(&event.export_id) {
        return Err(ExportEventError::Invalid("the export id"));
    }
    if event.personas.is_empty() {
        return Err(ExportEventError::Invalid("no Persona"));
    }
    if !event.personas.iter().all(|p| narrow_id(&p.persona_id)) {
        return Err(ExportEventError::Invalid("a Persona id"));
    }
    let exported_at =
        fixed_width_utc(&event.exported_at).ok_or(ExportEventError::Invalid("the time"))?;

    sqlx::query("SAVEPOINT record_export_event")
        .execute(&mut *conn)
        .await?;
    let written = write_rows(conn, event, &exported_at).await;
    match written {
        Ok(()) => {
            sqlx::query("RELEASE record_export_event")
                .execute(&mut *conn)
                .await?;
            Ok(())
        }
        Err(e) => {
            rollback_to_and_release(conn, "record_export_event").await;
            Err(e)
        }
    }
}

async fn write_rows(
    conn: &mut SqliteConnection,
    event: &NewExportEvent,
    exported_at: &str,
) -> Result<(), ExportEventError> {
    sqlx::query("INSERT INTO export_events (export_id, exported_at) VALUES (?, ?)")
        .bind(&event.export_id)
        .bind(exported_at)
        .execute(&mut *conn)
        .await
        .map_err(|e| match &e {
            sqlx::Error::Database(db) if db.is_unique_violation() => {
                ExportEventError::AlreadyRecorded
            }
            _ => ExportEventError::Database(e),
        })?;
    for persona in &event.personas {
        sqlx::query(
            "INSERT INTO export_event_personas
             (export_id, persona_id, section_count, fact_count)
             VALUES (?, ?, ?, ?)",
        )
        .bind(&event.export_id)
        .bind(&persona.persona_id)
        .bind(persona.section_count)
        .bind(persona.fact_count)
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

/// Every record, newest first: by time, and where two share a time, the one
/// recorded later first (rowid follows insertion, since nothing is removed).
pub async fn list_conn(conn: &mut SqliteConnection) -> Result<Vec<ExportEvent>, ExportEventError> {
    let rows = sqlx::query(
        "SELECT export_id, exported_at FROM export_events
         ORDER BY exported_at DESC, rowid DESC",
    )
    .fetch_all(&mut *conn)
    .await?;
    let mut events = Vec::with_capacity(rows.len());
    for row in rows {
        let export_id: String = row.try_get("export_id")?;
        let personas = personas_of(conn, &export_id).await?;
        events.push(ExportEvent {
            export_id,
            exported_at: row.try_get("exported_at")?,
            personas,
        });
    }
    Ok(events)
}

/// The newest record, if any, in [`list_conn`]'s order.
pub async fn latest_conn(
    conn: &mut SqliteConnection,
) -> Result<Option<ExportEvent>, ExportEventError> {
    let row = sqlx::query(
        "SELECT export_id, exported_at FROM export_events
         ORDER BY exported_at DESC, rowid DESC LIMIT 1",
    )
    .fetch_optional(&mut *conn)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let export_id: String = row.try_get("export_id")?;
    let personas = personas_of(conn, &export_id).await?;
    Ok(Some(ExportEvent {
        export_id,
        exported_at: row.try_get("exported_at")?,
        personas,
    }))
}

async fn personas_of(
    conn: &mut SqliteConnection,
    export_id: &str,
) -> Result<Vec<PersonaExportCount>, sqlx::Error> {
    sqlx::query(
        "SELECT persona_id, section_count, fact_count FROM export_event_personas
         WHERE export_id = ? ORDER BY rowid",
    )
    .bind(export_id)
    .fetch_all(&mut *conn)
    .await?
    .iter()
    .map(|row| {
        Ok(PersonaExportCount {
            persona_id: row.try_get("persona_id")?,
            section_count: row.try_get("section_count")?,
            fact_count: row.try_get("fact_count")?,
        })
    })
    .collect()
}

#[cfg(test)]
#[path = "export_event_store_tests.rs"]
mod tests;
