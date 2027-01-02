// What the user took out of the app: a reviewed copy to the clipboard
// (items.id=1089, L-22) and a document saved to a file (items.id=1051). One
// disclosure_log row each, holding no content and no field name, written before
// the clipboard or the file is: what cannot be recorded does not happen.

use crate::conductor::privacy::logger::DisclosureLogEntry;

/// Every event of this kind: the user took text out of the app. What QR shared
/// lists them although their tier is 1.
pub const USER_TOOK_OUT_EVENTS: [&str; 2] = ["clipboard_copy", "word_export"];

/// A copy belongs to no run. Its row's run id starts with this.
pub const COPY_RUN_ID_PREFIX: &str = "clipboard-copy-";
/// The same for a saved file.
pub const EXPORT_RUN_ID_PREFIX: &str = "file-export-";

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

/// The row of a document saved as a Word file. The file's name goes in
/// exported_file_name (disclosure_log_store::write_file_export).
pub fn export_entry() -> DisclosureLogEntry {
    DisclosureLogEntry {
        action_id: EXPORT_ACTION_ID.to_owned(),
        focus_run_id: format!("{EXPORT_RUN_ID_PREFIX}{}", uuid::Uuid::new_v4()),
        event_type: "word_export".to_owned(),
        ..entry()
    }
}

/// The action of a saved file's row.
pub const EXPORT_ACTION_ID: &str = "file-export";
/// The action of the row that says that file was never written (items.id=908,
/// 184-F2).
pub const EXPORT_FAILED_ACTION_ID: &str = "file-export-failed";

/// The file of the export row with run id `export_run_id` could not be written.
/// The log is append-only, so the export row stays; this row, at tier 1 and
/// under the same run id, takes the export out of What QR shared.
pub fn export_failed_entry(export_run_id: &str) -> DisclosureLogEntry {
    DisclosureLogEntry {
        action_id: EXPORT_FAILED_ACTION_ID.to_owned(),
        focus_run_id: export_run_id.to_owned(),
        event_type: "word_export_failed".to_owned(),
        ..entry()
    }
}
