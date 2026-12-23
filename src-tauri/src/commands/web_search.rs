//! items.id=939: Web Search IPC (decisions.id=1007).

use serde::Serialize;
use specta::Type;
use tauri::Emitter;

use crate::conductor::web_search::approval::Owner;
use crate::conductor::web_search::detect::CARD_EVENT;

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
