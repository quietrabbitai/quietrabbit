//! items.id=908: what the check of a draft says in the chat.
//!
//! After a Writing Assistant draft is saved, its facts are compared with the
//! user's own words (conductor::fact_check) and, when there is something to ask,
//! one message is added under the draft. Every word of that message comes from
//! this module, never from a model.
//!
//! What counts as given: the user's own messages of the whole chat, the notes the
//! user was shown, the Library sources chosen for the chat, and values the user
//! already said are right. A reply of the assistant, the previous draft with it,
//! never counts.
//!
//! No draft or message text is logged here.

use serde::{Deserialize, Serialize};
use sqlx::SqliteConnection;

use crate::conductor::fact_check::{self, FactKind, Unspoken};
use crate::persistence::message_store::{self, MessageRecord, MessageStoreError};

/// Above this many details the user is offered one rewrite instead of a list.
pub const MOST_ASKED: usize = 5;
/// The missing facts named in the one short line.
const MOST_MISSING: usize = 4;

pub const HEADER: &str = "Please check these before you use the draft:";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemState {
    Open,
    /// The user said it is right. It is not asked about again in this chat.
    Kept,
    /// The draft was changed for it.
    Changed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckState {
    Open,
    Answered,
    /// A newer draft has its own check.
    Superseded,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckItem {
    pub kind: FactKind,
    /// As the draft writes it.
    pub said: String,
    /// The one value the user wrote that it stands against, if there is one.
    pub yours: Option<String>,
    pub state: ItemState,
    /// What went into the draft for it, when the user chose or gave a value.
    #[serde(default)]
    pub to: Option<String>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckRecord {
    /// The saved draft the message is about.
    pub output_id: String,
    pub items: Vec<CheckItem>,
    /// Facts the user gave that the draft does not hold.
    pub missing: Vec<String>,
    pub state: CheckState,
    /// Whether the user had been shown the notes, so that a check of a later
    /// version counts them the same way.
    #[serde(default)]
    pub notes_shown: bool,
    /// items.id=1105: what else this draft was read for, so that a check of a
    /// later version reads for the same.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unspoken: Option<Unspoken>,
}

impl CheckRecord {
    /// More details than are asked one by one.
    pub fn offers_rewrite(&self) -> bool {
        self.items.len() > MOST_ASKED
    }
}

/// The words a draft may take its facts from.
#[derive(Default)]
pub struct Given<'a> {
    /// The user's messages: what `missing` is measured against.
    pub user: Vec<&'a str>,
    /// Notes the user was shown, and chosen Library sources.
    pub other: Vec<&'a str>,
}

/// The user's own messages of a chat: never a reply, an error row or a message of
/// ours.
pub fn user_words(history: &[MessageRecord]) -> Vec<&str> {
    history
        .iter()
        .filter(|m| {
            m.sender == "user"
                && !m.is_error
                && m.kind == message_store::KIND_TEXT
                && !m.content.is_empty()
        })
        .map(|m| m.content.as_str())
        .collect()
}

/// The values the user already said are right, or gave, in this chat.
pub fn kept_values(history: &[MessageRecord]) -> Vec<String> {
    history
        .iter()
        .filter_map(record_of)
        .flat_map(|r| r.items)
        .filter_map(|i| match i.state {
            ItemState::Kept => Some(i.said),
            ItemState::Changed => i.to,
            ItemState::Open => None,
        })
        .collect()
}

/// The record of a check message, None for any other row.
pub fn record_of(m: &MessageRecord) -> Option<CheckRecord> {
    if m.kind != message_store::KIND_FACT_CHECK {
        return None;
    }
    serde_json::from_str(m.check_json.as_deref()?).ok()
}

/// The check of one draft, or None when there is nothing to say.
pub fn examine(
    output_id: &str,
    draft: &str,
    given: &Given<'_>,
    kept: &[String],
) -> Option<CheckRecord> {
    examine_also(output_id, draft, given, kept, None)
}

/// examine(), and for a writing profile's draft the days and promises the user
/// did not give (items.id=1105).
pub fn examine_also(
    output_id: &str,
    draft: &str,
    given: &Given<'_>,
    kept: &[String],
    unspoken: Option<Unspoken>,
) -> Option<CheckRecord> {
    let allowed: Vec<&str> = given
        .user
        .iter()
        .chain(&given.other)
        .copied()
        .chain(kept.iter().map(String::as_str))
        .collect();
    let mut items: Vec<CheckItem> = Vec::new();
    let mut found = fact_check::check(draft, &allowed);
    if let Some(scope) = unspoken {
        found.extend(fact_check::unspoken(draft, &allowed, scope));
    }
    for f in found {
        let said_before = |v: &String| v.eq_ignore_ascii_case(&f.said);
        if kept.iter().any(said_before) || items.iter().any(|i| i.said == f.said) {
            continue;
        }
        items.push(CheckItem {
            kind: f.kind,
            said: f.said,
            yours: f.yours,
            state: ItemState::Open,
            to: None,
        });
    }
    let missing = fact_check::missing(draft, &given.user);
    if items.is_empty() && missing.is_empty() {
        return None;
    }
    let state = if items.is_empty() {
        CheckState::Answered
    } else {
        CheckState::Open
    };
    Some(CheckRecord {
        output_id: output_id.to_owned(),
        items,
        missing,
        state,
        notes_shown: false,
        unspoken,
    })
}

/// "a", "a and b", "a, b and c".
pub fn list(parts: &[String]) -> String {
    match parts {
        [] => String::new(),
        [one] => one.clone(),
        [head @ .., last] => format!("{} and {last}", head.join(", ")),
    }
}

/// The sentence about one detail.
pub fn question(item: &CheckItem) -> String {
    match item.kind {
        FactKind::When => {
            return format!(
                "This draft says \u{201c}{}\u{201d}, and you did not name a day.",
                item.said
            )
        }
        FactKind::Promise => {
            return format!(
                "This draft makes a promise you did not mention: \u{201c}{}\u{201d}",
                item.said
            )
        }
        _ => {}
    }
    match &item.yours {
        Some(yours) => format!(
            "The draft says {}. You wrote {yours}. Which is right?",
            item.said
        ),
        None => format!("The draft says {}. You didn't give me that.", item.said),
    }
}

/// The text of a check message.
pub fn message_text(record: &CheckRecord) -> String {
    let mut parts: Vec<String> = Vec::new();
    if record.offers_rewrite() {
        parts.push(format!(
            "{} details in this draft don't match what you told me. Shall I write it again from your facts?",
            record.items.len()
        ));
    } else if !record.items.is_empty() {
        parts.push(HEADER.to_owned());
        parts.extend(record.items.iter().map(question));
    }
    if !record.missing.is_empty() {
        let mut named: Vec<String> = record.missing.iter().take(MOST_MISSING).cloned().collect();
        let more = record.missing.len() - named.len();
        if more > 0 {
            named.push(format!("{more} more"));
        }
        parts.push(format!(
            "You also told me {}. That isn't in the draft.",
            list(&named)
        ));
    }
    parts.join("\n")
}

/// Marks every open check of this chat as overtaken by a newer draft.
pub async fn supersede_open(
    conn: &mut SqliteConnection,
    history: &[MessageRecord],
) -> Result<(), MessageStoreError> {
    for m in history {
        let Some(mut record) = record_of(m) else {
            continue;
        };
        if record.state != CheckState::Open {
            continue;
        }
        record.state = CheckState::Superseded;
        save_record(conn, &m.id, &record).await?;
    }
    Ok(())
}

pub async fn save_record(
    conn: &mut SqliteConnection,
    message_id: &str,
    record: &CheckRecord,
) -> Result<(), MessageStoreError> {
    message_store::set_check_json(conn, message_id, &to_json(record)?).await
}

fn to_json(record: &CheckRecord) -> Result<String, MessageStoreError> {
    serde_json::to_string(record).map_err(|e| MessageStoreError::Validation(e.to_string()))
}

/// Who and where a check message is written.
pub struct ChatRef<'a> {
    pub user_id: &'a str,
    pub persona_id: &'a str,
    pub key_hex: &'a str,
    pub context_key: &'a str,
}

/// Runs the check of a saved draft and adds its message to the chat. `shown_notes`
/// is the notes only when the user was shown them.
pub async fn post(
    chat: &ChatRef<'_>,
    output_id: &str,
    draft: &str,
    shown_notes: Option<&str>,
    sources: &[&str],
    unspoken: Option<Unspoken>,
) -> Result<Option<CheckRecord>, MessageStoreError> {
    let history = message_store::list_messages(
        chat.user_id,
        chat.persona_id,
        chat.key_hex,
        chat.context_key,
    )
    .await?;
    let given = Given {
        user: user_words(&history),
        other: shown_notes
            .into_iter()
            .chain(sources.iter().copied())
            .collect(),
    };
    // No words of the user's in this chat: there is nothing to compare with.
    if given.user.is_empty() {
        return Ok(None);
    }
    let mut record = examine_also(output_id, draft, &given, &kept_values(&history), unspoken);
    if let Some(record) = &mut record {
        record.notes_shown = shown_notes.is_some();
    }
    let mut conn =
        message_store::open_messages_db(chat.user_id, chat.persona_id, chat.key_hex).await?;
    supersede_open(&mut conn, &history).await?;
    if let Some(record) = &record {
        message_store::save_check_message(
            &mut conn,
            chat.context_key,
            &message_text(record),
            &to_json(record)?,
        )
        .await?;
    }
    Ok(record)
}

#[cfg(test)]
#[path = "fact_check_chat_tests.rs"]
mod tests;
