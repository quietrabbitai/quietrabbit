//! The CEF browsers that are still alive, so the app's exit can wait for them
//! to close before `cef::shutdown()` (items.id=992).
//!
//! `close_browser` only asks: CEF tears the browser down on its own UI thread
//! and says so with `on_before_close`. Panes and popups are listed here from
//! `on_after_created` until that call. A pane browser asked for and not yet
//! created is counted as well. A popup still being created is not: CEF opens
//! those itself, so one can be missed by the wait.
//!
//! Only the exit handler waits (`pane_host::wait_for_browsers_closed`).
//! Sign-out closes the panes without waiting.

use std::collections::BTreeMap;
use std::sync::{Condvar, Mutex};
use std::time::Duration;

use crate::cloud_chat_gpu_pane::lock_recover;

struct State<H> {
    /// By browser identifier, so a repeated call cannot count twice.
    open: BTreeMap<i32, H>,
    /// Pane browsers asked for and not yet created.
    coming: usize,
}

impl<H> State<H> {
    fn left(&self) -> usize {
        self.open.len() + self.coming
    }
}

/// `H` is what is kept of a browser: `cef::Browser` in the app.
pub struct Registry<H> {
    state: Mutex<State<H>>,
    changed: Condvar,
}

impl<H: Clone> Default for Registry<H> {
    fn default() -> Self {
        Self::new()
    }
}

impl<H: Clone> Registry<H> {
    pub const fn new() -> Self {
        Self {
            state: Mutex::new(State {
                open: BTreeMap::new(),
                coming: 0,
            }),
            changed: Condvar::new(),
        }
    }

    /// A pane browser is about to be asked for. Call before asking: it can be
    /// created before the call returns.
    pub fn asked(&self) {
        lock_recover(&self.state).coming += 1;
    }

    /// CEF refused the pane browser just asked for.
    pub fn refused(&self) {
        let mut state = lock_recover(&self.state);
        state.coming = state.coming.saturating_sub(1);
        drop(state);
        self.changed.notify_all();
    }

    /// A pane browser asked for has been created.
    pub fn pane_created(&self, id: i32, browser: H) {
        let mut state = lock_recover(&self.state);
        state.coming = state.coming.saturating_sub(1);
        state.open.insert(id, browser);
    }

    /// A popup's browser has been created.
    pub fn popup_created(&self, id: i32, browser: H) {
        lock_recover(&self.state).open.insert(id, browser);
    }

    pub fn closed(&self, id: i32) {
        // Released after the lock: the last reference can run CEF code.
        let browser = lock_recover(&self.state).open.remove(&id);
        self.changed.notify_all();
        drop(browser);
    }

    /// The browsers open now.
    pub fn open(&self) -> Vec<H> {
        lock_recover(&self.state).open.values().cloned().collect()
    }

    /// Waits until none is left, at most `bound`. Returns how many were left.
    /// Those are forgotten, so no reference is held into `cef::shutdown()` and
    /// a later wait does not count them again.
    pub fn wait_for_none(&self, bound: Duration) -> usize {
        let state = lock_recover(&self.state);
        let (mut state, _) = self
            .changed
            .wait_timeout_while(state, bound, |s| s.left() > 0)
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let left = state.left();
        let forgotten = std::mem::take(&mut state.open);
        state.coming = 0;
        drop(state);
        drop(forgotten);
        left
    }
}

/// The app's browsers.
pub static BROWSERS: Registry<cef::Browser> = Registry::new();

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{mpsc, Arc};

    const BOUND: Duration = Duration::from_millis(200);
    /// Long enough that only a wake-up can end the wait in time.
    const LONG: Duration = Duration::from_secs(60);

    /// Runs the wait on its own thread, so one that ignores its bound fails the
    /// test instead of hanging it.
    fn wait(registry: &Arc<Registry<()>>, bound: Duration) -> mpsc::Receiver<usize> {
        let (tx, rx) = mpsc::channel();
        let registry = registry.clone();
        std::thread::spawn(move || tx.send(registry.wait_for_none(bound)));
        rx
    }

    fn answer(rx: &mpsc::Receiver<usize>) -> usize {
        rx.recv_timeout(Duration::from_secs(20))
            .expect("the wait did not return")
    }

    #[test]
    fn with_nothing_open_it_returns_at_once() {
        let registry = Arc::new(Registry::new());
        assert_eq!(answer(&wait(&registry, LONG)), 0);
    }

    #[test]
    fn a_close_from_another_thread_ends_the_wait() {
        let registry = Arc::new(Registry::new());
        registry.popup_created(1, ());
        registry.popup_created(2, ());
        let waiting = wait(&registry, LONG);
        registry.closed(1);
        assert!(waiting.recv_timeout(BOUND).is_err(), "one is still open");
        registry.closed(2);
        assert_eq!(answer(&waiting), 0);
    }

    #[test]
    fn the_bound_ends_the_wait_and_what_was_left_is_not_counted_again() {
        let registry = Arc::new(Registry::new());
        registry.popup_created(1, ());
        registry.asked();
        assert_eq!(answer(&wait(&registry, BOUND)), 2);
        assert_eq!(answer(&wait(&registry, LONG)), 0);
        assert!(registry.open().is_empty(), "no reference is kept");
    }

    #[test]
    fn a_pane_asked_for_is_waited_for_until_it_closes() {
        let registry = Arc::new(Registry::new());
        registry.asked();
        let waiting = wait(&registry, LONG);
        assert!(waiting.recv_timeout(BOUND).is_err(), "not yet created");
        registry.pane_created(1, ());
        assert!(waiting.recv_timeout(BOUND).is_err(), "not yet closed");
        registry.closed(1);
        assert_eq!(answer(&waiting), 0);
    }

    #[test]
    fn a_refused_pane_is_not_waited_for() {
        let registry = Arc::new(Registry::new());
        registry.asked();
        registry.refused();
        assert_eq!(answer(&wait(&registry, LONG)), 0);
    }

    #[test]
    fn unknown_and_repeated_calls_leave_the_count_right() {
        let registry = Arc::new(Registry::new());
        registry.closed(7);
        registry.refused();
        registry.popup_created(1, ());
        registry.popup_created(1, ());
        registry.closed(1);
        registry.closed(1);
        assert_eq!(answer(&wait(&registry, LONG)), 0);
        registry.asked();
        assert_eq!(answer(&wait(&registry, BOUND)), 1, "nothing went below 0");
    }

    /// The handlers need a running app (an `AppHandle`), so a textual check:
    /// each lists its browser and takes it off again.
    #[test]
    fn the_pane_and_popup_handlers_list_their_browsers() {
        let src = include_str!("render.rs");
        for (builder, created) in [
            ("LifeSpanHandlerBuilder", "BROWSERS.pane_created("),
            ("PopupLifeSpanHandlerBuilder", "BROWSERS.popup_created("),
        ] {
            let handler = src
                .split(&format!("pub(crate) struct {builder} {{"))
                .nth(1)
                .unwrap()
                .split(&format!("\nimpl {builder} {{"))
                .next()
                .unwrap();
            let after = handler.split("fn on_after_created(").nth(1).unwrap();
            let after = after.split("\n        }").next().unwrap();
            let closing = handler.split("fn on_before_close(").nth(1).unwrap();
            let closing = closing.split("\n        }").next().unwrap();
            // Listed before the send, which can close it (mailbox.rs).
            let listed = after.find(created).expect(builder);
            assert!(listed < after.find(".send(").unwrap(), "{builder}");
            assert!(closing.contains("BROWSERS.closed("), "{builder}");
        }

        let host = include_str!("pane_host.rs");
        let asked = host.find("BROWSERS.asked();").unwrap();
        let create = host.find("= cef::browser_host_create_browser(").unwrap();
        assert!(asked < create);
        assert!(host[create..].contains("BROWSERS.refused();"));
    }

    /// Sign-out calls `close_all_panes` too and must not block the main thread.
    #[test]
    fn only_the_exit_waits() {
        let host = include_str!("pane_host.rs");
        let close_all = host.split("\npub fn close_all_panes() {").nth(1).unwrap();
        let close_all = close_all.split("\n}").next().unwrap();
        for call in ["wait_for", "wait_timeout", "BROWSERS"] {
            assert!(!close_all.contains(call), "{call}: {close_all}");
        }
        assert!(!include_str!("session_hygiene.rs").contains("wait_for_browsers_closed"));
    }
}
