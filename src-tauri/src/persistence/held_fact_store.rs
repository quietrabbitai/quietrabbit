// items.id=973 (decisions.id=1012 points 3 to 5): what happens to a value the user
// typed or confirmed, and the one write that labels it "this computer only".
//
// A high-risk detail is saved, marked and recorded in consent_audit_records, in the
// caller's transaction. A secret or a card security code is not saved, unless the
// user says it is not one (never for a recovery phrase). No error or record holds
// the value.

use serde::{Deserialize, Serialize};
use specta::Type;
use sqlx::SqliteConnection;
use thiserror::Error;

use crate::conductor::privacy::high_risk::{check_fact, held, treatment, Kind, Route, Treatment};
use crate::persistence::consent_audit_store::{self as audit, ConsentAuditError, ConsentEventType};
use crate::persistence::savepoint::rollback_to_and_release;

/// The focus_slug of a record about a fact no Focus owns.
pub(crate) const MY_FACTS_SLUG: &str = "my-facts";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Typed {
    Ordinary,
    /// Saved, marked and recorded.
    Mark(Kind),
    NotSaved(Kind),
    /// The user said it is not one: saved and marked ordinary.
    Released,
}

#[derive(Debug, Error)]
pub(crate) enum HeldFactError {
    #[error("fact_not_found")]
    NotFound,
    #[error("fact_not_releasable")]
    NotReleasable,
    #[error("Database error: {0}")]
    Database(#[from] sqlx::Error),
    #[error(transparent)]
    Audit(#[from] ConsentAuditError),
}

/// Why a shown fact stays on this computer, for a screen. Never the value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct HeldView {
    /// A kind id of restricted_fact_kinds.json, or None when only the mark says so.
    pub kind: Option<String>,
    /// False for a recovery phrase: no "It isn't one".
    pub releasable: bool,
}

pub(crate) fn view(label: &str, value: &str, mark: Option<i64>) -> Option<HeldView> {
    held(label, value, mark).map(|h| HeldView {
        kind: h.kind.map(|k| k.id().to_owned()),
        releasable: h.releasable,
    })
}

pub(crate) fn judge(label: &str, value: &str, not_one: bool) -> Typed {
    let found = check_fact(label, value);
    if found.is_empty() {
        return Typed::Ordinary;
    }
    if not_one && found.kinds().all(|(k, _)| k.may_be_denied()) {
        return Typed::Released;
    }
    let worst = found
        .kinds()
        .map(|(k, _)| k)
        .max_by_key(|&k| treatment(k, Route::Saving));
    match worst {
        Some(k) if treatment(k, Route::Saving) == Treatment::NotSaved => Typed::NotSaved(k),
        Some(k) => Typed::Mark(k),
        None => Typed::Ordinary,
    }
}

/// Apply `judged` to the row just written, in the caller's transaction. NotSaved
/// writes nothing: the caller refuses before it writes a row.
pub(crate) async fn apply_conn(
    conn: &mut SqliteConnection,
    fact_id: &str,
    judged: Typed,
    focus_slug: &str,
) -> Result<(), HeldFactError> {
    match judged {
        Typed::Mark(kind) => {
            sqlx::query("UPDATE entity_facts SET restricted = 1 WHERE id = ?")
                .bind(fact_id)
                .execute(&mut *conn)
                .await?;
            let summary = format!("Saved on this computer only: {}", kind.id());
            audit::append(
                conn,
                &audit::NewConsentEvent {
                    event_type: ConsentEventType::HighSensitivityStorage,
                    focus_slug,
                    run_id: None,
                    text_version: Some(1),
                    consent_reference_id: None,
                    content_summary: &summary,
                    document_type: None,
                },
            )
            .await?;
        }
        Typed::Released => {
            release_conn(conn, fact_id).await?;
        }
        Typed::Ordinary | Typed::NotSaved(_) => {}
    }
    Ok(())
}

/// "It isn't one" and "Allow again" (decisions.id=1012 point 4): end the active row
/// `fact_id` and write the same value again with the mark 0. The old row keeps its
/// mark. Refused for a recovery phrase. Returns the new row's id.
pub(crate) async fn release_conn(
    conn: &mut SqliteConnection,
    fact_id: &str,
) -> Result<String, HeldFactError> {
    let row: Option<(String, String)> = sqlx::query_as(
        "SELECT field_name, CAST(field_value AS TEXT) FROM entity_facts
         WHERE id = ? AND valid_until IS NULL",
    )
    .bind(fact_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((label, value)) = row else {
        return Err(HeldFactError::NotFound);
    };
    if held(&label, &value, Some(0)).is_some_and(|h| !h.releasable) {
        return Err(HeldFactError::NotReleasable);
    }
    let new_id = uuid::Uuid::new_v4().to_string();
    let now = crate::providers::utils::now();
    sqlx::query("SAVEPOINT release_held_fact")
        .execute(&mut *conn)
        .await?;
    let step: Result<(), sqlx::Error> = async {
        sqlx::query("UPDATE entity_facts SET valid_until = ? WHERE id = ?")
            .bind(&now)
            .bind(fact_id)
            .execute(&mut *conn)
            .await?;
        sqlx::query(
            "INSERT INTO entity_facts
             (id, entity_id, field_name, field_value, sensitivity, abstraction_tier2,
              abstraction_tier3, source, valid_from, created_at, extra_metadata,
              source_persona_id, cross_persona_export, origin_persona_id,
              forked_from_instance_id, forked_at, restricted)
             SELECT ?, entity_id, field_name, field_value, sensitivity, abstraction_tier2,
              abstraction_tier3, source, valid_from, ?, extra_metadata,
              source_persona_id, cross_persona_export, origin_persona_id,
              forked_from_instance_id, forked_at, 0
             FROM entity_facts WHERE id = ?",
        )
        .bind(&new_id)
        .bind(&now)
        .bind(fact_id)
        .execute(&mut *conn)
        .await?;
        Ok(())
    }
    .await;
    match step {
        Ok(()) => {
            sqlx::query("RELEASE release_held_fact")
                .execute(&mut *conn)
                .await?;
            Ok(new_id)
        }
        Err(e) => {
            rollback_to_and_release(conn, "release_held_fact").await;
            Err(e.into())
        }
    }
}

#[cfg(test)]
#[path = "held_fact_store_tests.rs"]
mod tests;
