// items.id=263 U4 (decisions.id=1014 addendum 2026-12-26): the waiting list of facts
// noticed in a chat (outputs_024.sql, one per Persona in its encrypted outputs.db).
// items.id=1099 writes it after a reply; items.id=165 shows it ('N facts to review'
// counts the last 30 days); My Facts lists the older ones. Nothing is saved from it
// without the user's yes: accepting goes through U2's save path.
//
//   * A fact already saved with the same value is not listed (fact_proposal::compare).
//   * One suggestion per label: a newer different value replaces the older one; the
//     same value again moves to the message where it was last said.
//   * A dismissed fact is not suggested again: its fingerprint is kept (a hash of the
//     label's words and the evened value), never the value.
//   * A card, passport, bank account or ID number is listed as its kind and its
//     message only, under a label code writes from the kind (the model's label
//     could hold the number); a number of the fixed patterns anywhere in a
//     proposal's label or value makes it such a row. On Add, the fixed-pattern check finds it in that message again
//     and fills in the form, which the user saves (point (f)). A dismissed one is
//     keyed by its kind and message.
//   * A password, key or recovery phrase never reaches the list: the engine never
//     offers one, and add refuses it again here.
//   * Nothing leaves because of its age. A row leaves when it is saved, dismissed,
//     or its chat is archived (clear_chat_in_tx, called by chat_clear.rs), and the
//     Persona's database goes with the Persona. A key change re-encrypts the file.
// Logs hold counts only.

use sha2::{Digest, Sha256};
use sqlx::SqliteConnection;
use thiserror::Error;

use crate::conductor::facts::check::normalise;
use crate::conductor::facts::labels::{canonical, label_key};
use crate::conductor::facts::ProposedFact;
use crate::conductor::privacy::high_risk;
use crate::persistence::fact_proposal::{
    self, Compared, FactForm, FactProposalError, Origin, Saved, Yes,
};
use crate::persistence::held_fact_store::{judge, Typed};
use crate::persistence::output_store::{open_outputs_db, OutputStoreError};

/// Suggestions noticed in this many days count on the Active Board card.
pub const RECENT_DAYS: i64 = 30;

const SOURCE_CHAT: &str = "chat";

#[derive(Debug, Error)]
pub enum FactSuggestionError {
    #[error("suggestion_not_found")]
    NotFound,
    #[error(transparent)]
    Outputs(#[from] OutputStoreError),
    #[error(transparent)]
    Proposal(#[from] FactProposalError),
    #[error("Database error: {0}")]
    Database(#[from] sqlx::Error),
}

/// One waiting suggestion. Holds the user's words: never logged.
#[derive(Clone, PartialEq, Eq)]
pub struct Suggestion {
    pub id: i64,
    pub chat_id: String,
    pub message_id: Option<String>,
    pub label: String,
    /// None for a high-risk detail: only its kind is kept.
    pub value: Option<String>,
    pub held_kind: Option<String>,
    pub sensitivity: String,
    pub noticed_at: String,
    /// Noticed in the last RECENT_DAYS days.
    pub recent: bool,
}

impl std::fmt::Debug for Suggestion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Suggestion")
            .field("id", &self.id)
            .field("held_kind", &self.held_kind)
            .field("recent", &self.recent)
            .finish_non_exhaustive()
    }
}

/// What one notice did. Numbers only.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Noticed {
    pub added: u32,
    pub replaced: u32,
    /// Already saved, already listed, dismissed before, or never kept.
    pub skipped: u32,
}

/// The form a suggestion opens, or why it cannot be filled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fill {
    Form(FactForm),
    /// The high-risk detail is not in its message any more (the message is gone or
    /// changed, or holds more than one of that kind): the user types it.
    HeldNotFound,
}

fn fingerprint(label_key: &str, value: &str) -> String {
    hex(&Sha256::digest(format!(
        "fact\0{label_key}\0{}",
        normalise(value)
    )))
}

fn held_fingerprint(kind: &str, message_id: &str) -> String {
    hex(&Sha256::digest(format!("held\0{kind}\0{message_id}")))
}

/// The key two labels share: the catalogue name where one fits, its words evened.
fn key_of(label: &str) -> String {
    label_key(&canonical(label))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn cutoff(now: chrono::DateTime<chrono::Utc>) -> String {
    (now - chrono::Duration::days(RECENT_DAYS)).to_rfc3339()
}

async fn dismissed(conn: &mut SqliteConnection, fingerprint: &str) -> Result<bool, sqlx::Error> {
    let n: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM fact_suggestion_dismissals WHERE fingerprint = ?")
            .bind(fingerprint)
            .fetch_one(&mut *conn)
            .await?;
    Ok(n > 0)
}

/// The label a held row carries: written by code from its kind, never the
/// model's words, which could hold the number itself.
fn held_label(kind: high_risk::Kind) -> &'static str {
    use high_risk::Kind as K;
    match kind {
        K::CardNumber => "card number",
        K::BankAccount => "bank account number",
        K::Iban => "IBAN",
        K::Passport => "passport number",
        K::DriversLicence => "driving licence number",
        K::NationalId => "national ID number",
        K::NationalIdentityNumber => "national identity number",
        K::VisaNumber => "visa number",
        other => other.id(),
    }
}

/// What add did with one fact.
enum Put {
    New,
    Replaced,
    Skipped,
}

/// Put one checked fact in the list, in the caller's transaction.
async fn add_in_tx(
    conn: &mut SqliteConnection,
    chat_id: &str,
    message_id: &str,
    fact: &ProposedFact,
    now: &str,
) -> Result<Put, sqlx::Error> {
    // Code decides again here, whatever the caller says: a secret is never listed,
    // and a number of the fixed patterns anywhere in the label or value makes the
    // row a held one, which keeps no word the model wrote.
    let in_text: Vec<high_risk::Kind> = high_risk::locate(&fact.label)
        .into_iter()
        .chain(high_risk::locate(&fact.value))
        .map(|h| h.kind)
        .collect();
    if in_text
        .iter()
        .any(|k| k.class() != high_risk::Class::HighRisk)
    {
        return Ok(Put::Skipped);
    }
    let held = match judge(&fact.label, &fact.value, false) {
        Typed::NotSaved(_) => return Ok(Put::Skipped),
        Typed::Mark(kind) => Some(kind),
        _ => fact.held.or(in_text.first().copied()),
    };
    if let Some(kind) = held {
        if dismissed(conn, &held_fingerprint(kind.id(), message_id)).await? {
            return Ok(Put::Skipped);
        }
        let label = held_label(kind);
        let done = sqlx::query(
            "INSERT OR IGNORE INTO fact_suggestions
             (source_kind, source_id, message_id, label, label_key, value, held_kind,
              sensitivity, noticed_at)
             VALUES (?, ?, ?, ?, ?, NULL, ?, ?, ?)",
        )
        .bind(SOURCE_CHAT)
        .bind(chat_id)
        .bind(message_id)
        .bind(label)
        .bind(key_of(label))
        .bind(kind.id())
        .bind(fact.sensitivity)
        .bind(now)
        .execute(&mut *conn)
        .await?;
        return Ok(if done.rows_affected() == 1 {
            Put::New
        } else {
            Put::Skipped
        });
    }
    let key = key_of(&fact.label);
    if dismissed(conn, &fingerprint(&key, &fact.value)).await? {
        return Ok(Put::Skipped);
    }
    let listed: Option<(i64, String)> = sqlx::query_as(
        "SELECT id, value FROM fact_suggestions WHERE label_key = ? AND held_kind IS NULL",
    )
    .bind(&key)
    .fetch_optional(&mut *conn)
    .await?;
    match listed {
        Some((id, value)) if normalise(&value) == normalise(&fact.value) => {
            // The same fact again: it now stands where it was last said.
            sqlx::query(
                "UPDATE fact_suggestions SET source_id = ?, message_id = ?, noticed_at = ?
                 WHERE id = ?",
            )
            .bind(chat_id)
            .bind(message_id)
            .bind(now)
            .bind(id)
            .execute(&mut *conn)
            .await?;
            Ok(Put::Skipped)
        }
        listed => {
            if let Some((id, _)) = listed {
                sqlx::query("DELETE FROM fact_suggestions WHERE id = ?")
                    .bind(id)
                    .execute(&mut *conn)
                    .await?;
            }
            sqlx::query(
                "INSERT INTO fact_suggestions
                 (source_kind, source_id, message_id, label, label_key, value, held_kind,
                  sensitivity, noticed_at)
                 VALUES (?, ?, ?, ?, ?, ?, NULL, ?, ?)",
            )
            .bind(SOURCE_CHAT)
            .bind(chat_id)
            .bind(message_id)
            .bind(&fact.label)
            .bind(&key)
            .bind(&fact.value)
            .bind(fact.sensitivity)
            .bind(now)
            .execute(&mut *conn)
            .await?;
            Ok(if listed.is_some() {
                Put::Replaced
            } else {
                Put::New
            })
        }
    }
}

/// List the facts the engine proposed from `message_id` of chat `chat_id`, leaving
/// out what this Persona has already saved with the same value.
pub async fn notice(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    chat_id: &str,
    message_id: &str,
    facts: &[ProposedFact],
) -> Result<Noticed, FactSuggestionError> {
    let mut kept = Vec::with_capacity(facts.len());
    let mut out = Noticed::default();
    for fact in facts {
        let compared =
            fact_proposal::compare(user_id, persona_id, key_hex, &fact.label, &fact.value).await?;
        if matches!(compared, Compared::Same { .. }) {
            out.skipped += 1;
        } else {
            kept.push(fact);
        }
    }
    if kept.is_empty() {
        return Ok(out);
    }
    crate::persistence::session_store::validate_context_key(chat_id)
        .map_err(|e| OutputStoreError::Validation(e.to_string()))?;
    let mut conn = open_outputs_db(user_id, persona_id, key_hex).await?;
    crate::persistence::session_store::begin_write(&mut conn).await?;
    let now = crate::providers::utils::now();
    let result: Result<Noticed, OutputStoreError> = async {
        for fact in kept {
            match add_in_tx(&mut conn, chat_id, message_id, fact, &now).await? {
                Put::New => out.added += 1,
                Put::Replaced => out.replaced += 1,
                Put::Skipped => out.skipped += 1,
            }
        }
        Ok(out)
    }
    .await;
    let out = crate::persistence::session_store::finish_write(&mut conn, result).await?;
    log::info!(
        "fact suggestions: {} added, {} replaced, {} skipped",
        out.added,
        out.replaced,
        out.skipped
    );
    Ok(out)
}

fn row_to_suggestion(r: &sqlx::sqlite::SqliteRow, cutoff: &str) -> Result<Suggestion, sqlx::Error> {
    use sqlx::Row;
    let noticed_at: String = r.try_get("noticed_at")?;
    Ok(Suggestion {
        id: r.try_get("id")?,
        chat_id: r.try_get("source_id")?,
        message_id: r.try_get("message_id")?,
        label: r.try_get("label")?,
        value: r.try_get("value")?,
        held_kind: r.try_get("held_kind")?,
        sensitivity: r.try_get("sensitivity")?,
        recent: noticed_at.as_str() >= cutoff,
        noticed_at,
    })
}

/// Every waiting suggestion, newest first.
pub async fn list(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<Vec<Suggestion>, FactSuggestionError> {
    let mut conn = open_outputs_db(user_id, persona_id, key_hex).await?;
    let rows = sqlx::query(
        "SELECT id, source_id, message_id, label, value, held_kind, sensitivity, noticed_at
         FROM fact_suggestions ORDER BY noticed_at DESC, id DESC",
    )
    .fetch_all(&mut conn)
    .await?;
    let cutoff = cutoff(now);
    Ok(rows
        .iter()
        .map(|r| row_to_suggestion(r, &cutoff))
        .collect::<Result<_, _>>()?)
}

/// How many suggestions were noticed in the last RECENT_DAYS days: the card's count.
pub async fn count_recent(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<u32, FactSuggestionError> {
    let mut conn = open_outputs_db(user_id, persona_id, key_hex).await?;
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM fact_suggestions WHERE noticed_at >= ?")
        .bind(cutoff(now))
        .fetch_one(&mut conn)
        .await?;
    Ok(n as u32)
}

async fn one(conn: &mut SqliteConnection, id: i64) -> Result<Suggestion, FactSuggestionError> {
    let row = sqlx::query(
        "SELECT id, source_id, message_id, label, value, held_kind, sensitivity, noticed_at
         FROM fact_suggestions WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or(FactSuggestionError::NotFound)?;
    Ok(row_to_suggestion(&row, "")?)
}

/// Remove `id` and keep its fingerprint, in the caller's transaction.
async fn dismiss_in_tx(conn: &mut SqliteConnection, s: &Suggestion) -> Result<(), sqlx::Error> {
    let print = match (&s.held_kind, &s.value, &s.message_id) {
        (Some(kind), _, Some(message)) => held_fingerprint(kind, message),
        (_, Some(value), _) => fingerprint(&key_of(&s.label), value),
        _ => return Ok(()),
    };
    sqlx::query(
        "INSERT OR IGNORE INTO fact_suggestion_dismissals (fingerprint, dismissed_at)
         VALUES (?, ?)",
    )
    .bind(print)
    .bind(crate::providers::utils::now())
    .execute(&mut *conn)
    .await?;
    sqlx::query("DELETE FROM fact_suggestions WHERE id = ?")
        .bind(s.id)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// The user dismissed one suggestion: it leaves and is not suggested again.
pub async fn dismiss(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    id: i64,
) -> Result<(), FactSuggestionError> {
    let mut conn = open_outputs_db(user_id, persona_id, key_hex).await?;
    let s = one(&mut conn, id).await?;
    crate::persistence::session_store::begin_write(&mut conn).await?;
    let result = dismiss_in_tx(&mut conn, &s).await;
    Ok(crate::persistence::session_store::finish_write(&mut conn, result).await?)
}

/// The user dismissed every older suggestion at once (point (d)). Returns how many.
pub async fn dismiss_older(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<u32, FactSuggestionError> {
    let older: Vec<Suggestion> = list(user_id, persona_id, key_hex, now)
        .await?
        .into_iter()
        .filter(|s| !s.recent)
        .collect();
    let mut conn = open_outputs_db(user_id, persona_id, key_hex).await?;
    crate::persistence::session_store::begin_write(&mut conn).await?;
    let result: Result<u32, OutputStoreError> = async {
        for s in &older {
            dismiss_in_tx(&mut conn, s).await?;
        }
        Ok(older.len() as u32)
    }
    .await;
    Ok(crate::persistence::session_store::finish_write(&mut conn, result).await?)
}

/// The form suggestion `id` opens: its label and value, or for a high-risk detail
/// the number found again in its message by the fixed patterns (point (f)).
pub async fn fill(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    id: i64,
) -> Result<Fill, FactSuggestionError> {
    let s = {
        let mut conn = open_outputs_db(user_id, persona_id, key_hex).await?;
        one(&mut conn, id).await?
    };
    let form = |value: String| FactForm {
        label: s.label.clone(),
        value,
        sensitivity: Some(s.sensitivity.clone()),
    };
    if let Some(value) = &s.value {
        return Ok(Fill::Form(form(value.clone())));
    }
    let (Some(kind), Some(message_id)) = (&s.held_kind, &s.message_id) else {
        return Ok(Fill::HeldNotFound);
    };
    let message =
        crate::persistence::message_store::get_message(user_id, persona_id, key_hex, message_id)
            .await
            .ok()
            .flatten()
            .filter(|m| m.sender == "user" && m.context_key == s.chat_id);
    let Some(message) = message else {
        return Ok(Fill::HeldNotFound);
    };
    let found: Vec<String> = high_risk::locate(&message.content)
        .into_iter()
        .filter(|h| h.kind.id() == kind)
        .map(|h| message.content[h.start..h.end].to_owned())
        .collect();
    match found.as_slice() {
        [one] => Ok(Fill::Form(form(one.clone()))),
        _ => Ok(Fill::HeldNotFound),
    }
}

/// The user saved suggestion `id` with `form` (as they edited it) through U2's save
/// path, as a fact Quiet Rabbit found, with what they said yes to on the card. The
/// suggestion leaves the list once the fact is saved, or is already saved; it stays
/// while the save asks first (a high-risk detail, a change) or refuses.
pub async fn accept(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    id: i64,
    form: &FactForm,
    yes: Yes,
) -> Result<Saved, FactSuggestionError> {
    {
        let mut conn = open_outputs_db(user_id, persona_id, key_hex).await?;
        one(&mut conn, id).await?;
    }
    let saved = fact_proposal::save(user_id, persona_id, key_hex, form, Origin::Found, yes).await?;
    if matches!(saved, Saved::Saved { .. } | Saved::Unchanged { .. }) {
        let mut conn = open_outputs_db(user_id, persona_id, key_hex).await?;
        sqlx::query("DELETE FROM fact_suggestions WHERE id = ?")
            .bind(id)
            .execute(&mut conn)
            .await?;
    }
    Ok(saved)
}

/// The chat `context_key` was archived: its suggestions go (chat_clear.rs, in its
/// transaction). Dismissal fingerprints stay: they hold no value.
pub async fn clear_chat_in_tx(
    conn: &mut SqliteConnection,
    context_key: &str,
) -> Result<u64, sqlx::Error> {
    Ok(
        sqlx::query("DELETE FROM fact_suggestions WHERE source_kind = ? AND source_id = ?")
            .bind(SOURCE_CHAT)
            .bind(context_key)
            .execute(&mut *conn)
            .await?
            .rows_affected(),
    )
}

#[cfg(test)]
#[path = "fact_suggestion_store_tests.rs"]
mod tests;
