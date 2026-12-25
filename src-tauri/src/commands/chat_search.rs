//! Search of past chats in the Library (items.id=1098). The search stays
//! inside one Persona of the signed-in account. Nothing found is put into a
//! chat, and no query, message or excerpt is logged.

use serde::Serialize;
use specta::Type;
use tauri::State;

use crate::auth::registry::{key_hex, KeyRegistry};
use crate::chat_search::{self, words};
use crate::commands::chats::{to_chat_info, ChatInfo};
use crate::persistence::{chat_binding_store, chat_search_store};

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

#[cfg(test)]
#[path = "chat_search_tests.rs"]
mod tests;
