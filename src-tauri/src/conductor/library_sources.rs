// src-tauri/src/conductor/library_sources.rs
//
// items.id=906 (decisions.id=942 point 3): the Library documents a document chat
// takes as SOURCES. A chat stores their output ids only, plus the highest
// sensitivity of any source EVER chosen there (pass_artifact_store::RecordKind::
// LibrarySources); the text is read from the Library each time it is needed.
//
// WHAT MAY BE A SOURCE, checked at selection and again at every pass
// (resolve_source): an undeleted output of this Persona, not owned by a protected
// Focus (the rule of commands::library::get_output; a protected document and a
// missing one answer the same), with readable text. An ingested document's text is
// outputs.content; its encrypted blob holds the original bytes and is never read here.
//
// Nothing here logs a title or a text.

use serde::{Deserialize, Serialize};
use sqlx::SqliteConnection;

use crate::persistence::output_store;
use crate::persistence::pass_artifact_store::{self, PassArtifactError, RecordKind};

/// Most documents one chat takes as sources (Jason's ruling D1).
pub const MAX_SOURCES: usize = 5;

/// What a chat stores about its sources.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceRecord {
    pub output_ids: Vec<String>,
    /// The highest severity of any source ever chosen in this chat. Never lowered.
    pub severity: u8,
}

/// Severity 1 to 4 of an outputs.sensitivity word. A word this code does not know
/// is treated as the highest.
pub fn severity_of(sensitivity: &str) -> u8 {
    match sensitivity {
        "general" => 1,
        "personal" => 2,
        "medical" => 3,
        _ => 4,
    }
}

fn decode(text: &str) -> Result<SourceRecord, String> {
    serde_json::from_str(text).map_err(|_| "the source record is unreadable".to_owned())
}

/// The chat's record, or None when nothing was ever chosen. An unreadable record is
/// an error: the level it holds must not be read as none.
pub async fn load(
    conn: &mut SqliteConnection,
    context_key: &str,
    focus_id: &str,
) -> Result<Option<SourceRecord>, PassArtifactError> {
    pass_artifact_store::get_record(conn, context_key, focus_id, RecordKind::LibrarySources)
        .await?
        .map(|t| decode(&t).map_err(PassArtifactError::Validation))
        .transpose()
}

/// Replace the chosen ids. `severity` is the highest among them; the stored level
/// only ever rises.
pub async fn store(
    conn: &mut SqliteConnection,
    context_key: &str,
    focus_id: &str,
    output_ids: Vec<String>,
    severity: u8,
) -> Result<(), PassArtifactError> {
    pass_artifact_store::update_record(
        conn,
        context_key,
        focus_id,
        RecordKind::LibrarySources,
        "user_select",
        move |current| {
            let before = current.map(decode).transpose()?.map_or(0, |r| r.severity);
            serde_json::to_string(&SourceRecord {
                output_ids,
                severity: severity.max(before),
            })
            .map_err(|e| e.to_string())
        },
    )
    .await
    .map(|_| ())
}

/// One usable source. No Debug: it holds document text.
pub struct SourceDoc {
    pub title: String,
    pub text: String,
    pub severity: u8,
}

/// Why a document is not a source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// Missing, deleted, another Persona's, or a protected Focus's.
    NotFound,
    /// No readable text (a failed or pending extraction, an empty document).
    NoText,
}

/// Read one document as a source, on fresh reads. The outer error is a store that
/// could not be read; it carries no content.
pub async fn resolve_source(
    pool: &sqlx::SqlitePool,
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    output_id: &str,
) -> Result<Result<SourceDoc, Refusal>, String> {
    let record = output_store::get_output(user_id, persona_id, key_hex, output_id)
        .await
        .map_err(|e| e.to_string())?;
    let Some(record) = record else {
        return Ok(Err(Refusal::NotFound));
    };
    let focus = crate::commands::library::visibility_focus_id(&record).to_owned();
    if crate::commands::library::is_protected(pool, persona_id, &focus).await? {
        return Ok(Err(Refusal::NotFound));
    }
    let severity = severity_of(&record.sensitivity);
    let title = record.original_filename.unwrap_or_else(|| {
        let day: String = record.created_at.chars().take(10).collect();
        format!("{} {day}", record.output_type)
    });
    match record.content {
        Some(text) if !text.trim().is_empty() => Ok(Ok(SourceDoc {
            title,
            text,
            severity,
        })),
        _ => Ok(Err(Refusal::NoText)),
    }
}
