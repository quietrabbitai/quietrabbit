//! Clearing a pane's site data (items.id=622).
//!
//! Deleting the cookie jar does not touch the rest of what a provider's page
//! stores in CEF's one global profile: localStorage, IndexedDB, Cache Storage
//! and service workers. A canary written to each survived a sign-out in the
//! items.id=622 step 0 run. The DevTools protocol can clear them per origin
//! (`Storage.clearDataForOrigin`, measured to clear all four on a page target;
//! sessionStorage goes with the browser; cookies are left out, see
//! `STORAGE_TYPES_WITHOUT_COOKIES`), so this module
//!
//! - remembers which origins each pane has loaded (`note_origin`, fed by the
//!   pane's and its popup's load handlers, plus the provider's launch origin;
//!   kept until a clear that covered them is confirmed, `forget_origins`), and
//! - sends those clears, and `Network.clearBrowserCache`, through a pane's
//!   `BrowserHost` (`request_clear`), reporting when every answer has come back
//!   (`Tracker`), so the caller can close the panes after. It runs when an
//!   account's key leaves, not when a single pane closes: a provider's
//!   localStorage survives a pane being closed while another is open and
//!   reopened by the same account. Closing the LAST open pane clears every
//!   recorded origin too (`clear_all_then_close`), so nothing is left behind
//!   when no pane remains to reach it through.
//!
//! Everything touching CEF runs on the GTK main thread, like the rest of
//! `pane_host`; the origin map is plain data behind a mutex.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
#[cfg(target_os = "linux")]
use std::time::{Duration, Instant};

use cef::rc::Rc as _;
use cef::{
    dictionary_value_create, wrap_dev_tools_message_observer, Browser, BrowserHost, CefString,
    DevToolsMessageObserver, ImplBrowserHost, ImplDevToolsMessageObserver, ImplDictionaryValue,
    Registration, WrapDevToolsMessageObserver,
};
use tokio::sync::oneshot;

#[cfg(target_os = "linux")]
use super::platform::PaneSurface;
use super::{lock_recover, PaneKey};

/// The `storageTypes` of every `Storage.clearDataForOrigin`: all site data but
/// cookies. `"all"` includes cookies, and clearing them here deleted a provider's
/// session cookie from the jar before the pane-close persist (and a snapshot)
/// could write it to the encrypted store: a cookie set within one snapshot
/// interval of the last pane closing never came back (measured, items.id=622).
/// Cookies are the jar's business: the persist on close and the 30 s snapshot
/// keep them, and the key-leave cleanup deletes the jar itself.
const STORAGE_TYPES_WITHOUT_COOKIES: &str = "appcache,file_systems,indexeddb,local_storage,\
     shader_cache,websql,service_workers,cache_storage";

/// Distinct origins remembered across every pane, popups included, until a
/// confirmed clear. DevTools has no "every origin" clear, so an origin that is
/// not listed could never be cleared: a frame whose origin cannot be listed is
/// not loaded at all (`may_load`, called from every frame's `on_before_browse`).
/// items.id=1025 (M-13): was 512 per pane, past which origins loaded anyway and
/// kept their site data until the app quit. A provider's chat page and its
/// sign-in use a few dozen; this bound only keeps a runaway page from growing
/// the list without limit (about 300 KB at most).
const MAX_ORIGINS_TOTAL: usize = 4096;

/// Origins refused because the list was full, since the last clear.
static ORIGINS_NOT_RECORDED: AtomicUsize = AtomicUsize::new(0);

static ORIGINS: Mutex<Option<OriginBook>> = Mutex::new(None);

/// What `OriginBook::record` did with a URL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recorded {
    /// Not an http(s) URL: it has no site data to clear.
    NoOrigin,
    /// Listed (now or already), so a clear will reach it.
    Listed,
    /// New, and the list is full: it must not load.
    Full,
}

/// Which pane loaded which origin. Plain data, so the cap can be tested with a
/// small one.
#[derive(Debug)]
pub struct OriginBook {
    by_pane: HashMap<PaneKey, BTreeSet<String>>,
    cap: usize,
}

impl OriginBook {
    pub fn new(cap: usize) -> Self {
        Self {
            by_pane: HashMap::new(),
            cap,
        }
    }

    fn is_listed(&self, origin: &str) -> bool {
        self.by_pane.values().any(|set| set.contains(origin))
    }

    fn distinct(&self) -> usize {
        self.all().len()
    }

    /// List `url`'s origin under `key`, unless the list is full and the origin
    /// is new everywhere.
    pub fn record(&mut self, key: &str, url: &str) -> Recorded {
        let Some(origin) = origin_of(url) else {
            return Recorded::NoOrigin;
        };
        if !self.is_listed(&origin) && self.distinct() >= self.cap {
            return Recorded::Full;
        }
        self.by_pane
            .entry(key.to_owned())
            .or_default()
            .insert(origin);
        Recorded::Listed
    }

    pub fn for_pane(&self, key: &str) -> Vec<String> {
        self.by_pane
            .get(key)
            .map(|s| s.iter().cloned().collect())
            .unwrap_or_default()
    }

    pub fn all(&self) -> Vec<String> {
        let set: BTreeSet<&String> = self.by_pane.values().flatten().collect();
        set.into_iter().cloned().collect()
    }

    pub fn forget_pane(&mut self, key: &str) {
        self.by_pane.remove(key);
    }

    pub fn forget(&mut self, cleared: &[String]) {
        for set in self.by_pane.values_mut() {
            for origin in cleared {
                set.remove(origin);
            }
        }
        self.by_pane.retain(|_, set| !set.is_empty());
    }
}

fn record(key: &str, url: &str) -> Recorded {
    let mut book = lock_recover(&ORIGINS);
    let recorded = book
        .get_or_insert_with(|| OriginBook::new(MAX_ORIGINS_TOTAL))
        .record(key, url);
    if recorded == Recorded::Full {
        ORIGINS_NOT_RECORDED.fetch_add(1, Ordering::Relaxed);
    }
    recorded
}

/// Whether closing the last open pane clears the site data of every recorded
/// origin. Switched off while all panes are closed at once (key leave, which has
/// already cleared and waited; app exit, which must not start new work).
static CLEAR_ON_LAST_CLOSE: AtomicBool = AtomicBool::new(true);

#[cfg(target_os = "linux")]
/// How long a last pane's browser is kept alive for the clear to be answered.
const CLOSE_WAIT: Duration = Duration::from_millis(1500);

#[cfg(target_os = "linux")]
/// How often the main loop checks whether the answers are in.
const CLOSE_POLL: Duration = Duration::from_millis(25);

/// First DevTools message id handed out; each call takes the next, process-wide,
/// so a result is never mistaken for another pane's.
static NEXT_MESSAGE_ID: AtomicI32 = AtomicI32::new(1000);

/// `scheme://host[:port]` of an http(s) URL, lower-cased; `None` for anything
/// else (about:blank, data:, blob:, file:, malformed).
pub fn origin_of(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    let authority = rest.split(['/', '?', '#']).next()?;
    // drop userinfo
    let authority = authority.rsplit('@').next()?;
    if authority.is_empty()
        || !authority
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':' | b'[' | b']'))
    {
        return None;
    }
    Some(format!("{scheme}://{}", authority.to_ascii_lowercase()))
}

/// Remember the origin of `url` as one `key`'s pane, or its popup, has loaded.
/// Called after a load; `may_load` has already listed it before the load began.
pub fn note_origin(key: &str, url: &str) {
    let _ = record(key, url);
}

/// items.id=1025 (M-13): whether a frame of `key`'s pane or popup may start
/// loading `url`. Lists its origin first, so a clear can reach whatever the
/// frame stores; refuses only when the origin is new and the list is full.
pub fn may_load(key: &str, url: &str) -> bool {
    record(key, url) != Recorded::Full
}

/// How many loads were refused because the list was full since the last
/// confirmed clear.
pub fn origins_not_recorded() -> usize {
    ORIGINS_NOT_RECORDED.load(Ordering::Relaxed)
}

/// The origins remembered for `key`, in a stable order.
pub fn origins_for(key: &str) -> Vec<String> {
    lock_recover(&ORIGINS)
        .as_ref()
        .map(|b| b.for_pane(key))
        .unwrap_or_default()
}

/// Every origin any pane has loaded, deduplicated, in a stable order.
pub fn all_origins() -> Vec<String> {
    lock_recover(&ORIGINS)
        .as_ref()
        .map(OriginBook::all)
        .unwrap_or_default()
}

/// Forget `key`'s origins. Not called when a pane closes: its site data stays
/// until a key leaves, and the cleanup then needs the origin.
#[cfg(test)]
pub fn forget(key: &str) {
    if let Some(book) = lock_recover(&ORIGINS).as_mut() {
        book.forget_pane(key);
    }
}

/// Forget `cleared`, the origins a confirmed clear covered, from every pane's
/// list; origins recorded since the clear was sent stay. Called only once the
/// clear has been answered (audit M-13): an unconfirmed clear leaves the list
/// as it is, so the next clear (the last pane closing, or the next key leave)
/// sends those origins again.
pub fn forget_origins(cleared: &[String]) {
    if let Some(book) = lock_recover(&ORIGINS).as_mut() {
        book.forget(cleared);
    }
    ORIGINS_NOT_RECORDED.store(0, Ordering::Relaxed);
}

/// Log, without naming any host, that loads were refused because the list of
/// origins to clear was full.
pub fn warn_if_origins_not_recorded() {
    let missed = origins_not_recorded();
    if missed > 0 {
        log::warn!(
            "cloud_chat_gpu_pane::site_data: {missed} frame load(s) refused because the list of \
             {MAX_ORIGINS_TOTAL} origins to clear was full"
        );
    }
}

/// How long a new pane's first page waits for site data left from an earlier
/// session to be cleared. Measured clears answer in milliseconds (items.id=622).
#[cfg(target_os = "linux")]
pub const FIRST_LOAD_CLEAR_WAIT: Duration = Duration::from_millis(3000);

/// items.id=1025 (M-13): whether a pane being opened must clear listed site
/// data before its first page loads. Origins still listed with no other pane
/// open are left from an earlier session: a key that left with no pane to
/// clear through, or a last-pane clear that was not answered. A new pane (maybe
/// for another account) must not load a page over them. With another pane
/// open, the same account is still using them, so they stay.
pub fn must_clear_before_first_load(other_panes_open: usize, origins_listed: usize) -> bool {
    other_panes_open == 0 && origins_listed > 0
}

/// Where a first-load clear stands.
#[derive(Debug, PartialEq, Eq)]
pub enum FirstLoad {
    Waiting,
    /// Every call was answered: the page may load. The origins are forgotten.
    Cleared,
    /// No answer in time: the page must not load.
    NotCleared,
}

/// A clear sent before a new pane's first page load, polled each render tick.
pub struct FirstLoadClear {
    origins: Vec<String>,
    done: oneshot::Receiver<()>,
    deadline: std::time::Instant,
}

impl FirstLoadClear {
    /// Wraps a clear already sent for `origins`, answered through `done`.
    pub fn new(
        origins: Vec<String>,
        done: oneshot::Receiver<()>,
        deadline: std::time::Instant,
    ) -> Self {
        Self {
            origins,
            done,
            deadline,
        }
    }

    pub fn poll(&mut self, now: std::time::Instant) -> FirstLoad {
        match self.done.try_recv() {
            Ok(()) => {
                // Only now is it safe to stop remembering them (audit M-13).
                forget_origins(&self.origins);
                FirstLoad::Cleared
            }
            // The tracker went away without firing: nothing confirmed.
            Err(oneshot::error::TryRecvError::Closed) => FirstLoad::NotCleared,
            Err(oneshot::error::TryRecvError::Empty) if now >= self.deadline => {
                FirstLoad::NotCleared
            }
            Err(oneshot::error::TryRecvError::Empty) => FirstLoad::Waiting,
        }
    }
}

/// Whether a pane that just left `PaneManager` should clear all site data:
/// it was the last one open and the close is not part of closing every pane.
/// A single close while another pane is open never clears: the account keeps
/// its provider storage while it is still using Cloud Chat.
pub fn should_clear_on_close(panes_left_open: usize) -> bool {
    panes_left_open == 0 && CLEAR_ON_LAST_CLOSE.load(Ordering::SeqCst)
}

/// Held while every pane is being closed at once; dropping it restores the
/// last-pane clear.
pub struct LastCloseClearSuppressed(());

pub fn suppress_last_close_clear() -> LastCloseClearSuppressed {
    CLEAR_ON_LAST_CLOSE.store(false, Ordering::SeqCst);
    LastCloseClearSuppressed(())
}

impl Drop for LastCloseClearSuppressed {
    fn drop(&mut self) {
        CLEAR_ON_LAST_CLOSE.store(true, Ordering::SeqCst);
    }
}

/// Clear the cache and the site data of every origin any pane loaded this
/// session through `host`, then close `host`'s browser once the answers are in
/// (or after [`CLOSE_WAIT`]): the clear needs the browser alive, and closing it
/// at once could drop calls still in flight. Main thread only. The pane is
/// already gone from the UI; the browser lingers for milliseconds.
#[cfg(target_os = "linux")]
pub(super) fn clear_all_then_close(host: BrowserHost, surface: &dyn PaneSurface) {
    let (tracker, mut done) = Tracker::new();
    let origins = all_origins();
    warn_if_origins_not_recorded();
    request_clear(&host, &origins, &tracker);
    tracker.release();
    let started = Instant::now();
    let deadline = started + CLOSE_WAIT;
    surface.run_on_main_every(CLOSE_POLL, Box::new(move || {
        let answered = match done.try_recv() {
            Ok(()) => true,
            Err(oneshot::error::TryRecvError::Closed) => true,
            Err(oneshot::error::TryRecvError::Empty) => false,
        };
        if answered || Instant::now() >= deadline {
            if answered {
                log::info!(
                    "cloud_chat_gpu_pane::site_data: last pane closing, site data of {} origin(s) \
                     cleared in {:?}",
                    origins.len(),
                    started.elapsed()
                );
                // Only now is it safe to stop remembering them (audit M-13).
                forget_origins(&origins);
            } else {
                log::warn!(
                    "cloud_chat_gpu_pane::site_data: site data clear not confirmed in {CLOSE_WAIT:?}, \
                     closing the browser anyway; the origins stay listed for the next clear"
                );
            }
            host.close_browser(true as _);
            false
        } else {
            true
        }
    }));
}

/// Reports once every DevTools clear sent for it has been answered.
pub struct Tracker {
    remaining: AtomicUsize,
    done: Mutex<Option<oneshot::Sender<()>>>,
    /// Keeps each observer registered until the last answer.
    registrations: Mutex<Vec<Registration>>,
}

impl Tracker {
    /// A tracker that fires its receiver when it is told nothing is pending.
    /// Start it at 1 (a hold released by [`Tracker::release`]) so answers that
    /// arrive while messages are still being sent cannot finish it early.
    pub fn new() -> (Arc<Self>, oneshot::Receiver<()>) {
        let (tx, rx) = oneshot::channel();
        (
            Arc::new(Self {
                remaining: AtomicUsize::new(1),
                done: Mutex::new(Some(tx)),
                registrations: Mutex::new(Vec::new()),
            }),
            rx,
        )
    }

    fn add(&self, n: usize) {
        self.remaining.fetch_add(n, Ordering::SeqCst);
    }

    fn one_done(&self) {
        if self.remaining.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.finish();
        }
    }

    /// Drop the initial hold; fires if nothing is outstanding.
    pub fn release(&self) {
        self.one_done();
    }

    fn finish(&self) {
        if let Some(tx) = lock_recover(&self.done).take() {
            let _ = tx.send(());
        }
        lock_recover(&self.registrations).clear();
    }
}

wrap_dev_tools_message_observer! {
    struct ClearObserver {
        ids: Arc<Mutex<HashSet<i32>>>,
        tracker: Arc<Tracker>,
    }

    impl DevToolsMessageObserver {
        fn on_dev_tools_method_result(
            &self,
            _browser: Option<&mut Browser>,
            message_id: std::os::raw::c_int,
            success: std::os::raw::c_int,
            _result: Option<&[u8]>,
        ) {
            if lock_recover(&self.ids).remove(&message_id) {
                if success == 0 {
                    log::warn!(
                        "cloud_chat_gpu_pane::site_data: DevTools message {message_id} failed"
                    );
                }
                self.tracker.one_done();
            }
        }
    }
}

/// One DevTools call: a method and, for `Storage.clearDataForOrigin`, its origin.
struct Call {
    method: &'static str,
    origin: Option<String>,
}

fn calls_for(origins: &[String]) -> Vec<Call> {
    let mut calls = vec![Call {
        method: "Network.clearBrowserCache",
        origin: None,
    }];
    calls.extend(origins.iter().map(|o| Call {
        method: "Storage.clearDataForOrigin",
        origin: Some(o.clone()),
    }));
    calls
}

/// Ask `host`'s browser to clear its cache and, for each of `origins`, all of
/// that origin's site data (the profile is global, so any pane's browser can
/// reach every origin). `tracker` is told as each call is answered.
///
/// `execute_dev_tools_method` returns the message id only when called on CEF's
/// UI thread; from any other thread (this one is GTK's main thread, and CEF runs
/// its own UI thread) it posts the call there and returns 0. So the return
/// value says nothing about whether the call was submitted, and a 0 is not a
/// refusal: the only confirmation is the observer's answer, and the caller's
/// timeout covers one that never comes.
pub fn request_clear(host: &BrowserHost, origins: &[String], tracker: &Arc<Tracker>) {
    let calls = calls_for(origins);
    let ids: Vec<i32> = calls
        .iter()
        .map(|_| NEXT_MESSAGE_ID.fetch_add(1, Ordering::SeqCst))
        .collect();

    // Counted and registered before anything is sent: answers arrive on CEF's
    // UI thread while this thread is still sending.
    tracker.add(ids.len());
    let pending = Arc::new(Mutex::new(ids.iter().copied().collect::<HashSet<i32>>()));
    let mut observer = ClearObserver::new(pending, tracker.clone());
    if let Some(registration) = host.add_dev_tools_message_observer(Some(&mut observer)) {
        lock_recover(&tracker.registrations).push(registration);
    }

    for (call, id) in calls.iter().zip(&ids) {
        let mut params = None;
        if let Some(origin) = &call.origin {
            params = dictionary_value_create();
            let Some(dict) = params.as_ref() else {
                // Nothing was sent, so no answer will come: settle it here.
                log::warn!(
                    "cloud_chat_gpu_pane::site_data: could not build the parameters for {origin}"
                );
                tracker.one_done();
                continue;
            };
            dict.set_string(
                Some(&CefString::from("origin")),
                Some(&CefString::from(origin.as_str())),
            );
            dict.set_string(
                Some(&CefString::from("storageTypes")),
                Some(&CefString::from(STORAGE_TYPES_WITHOUT_COOKIES)),
            );
        }
        let _ = host.execute_dev_tools_method(
            *id,
            Some(&CefString::from(call.method)),
            params.as_mut(),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origins_are_scheme_host_and_port_only() {
        assert_eq!(
            origin_of("https://duck.ai/"),
            Some("https://duck.ai".into())
        );
        assert_eq!(
            origin_of("https://Chat.OpenAI.com/c/abc?x=1#y"),
            Some("https://chat.openai.com".into())
        );
        assert_eq!(
            origin_of("http://localhost:8080/a"),
            Some("http://localhost:8080".into())
        );
        assert_eq!(
            origin_of("https://user:pw@claude.ai/chats"),
            Some("https://claude.ai".into())
        );
        assert_eq!(
            origin_of("https://[::1]:443/"),
            Some("https://[::1]:443".into())
        );
    }

    #[test]
    fn non_web_and_malformed_urls_have_no_origin() {
        for url in [
            "about:blank",
            "data:text/html,hi",
            "blob:https://a.com/uuid",
            "file:///etc/passwd",
            "chrome://version",
            "https://",
            "https:///path",
            "https://bad host/",
            "https://a.com\\evil",
            "",
            "duck.ai",
        ] {
            assert_eq!(origin_of(url), None, "{url}");
        }
    }

    #[test]
    fn origins_are_kept_per_pane_deduplicated_and_forgotten() {
        let (a, b) = ("site-data-test-a", "site-data-test-b");
        forget(a);
        forget(b);
        note_origin(a, "https://duck.ai/x");
        note_origin(a, "https://duck.ai/y");
        note_origin(a, "https://improving.duckduckgo.com/e");
        note_origin(a, "about:blank");
        note_origin(b, "https://claude.ai/");
        assert_eq!(
            origins_for(a),
            vec![
                "https://duck.ai".to_owned(),
                "https://improving.duckduckgo.com".to_owned()
            ]
        );
        assert_eq!(origins_for(b), vec!["https://claude.ai".to_owned()]);
        forget(a);
        assert!(origins_for(a).is_empty());
        assert_eq!(
            origins_for(b).len(),
            1,
            "forgetting one pane leaves the other's"
        );
        forget(b);
    }

    #[test]
    fn all_origins_is_the_union_across_panes_and_survives_a_pane_going_away() {
        let (a, b) = ("site-data-test-union-a", "site-data-test-union-b");
        note_origin(a, "https://union-a.example/x");
        note_origin(b, "https://union-b.example/y");
        note_origin(b, "https://union-a.example/z");
        let all = all_origins();
        assert_eq!(
            all.iter()
                .filter(|o| *o == "https://union-a.example")
                .count(),
            1
        );
        assert!(all.contains(&"https://union-b.example".to_owned()));
        let sorted = {
            let mut v = all.clone();
            v.sort();
            v
        };
        assert_eq!(all, sorted, "stable order");
        // closing a pane does not forget its origins: the key-leave cleanup needs them
        assert!(all_origins().contains(&"https://union-a.example".to_owned()));
        forget(a);
        forget(b);
    }

    #[test]
    fn past_the_cap_a_new_origin_is_refused_and_a_listed_one_still_loads() {
        let mut book = OriginBook::new(3);
        for i in 0..3 {
            assert_eq!(
                book.record("p", &format!("https://h{i}.example/")),
                Recorded::Listed
            );
        }
        assert_eq!(book.record("p", "https://h3.example/"), Recorded::Full);
        assert_eq!(
            book.record("q", "https://h4.example/"),
            Recorded::Full,
            "the cap is total"
        );
        // Listed already (by any pane): loads, and nothing grows.
        assert_eq!(
            book.record("p", "https://h0.example/again"),
            Recorded::Listed
        );
        assert_eq!(book.record("q", "https://h1.example/"), Recorded::Listed);
        assert_eq!(book.all().len(), 3);
        assert_eq!(book.record("p", "about:blank"), Recorded::NoOrigin);
        // A confirmed clear makes room again.
        book.forget(&["https://h2.example".to_owned()]);
        assert_eq!(book.record("p", "https://h3.example/"), Recorded::Listed);
    }

    #[test]
    fn every_origin_a_page_may_load_is_listed_for_the_clear() {
        // items.id=1025 (M-13): on 9a9f2b9 origins past 512 per pane loaded and
        // were never listed, so their site data survived every clear.
        let key = "site-data-test-past-512";
        forget(key);
        for i in 0..600 {
            let url = format!("https://past{i}.example/");
            assert!(may_load(key, &url), "{url}");
        }
        let listed = origins_for(key);
        assert_eq!(listed.len(), 600, "every origin allowed to load is listed");
        forget(key);
    }

    #[test]
    fn a_new_pane_clears_left_over_site_data_before_its_first_page() {
        assert!(
            must_clear_before_first_load(0, 1),
            "left from an earlier session"
        );
        assert!(!must_clear_before_first_load(0, 0), "nothing listed");
        assert!(
            !must_clear_before_first_load(1, 5),
            "another pane is using them"
        );
    }

    #[tokio::test]
    async fn a_first_load_clear_lets_the_page_load_only_once_answered() {
        let now = std::time::Instant::now();
        let later = now + std::time::Duration::from_secs(10);

        let (tracker, done) = Tracker::new();
        tracker.add(1);
        let mut clear = FirstLoadClear::new(vec![], done, later);
        tracker.release();
        assert_eq!(
            clear.poll(now),
            FirstLoad::Waiting,
            "one answer outstanding"
        );
        tracker.one_done();
        assert_eq!(clear.poll(now), FirstLoad::Cleared);

        let (tracker, done) = Tracker::new();
        tracker.add(1);
        tracker.release();
        let mut clear = FirstLoadClear::new(vec![], done, later);
        assert_eq!(
            clear.poll(later),
            FirstLoad::NotCleared,
            "no answer in time"
        );

        let (tracker, done) = Tracker::new();
        let mut clear = FirstLoadClear::new(vec![], done, later);
        drop(tracker);
        assert_eq!(
            clear.poll(now),
            FirstLoad::NotCleared,
            "the tracker went away"
        );
    }

    #[test]
    fn a_first_load_clear_forgets_its_origins_only_when_cleared() {
        let key = "site-data-test-first-load";
        forget(key);
        note_origin(key, "https://left-over.example/");
        let now = std::time::Instant::now();
        let (tracker, done) = Tracker::new();
        tracker.add(1);
        tracker.release();
        let mut clear =
            FirstLoadClear::new(vec!["https://left-over.example".to_owned()], done, now);
        assert_eq!(clear.poll(now), FirstLoad::NotCleared);
        assert_eq!(
            origins_for(key).len(),
            1,
            "an unanswered clear forgets nothing"
        );

        let (tracker, done) = Tracker::new();
        let mut clear = FirstLoadClear::new(
            vec!["https://left-over.example".to_owned()],
            done,
            now + std::time::Duration::from_secs(10),
        );
        tracker.release();
        assert_eq!(clear.poll(now), FirstLoad::Cleared);
        assert!(origins_for(key).is_empty());
    }

    #[test]
    fn every_frame_load_is_checked_against_the_list_before_it_starts() {
        let render = source("render.rs");
        let browse = block(
            &render,
            "fn on_before_browse(",
            "
        fn on_open_urlfrom_tab(",
        );
        let check = browse.find("site_data::may_load(").expect(
            "on_before_browse lets a frame load an origin that cannot be listed for the clear",
        );
        let gate = browse
            .find("if !self.gate_main_frame")
            .expect("main-frame gate");
        assert!(
            check < gate,
            "the check runs for popups and subframes too, before any early return"
        );
    }

    #[test]
    fn opening_a_pane_does_not_list_its_origin_before_the_load() {
        // Listed at open, the pane's own address made every first open look
        // like it had site data left over. may_load lists it as the frame
        // starts to load.
        let command = source("../commands/cloud_chat_pane.rs");
        assert!(!command.contains("site_data::note_origin("));
    }

    #[test]
    fn a_new_pane_holds_its_first_page_until_left_over_data_is_cleared() {
        let host = source("pane_host.rs");
        let open = block(
            &host,
            "    fn open_pane(",
            "
    fn close_pane(",
        );
        assert!(
            open.contains("must_clear_before_first_load("),
            "open_pane loads its first page over site data left from an earlier session"
        );
        assert!(open.contains(".hold_first_load()"));
        assert!(block(
            &host,
            "    fn drain_ready_browsers(",
            "
    }

",
        )
        .contains("self.settle_first_loads()"));
        let drain = block(
            &host,
            "    fn settle_first_loads(",
            "
    }

",
        );
        assert!(drain.contains("FirstLoadClear::new("));
        assert!(drain.contains("FirstLoad::Cleared"));
        assert!(drain.contains(".release_first_load()"));
        assert!(drain.contains(".drop_first_load()"));
    }

    #[test]
    fn a_confirmed_clear_forgets_only_what_it_covered() {
        let (a, b) = ("site-data-test-forget-a", "site-data-test-forget-b");
        note_origin(a, "https://covered-a.example/");
        note_origin(b, "https://covered-b.example/");
        let sent = vec![
            "https://covered-a.example".to_owned(),
            "https://covered-b.example".to_owned(),
        ];
        // Loaded while the clear was in flight.
        note_origin(a, "https://late-a.example/");
        forget_origins(&sent);
        assert_eq!(origins_for(a), vec!["https://late-a.example".to_owned()]);
        assert!(origins_for(b).is_empty());
        forget(a);
    }

    #[test]
    fn the_storage_types_clear_site_data_but_never_cookies() {
        let types: Vec<&str> = STORAGE_TYPES_WITHOUT_COOKIES.split(',').collect();
        assert!(!types.contains(&"cookies"));
        assert!(!types.contains(&"all"), "\"all\" includes cookies");
        for needed in [
            "local_storage",
            "indexeddb",
            "cache_storage",
            "service_workers",
        ] {
            assert!(types.contains(&needed), "{needed}");
        }
        assert!(
            types.iter().all(|t| !t.is_empty() && !t.contains(' ')),
            "{types:?}"
        );
    }

    #[test]
    fn the_call_list_is_one_cache_clear_then_one_storage_clear_per_origin() {
        let calls = calls_for(&["https://a.com".to_owned(), "https://b.com".to_owned()]);
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[0].method, "Network.clearBrowserCache");
        assert!(calls[0].origin.is_none());
        assert_eq!(calls[1].method, "Storage.clearDataForOrigin");
        assert_eq!(calls[2].origin.as_deref(), Some("https://b.com"));
        assert_eq!(calls_for(&[]).len(), 1);
    }

    #[test]
    fn only_the_last_pane_closing_on_its_own_clears() {
        // the flag is process-wide: this is the only test that touches it
        assert!(!should_clear_on_close(1), "another pane is still open");
        assert!(!should_clear_on_close(3));
        assert!(should_clear_on_close(0), "the last pane");
        {
            let _closing_everything = suppress_last_close_clear();
            assert!(
                !should_clear_on_close(0),
                "key leave and exit close all panes"
            );
        }
        assert!(should_clear_on_close(0), "restored when the guard drops");
    }

    #[tokio::test]
    async fn a_tracker_fires_only_after_every_answer_and_the_release() {
        let (tracker, mut rx) = Tracker::new();
        tracker.add(2);
        tracker.one_done();
        tracker.release();
        assert!(rx.try_recv().is_err(), "one answer is still outstanding");
        tracker.one_done();
        assert!(rx.await.is_ok());
    }

    #[tokio::test]
    async fn a_tracker_with_nothing_sent_fires_on_release() {
        let (tracker, rx) = Tracker::new();
        tracker.release();
        assert!(rx.await.is_ok());
    }

    // Handoff 4 task 17, audit M-13. The first three were written against the
    // old code and failed there.

    fn source(file: &str) -> String {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src/cloud_chat_gpu_pane")
            .join(file);
        std::fs::read_to_string(path).unwrap()
    }

    /// The text from `start` up to the next line that is exactly `end`.
    fn block<'a>(text: &'a str, start: &str, end: &str) -> &'a str {
        let from = text
            .find(start)
            .unwrap_or_else(|| panic!("{start} not found"));
        let rest = &text[from..];
        let to = rest.find(end).unwrap_or(rest.len());
        &rest[..to]
    }

    #[test]
    fn popup_pages_record_their_origins_too() {
        let render = source("render.rs");
        let popup_loads = block(
            &render,
            "handler: PopupLoadHandler,",
            "\nimpl PopupLoadHandlerBuilder",
        );
        assert!(
            popup_loads.contains("note_origin("),
            "a sign-in popup's origins are never recorded, so sign-out never clears them"
        );
    }

    #[test]
    fn the_origin_list_is_kept_until_the_clear_is_confirmed() {
        let site_data = source("site_data.rs");
        let close = block(
            &site_data,
            "fn clear_all_then_close(",
            "surface.run_on_main_every",
        );
        assert!(
            !close.contains("forget"),
            "clear_all_then_close forgets the origins before the clear is answered"
        );
        let hygiene = source("session_hygiene.rs");
        let cleanup = block(&hygiene, "async fn run_cleanup(", "\n}\n");
        assert!(
            !cleanup.contains("forget_all()"),
            "the key-leave cleanup forgets every origin whether or not the clear was confirmed"
        );
    }

    #[test]
    fn a_sign_in_that_loads_many_origins_has_them_all_cleared() {
        let key = "site-data-test-many";
        forget(key);
        for i in 0..100 {
            note_origin(key, &format!("https://many{i}.example/"));
        }
        let all = all_origins();
        let missing = (0..100)
            .filter(|i| !all.contains(&format!("https://many{i}.example")))
            .count();
        assert_eq!(
            missing, 0,
            "{missing} of 100 origins would never be cleared"
        );
        forget(key);
    }
}
