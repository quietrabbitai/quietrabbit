// items.id=1083: a screen replaced raw database or file-system text with a
// plain sentence (frontend lib/commandError.ts). This leaves a trace in the
// log with nothing of the text in it.

#[derive(Debug, Clone, Copy, serde::Deserialize, specta::Type)]
#[serde(rename_all = "snake_case")]
pub enum HiddenErrorKind {
    Damaged,
    Internal,
}

#[tauri::command]
#[specta::specta]
pub fn note_hidden_error(kind: HiddenErrorKind, sqlite_code: Option<u32>) {
    log::warn!("screen: a raw error was replaced (kind={kind:?}, sqlite_code={sqlite_code:?})");
}
