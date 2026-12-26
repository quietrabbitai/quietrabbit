// src-tauri/src/providers/pin_set.rs
//
// The set of model digest pins that every use of a local model asks
// (items.id=1061, decisions.id=1001): the pins compiled into the app
// (curated_models) and the signed-in account's own (user_local_models in its
// integration_keys.db).
//
// A COMPILED PIN WINS. A user row under a name the app has a pin for is never
// read, in any spelling. Names compare ignoring case.
//
// ONE HOLDER, ONE ACCOUNT. The user's pins are held once for the process.
// auth::registry::KeyRegistry empties the holder when a key leaves, and hands
// out the ticket a fill needs while the account's key is in its slot, so a
// read that finishes after a lock or another sign-in is dropped. Until a fill
// lands, and when the read fails, only the compiled pins count.
//
// NAMES. A user's model name is never written to a log (log_name).

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, PoisonError};

use crate::auth::registry::KeyRegistry;
use crate::persistence::{integration_keys_store, user_local_model_store};
use crate::providers::curated_models;

/// The pin a model must have, and whose it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pin {
    /// Built into the app.
    Compiled(&'static str),
    /// Recorded by the signed-in account.
    User(String),
}

impl Pin {
    pub fn digest(&self) -> &str {
        match self {
            Pin::Compiled(digest) => digest,
            Pin::User(digest) => digest,
        }
    }

    /// Whether `/api/tags` is searched for this model ignoring case. Ollama
    /// lists a user's model under the spelling first pulled.
    pub fn any_case(&self) -> bool {
        matches!(self, Pin::User(_))
    }
}

/// Proof that the holder was opened for an account whose key was resident.
/// A fill with a ticket the holder has moved past does nothing.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Ticket(u64);

struct Held {
    user_id: String,
    ticket: u64,
    /// By name in lower case.
    pins: HashMap<String, String>,
}

struct Holder {
    held: Option<Held>,
    last_ticket: u64,
}

static HOLDER: Mutex<Holder> = Mutex::new(Holder {
    held: None,
    last_ticket: 0,
});

fn holder() -> MutexGuard<'static, Holder> {
    HOLDER.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The pin `tag` must have, or None when it may not run.
pub fn pin_for(tag: &str) -> Option<Pin> {
    if curated_models::is_compiled_name(tag) {
        // Exactly as the app spells it, or not at all: never an account's pin.
        return curated_models::pinned_digest(tag).map(Pin::Compiled);
    }
    holder()
        .held
        .as_ref()?
        .pins
        .get(&tag.to_ascii_lowercase())
        .cloned()
        .map(Pin::User)
}

/// Empties the holder and opens it for `user_id`. Only KeyRegistry calls this,
/// with the account's key in its slot.
pub(crate) fn open_for(user_id: &str) -> Ticket {
    let mut holder = holder();
    holder.last_ticket += 1;
    let ticket = holder.last_ticket;
    holder.held = Some(Held {
        user_id: user_id.to_owned(),
        ticket,
        pins: HashMap::new(),
    });
    Ticket(ticket)
}

/// Holds `pins` (name, digest), unless the holder has moved on.
pub(crate) fn fill(ticket: Ticket, pins: impl IntoIterator<Item = (String, String)>) {
    if let Some(held) = holder().held.as_mut().filter(|h| h.ticket == ticket.0) {
        held.pins = pins
            .into_iter()
            .map(|(name, pin)| (name.to_ascii_lowercase(), pin))
            .collect();
    }
}

/// Empties the holder if it is `user_id`'s.
pub(crate) fn drop_user(user_id: &str) {
    let mut holder = holder();
    if holder.held.as_ref().is_some_and(|h| h.user_id == user_id) {
        holder.held = None;
    }
}

/// Reads the signed-in account's pins into the holder. Best effort: a failure
/// leaves only the compiled pins.
pub(crate) async fn load_user_pins(registry: &KeyRegistry, user_id: &str, key_hex: &str) {
    let Some(ticket) = registry.open_user_pins(user_id).await else {
        return;
    };
    let read = async {
        let mut conn = integration_keys_store::open_integration_keys_db(user_id, key_hex).await?;
        let models = user_local_model_store::list_conn(&mut conn).await?;
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(models)
    }
    .await;
    match read {
        Ok(models) => fill(
            ticket,
            models
                .into_iter()
                .map(|m| (m.name.as_str().to_owned(), m.pin)),
        ),
        Err(e) => log::warn!(
            "pin_set: the added models' pins could not be read for user={user_id}: {e}; \
             only the built-in models can run"
        ),
    }
}

/// `tag` as a log line may show it: a name the app ships, or no name at all.
pub(crate) fn log_name(tag: &str) -> &str {
    if curated_models::is_compiled_name(tag) {
        tag
    } else {
        "a model that is not built in"
    }
}

#[cfg(test)]
#[path = "pin_set_tests.rs"]
mod tests;
