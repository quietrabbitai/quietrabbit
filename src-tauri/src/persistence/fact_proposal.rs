// items.id=263 U2: compare a fact with what the Persona has saved, and the one save
// path for a fact the user typed or one Quiet Rabbit found (decisions.id=968
// addendum 4: a proposal fills in the same form as adding by hand, so this serves
// both). General facts only (entity_id IS NULL); a section's facts are items.id=961.
//
// COMPARE. Labels compare by their words (labels::label_key) after the catalogue
// aliases, values with case, spaces and apostrophes evened:
//   same label, same value  -> Same: nothing is offered, nothing written;
//   same label, new value   -> Change: offered with the old value and saved under
//                              the saved label, only on the user's yes to the
//                              change (save answers AskReplace until then): never
//                              a silent overwrite, typed or found;
//   anything else           -> New.
// Only the active rows of the one Persona asked about are read. A stopped fact is
// not active, so saying it again proposes it again (Use again is the other way).
//
// SAVE (decisions.id=1012 point 3 and point 5). The fixed-pattern check judges the
// label and value first:
//   a password, PIN, key, recovery phrase or card security code: NotSaved, nothing
//     written, whoever typed or found it;
//   a card, passport, bank account or ID number TYPED by the user: saved, marked
//     "on this computer only" and recorded, with no question;
//   the same FOUND by Quiet Rabbit: AskFirst until the user says yes; then saved,
//     marked and recorded, with source high_sensitivity_consent;
//   anything else: saved. source user_confirmed (typed) or extract_confirm (found),
//     both shown as "You confirmed this".
// The write is personal_store::save_personal_field, the one writer of a General
// fact (held_fact_store_tests' writer scan): this file writes no row itself.

use thiserror::Error;

use crate::conductor::facts::check::normalise;
use crate::conductor::facts::labels::{self, MAX_LABEL_CHARS};
use crate::persistence::held_fact_store::{judge, Typed};
use crate::persistence::personal_store::{self, PersonalStoreError};

/// entity_facts.source of a found high-risk fact the user said yes to.
pub const SOURCE_HIGH_SENSITIVITY_CONSENT: &str = "high_sensitivity_consent";
/// entity_facts.source of a fact the user typed.
pub const SOURCE_TYPED: &str = "user_confirmed";
/// entity_facts.source of a found fact the user saved.
pub const SOURCE_FOUND: &str = "extract_confirm";

/// The longest value the form takes, in characters.
pub const MAX_VALUE_CHARS: usize = 2_000;

/// What the user's form holds. Holds the user's words: never logged.
#[derive(Clone, PartialEq, Eq)]
pub struct FactForm {
    pub label: String,
    pub value: String,
    /// general, personal, medical or financial; None takes the label's level.
    pub sensitivity: Option<String>,
}

impl std::fmt::Debug for FactForm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FactForm")
            .field("sensitivity", &self.sensitivity)
            .finish_non_exhaustive()
    }
}

/// Who filled in the form.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    /// The user typed it.
    Typed,
    /// Quiet Rabbit proposed it (the fact engine, a chat or a document).
    Found,
}

/// How a fact stands against what is saved.
#[derive(Clone, PartialEq, Eq)]
pub enum Compared {
    New,
    Same {
        fact_id: String,
    },
    /// Holds the old value for the card ("You already have ...").
    Change {
        fact_id: String,
        saved_label: String,
        old_value: String,
    },
}

impl std::fmt::Debug for Compared {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Compared::New => f.write_str("New"),
            Compared::Same { .. } => f.write_str("Same"),
            Compared::Change { .. } => f.write_str("Change"),
        }
    }
}

/// What the user said yes to on the card.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Yes {
    /// Save a high-risk detail Quiet Rabbit found (decisions.id=1012 point 3).
    pub high_risk: bool,
    /// Replace the saved value of the same label.
    pub replace: bool,
}

/// What a save did. Kind ids only, never the value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Saved {
    Saved {
        fact_id: String,
        /// Kept on this computer only: the kind id.
        held: Option<&'static str>,
    },
    /// The same fact is already saved: nothing written.
    Unchanged { fact_id: String },
    /// A high-risk detail Quiet Rabbit found: nothing written until the user's yes.
    AskFirst { kind: &'static str },
    /// The label is saved with another value: nothing written until the user says
    /// to change it (compare gives the old value for the card).
    AskReplace { fact_id: String },
    /// A secret or card security code: never written.
    NotSaved { kind: &'static str },
}

#[derive(Debug, Error)]
pub enum FactProposalError {
    #[error("invalid_form")]
    InvalidForm,
    #[error(transparent)]
    Store(#[from] PersonalStoreError),
}

/// One saved General fact as compare reads it.
struct SavedRow {
    id: String,
    label: String,
    value: String,
}

/// How `label` and `value` stand against `saved` (pure).
fn compare_rows(saved: &[SavedRow], label: &str, value: &str) -> Compared {
    let key = labels::label_key(&labels::canonical(label));
    let value = normalise(value);
    let mut change = None;
    for row in saved {
        if labels::label_key(&labels::canonical(&row.label)) != key {
            continue;
        }
        if normalise(&row.value) == value {
            return Compared::Same {
                fact_id: row.id.clone(),
            };
        }
        change.get_or_insert_with(|| Compared::Change {
            fact_id: row.id.clone(),
            saved_label: row.label.clone(),
            old_value: row.value.clone(),
        });
    }
    change.unwrap_or(Compared::New)
}

async fn saved_rows(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
) -> Result<Vec<SavedRow>, PersonalStoreError> {
    let mut conn = personal_store::open_personal_db(user_id, persona_id, key_hex).await?;
    let rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT id, field_name, CAST(field_value AS TEXT) FROM entity_facts
         WHERE entity_id IS NULL AND valid_until IS NULL
         ORDER BY created_at DESC, id",
    )
    .fetch_all(&mut conn)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(id, label, value)| SavedRow { id, label, value })
        .collect())
}

/// How a fact stands against the General facts of this one Persona.
pub async fn compare(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    label: &str,
    value: &str,
) -> Result<Compared, FactProposalError> {
    let saved = saved_rows(user_id, persona_id, key_hex).await?;
    Ok(compare_rows(&saved, label, value))
}

/// Save the form as a General fact of this Persona, by the rules of the module
/// comment. `yes` is what the user said yes to on the card.
pub async fn save(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    form: &FactForm,
    origin: Origin,
    yes: Yes,
) -> Result<Saved, FactProposalError> {
    let label = labels::canonical(&form.label);
    let value = form.value.trim();
    if label.is_empty()
        || label.chars().count() > MAX_LABEL_CHARS
        || value.is_empty()
        || value.chars().count() > MAX_VALUE_CHARS
    {
        return Err(FactProposalError::InvalidForm);
    }
    let judged = judge(&label, value, false);
    let source = match (judged, origin) {
        (Typed::NotSaved(kind), _) => return Ok(Saved::NotSaved { kind: kind.id() }),
        (Typed::Mark(kind), Origin::Found) if !yes.high_risk => {
            return Ok(Saved::AskFirst { kind: kind.id() })
        }
        (Typed::Mark(_), Origin::Found) => SOURCE_HIGH_SENSITIVITY_CONSENT,
        (_, Origin::Found) => SOURCE_FOUND,
        (_, Origin::Typed) => SOURCE_TYPED,
    };
    let field_name = match compare(user_id, persona_id, key_hex, &label, value).await? {
        Compared::Same { fact_id } => return Ok(Saved::Unchanged { fact_id }),
        Compared::Change { fact_id, .. } if !yes.replace => {
            return Ok(Saved::AskReplace { fact_id })
        }
        Compared::Change { saved_label, .. } => saved_label,
        Compared::New => label,
    };
    let sensitivity = match form.sensitivity.as_deref() {
        Some(level) => level.to_owned(),
        None => crate::conductor::extract::classify_sensitivity(&field_name).to_owned(),
    };
    let abstraction = personal_store::default_abstraction_for(&sensitivity);
    let fact_id = personal_store::save_personal_field(
        user_id,
        persona_id,
        key_hex,
        &field_name,
        value,
        &sensitivity,
        "user",
        "self",
        abstraction,
        abstraction,
        source,
        None,
    )
    .await?;
    let held = match judged {
        Typed::Mark(kind) => Some(kind.id()),
        _ => None,
    };
    Ok(Saved::Saved { fact_id, held })
}

#[cfg(test)]
#[path = "fact_proposal_tests.rs"]
mod tests;
