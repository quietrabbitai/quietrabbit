//! items.id=939: the searches waiting for the user's answer. Memory only, one per
//! chat, single use, bound to user, Persona, chat and run: a restart, a logout, an
//! idle lock, a key change or a deleted chat ends them with nothing sent. The
//! frontend answers with an id and a choice, never a text or an address.
//!
//! The same store holds the one detection that may be running, so that a new
//! message cancels it under the same lock that would publish its card.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Mutex, MutexGuard, OnceLock};

use tokio::task::AbortHandle;

use super::check::Checked;

/// Whose card: one per chat.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Owner {
    pub user_id: String,
    pub persona_id: String,
    pub context_key: String,
}

/// A line shown in place of a search. Nothing can be answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Notice {
    /// The setting turns searches off.
    LocalOnly,
    /// The setting could not be read, so whether they are off is not known.
    SettingUnreadable,
    CheckNotReady,
    CheckFailed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Card {
    Offer {
        id: String,
        checked: Checked,
        /// True after the user's own edit added private details.
        edited: bool,
    },
    Notice(Notice),
}

impl Card {
    pub fn offer(checked: Checked, edited: bool) -> Self {
        Card::Offer {
            id: uuid::Uuid::new_v4().to_string(),
            checked,
            edited,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pending {
    pub run_id: String,
    pub card: Card,
}

/// Which button was pressed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Choice {
    /// "Search", on a search with nothing private found.
    Search,
    /// "Search without private details".
    Cleaned,
    /// "Search as written".
    AsWritten,
    Cancel,
}

/// The answer to an offer. Debug never prints the search.
#[derive(Clone, PartialEq, Eq)]
pub enum Answer {
    Send {
        text: String,
        included_private: bool,
    },
    Cancelled,
}

impl std::fmt::Debug for Answer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Answer::Send {
                included_private, ..
            } => f
                .debug_struct("Answer::Send")
                .field("included_private", included_private)
                .finish_non_exhaustive(),
            Answer::Cancelled => f.write_str("Answer::Cancelled"),
        }
    }
}

/// The text a button sends, or None for a button that offer does not have.
fn resolve(checked: &Checked, choice: Choice) -> Option<Answer> {
    let send = |text: &str, included_private| Answer::Send {
        text: text.to_owned(),
        included_private,
    };
    match (checked, choice) {
        (_, Choice::Cancel) => Some(Answer::Cancelled),
        (Checked::Plain(text), Choice::Search) => Some(send(text, false)),
        (
            Checked::Sensitive {
                cleaned: Some(text),
                ..
            },
            Choice::Cleaned,
        ) => Some(send(text, false)),
        (Checked::Sensitive { as_written, .. }, Choice::AsWritten) => Some(send(as_written, true)),
        _ => None,
    }
}

#[derive(Default)]
struct Inner {
    /// Raised by every cancel. A detection publishes only under the value it
    /// started with.
    epoch: u64,
    detection: Option<AbortHandle>,
    pending: HashMap<Owner, Pending>,
}

impl Inner {
    fn cancel_detection(&mut self) {
        self.epoch += 1;
        if let Some(running) = self.detection.take() {
            running.abort();
        }
    }
}

#[derive(Default)]
pub struct WebSearchStore {
    inner: Mutex<Inner>,
}

impl WebSearchStore {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        // Every change under the lock is whole, so a poisoned lock is still usable.
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The value a later `spawn_detection` or `publish` must still match.
    pub fn epoch(&self) -> u64 {
        self.lock().epoch
    }

    /// Stop the running detection and refuse any not yet started.
    pub fn cancel_detection(&self) {
        self.lock().cancel_detection();
    }

    /// A new message in a chat: cancel detection, drop that chat's card, and
    /// return the epoch for the detection that follows this message's reply.
    pub fn new_message(&self, owner: &Owner) -> u64 {
        let mut inner = self.lock();
        inner.cancel_detection();
        inner.pending.remove(owner);
        inner.epoch
    }

    /// The chat was closed or deleted.
    pub fn clear_chat(&self, owner: &Owner) {
        let mut inner = self.lock();
        inner.cancel_detection();
        inner.pending.remove(owner);
    }

    /// Logout, idle lock, key change: everything goes.
    pub fn clear_all(&self) {
        let mut inner = self.lock();
        inner.cancel_detection();
        inner.pending.clear();
    }

    /// Whether a detection is running now.
    pub fn detection_running(&self) -> bool {
        self.lock()
            .detection
            .as_ref()
            .is_some_and(|d| !d.is_finished())
    }

    /// Run `detection` unless something was cancelled since `epoch` was read.
    pub fn spawn_detection<F>(&self, epoch: u64, detection: F) -> bool
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let mut inner = self.lock();
        if inner.epoch != epoch {
            return false;
        }
        if let Some(older) = inner.detection.take() {
            older.abort();
        }
        inner.detection = Some(tokio::spawn(detection).abort_handle());
        true
    }

    /// Put a card up, unless something was cancelled since `epoch` was read.
    pub fn publish(&self, epoch: u64, owner: Owner, pending: Pending) -> bool {
        let mut inner = self.lock();
        if inner.epoch != epoch {
            return false;
        }
        inner.pending.insert(owner, pending);
        true
    }

    /// Put a card up in answer to the user's own action (an edit).
    pub fn replace(&self, owner: Owner, pending: Pending) {
        self.lock().pending.insert(owner, pending);
    }

    /// Replace the offer `id` with `pending`. False, and nothing changes, when
    /// that offer is no longer the one waiting.
    pub fn swap(&self, owner: &Owner, id: &str, pending: Pending) -> bool {
        let mut inner = self.lock();
        let waiting = matches!(
            inner.pending.get(owner),
            Some(Pending { card: Card::Offer { id: w, .. }, .. }) if w == id
        );
        if waiting {
            inner.pending.insert(owner.clone(), pending);
        }
        waiting
    }

    pub fn get(&self, owner: &Owner) -> Option<Pending> {
        self.lock().pending.get(owner).cloned()
    }

    /// Spend the offer `id`. None when it is not the one waiting in this chat, or
    /// has no such button: nothing is spent and nothing may be sent.
    pub fn answer(&self, owner: &Owner, id: &str, choice: Choice) -> Option<(String, Answer)> {
        let mut inner = self.lock();
        let pending = inner.pending.get(owner)?;
        let Card::Offer {
            id: waiting,
            checked,
            ..
        } = &pending.card
        else {
            return None;
        };
        if waiting != id {
            return None;
        }
        let answer = resolve(checked, choice)?;
        let pending = inner.pending.remove(owner)?;
        Some((pending.run_id, answer))
    }

    /// The run of the offer `id`, without spending it (an edit reads it first).
    pub fn waiting_run(&self, owner: &Owner, id: &str) -> Option<String> {
        let inner = self.lock();
        let pending = inner.pending.get(owner)?;
        match &pending.card {
            Card::Offer { id: waiting, .. } if waiting == id => Some(pending.run_id.clone()),
            _ => None,
        }
    }
}

/// The app's one store.
pub fn store() -> &'static WebSearchStore {
    static STORE: OnceLock<WebSearchStore> = OnceLock::new();
    STORE.get_or_init(WebSearchStore::default)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owner(context: &str) -> Owner {
        Owner {
            user_id: "u".to_owned(),
            persona_id: "p".to_owned(),
            context_key: context.to_owned(),
        }
    }

    fn put(store: &WebSearchStore, context: &str, checked: Checked) -> String {
        let card = Card::offer(checked, false);
        let Card::Offer { id, .. } = &card else {
            panic!("offer");
        };
        let id = id.clone();
        assert!(store.publish(
            store.epoch(),
            owner(context),
            Pending {
                run_id: "r".to_owned(),
                card
            }
        ));
        id
    }

    fn sensitive() -> Checked {
        Checked::Sensitive {
            as_written: "written".to_owned(),
            cleaned: Some("cleaned".to_owned()),
        }
    }

    #[test]
    fn an_offer_is_spent_once_and_only_by_its_own_chat_and_id() {
        let store = WebSearchStore::default();
        let id = put(&store, "c", Checked::Plain("q".to_owned()));
        assert_eq!(store.answer(&owner("other"), &id, Choice::Search), None);
        assert_eq!(store.answer(&owner("c"), "wrong", Choice::Search), None);
        let mut stranger = owner("c");
        stranger.user_id = "v".to_owned();
        assert_eq!(store.answer(&stranger, &id, Choice::Search), None);
        assert!(store.answer(&owner("c"), &id, Choice::Search).is_some());
        assert_eq!(store.answer(&owner("c"), &id, Choice::Search), None);
    }

    #[test]
    fn each_button_sends_its_own_text_and_no_other_button_works() {
        let store = WebSearchStore::default();
        let id = put(&store, "c", sensitive());
        assert_eq!(store.answer(&owner("c"), &id, Choice::Search), None);
        let (run, answer) = store.answer(&owner("c"), &id, Choice::Cleaned).unwrap();
        assert_eq!(run, "r");
        assert_eq!(
            answer,
            Answer::Send {
                text: "cleaned".to_owned(),
                included_private: false
            }
        );
        let id = put(&store, "c", sensitive());
        let (_, answer) = store.answer(&owner("c"), &id, Choice::AsWritten).unwrap();
        assert_eq!(
            answer,
            Answer::Send {
                text: "written".to_owned(),
                included_private: true
            }
        );
        let id = put(&store, "c", Checked::Plain("q".to_owned()));
        assert_eq!(store.answer(&owner("c"), &id, Choice::AsWritten), None);
        assert_eq!(
            store.answer(&owner("c"), &id, Choice::Cancel).unwrap().1,
            Answer::Cancelled
        );
        assert!(!format!("{answer:?}").contains("written"));
    }

    #[test]
    fn a_new_message_or_a_lock_ends_the_card() {
        let store = WebSearchStore::default();
        let id = put(&store, "c", sensitive());
        store.new_message(&owner("c"));
        assert_eq!(store.answer(&owner("c"), &id, Choice::Cancel), None);
        let id = put(&store, "c", sensitive());
        store.clear_all();
        assert_eq!(store.answer(&owner("c"), &id, Choice::Cancel), None);
    }

    #[tokio::test]
    async fn a_running_detection_is_stopped_and_publishes_nothing() {
        let cancels: [fn(&WebSearchStore); 4] = [
            |s| {
                s.new_message(&owner("another chat"));
            },
            |s| s.clear_chat(&owner("c")),
            |s| s.clear_all(),
            |s| s.cancel_detection(),
        ];
        for cancel in cancels {
            let store = std::sync::Arc::new(WebSearchStore::default());
            let epoch = store.epoch();
            let (release, wait) = tokio::sync::oneshot::channel::<()>();
            let (done, mut dropped) = tokio::sync::oneshot::channel::<()>();
            let inside = store.clone();
            assert!(store.spawn_detection(epoch, async move {
                let _held = done;
                let _ = wait.await;
                inside.publish(
                    epoch,
                    owner("c"),
                    Pending {
                        run_id: "r".to_owned(),
                        card: Card::Notice(Notice::LocalOnly),
                    },
                );
            }));
            tokio::task::yield_now().await;
            cancel(&store);
            // The task is gone: its sender was dropped without the release.
            let gone = tokio::time::timeout(std::time::Duration::from_secs(5), &mut dropped).await;
            assert!(gone.expect("the detection must be dropped").is_err());
            assert!(release.send(()).is_err());
            assert_eq!(store.get(&owner("c")), None);
        }
    }

    #[test]
    fn a_detection_older_than_a_cancel_neither_starts_nor_publishes() {
        let store = WebSearchStore::default();
        let epoch = store.epoch();
        store.cancel_detection();
        assert!(!store.spawn_detection(epoch, async {}));
        assert!(!store.publish(
            epoch,
            owner("c"),
            Pending {
                run_id: "r".to_owned(),
                card: Card::Notice(Notice::LocalOnly)
            }
        ));
    }
}
