//! Search of past chats in the Library (items.id=1098). The search stays
//! inside one Persona of the signed-in account. Nothing found is put into a
//! chat, and no query, message or excerpt is logged.

use serde::{Deserialize, Serialize};
use specta::Type;
use sqlx::Connection;
use tauri::State;

use crate::auth::registry::{key_hex, KeyRegistry};
use crate::chat_search::indexer::has_messages_db;
use crate::chat_search::{self, meaning, words, EXCERPT_LEAD, MAX_QUERY_CHARS};
use crate::commands::chats::{to_chat_info, ChatInfo};
use crate::commands::model_install::PullCancellationRegistry;
use crate::commands::provider_credentials::open_with;
use crate::persistence::{chat_binding_store, chat_search_store, message_store};
use crate::provider_credentials::opener::SystemOpener;
use crate::providers::curated_models::SEARCH_MODEL_TAG;
use crate::providers::ollama_client::{trusted_base_url, EmbedError, OllamaClient, PinCheck};

/// The most messages one search returns in a group.
pub(crate) const MAX_HITS: u32 = 30;

/// The one error a search returns. The cause is not passed on: it could hold
/// what was typed.
pub(crate) const SEARCH_FAILED: &str = "chat_search_failed";

#[derive(Debug, Serialize, Type)]
pub struct ChatSearchHit {
    pub chat: ChatInfo,
    pub message_id: String,
    /// "user" or "assistant".
    pub sender: String,
    pub created_at: String,
    pub excerpt: String,
}

#[derive(Debug, Serialize, Type)]
pub struct ChatWordResults {
    pub hits: Vec<ChatSearchHit>,
    /// False when no message held every word, so these hold some of them.
    pub every_word: bool,
}

/// The messages found, as the screen shows them. `place` is where in each
/// message the excerpt is cut. A chat whose binding cannot be read fails the
/// search, as it fails the list (commands/chats.rs).
pub(crate) async fn to_hits(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    found: Vec<(chat_search_store::FoundMessage, usize)>,
) -> Result<Vec<ChatSearchHit>, String> {
    let bindings = chat_binding_store::list_bindings(user_id, persona_id, key_hex)
        .await
        .map_err(|_| SEARCH_FAILED.to_owned())?;
    Ok(found
        .into_iter()
        .map(|(f, place)| {
            let binding = bindings.get(&f.chat.context_key);
            ChatSearchHit {
                excerpt: chat_search::excerpt_at(&f.content, place),
                message_id: f.message_id,
                sender: f.sender,
                created_at: f.created_at,
                chat: to_chat_info(f.chat, binding),
            }
        })
        .collect())
}

/// Messages of this Persona's chats that hold the words typed.
#[tauri::command]
#[specta::specta]
pub async fn search_chat_words(
    persona_id: String,
    query: String,
    key_registry: State<'_, KeyRegistry>,
    pool: State<'_, sqlx::SqlitePool>,
) -> Result<ChatWordResults, String> {
    let user_id = crate::auth::session::require_session(&key_registry)
        .await?
        .user_id()
        .to_owned();
    crate::auth::session::require_persona_of(&pool, &user_id, &persona_id).await?;
    let _lease = crate::auth::writer_gate::command(&key_registry).await?;
    let key_hex = key_registry
        .with_key(|k| key_hex(&k.data_key))
        .await
        .ok_or_else(|| "not logged in".to_owned())?;

    let terms = words::terms(&query);
    let found = chat_search_store::search_words(&user_id, &persona_id, &key_hex, &terms, MAX_HITS)
        .await
        .map_err(|_| {
            log::warn!("chat_search: the word search failed");
            SEARCH_FAILED.to_owned()
        })?;
    let placed = found
        .hits
        .into_iter()
        .map(|f| {
            let place = words::first_match(&f.content, &terms);
            (f, place)
        })
        .collect();
    Ok(ChatWordResults {
        every_word: found.every_word,
        hits: to_hits(&user_id, &persona_id, &key_hex, placed).await?,
    })
}

/// Whether a search by meaning could be made.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum MeaningState {
    Ok,
    /// The search model is not installed. The screen offers it.
    NoModel,
    /// The local AI did not answer.
    Unavailable,
}

#[derive(Debug, Serialize, Type)]
pub struct ChatMeaningResults {
    pub state: MeaningState,
    pub hits: Vec<ChatSearchHit>,
    /// Messages that have vectors, of those that should.
    pub ready: u32,
    pub total: u32,
}

/// Messages of this Persona's chats that may mean what was typed.
#[tauri::command]
#[specta::specta]
pub async fn search_chat_meaning(
    persona_id: String,
    query: String,
    key_registry: State<'_, KeyRegistry>,
    pool: State<'_, sqlx::SqlitePool>,
    client: State<'_, OllamaClient>,
) -> Result<ChatMeaningResults, String> {
    let user_id = crate::auth::session::require_session(&key_registry)
        .await?
        .user_id()
        .to_owned();
    crate::auth::session::require_persona_of(&pool, &user_id, &persona_id).await?;
    let _lease = crate::auth::writer_gate::command(&key_registry).await?;
    let key_hex = key_registry
        .with_key(|k| key_hex(&k.data_key))
        .await
        .ok_or_else(|| "not logged in".to_owned())?;

    let nothing = |state| ChatMeaningResults {
        state,
        hits: Vec::new(),
        ready: 0,
        total: 0,
    };
    let asked: String = query.trim().chars().take(MAX_QUERY_CHARS).collect();
    if asked.is_empty() || !has_messages_db(&user_id, &persona_id) {
        return Ok(nothing(MeaningState::Ok));
    }
    let vector = match client
        .embed(SEARCH_MODEL_TAG, &[meaning::query_prompt(&asked)])
        .await
    {
        Ok(mut made) => made.pop().unwrap_or_default(),
        Err(EmbedError::NotInstalled) => return Ok(nothing(MeaningState::NoModel)),
        Err(EmbedError::Unavailable | EmbedError::Refused) => {
            return Ok(nothing(MeaningState::Unavailable))
        }
    };
    // At length 1, as the stored vectors are.
    let vector: Vec<f32> = meaning::to_blob(&vector)
        .chunks_exact(4)
        .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        .collect();

    let failed = |_| {
        log::warn!("chat_search: the search by meaning failed");
        SEARCH_FAILED.to_owned()
    };
    let mark = meaning::mark();
    let mut conn = message_store::open_messages_db(&user_id, &persona_id, &key_hex)
        .await
        .map_err(|_| SEARCH_FAILED.to_owned())?;
    let alike = chat_search_store::search_meaning(
        &mut conn,
        &persona_id,
        &mark,
        &vector,
        MAX_HITS as usize,
    )
    .await
    .map_err(failed)?;
    let (ready, total) = chat_search_store::progress(&mut conn, &persona_id, &mark)
        .await
        .map_err(failed)?;
    let _ = conn.close().await;

    let placed = alike
        .into_iter()
        .map(|a| {
            let place = meaning::piece_start(&a.found.content, a.piece) + EXCERPT_LEAD;
            // A first piece is shown from the start of the message.
            let place = if a.piece == 0 { 0 } else { place };
            (a.found, place)
        })
        .collect();
    Ok(ChatMeaningResults {
        state: MeaningState::Ok,
        hits: to_hits(&user_id, &persona_id, &key_hex, placed).await?,
        ready,
        total,
    })
}

/// Whether search by meaning can be had on this computer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum SearchModelState {
    Installed,
    NotInstalled,
    Downloading,
    /// The local AI could not be asked.
    Unavailable,
}

#[derive(Debug, Serialize, Type)]
pub struct SearchModelStatus {
    pub state: SearchModelState,
    /// The running download, to follow its progress.
    pub task_id: Option<String>,
    /// This account answered "Not now".
    pub offer_hidden: bool,
}

fn offer_key(user_id: &str) -> String {
    format!("chat_search_offer_hidden:{user_id}")
}

#[tauri::command]
#[specta::specta]
pub async fn chat_search_model_status(
    key_registry: State<'_, KeyRegistry>,
    pool: State<'_, sqlx::SqlitePool>,
    pulls: State<'_, tokio::sync::Mutex<PullCancellationRegistry>>,
    client: State<'_, OllamaClient>,
) -> Result<SearchModelStatus, String> {
    let user_id = crate::auth::session::require_session(&key_registry)
        .await?
        .user_id()
        .to_owned();
    let _lease = crate::auth::writer_gate::command(&key_registry).await?;
    let offer_hidden: Option<(String,)> =
        sqlx::query_as("SELECT value FROM instance_config WHERE key = ?")
            .bind(offer_key(&user_id))
            .fetch_optional(pool.inner())
            .await
            .map_err(|_| SEARCH_FAILED.to_owned())?;
    let task_id = pulls.lock().await.search_download();
    let state = if task_id.is_some() {
        SearchModelState::Downloading
    } else {
        model_state(&client).await
    };
    Ok(SearchModelStatus {
        state,
        task_id,
        offer_hidden: offer_hidden.is_some(),
    })
}

/// What the sidecar holds now. A model under another digest counts as not
/// installed: nothing runs it.
pub(crate) async fn model_state(client: &OllamaClient) -> SearchModelState {
    let Some(base) = trusted_base_url() else {
        return SearchModelState::Unavailable;
    };
    match client.check_pinned_digest(&base, SEARCH_MODEL_TAG).await {
        PinCheck::Matches => SearchModelState::Installed,
        PinCheck::Unreadable => SearchModelState::Unavailable,
        PinCheck::NotInstalled | PinCheck::Mismatch(_) | PinCheck::NotPinned => {
            SearchModelState::NotInstalled
        }
    }
}

/// "Not now": this account is not offered the download again.
#[tauri::command]
#[specta::specta]
pub async fn hide_chat_search_offer(
    key_registry: State<'_, KeyRegistry>,
    pool: State<'_, sqlx::SqlitePool>,
) -> Result<(), String> {
    let user_id = crate::auth::session::require_session(&key_registry)
        .await?
        .user_id()
        .to_owned();
    let _lease = crate::auth::writer_gate::command(&key_registry).await?;
    sqlx::query("INSERT OR REPLACE INTO instance_config (key, value) VALUES (?, '1')")
        .bind(offer_key(&user_id))
        .execute(pool.inner())
        .await
        .map_err(|_| SEARCH_FAILED.to_owned())?;
    Ok(())
}

/// A licence page of the search model. The screen names one; the addresses
/// are held here.
#[derive(Debug, Clone, Copy, Deserialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum SearchTermsPage {
    Terms,
    ProhibitedUse,
}

impl SearchTermsPage {
    pub(crate) fn url(self) -> &'static str {
        match self {
            Self::Terms => "https://ai.google.dev/gemma/terms",
            Self::ProhibitedUse => "https://ai.google.dev/gemma/prohibited_use_policy",
        }
    }
}

/// Opens a licence page in the default browser.
#[tauri::command]
#[specta::specta]
pub async fn open_chat_search_terms(
    page: SearchTermsPage,
    key_registry: State<'_, KeyRegistry>,
) -> Result<(), String> {
    crate::auth::session::require_session(&key_registry).await?;
    tokio::task::spawn_blocking(move || open_with(&SystemOpener, page.url()))
        .await
        .map_err(|_| "open_failed".to_owned())?
}

#[cfg(test)]
#[path = "chat_search_tests.rs"]
mod tests;
