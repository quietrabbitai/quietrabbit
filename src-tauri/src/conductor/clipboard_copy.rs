// items.id=1089 (L-22): the record of a reviewed copy to the clipboard. One
// disclosure_log row per copy, holding no content and no field name. It is written
// before the clipboard is, so a copy that cannot be recorded does not happen.

use crate::conductor::privacy::logger::DisclosureLogEntry;

/// Every event of this kind: the user took text out of the app. What QR shared
/// lists them although their tier is 1.
pub const USER_TOOK_OUT_EVENTS: [&str; 1] = ["clipboard_copy"];

/// A copy belongs to no run. Its row's run id starts with this.
pub const COPY_RUN_ID_PREFIX: &str = "clipboard-copy-";

pub fn entry() -> DisclosureLogEntry {
    DisclosureLogEntry {
        action_id: "clipboard-copy".to_owned(),
        focus_run_id: format!("{COPY_RUN_ID_PREFIX}{}", uuid::Uuid::new_v4()),
        execution_tier: 1,
        abstraction_tier: None,
        provider: None,
        fields_shared: Default::default(),
        fields_abstracted: Default::default(),
        fields_withheld: Default::default(),
        override_declined: false,
        event_type: "clipboard_copy".to_owned(),
        category: None,
        fact_key: None,
    }
}
