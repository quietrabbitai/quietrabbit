//! Composed text as the frontend forwards it (items.id=1076). Every platform
//! compiles this: the commands and `PaneCommand` carry it. key_input.rs holds
//! what the Linux host does with it.
//!
//! Composed text is what the person typed: it is never logged, and `Debug`
//! does not print it.

/// Text an input method is composing or has composed.
#[derive(Clone, serde::Serialize, serde::Deserialize, specta::Type)]
pub struct Composed(pub(super) String);

impl Composed {
    pub fn new(text: impl Into<String>) -> Self {
        Self(text.into())
    }
}

impl std::fmt::Debug for Composed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Composed(..)")
    }
}

/// One step of a composition, as the frontend forwards it.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, specta::Type)]
#[serde(tag = "step", content = "text")]
pub enum TextInput {
    /// The composition as it reads now.
    Compose(Composed),
    /// Enter this text, in place of the composition if there is one.
    Commit(Composed),
    /// Drop the composition.
    Cancel,
    /// Keep the composition as entered text.
    Finish,
}
