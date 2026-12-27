//! items.id=908: carries out answers to a draft check against the stores.
//!
//! A changed draft is a NEW saved document that supersedes the old one, and a new
//! message in the chat; the old draft stays where it was. The new version is
//! checked again.
//!
//! No draft, message or value is logged here.

use std::future::Future;

use serde::{Deserialize, Serialize};
use sqlx::{Row, SqliteConnection};

use crate::conductor::fact_check_answer::{
    accept_rewrite, plan, rewrite_prompt, CheckAnswer, Plan,
};
use crate::conductor::fact_check_chat::{self, record_of, ChatRef, CheckRecord, CheckState};
use crate::persistence::message_store::{self, MessageRecord};
use crate::persistence::pass_artifact_store::{self, ArtifactKind, ArtifactWrite};

const FOCUS_ID: &str = "writing-assistant";

/// A new version of a draft, noted on its chat message.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VersionNote {
    pub output_id: String,
    /// 2 for the first change of a draft.
    pub version: u32,
    /// "13 March → 3 March", "removed $45".
    pub changed: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Applied {
    /// Carried out. `new_version` when the draft changed.
    Done { new_version: bool },
    /// The draft of this check is no longer the newest one.
    Stale,
}

#[derive(Debug, thiserror::Error)]
pub enum ApplyError {
    /// The message is not an open check of this chat.
    #[error("no_open_check")]
    NoOpenCheck,
    /// The answers ask for nothing that can be done.
    #[error("nothing_to_change")]
    NothingToChange,
    #[error("store: {0}")]
    Store(String),
    /// A write failed and what had been written could not be taken back.
    #[error("left_behind")]
    LeftBehind,
}

fn store<E: std::fmt::Display>(e: E) -> ApplyError {
    ApplyError::Store(e.to_string())
}

/// What a saved draft carries over to its next version.
struct Draft {
    output_id: String,
    focus_run_id: String,
    output_type: String,
    sensitivity: String,
    content: String,
    /// The local model that wrote it, if one did.
    local_model: Option<String>,
}

async fn draft_row(
    conn: &mut SqliteConnection,
    column: &str,
    value: &str,
) -> Result<Option<Draft>, ApplyError> {
    // `column` is one of the two literals below, never input.
    let row = sqlx::query(&format!(
        "SELECT id, focus_run_id, output_type, sensitivity, content,
                json_extract(extra_metadata, '$.producing_model_id') AS model_id,
                json_extract(extra_metadata, '$.producing_provider_id') AS provider_id
         FROM outputs WHERE {column} = ? AND deleted_at IS NULL
         ORDER BY created_at DESC, rowid DESC LIMIT 1"
    ))
    .bind(value)
    .fetch_optional(&mut *conn)
    .await
    .map_err(store)?;
    let Some(r) = row else { return Ok(None) };
    let provider: Option<String> = r.try_get("provider_id").map_err(store)?;
    let model: Option<String> = r.try_get("model_id").map_err(store)?;
    Ok(Some(Draft {
        output_id: r.try_get("id").map_err(store)?,
        focus_run_id: r.try_get("focus_run_id").map_err(store)?,
        output_type: r.try_get("output_type").map_err(store)?,
        sensitivity: r.try_get("sensitivity").map_err(store)?,
        content: r
            .try_get::<Option<String>, _>("content")
            .map_err(store)?
            .unwrap_or_default(),
        local_model: model.filter(|_| provider.is_none()),
    }))
}

fn version_of(history: &[MessageRecord], output_id: &str) -> u32 {
    history
        .iter()
        .filter(|m| m.kind == message_store::KIND_TEXT)
        .filter_map(|m| serde_json::from_str::<VersionNote>(m.check_json.as_deref()?).ok())
        .find(|n| n.output_id == output_id)
        .map_or(1, |n| n.version)
}

/// Answers one check message. `rewrite` rewords one sentence with a local model,
/// named by the first argument; None deletes the sentence.
pub async fn answer<R, Fut>(
    chat: &ChatRef<'_>,
    pool: &sqlx::SqlitePool,
    message_id: &str,
    answers: &[CheckAnswer],
    onto_newest: bool,
    rewrite: R,
) -> Result<Applied, ApplyError>
where
    R: Fn(String, String) -> Fut,
    Fut: Future<Output = Option<String>>,
{
    let history = message_store::list_messages(
        chat.user_id,
        chat.persona_id,
        chat.key_hex,
        chat.context_key,
    )
    .await
    .map_err(store)?;
    let mut record: CheckRecord = history
        .iter()
        .find(|m| m.id == message_id)
        .and_then(record_of)
        .ok_or(ApplyError::NoOpenCheck)?;
    if record.state == CheckState::Answered {
        return Err(ApplyError::NoOpenCheck);
    }

    let mut outputs = crate::persistence::output_store::open_outputs_db(
        chat.user_id,
        chat.persona_id,
        chat.key_hex,
    )
    .await
    .map_err(store)?;
    // A check of a superseded document is late, whatever its own record says.
    let superseded: Option<String> =
        sqlx::query_scalar("SELECT superseded_by FROM outputs WHERE id = ?")
            .bind(&record.output_id)
            .fetch_optional(&mut outputs)
            .await
            .map_err(store)?
            .flatten();
    let stale = record.state == CheckState::Superseded || superseded.is_some();
    if stale && !onto_newest {
        return Ok(Applied::Stale);
    }
    let artifact = pass_artifact_store::get_artifact(
        &mut outputs,
        chat.context_key,
        FOCUS_ID,
        ArtifactKind::WorkingDraft,
    )
    .await
    .map_err(store)?;
    // The newest draft of the chat is the one its working draft came from. A chat
    // that stores none (a one-time chat) has only the checked draft.
    let draft = match (&artifact, stale) {
        (Some(a), true) => draft_row(&mut outputs, "focus_run_id", &a.written_by_run).await?,
        _ => draft_row(&mut outputs, "id", &record.output_id).await?,
    }
    .ok_or(ApplyError::NoOpenCheck)?;

    let steps: Plan = plan(&draft.content, &record, answers);
    if steps.answered() == 0 {
        return Err(ApplyError::NothingToChange);
    }
    let mut rewrites: Vec<Option<String>> = Vec::new();
    for (i, removal) in steps.removals.iter().enumerate() {
        let sentence = steps.sentence_to_reword(&draft.content, i);
        // items.id=1105: a sentence that is itself what has to go is deleted.
        let whole = removal.said.iter().any(|s| s == removal.sentence.trim());
        let reworded = match draft.local_model.as_ref().filter(|_| !whole) {
            Some(model) => rewrite(model.clone(), rewrite_prompt(&sentence, &removal.said)).await,
            None => None,
        };
        rewrites.push(
            reworded
                .map(|r| r.trim().to_owned())
                .filter(|r| accept_rewrite(&sentence, r, &removal.said)),
        );
    }
    let content = steps.apply(&draft.content, &rewrites);
    let changed = content != draft.content;

    let mut messages = message_store::open_messages_db(chat.user_id, chat.persona_id, chat.key_hex)
        .await
        .map_err(store)?;
    let new_output = if changed {
        // A long document holds the section the message showed; anything else
        // holds the draft itself.
        let whole = artifact.as_ref().map(|a| {
            if a.content.contains(&draft.content) {
                a.content.replacen(&draft.content, &content, 1)
            } else {
                plan(&a.content, &record, answers).apply(&a.content, &[])
            }
        });
        // Everything that can be refused is checked before the first write.
        if content.trim().is_empty() {
            return Err(ApplyError::Store("the new version is empty".to_owned()));
        }
        if let Some(whole) = &whole {
            pass_artifact_store::validate_content(whole).map_err(ApplyError::Store)?;
        }
        let mut change = Change {
            chat,
            previous: &draft,
            id: uuid::Uuid::new_v4().to_string(),
            replaced: None,
        };
        // The stores are three writes in two databases. A failure takes back
        // what was written, so that "as it was" stays true.
        if let (Some(a), Some(whole)) = (&artifact, &whole) {
            if *whole != a.content {
                put_draft(&mut outputs, chat, whole, &draft.focus_run_id, a.version).await?;
                change.replaced = Some(a);
            }
        }
        let note = VersionNote {
            output_id: change.id.clone(),
            version: version_of(&history, &draft.output_id) + 1,
            changed: steps.changed.clone(),
        };
        let written = async {
            save_version(chat, &draft, &content, &change.id).await?;
            message_store::save_version_message(
                &mut messages,
                chat.context_key,
                &content,
                &serde_json::to_string(&note).map_err(store)?,
            )
            .await
            .map_err(store)
        }
        .await;
        if let Err(e) = written {
            return Err(change.take_back(&mut outputs, e).await);
        }
        Some(change.id)
    } else {
        None
    };

    // The answers are recorded before the new version is checked, so what was
    // kept or typed is not asked again. A stale check keeps its state.
    steps.settle(&mut record.items);
    if !record
        .items
        .iter()
        .any(|i| i.state == fact_check_chat::ItemState::Open)
    {
        record.state = CheckState::Answered;
    }
    let saved = fact_check_chat::save_record(&mut messages, message_id, &record)
        .await
        .map_err(store);
    let Some(id) = new_output else {
        saved?;
        return Ok(Applied::Done { new_version: false });
    };
    // From here the new version is on screen: the change is made, and a later
    // failure is not reported as if it were not.
    if saved.is_err() {
        log::warn!("draft check: the answers were not recorded");
    }
    if recheck(chat, pool, &mut outputs, &record, &id, &content)
        .await
        .is_err()
    {
        log::warn!("draft check: a new version was not checked");
    }
    Ok(Applied::Done { new_version: true })
}

/// Checks the new version of a draft.
async fn recheck(
    chat: &ChatRef<'_>,
    pool: &sqlx::SqlitePool,
    outputs: &mut SqliteConnection,
    record: &CheckRecord,
    output_id: &str,
    content: &str,
) -> Result<(), ApplyError> {
    let library = crate::conductor::library_sources::read_for_pass(
        outputs,
        pool,
        chat.user_id,
        chat.persona_id,
        chat.key_hex,
        chat.context_key,
        FOCUS_ID,
    )
    .await
    .map_err(store)?;
    let notes = if record.notes_shown {
        pass_artifact_store::get_artifact(
            outputs,
            chat.context_key,
            FOCUS_ID,
            ArtifactKind::ContentBrief,
        )
        .await
        .map_err(store)?
    } else {
        None
    };
    fact_check_chat::post(
        chat,
        output_id,
        content,
        notes.as_ref().map(|n| n.content.as_str()),
        &library.texts().collect::<Vec<_>>(),
        record.unspoken,
    )
    .await
    .map_err(store)?;
    Ok(())
}

async fn put_draft(
    outputs: &mut SqliteConnection,
    chat: &ChatRef<'_>,
    content: &str,
    written_by_run: &str,
    expected_version: i64,
) -> Result<(), ApplyError> {
    pass_artifact_store::put_artifact(
        outputs,
        &ArtifactWrite {
            context_key: chat.context_key,
            focus_id: FOCUS_ID,
            kind: ArtifactKind::WorkingDraft,
            content,
            written_by_run,
            expected_version: Some(expected_version),
        },
    )
    .await
    .map_err(store)?;
    Ok(())
}

/// A change being written, and what it takes to undo it.
struct Change<'a> {
    chat: &'a ChatRef<'a>,
    previous: &'a Draft,
    /// The new document's id.
    id: String,
    /// The working draft as it was, once it has been replaced.
    replaced: Option<&'a pass_artifact_store::PassArtifact>,
}

impl Change<'_> {
    /// The error to report: `cause`, or LeftBehind when not all could be undone.
    async fn take_back(&self, outputs: &mut SqliteConnection, cause: ApplyError) -> ApplyError {
        let document = crate::persistence::output_store::retract_version(
            self.chat.user_id,
            self.chat.persona_id,
            self.chat.key_hex,
            &self.id,
            &self.previous.output_id,
        )
        .await;
        let working = match self.replaced {
            Some(a) => {
                put_draft(
                    outputs,
                    self.chat,
                    &a.content,
                    &a.written_by_run,
                    a.version + 1,
                )
                .await
            }
            None => Ok(()),
        };
        if document.is_ok() && working.is_ok() {
            cause
        } else {
            ApplyError::LeftBehind
        }
    }
}

/// The reply to a typed answer that does not say which. The check, `message_id`,
/// is shown again under it so that it is still the last thing said.
pub async fn say_not_followed(
    chat: &ChatRef<'_>,
    message_id: &str,
    record: &CheckRecord,
) -> Result<(), ApplyError> {
    let said = record
        .items
        .iter()
        .find(|i| i.state == fact_check_chat::ItemState::Open)
        .map_or("it", |i| i.said.as_str());
    let mut messages = message_store::open_messages_db(chat.user_id, chat.persona_id, chat.key_hex)
        .await
        .map_err(store)?;
    message_store::repeat_check_message(
        &mut messages,
        message_id,
        &format!(
            "I didn't follow that. Use the buttons, or tell me what {said} should be.\n{}",
            fact_check_chat::message_text(record)
        ),
    )
    .await
    .map_err(store)
}

/// "Write it again" for a draft with too many details to ask one by one: the
/// working draft is taken away, so the next message writes the draft anew from the
/// user's words and notes instead of revising this one.
pub async fn forget_draft(chat: &ChatRef<'_>, message_id: &str) -> Result<(), ApplyError> {
    let history = message_store::list_messages(
        chat.user_id,
        chat.persona_id,
        chat.key_hex,
        chat.context_key,
    )
    .await
    .map_err(store)?;
    let mut record = history
        .iter()
        .find(|m| m.id == message_id)
        .and_then(record_of)
        .filter(|r| r.state == CheckState::Open && r.offers_rewrite())
        .ok_or(ApplyError::NoOpenCheck)?;
    let mut outputs = crate::persistence::output_store::open_outputs_db(
        chat.user_id,
        chat.persona_id,
        chat.key_hex,
    )
    .await
    .map_err(store)?;
    let artifact = pass_artifact_store::get_artifact(
        &mut outputs,
        chat.context_key,
        FOCUS_ID,
        ArtifactKind::WorkingDraft,
    )
    .await
    .map_err(store)?;
    if artifact.is_some() {
        pass_artifact_store::clear_artifact(
            &mut outputs,
            chat.context_key,
            FOCUS_ID,
            ArtifactKind::WorkingDraft,
        )
        .await
        .map_err(store)?;
    }
    let mut messages = message_store::open_messages_db(chat.user_id, chat.persona_id, chat.key_hex)
        .await
        .map_err(store)?;
    record.state = CheckState::Answered;
    // The draft is already set aside: a record that cannot be saved is not
    // reported as if it were not.
    if fact_check_chat::save_record(&mut messages, message_id, &record)
        .await
        .is_err()
    {
        log::warn!("draft check: the answers were not recorded");
    }
    Ok(())
}

/// Saves `content` as the document that supersedes `draft`, scanned as any output
/// is.
async fn save_version(
    chat: &ChatRef<'_>,
    draft: &Draft,
    content: &str,
    id: &str,
) -> Result<(), ApplyError> {
    use crate::persistence::output_store::{
        save_output_with_metadata, update_active_document, OutputCreationMetadata,
    };
    let logger = crate::persistence::disclosure_log_store::SqliteDisclosureLogger::new(
        chat.user_id,
        chat.persona_id,
        crate::auth::registry::unwiped_copy(&zeroize::Zeroizing::new(chat.key_hex.to_owned())),
    );
    let scan = crate::conductor::privacy::output_scan::scan_output(
        &logger,
        "output-creation",
        &draft.focus_run_id,
        content,
        1,
        crate::conductor::library_sources::severity_of(&draft.sensitivity),
        crate::conductor::privacy::output_scan::ScanIntensity::Full,
    )
    .await
    .map_err(store)?;
    save_output_with_metadata(
        chat.user_id,
        chat.persona_id,
        chat.key_hex,
        &draft.focus_run_id,
        &draft.output_type,
        content,
        &draft.sensitivity,
        Some(id),
        Some(&scan),
        &OutputCreationMetadata::default(),
    )
    .await
    .map_err(store)?;
    update_active_document(
        chat.user_id,
        chat.persona_id,
        chat.key_hex,
        id,
        &draft.output_id,
    )
    .await
    .map_err(store)
}

#[cfg(test)]
#[path = "fact_check_apply_tests.rs"]
mod tests;
