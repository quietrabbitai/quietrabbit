//! items.id=1076: the app's side of `page_field.rs`. One `FieldSurface` per
//! pane or popup browser turns what its page process says into the kind the
//! frontend is told.
//!
//! THE PAGE PROCESS IS NOT TRUSTED. A page that has taken it over can send any
//! of the messages at any rate. All that buys is the wrong typing help in its
//! own pane or popup: only the message's name is read (never an argument), a
//! surface is fixed when its browser is made, a change is all that reaches the
//! frontend, at most `CHANGES_PER_SECOND` of them, and nothing is logged.
//!
//! UNKNOWN IS SENSITIVE: before the first report, after a new page, after the
//! page process ends, and for a `qr.field.` message of no known name.

use super::cache_gate::GatedCache;
use super::{lock_recover, page_field, PaneKey};
use crate::commands::cloud_chat_pane::{FieldKind, PaneFieldKindPayload};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

/// More changes than a person makes. Past this the surface holds `Sensitive`
/// until the second is over.
const CHANGES_PER_SECOND: u32 = 20;

/// What each open pane and popup was last told, for a view that mounts later.
static PANE_KINDS: LazyLock<GatedCache<PaneFieldKindPayload>> = LazyLock::new(GatedCache::new);
static POPUP_KINDS: LazyLock<GatedCache<PaneFieldKindPayload>> = LazyLock::new(GatedCache::new);
/// Orders a payload read by command against one that arrives as an event.
static NEXT_SEQ: AtomicU32 = AtomicU32::new(1);

fn cache(popup: bool) -> &'static GatedCache<PaneFieldKindPayload> {
    if popup {
        &POPUP_KINDS
    } else {
        &PANE_KINDS
    }
}

/// The kind a pane (or its popup) has now; `Sensitive` with `seq` 0 when
/// nothing was ever said.
pub fn current(provider_id: &str, popup: bool) -> PaneFieldKindPayload {
    cache(popup)
        .get(&provider_id.to_owned())
        .unwrap_or_else(|| PaneFieldKindPayload {
            provider_id: provider_id.to_owned(),
            popup,
            kind: FieldKind::Sensitive,
            seq: 0,
        })
}

/// The browser of `generation` is closed: nothing more is taken from it.
pub fn forget(key: &PaneKey, popup: bool, generation: u64) {
    cache(popup).retire(key, generation);
}

struct State {
    kind: FieldKind,
    /// The frame whose focused box `kind` is of.
    holder: Option<String>,
    second: Instant,
    changes: u32,
}

impl State {
    fn new(now: Instant) -> Self {
        Self {
            kind: FieldKind::Sensitive,
            holder: None,
            second: now,
            changes: 0,
        }
    }

    /// A message from the frame `frame`. Returns the new kind if it changed.
    fn report(&mut self, frame: &str, name: &str, now: Instant) -> Option<FieldKind> {
        let kind = match name {
            page_field::LEFT => {
                if self.holder.as_deref() != Some(frame) {
                    return None;
                }
                self.holder = None;
                FieldKind::Sensitive
            }
            page_field::ORDINARY => {
                self.holder = Some(frame.to_owned());
                FieldKind::Ordinary
            }
            _ => {
                self.holder = Some(frame.to_owned());
                FieldKind::Sensitive
            }
        };
        if now.duration_since(self.second) >= Duration::from_secs(1) {
            self.second = now;
            self.changes = 0;
        }
        if kind == self.kind {
            return None;
        }
        // Turning sensitive is never refused; turning ordinary is.
        if kind == FieldKind::Ordinary && self.changes >= CHANGES_PER_SECOND {
            return None;
        }
        self.changes = self.changes.saturating_add(1);
        self.kind = kind;
        Some(kind)
    }

    /// A new page, or no page: not subject to the rate.
    fn reset(&mut self) -> Option<FieldKind> {
        self.holder = None;
        let changed = self.kind != FieldKind::Sensitive;
        self.kind = FieldKind::Sensitive;
        changed.then_some(FieldKind::Sensitive)
    }
}

/// Where a change goes: the frontend, or a test.
pub type Sink = Arc<dyn Fn(&PaneFieldKindPayload) + Send + Sync>;

/// One pane's or popup's browser.
#[derive(Clone)]
pub struct FieldSurface {
    key: PaneKey,
    popup: bool,
    generation: u64,
    state: Arc<Mutex<State>>,
    sink: Sink,
}

impl FieldSurface {
    pub fn new(key: PaneKey, popup: bool, generation: u64, sink: Sink) -> Self {
        Self {
            key,
            popup,
            generation,
            state: Arc::new(Mutex::new(State::new(Instant::now()))),
            sink,
        }
    }

    /// `Client::on_process_message_received`: true if the message is this
    /// module's. Its arguments are never read.
    pub fn on_message(
        &self,
        frame: Option<&mut cef::Frame>,
        message: Option<&mut cef::ProcessMessage>,
    ) -> bool {
        use cef::{CefString, ImplFrame, ImplProcessMessage};
        let Some(message) = message else {
            return false;
        };
        let name = CefString::from(&message.name()).to_string();
        if !name.starts_with("qr.field.") {
            return false;
        }
        if let Some(frame) = frame {
            let frame = CefString::from(&frame.identifier()).to_string();
            let changed = lock_recover(&self.state).report(&frame, &name, Instant::now());
            self.tell(changed);
        }
        true
    }

    /// `LoadHandler::on_load_start`: a new document in the main frame.
    pub fn on_load_start(&self, frame: Option<&mut cef::Frame>) {
        use cef::ImplFrame;
        if frame.is_some_and(|f| f.is_main() != 0) {
            self.reset();
        }
    }

    /// The page process ended (`on_render_process_terminated`).
    pub fn reset(&self) {
        let changed = lock_recover(&self.state).reset();
        self.tell(changed);
    }

    /// Says what a browser just made is: not known. Without it a view still
    /// holding the last browser's "ordinary" would hear nothing until a change,
    /// and a first password box is no change.
    pub fn announce(&self) {
        let kind = lock_recover(&self.state).kind;
        self.tell(Some(kind));
    }

    fn tell(&self, changed: Option<FieldKind>) {
        let Some(kind) = changed else {
            return;
        };
        let payload = PaneFieldKindPayload {
            provider_id: self.key.clone(),
            popup: self.popup,
            kind,
            seq: NEXT_SEQ.fetch_add(1, Ordering::Relaxed),
        };
        // Refused once this browser is closed: its key may be another's now.
        if cache(self.popup).put(&self.key, self.generation, payload.clone()) {
            (self.sink)(&payload);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use FieldKind::{Ordinary, Sensitive};

    #[test]
    fn left_counts_only_from_the_frame_that_holds_the_box() {
        let now = Instant::now();
        let mut s = State::new(now);
        assert_eq!(s.kind, Sensitive);
        assert_eq!(s.report("main", page_field::ORDINARY, now), Some(Ordinary));
        // The frame that lost the focus answers after the one that got it.
        assert_eq!(s.report("child", page_field::ORDINARY, now), None);
        assert_eq!(s.report("main", page_field::LEFT, now), None);
        assert_eq!(s.kind, Ordinary);
        assert_eq!(s.report("child", page_field::LEFT, now), Some(Sensitive));
    }

    #[test]
    fn a_name_no_one_knows_is_sensitive() {
        let now = Instant::now();
        let mut s = State::new(now);
        s.report("main", page_field::ORDINARY, now);
        assert_eq!(s.report("main", "qr.field.", now), Some(Sensitive));
    }

    #[test]
    fn a_flood_ends_up_sensitive_and_only_for_that_second() {
        let now = Instant::now();
        let mut s = State::new(now);
        let sent = (0..10_000)
            .filter_map(|n| {
                let name = if n % 2 == 0 {
                    page_field::ORDINARY
                } else {
                    page_field::SENSITIVE
                };
                s.report("main", name, now)
            })
            .count();
        assert!(sent <= CHANGES_PER_SECOND as usize + 1, "{sent}");
        assert_eq!(s.kind, Sensitive);
        let later = now + Duration::from_secs(1);
        assert_eq!(
            s.report("main", page_field::ORDINARY, later),
            Some(Ordinary)
        );
    }

    #[test]
    fn a_reset_is_sensitive_and_forgets_the_holding_frame() {
        let now = Instant::now();
        let mut s = State::new(now);
        s.report("main", page_field::ORDINARY, now);
        assert_eq!(s.reset(), Some(Sensitive));
        assert_eq!(s.reset(), None);
        assert_eq!(s.report("main", page_field::LEFT, now), None);
    }

    #[test]
    fn a_new_browser_says_it_is_not_known() {
        let told: Arc<Mutex<Vec<FieldKind>>> = Arc::default();
        let sink = told.clone();
        let surface = FieldSurface::new(
            "field-test-new".to_owned(),
            false,
            20,
            Arc::new(move |p| lock_recover(&sink).push(p.kind)),
        );
        surface.announce();
        assert_eq!(*lock_recover(&told), [Sensitive]);
    }

    #[test]
    fn a_closed_browser_is_not_heard_and_one_surface_never_speaks_for_another() {
        let told: Arc<Mutex<Vec<PaneFieldKindPayload>>> = Arc::default();
        let surface = |key: &str, popup, generation| {
            let told = told.clone();
            FieldSurface::new(
                key.to_owned(),
                popup,
                generation,
                Arc::new(move |p| lock_recover(&told).push(p.clone())),
            )
        };
        let key = "field-test-a".to_owned();
        let pane = surface(&key, false, 10);
        pane.tell(Some(Ordinary));
        assert_eq!(current(&key, false).kind, Ordinary);
        assert_eq!(current(&key, true).kind, Sensitive);
        assert_eq!(current("field-test-b", false).kind, Sensitive);
        forget(&key, false, 10);
        pane.tell(Some(Ordinary));
        assert_eq!(current(&key, false).kind, Sensitive);
        assert_eq!(lock_recover(&told).len(), 1);
        surface(&key, false, 11).tell(Some(Ordinary));
        assert_eq!(lock_recover(&told).len(), 2);
        let seqs: Vec<u32> = lock_recover(&told).iter().map(|p| p.seq).collect();
        assert!(seqs[1] > seqs[0]);
    }
}
