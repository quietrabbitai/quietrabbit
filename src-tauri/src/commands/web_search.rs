//! items.id=939: Web Search IPC (decisions.id=1007).

use serde::{Deserialize, Serialize};
use specta::Type;
use tauri::{Emitter, State};
use zeroize::Zeroizing;

use crate::auth::registry::{key_hex, KeyRegistry};
use crate::conductor::web_search::approval::{self, Card, Choice, Notice, Owner};
use crate::conductor::web_search::check::{Checked, PrivacyFilterClassifier};
use crate::conductor::web_search::detect::{DbSources, CARD_EVENT};
use crate::conductor::web_search::open::{self, DbSearchLog, Outcome};
use crate::provider_credentials::opener::SystemOpener;

/// The card event: which chat changed. No search text.
#[derive(Debug, Clone, Serialize, Type)]
pub struct WebSearchCardEvent {
    pub persona_id: String,
    pub context_key: String,
}

pub(crate) fn emit_card(app_handle: Option<&tauri::AppHandle>, owner: &Owner) {
    let Some(app_handle) = app_handle else {
        return;
    };
    let event = WebSearchCardEvent {
        persona_id: owner.persona_id.clone(),
        context_key: owner.context_key.clone(),
    };
    if let Err(e) = app_handle.emit(CARD_EVENT, event) {
        log::warn!("web search: the card event could not be sent: {e}");
    }
}

/// What the card shows. The frontend answers with `id` and a button, never with
/// a text or an address.
#[derive(Clone, Serialize, Type)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WebSearchCard {
    /// Nothing private was found.
    Plain {
        id: String,
        text: String,
        edited: bool,
    },
    Sensitive {
        id: String,
        cleaned: Option<String>,
        as_written: String,
        edited: bool,
    },
    LocalOnly,
    SettingUnreadable,
    CheckNotReady,
    CheckFailed,
}

impl From<Card> for WebSearchCard {
    fn from(card: Card) -> Self {
        match card {
            Card::Offer {
                id,
                checked: Checked::Plain(text),
                edited,
            } => WebSearchCard::Plain { id, text, edited },
            Card::Offer {
                id,
                checked:
                    Checked::Sensitive {
                        as_written,
                        cleaned,
                    },
                edited,
            } => WebSearchCard::Sensitive {
                id,
                cleaned,
                as_written,
                edited,
            },
            Card::Notice(Notice::LocalOnly) => WebSearchCard::LocalOnly,
            Card::Notice(Notice::SettingUnreadable) => WebSearchCard::SettingUnreadable,
            Card::Notice(Notice::CheckNotReady) => WebSearchCard::CheckNotReady,
            Card::Notice(Notice::CheckFailed) => WebSearchCard::CheckFailed,
        }
    }
}

/// The button pressed.
#[derive(Debug, Clone, Copy, Deserialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum WebSearchChoice {
    Search,
    Cleaned,
    AsWritten,
    Cancel,
}

impl From<WebSearchChoice> for Choice {
    fn from(choice: WebSearchChoice) -> Self {
        match choice {
            WebSearchChoice::Search => Choice::Search,
            WebSearchChoice::Cleaned => Choice::Cleaned,
            WebSearchChoice::AsWritten => Choice::AsWritten,
            WebSearchChoice::Cancel => Choice::Cancel,
        }
    }
}

/// What happened. `query` is for the card's Copy button.
#[derive(Clone, Serialize, Type)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WebSearchResult {
    Opened { query: String },
    OpenFailed { query: String },
    Cancelled,
}

/// The card owner of a session already checked for this Persona.
fn owner(user_id: &str, persona_id: String, context_key: String) -> Owner {
    Owner {
        user_id: user_id.to_owned(),
        persona_id,
        context_key,
    }
}

async fn session_key(key_registry: &KeyRegistry) -> Result<Zeroizing<String>, String> {
    key_registry
        .with_key(|k| key_hex(&k.data_key))
        .await
        .ok_or_else(|| "not logged in".to_owned())
}

/// The card waiting in this chat, if any.
#[tauri::command]
#[specta::specta]
pub async fn get_web_search_card(
    persona_id: String,
    context_key: String,
    key_registry: State<'_, KeyRegistry>,
    pool: State<'_, sqlx::SqlitePool>,
) -> Result<Option<WebSearchCard>, String> {
    // items.id=638: the account from the session, a Persona of that account.
    let session = crate::auth::session::require_session(&key_registry).await?;
    crate::auth::session::require_persona_of(&pool, session.user_id(), &persona_id).await?;
    let owner = owner(session.user_id(), persona_id, context_key);
    let _lease = crate::auth::writer_gate::command(&key_registry).await?;
    Ok(approval::store().get(&owner).map(|p| p.card.into()))
}

/// Answer an offer. A search opens in DuckDuckGo in the system browser.
#[tauri::command]
#[specta::specta]
pub async fn answer_web_search(
    persona_id: String,
    context_key: String,
    search_id: String,
    choice: WebSearchChoice,
    key_registry: State<'_, KeyRegistry>,
    pool: State<'_, sqlx::SqlitePool>,
) -> Result<WebSearchResult, String> {
    // items.id=638: the account from the session, a Persona of that account.
    let session = crate::auth::session::require_session(&key_registry).await?;
    crate::auth::session::require_persona_of(&pool, session.user_id(), &persona_id).await?;
    let owner = owner(session.user_id(), persona_id, context_key);
    let _lease = crate::auth::writer_gate::command(&key_registry).await?;
    let key_hex = session_key(&key_registry).await?;
    let sources = DbSources {
        pool: pool.inner().clone(),
        user_id: owner.user_id.clone(),
        persona_id: owner.persona_id.clone(),
        key_hex: key_hex.clone(),
    };
    let log = DbSearchLog {
        user_id: &owner.user_id,
        persona_id: &owner.persona_id,
        key_hex: &key_hex,
    };
    let outcome = open::answer(
        approval::store(),
        &owner,
        &search_id,
        choice.into(),
        &sources,
        &log,
        &SystemOpener,
    )
    .await
    .map_err(|e| e.to_string())?;
    Ok(match outcome {
        Outcome::Opened { query } => WebSearchResult::Opened { query },
        Outcome::OpenFailed { query } => WebSearchResult::OpenFailed { query },
        Outcome::Cancelled => WebSearchResult::Cancelled,
    })
}

/// The user's own wording of an offered search: checked again and offered anew.
#[tauri::command]
#[specta::specta]
pub async fn edit_web_search(
    persona_id: String,
    context_key: String,
    search_id: String,
    text: String,
    key_registry: State<'_, KeyRegistry>,
    pool: State<'_, sqlx::SqlitePool>,
) -> Result<WebSearchCard, String> {
    // items.id=638: the account from the session, a Persona of that account.
    let session = crate::auth::session::require_session(&key_registry).await?;
    crate::auth::session::require_persona_of(&pool, session.user_id(), &persona_id).await?;
    let owner = owner(session.user_id(), persona_id, context_key);
    let _lease = crate::auth::writer_gate::command(&key_registry).await?;
    let sources = DbSources {
        pool: pool.inner().clone(),
        user_id: owner.user_id.clone(),
        persona_id: owner.persona_id.clone(),
        key_hex: session_key(&key_registry).await?,
    };
    open::edit(
        approval::store(),
        &owner,
        &search_id,
        &text,
        &sources,
        &PrivacyFilterClassifier,
    )
    .await
    .map(WebSearchCard::from)
    .map_err(|e| e.to_string())
}

/// The chat was closed: its card and any detection end.
#[tauri::command]
#[specta::specta]
pub async fn dismiss_web_search(
    persona_id: String,
    context_key: String,
    key_registry: State<'_, KeyRegistry>,
    pool: State<'_, sqlx::SqlitePool>,
) -> Result<(), String> {
    // items.id=638: the account from the session, a Persona of that account.
    let session = crate::auth::session::require_session(&key_registry).await?;
    crate::auth::session::require_persona_of(&pool, session.user_id(), &persona_id).await?;
    let owner = owner(session.user_id(), persona_id, context_key);
    let _lease = crate::auth::writer_gate::command(&key_registry).await?;
    approval::store().clear_chat(&owner);
    Ok(())
}
