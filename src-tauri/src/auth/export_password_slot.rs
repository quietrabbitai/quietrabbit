// src-tauri/src/auth/export_password_slot.rs
//
// The password of an export file, held in memory between the moment it passed
// its checks and the moment the export takes it (items.id=966 unit 4,
// decisions.id=975). A field of KeyRegistry. moving_day::export_password is
// the only thing that puts a password in.
//
// THE GENERATION. A number that goes up each time the slot is emptied on
// purpose: KeyRegistry::clear (so every lock: idle timeout, the session
// ceiling, a key-epoch change, an unverifiable session, sign-out, the end of a
// credential change), KeyRegistry::replace (a new sign-in), the next submit,
// and drop_export_password. A password is put in only if the number is still
// the one read when its check began, so a check that finishes after a lock
// holds nothing. KeyRegistry raises it and installs under its own main lock,
// which is what makes the two one step.
//
// A LOCK CANNOT REACH A COPY ALREADY TAKEN. Whoever takes the password asks
// HeldExportPassword::still_current before each step that matters.
//
// NOTHING HERE PRINTS. No type here that holds the password has a Debug or a
// Clone: Zeroizing's own Debug would print the text. A scan in
// moving_day::export_password pins that.

use std::sync::{Mutex, MutexGuard, PoisonError};

use zeroize::Zeroizing;

#[derive(Default)]
struct State {
    generation: u64,
    held: Option<Zeroizing<String>>,
}

#[derive(Default)]
pub(crate) struct ExportPasswordSlot {
    /// Held for the length of one account check. RAII: a panic or a dropped
    /// command future releases it with everything else (tokio's mutex does not
    /// poison).
    checking: tokio::sync::Mutex<()>,
    state: Mutex<State>,
}

/// Proof that one account check is running. Dropping it lets the next start.
pub(crate) struct ExportCheckGuard<'a>(#[allow(dead_code)] tokio::sync::MutexGuard<'a, ()>);

impl ExportPasswordSlot {
    /// None while another check is running.
    pub(crate) fn begin_check(&self) -> Option<ExportCheckGuard<'_>> {
        self.checking.try_lock().ok().map(ExportCheckGuard)
    }

    fn state(&self) -> MutexGuard<'_, State> {
        // Nothing that can panic runs under this lock, and a poisoned slot must
        // still be emptied by a lock.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Empty the slot and start a new generation.
    pub(crate) fn discard(&self) -> u64 {
        let mut state = self.state();
        state.held = None;
        state.generation = state.generation.wrapping_add(1);
        state.generation
    }

    pub(crate) fn is_current(&self, generation: u64) -> bool {
        self.state().generation == generation
    }

    /// Hold `password` if nothing has emptied the slot since `generation`.
    /// Otherwise it is dropped, and so zeroized, here.
    pub(crate) fn hold_if_current(&self, generation: u64, password: Zeroizing<String>) -> bool {
        let mut state = self.state();
        if state.generation != generation {
            return false;
        }
        state.held = Some(password);
        true
    }

    /// Move the password out. The generation stays, so the taker can ask
    /// whether it is still current.
    pub(crate) fn take(&self) -> Option<HeldExportPassword> {
        let mut state = self.state();
        let generation = state.generation;
        state.held.take().map(|password| HeldExportPassword {
            password,
            generation,
        })
    }

    #[cfg(test)]
    pub(crate) fn is_holding(&self) -> bool {
        self.state().held.is_some()
    }
}

/// A password that passed its checks, moved out of the slot to be used once. No
/// Clone and no Debug. Zeroized when dropped.
pub struct HeldExportPassword {
    password: Zeroizing<String>,
    generation: u64,
}

impl HeldExportPassword {
    pub fn as_str(&self) -> &str {
        &self.password
    }

    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }
}
