//! items.id=908: the answers to a draft check, from its buttons or typed.

use serde::Serialize;
use tauri::State;

use crate::auth::registry::{key_hex, KeyRegistry};
use crate::commands::messages::{list_messages, MessageInfo};
use crate::conductor::fact_check_answer::{read_typed, CheckAnswer};
use crate::conductor::fact_check_apply::{self, Applied};
use crate::conductor::fact_check_chat::{record_of, ChatRef, CheckState};
use crate::persistence::message_store;
use crate::providers::ollama_client::OllamaClient;
use crate::providers::types::{GenerateOptions, GenerateRequest};

/// How long a sentence may take to be reworded before it is deleted instead.
const REWORD_WAIT: std::time::Duration = std::time::Duration::from_secs(90);

/// Why an answer did nothing, as the pane words it.
const FAILED: &str = "draft_check_failed";
/// A change was only partly taken back.
const PARTLY: &str = "draft_check_partly";

#[derive(Debug, Serialize, specta::Type)]
pub struct DraftCheckReply {
    /// The draft of that check is no longer the newest one: nothing was done.
    pub stale: bool,
    pub messages: Vec<MessageInfo>,
}

/// One sentence, on the local model that wrote the draft.
async fn reword(model: String, prompt: String) -> Option<String> {
    // items.id=1105: a draft from before a model was renamed records the old name.
    let model = crate::providers::curated_models::current_name(&model).to_owned();
    let num_ctx = crate::conductor::writing_profile::context_for(&model).unwrap_or(4096);
    let request = GenerateRequest {
        provider_id: None,
        model_id: model,
        prompt,
        images: None,
        task_type: "draft_revision".to_owned(),
        stream: Some(false),
        options: Some(GenerateOptions {
            temperature: 0.0,
            top_p: 0.9,
            // items.id=1105: the drafting model keeps its own window, so this
            // call does not make Ollama load it again.
            num_ctx,
            num_predict: 200,
        }),
    };
    match tokio::time::timeout(REWORD_WAIT, OllamaClient::new().generate(&request)).await {
        Ok(Ok(reply)) => Some(reply.content),
        _ => {
            log::warn!("draft check: a sentence was not reworded");
            None
        }
    }
}

/// The session's account.
async fn account(key_registry: &KeyRegistry) -> Result<String, String> {
    Ok(crate::auth::session::require_session(key_registry)
        .await?
        .user_id()
        .to_owned())
}

async fn session_key(key_registry: &KeyRegistry) -> Result<zeroize::Zeroizing<String>, String> {
    key_registry
        .with_key(|k| key_hex(&k.data_key))
        .await
        .ok_or_else(|| "not logged in".to_owned())
}

async fn apply(
    chat: &ChatRef<'_>,
    pool: &sqlx::SqlitePool,
    message_id: &str,
    answers: &[CheckAnswer],
    onto_newest: bool,
) -> Result<Applied, String> {
    fact_check_apply::answer(chat, pool, message_id, answers, onto_newest, reword)
        .await
        .map_err(|e| {
            log::warn!("draft check: an answer was not carried out: {e}");
            match e {
                fact_check_apply::ApplyError::LeftBehind => PARTLY,
                _ => FAILED,
            }
            .to_owned()
        })
}

/// The buttons of one check message, all answered in one go.
#[tauri::command]
#[specta::specta]
pub async fn answer_draft_check(
    persona_id: String,
    context_key: String,
    message_id: String,
    answers: Vec<CheckAnswer>,
    onto_newest: bool,
    key_registry: State<'_, KeyRegistry>,
    pool: State<'_, sqlx::SqlitePool>,
) -> Result<DraftCheckReply, String> {
    let user_id = account(&key_registry).await?;
    crate::auth::session::require_persona_of(&pool, &user_id, &persona_id).await?;
    let key = session_key(&key_registry).await?;
    let applied = {
        let _lease = crate::auth::writer_gate::command(&key_registry).await?;
        let chat = ChatRef {
            user_id: &user_id,
            persona_id: &persona_id,
            key_hex: &key,
            context_key: &context_key,
        };
        apply(&chat, &pool, &message_id, &answers, onto_newest).await?
    };
    Ok(DraftCheckReply {
        stale: applied == Applied::Stale,
        messages: list_messages(persona_id, key_registry, pool, context_key).await?,
    })
}

/// Words that are plainly meant as an answer and do not say which.
const UNCLEAR: &[&str] = &["yes", "no", "keep", "remove", "change it", "fix it"];

/// A typed message while a check is open. None when it is not an answer to it: it
/// then goes on as any message does.
#[tauri::command]
#[specta::specta]
pub async fn answer_typed_draft_check(
    persona_id: String,
    context_key: String,
    text: String,
    key_registry: State<'_, KeyRegistry>,
    pool: State<'_, sqlx::SqlitePool>,
) -> Result<Option<DraftCheckReply>, String> {
    // items.id=1105 (decisions.id=607): FIRST, before anything that can refuse.
    // None sends the message on to send_message, which gives it the normal
    // handling; nothing is saved here and the check stays open.
    if crate::conductor::crisis::detect(&text) {
        return Ok(None);
    }
    let user_id = account(&key_registry).await?;
    crate::auth::session::require_persona_of(&pool, &user_id, &persona_id).await?;
    let key = session_key(&key_registry).await?;
    let handled = {
        let _lease = crate::auth::writer_gate::command(&key_registry).await?;
        let chat = ChatRef {
            user_id: &user_id,
            persona_id: &persona_id,
            key_hex: &key,
            context_key: &context_key,
        };
        typed(&chat, &pool, &text).await?
    };
    if !handled {
        return Ok(None);
    }
    Ok(Some(DraftCheckReply {
        stale: false,
        messages: list_messages(persona_id, key_registry, pool, context_key).await?,
    }))
}

/// Whether `text` answered the newest open check of the chat.
async fn typed(chat: &ChatRef<'_>, pool: &sqlx::SqlitePool, text: &str) -> Result<bool, String> {
    let history = message_store::list_messages(
        chat.user_id,
        chat.persona_id,
        chat.key_hex,
        chat.context_key,
    )
    .await
    .map_err(|e| e.to_string())?;
    // Only a check that is still the last thing said is answered by typing.
    let Some(last) = history.last() else {
        return Ok(false);
    };
    let Some(record) =
        record_of(last).filter(|r| r.state == CheckState::Open && !r.offers_rewrite())
    else {
        return Ok(false);
    };
    let answers = read_typed(text, &record);
    let unclear = UNCLEAR.contains(
        &text
            .trim()
            .trim_end_matches(['.', '!'])
            .to_lowercase()
            .as_str(),
    );
    if answers.is_none() && !unclear {
        return Ok(false);
    }
    // The user's words are saved first: a value they typed is theirs.
    let words = message_store::save_message(
        chat.user_id,
        chat.persona_id,
        chat.key_hex,
        chat.context_key,
        "user",
        text,
        None,
    )
    .await
    .map_err(|e| e.to_string())?;
    let done = match answers {
        Some(answers) => apply(chat, pool, &last.id, &answers, false).await.map(drop),
        None => fact_check_apply::say_not_followed(chat, &last.id, &record)
            .await
            .map_err(|e| {
                log::warn!("draft check: the check was not shown again: {e}");
                FAILED.to_owned()
            }),
    };
    if let Err(code) = done {
        // The pane puts the words back in the box, so they are not left here too.
        let removed = async {
            let mut conn =
                message_store::open_messages_db(chat.user_id, chat.persona_id, chat.key_hex)
                    .await?;
            message_store::delete_message(&mut conn, &words.id).await
        }
        .await;
        if removed.is_err() {
            log::warn!("draft check: a typed answer was left in the chat");
        }
        return Err(code);
    }
    Ok(true)
}

/// "Write it again": the next message writes the draft anew from the user's facts.
#[tauri::command]
#[specta::specta]
pub async fn rewrite_draft_from_facts(
    persona_id: String,
    context_key: String,
    message_id: String,
    key_registry: State<'_, KeyRegistry>,
    pool: State<'_, sqlx::SqlitePool>,
) -> Result<(), String> {
    let user_id = account(&key_registry).await?;
    crate::auth::session::require_persona_of(&pool, &user_id, &persona_id).await?;
    let key = session_key(&key_registry).await?;
    let _lease = crate::auth::writer_gate::command(&key_registry).await?;
    let chat = ChatRef {
        user_id: &user_id,
        persona_id: &persona_id,
        key_hex: &key,
        context_key: &context_key,
    };
    fact_check_apply::forget_draft(&chat, &message_id)
        .await
        .map_err(|e| {
            log::warn!("draft check: the draft was not set aside: {e}");
            FAILED.to_owned()
        })
}

#[cfg(test)]
#[path = "draft_check_tests.rs"]
mod tests;
