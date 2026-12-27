// src-tauri/src/commands/cloud_chat_pane.rs
//
// Group 13 -- Cloud Chat pane lifecycle & provider catalog.
// Commands: list_active_providers, open_cloud_chat_panes, close_cloud_chat_pane,
// set_pane_layout, forward_pane_mouse_click, forward_pane_mouse_move,
// forward_pane_mouse_wheel, forward_popup_mouse_click,
// forward_popup_mouse_move, forward_popup_mouse_wheel (items.id=234),
// forward_pane_key (items.id=332), adjust_pane_zoom (items.id=364),
// forward_popup_key (items.id=367).
//
// items.id=202 piece 5 / items.id=223 connective tissue: neither item's own
// description enumerates an IPC command, but on-demand pane creation
// (items.id=223's whole point) needs something to actually call
// cloud_chat_gpu_pane::pane_host's open/close from the frontend side -- this module
// is that something.
//
// list_active_providers wraps persistence::provider_store::list_active_providers()
// (commit 4e5147f) in a frontend-facing DTO rather than exposing
// provider_store::Provider directly -- that type isn't specta::Type (a
// persistence-layer type shouldn't carry an IPC-serialization derive just
// for this one caller, same reasoning as qr_hosted.rs's QrHostedConfig being a
// distinct non-secret DTO rather than the full stored credential type) and
// carries several fields (documentation_gate, review bookkeeping) this
// screen has no use for.
//
// open_cloud_chat_panes/close_cloud_chat_pane call pane_host::open and dispatch PaneCommand::Close via
// AppHandle::run_on_main_thread (items.id=202 real positioning fix,
// 2026-08-07 -- replaces the old EventLoopProxy<PaneCommand>, dropped along
// with the rest of winit; see cloud_chat_gpu_pane::pane_host's module docs).
// PaneHost lives in a main-thread-only thread-local (GTK objects aren't
// Send), reached via pane_host::dispatch() from inside the
// run_on_main_thread closure -- that closure itself only needs to be Send,
// which plain owned Strings/PaneKeys satisfy. launch_url is resolved
// server-side from provider_store, not accepted from the frontend -- the
// frontend only ever knows provider IDs.
//
// COOKIE PERSISTENCE (items.id=224 resolution, decisions.id=711): CEF's
// Chrome-runtime ChromeBrowserContext structurally rejects any second
// RequestContext (confirmed via gdb, src-tauri/examples/repro_224.rs) --
// every pane now shares CEF's one working global context/cookie jar
// instead (pane_host.rs no longer builds a per-pane context at all). This
// module is the actual lifecycle hook for per-provider persistence across
// app restarts: open_cloud_chat_panes restores a provider's stored cookies into
// that shared jar (via CookieManager::set_cookie, awaited) *before*
// opening the pane, so they're already in place before the
// pane's first navigation; close_cloud_chat_pane reads the jar back (via
// CookieManager::visit_url_cookies, awaited with a bounded timeout -- see
// that function's own doc on why a timeout is required, not optional) and
// persists via persistence::cloud_chat_cookie_store *before* dispatching
// PaneCommand::Close. Both directions are best-effort: a cookie
// restore/persist failure is logged, never silently dropped, but must not
// block the pane open/close itself -- worse cookie fidelity is a real but
// recoverable degradation; a pane that won't open or won't close is not.
//
// CookieManager (and SetCookieCallback/CookieVisitor) are Send + Sync
// (cef::rc::RefGuard's own unconditional unsafe impl) and, per their own
// doc comment, "may be called on any thread" -- callable directly from
// this module's async Tokio context, no need to route through the
// main-thread-only pane host at all.

use crate::cloud_chat_gpu_pane::text_input::TextInput;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use cef::rc::Rc as _;
use cef::{
    wrap_cookie_visitor, wrap_set_cookie_callback, Basetime, CefString, Cookie, CookiePriority,
    CookieSameSite, CookieVisitor, ImplCookieManager, ImplCookieVisitor, ImplSetCookieCallback,
    SetCookieCallback, WrapCookieVisitor, WrapSetCookieCallback,
};
use tauri::{Manager, State};
use tokio::sync::oneshot;

use crate::auth::registry::{key_hex, KeyRegistry};
use crate::cloud_chat_gpu_pane::bootstrap::{cef_available, ensure_cef_available};
use crate::cloud_chat_gpu_pane::lock_recover;
use crate::cloud_chat_gpu_pane::pane_host::{self, PaneCommand};
use crate::cloud_chat_gpu_pane::session_hygiene::{self, JarGuard};
use crate::cloud_chat_gpu_pane::PaneKey;
use crate::persistence::cloud_chat_cookie_store::{self, StoredCookie};
use crate::persistence::provider_store;

/// How long to wait for a single CEF cookie-jar round trip
/// (set_cookie's completion callback, or visit_url_cookies' last-cookie
/// signal) before giving up. Generous relative to an in-process IPC call
/// (this is not a network round trip -- CEF's UI thread is on the same
/// machine), but bounded: visit_url_cookies' own doc confirms its visitor
/// "may never be called if no cookies are found" -- there is no
/// zero-results completion signal from the API at all, so a bounded wait
/// is the only way to resolve that case rather than hanging forever.
const COOKIE_OP_TIMEOUT: Duration = Duration::from_millis(500);

// ---------------------------------------------------------------------------
// IPC types
// ---------------------------------------------------------------------------

/// Selector-screen-facing provider summary. `lane` matches the frontend's
/// `ProviderLane` string type (cloudChatAccessConfig.ts) verbatim -- no further
/// transformation needed on the TypeScript side.
///
/// items.id=427: providers has no tier column any more (Part 1's core
/// rule -- tier is a display label only, never stored). `lane` is now
/// derived here, at the display layer, from `provider_type` instead --
/// exactly the pattern the spec permits ("tier labels computed only at the
/// display layer"). Output is byte-identical to the old tier-based
/// derivation for the 4 known providers; a future provider_type this match
/// doesn't recognize falls back to the raw provider_type string, which
/// won't satisfy the frontend's closed `'cloud_anonymous' | 'cloud_frontier'`
/// type -- that's Part 3c/5a's problem to solve when a new lane is
/// actually needed, not this one.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, specta::Type)]
pub struct CloudChatProviderSummary {
    pub id: String,
    pub display_name: String,
    pub lane: String,
    pub login_required: bool,
    pub is_anonymous: bool,
    /// items.id=603 (decisions.id=851): non-optional -- no rail-visible
    /// provider may lack a level; rows without one are skipped (see
    /// summarize_for_rail).
    pub privacy_guardian_default_level: provider_store::PrivacyGuardianDefaultLevel,
    /// items.id=465: whether QR itself recommends this provider, within its
    /// own provider_type slot -- not a cross-slot ranking (see
    /// provider_store::Provider::qr_recommended's own doc).
    pub qr_recommended: bool,
    /// items.id=465: throughput/latency class, nullable. Serialized to a
    /// JSON string rather than carried as serde_json::Value -- that type is
    /// self-referential and specta's TypeScript exporter recurses through
    /// it without terminating (see commands/mod.rs's PlaceholderPayload doc
    /// for the same constraint hitting this codebase before). The frontend
    /// JSON.parse()s this field if it needs the structured shape.
    pub performance_profile: Option<String>,
    /// items.id=465: contractual vs. policy-only privacy commitment,
    /// human-curated, NULL until assessed.
    pub privacy_commitment_basis: Option<provider_store::PrivacyCommitmentBasis>,
}

fn lane_str(provider_type: &str) -> &str {
    match provider_type {
        "split_screen_web" => "cloud_anonymous",
        "external_service" => "cloud_frontier",
        other => other,
    }
}

/// One pane's target region, as a fraction (0..1) of the main window's own
/// *content* area -- not absolute screen pixels. Dimensionless on purpose:
/// the frontend computes this from plain DOM geometry
/// (`getBoundingClientRect()` / `window.innerWidth`/`innerHeight`), with no
/// need for `devicePixelRatio` or a Tauri window-position API call. Under
/// single-window compositing (items.id=202 real positioning fix,
/// 2026-08-07, see pane_host.rs) this fraction is multiplied directly
/// against GTK's own live `GLArea` size inside `RenderState::render()` --
/// no Rust-side window-geometry query is involved at all, so a window
/// *move* alone stays correctly synced for free (GTK relayouts the GLArea
/// as an ordinary child widget), and even a resize only needs the GLArea's
/// own `resize` signal, not anything from `main.rs`.
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize, specta::Type)]
pub struct PaneRectFraction {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// `Vec`, not `HashMap`, to match this codebase's existing IPC-struct
/// convention -- no command signature anywhere else uses `HashMap`.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, specta::Type)]
pub struct PaneLayoutEntry {
    pub provider_id: String,
    pub rect: PaneRectFraction,
}

/// Tauri-managed state holding the frontend's last-reported layout. Plain
/// data (`Arc<Mutex<HashMap<...>>>`), trivially `Send + Sync` -- unlike
/// `PaneHost`/`PaneManager` (GTK objects throughout), nothing here is
/// thread-affine, so this can be read directly from pane_host.rs's GLArea
/// `render`/`resize` closures via `AppHandle::state()`.
#[derive(Default)]
pub struct PaneLayoutState(pub Mutex<HashMap<PaneKey, PaneRectFraction>>);

/// The four modifier keys a browser `PointerEvent`/`WheelEvent` reports as
/// separate booleans (`shiftKey`/`ctrlKey`/`altKey`/`metaKey`) -- forwarded
/// as-is by `forward_pane_mouse_click`/`_move`/`_wheel` rather than
/// pre-converted to CEF's own bit-flag values client-side, so the one place
/// that knows CEF's actual flag constants stays in pane_host.rs
/// (`cef_modifiers_from_dom`).
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize, specta::Type)]
pub struct PaneEventModifiers {
    pub shift: bool,
    pub ctrl: bool,
    pub alt: bool,
    pub meta: bool,
}

/// Mirrors `cef::MouseButtonType`'s 3-button model -- not reused directly
/// since that type isn't `specta::Type`. The frontend maps a DOM
/// `PointerEvent.button` (0/1/2) to this before sending; button values with
/// no CEF equivalent (DOM also reports 3/4 for back/forward) are simply not
/// forwarded, same policy `cef_mouse_button_from_gdk` already applied to
/// GDK's own out-of-range button numbers.
/// Mirrors `cef::KeyEventType`'s 3 variants used here -- not reused directly
/// for the same reason `PaneMouseButton` isn't (that type isn't
/// `specta::Type`). No `Char`-vs-`RawKeyDown` ambiguity on the wire: the
/// frontend sends both explicitly for a printable keypress (see
/// `forward_pane_key`'s own doc), this enum just names which one a given
/// call is.
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize, specta::Type)]
pub enum PaneKeyEventType {
    RawKeyDown,
    Char,
    KeyUp,
}

#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize, specta::Type)]
pub enum PaneMouseButton {
    Left,
    Middle,
    Right,
}

/// items.id=1076: `cloud-chat-caret` event payload: where the composed text
/// ends in a pane (or its popup), in that browser's view pixels, page zoom
/// included. The frontend puts its input method's candidate window there.
#[derive(Debug, Clone, serde::Serialize, specta::Type)]
pub struct PaneCaretPayload {
    pub provider_id: String,
    pub popup: bool,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl PaneCaretPayload {
    /// The last character's box. None when CEF reports no characters.
    pub fn at_end_of(provider_id: &str, popup: bool, bounds: Option<&[cef::Rect]>) -> Option<Self> {
        let last = bounds?.last()?;
        Some(Self {
            provider_id: provider_id.to_owned(),
            popup,
            x: last.x,
            y: last.y,
            width: last.width,
            height: last.height,
        })
    }
}

/// items.id=364: a pane's own Ctrl+=/Ctrl+-/Ctrl+0 shortcuts, intercepted by
/// the frontend (`PaneHitLayer.tsx`) before they'd otherwise reach CEF as
/// ordinary forwarded key events -- CEF's Chrome-runtime browser has no
/// window chrome of its own to interpret these as a zoom accelerator (that's
/// normally a browser-UI concern, not something Blink handles unprompted),
/// so the host app applies the zoom explicitly via
/// `BrowserHost::set_zoom_level` instead (see `adjust_pane_zoom`'s own doc).
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize, specta::Type)]
pub enum ZoomDirection {
    In,
    Out,
    Reset,
}

/// items.id=1076: what kind of box has the focus in a pane's or popup's page.
/// `Sensitive` is a password or sign-in code box, and also whenever it is not
/// known.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, specta::Type)]
#[serde(rename_all = "lowercase")]
pub enum FieldKind {
    Ordinary,
    Sensitive,
}

/// items.id=1076: `cloud-chat-field-kind` event payload. Of two for one pane
/// or popup, the higher `seq` is the newer.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, specta::Type)]
pub struct PaneFieldKindPayload {
    pub provider_id: String,
    pub popup: bool,
    pub kind: FieldKind,
    pub seq: u32,
}

/// items.id=1076: where a sensitive box is typed: into a hidden password box,
/// or, where the input path cannot be told it is one (XIM), into no box at all,
/// so that no input method gets the keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, specta::Type)]
#[serde(rename_all = "lowercase")]
pub enum PasswordRoute {
    Field,
    Off,
}

/// items.id=234: `cloud-chat-popup-opened` event payload -- emitted the moment
/// `pane_host.rs`'s `drain_popup_requests` resolves and inserts a new
/// `PopupState` (immediately, not gated on the popup's first paint, so the
/// frontend can show the overlay promptly). Hand-declared here rather than
/// added to `collect_commands!` -- it's an event payload, not a command
/// argument, same convention as consent.rs's `ConsentRequestPayload`.
#[derive(Debug, Clone, serde::Serialize, specta::Type)]
pub struct PopupOpenedPayload {
    pub provider_id: String,
    pub rect: PaneRectFraction,
}

/// items.id=234: `cloud-chat-popup-closed` event payload -- emitted for the two
/// close paths the frontend has no other way to learn about: the popup
/// self-closing (`window.close()` after a completed OAuth login) and the
/// parent pane navigating away. NOT emitted when the parent pane itself
/// closes (that popup teardown is synchronous inside `close_pane`, not
/// queued through the same per-tick drain) -- `CloudChatAccessPane.tsx`
/// proactively clears its own popup state on pane-close instead, without
/// waiting for an event.
#[derive(Debug, Clone, serde::Serialize, specta::Type)]
pub struct PopupClosedPayload {
    pub provider_id: String,
}

/// Payload for `cloud-chat-pane-not-loaded` (items.id=1093): the pane is open
/// but its page was not loaded, because left-over site data could not be
/// cleared first. An event payload, hand-declared on the frontend.
#[derive(Debug, Clone, serde::Serialize, specta::Type)]
pub struct PaneNotLoadedPayload {
    pub provider_id: String,
}

// ---------------------------------------------------------------------------
// cef::Cookie <-> StoredCookie conversions
// ---------------------------------------------------------------------------
//
// same_site/priority: cef_cookie_same_site_t/cef_cookie_priority_t have no
// From<i32> in the vendored cef crate (confirmed) -- explicit match here,
// falling back to a documented safe default rather than panicking; a
// stored value should never be out of range, since it can only have come
// from get_raw() below, but a future schema/crate-version drift should
// degrade, not crash.

fn same_site_from_i32(v: i32) -> CookieSameSite {
    match v {
        1 => CookieSameSite::NO_RESTRICTION,
        2 => CookieSameSite::LAX_MODE,
        3 => CookieSameSite::STRICT_MODE,
        4 => CookieSameSite::NUM_VALUES,
        _ => CookieSameSite::UNSPECIFIED,
    }
}

fn priority_from_i32(v: i32) -> CookiePriority {
    match v {
        -1 => CookiePriority::LOW,
        1 => CookiePriority::HIGH,
        _ => CookiePriority::MEDIUM,
    }
}

/// The domain a restored cookie is set with (items.id=873 Part B, handoff 618).
///
/// CEF reads a host-only cookie back with its host and no leading dot
/// ("gemini.google.com"), and a domain cookie with a leading dot
/// (".google.com"). `set_cookie` documents the opposite rule for what it is given:
/// an empty domain makes a HOST cookie, a non-empty one a DOMAIN cookie. Restoring
/// the stored string verbatim therefore turned every host-only cookie into a second,
/// domain-form copy beside the one the live jar still held (".gemini.google.com"
/// next to "gemini.google.com" for OSID, __Secure-OSID and COMPASS). The browser
/// then sent both, and Google answered accounts.google.com/CookieMismatch. Deleting
/// only those copies made Gemini load again, and closing and reopening the pane
/// brought them back (rig test, this item).
///
/// So: a leading dot stays a domain cookie. A domain with no dot that is the launch
/// host is a host cookie, set with an EMPTY domain (the `set_cookie` URL then binds
/// it to the launch host). Anything else is kept as stored, as before: a host-only
/// cookie can only match its own host, so the launch URL's cookies never hold one
/// for another host, and a legacy row like that keeps its old behaviour rather than
/// being bound to the wrong host. Stored rows need no migration: the dot is
/// already in them.
fn restore_domain(stored_domain: &str, launch_host: &str) -> String {
    if stored_domain.starts_with('.') {
        return stored_domain.to_owned();
    }
    let normalised = stored_domain.strip_suffix('.').unwrap_or(stored_domain);
    if !normalised.is_empty() && normalised.eq_ignore_ascii_case(launch_host) {
        return String::new();
    }
    stored_domain.to_owned()
}

/// The launch host in the form used to compare stored domains: lowercase, one
/// trailing dot stripped.
fn normalised_host(host: &str) -> String {
    host.strip_suffix('.').unwrap_or(host).to_ascii_lowercase()
}

/// The stored cookies to restore, with every DOMAIN-form row that shadows a
/// host-only row left out (items.id=873 Part B, handoff 618).
///
/// The old restore wrote a ".{launch host}" domain cookie beside each host-only
/// cookie, and the 30 s snapshot saves every cookie the launch URL sees, so a store
/// written before the fix can hold BOTH rows for one name and path. Restoring both
/// recreates the shadowing the empty-domain fix removes. When a host-only row of the
/// launch host and a ".{launch host}" row share name and path, only the host-only row
/// is restored. A domain row with no host-only twin is kept, a host-only row is
/// always kept, and the same name on a different path is a different cookie. Domain
/// rows of any other domain (".google.com") are never touched.
fn without_shadowing_domain_rows<'a>(
    stored: &'a [StoredCookie],
    launch_host: &str,
) -> Vec<&'a StoredCookie> {
    let host = normalised_host(launch_host);
    if host.is_empty() {
        return stored.iter().collect();
    }
    let dotted = format!(".{host}");
    let is_host_only = |c: &StoredCookie| normalised_host(&c.domain) == host;
    let is_dotted = |c: &StoredCookie| c.domain.to_ascii_lowercase() == dotted;
    stored
        .iter()
        .filter(|c| {
            !(is_dotted(c)
                && stored
                    .iter()
                    .any(|h| is_host_only(h) && h.name == c.name && h.path == c.path))
        })
        .collect()
}

/// The lowercase host of a launch URL, or empty when it has none.
fn launch_host_of(launch_url: &str) -> String {
    reqwest::Url::parse(launch_url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_ascii_lowercase))
        .unwrap_or_default()
}

fn stored_cookie_to_cef(c: &StoredCookie, launch_host: &str) -> Cookie {
    Cookie {
        name: CefString::from(c.name.as_str()),
        value: CefString::from(c.value.as_str()),
        domain: CefString::from(restore_domain(&c.domain, launch_host).as_str()),
        path: CefString::from(c.path.as_str()),
        secure: c.secure as i32,
        httponly: c.httponly as i32,
        creation: Basetime { val: c.creation },
        last_access: Basetime { val: c.last_access },
        has_expires: c.has_expires as i32,
        // has_expires=false -> expires is CEF's zeroed default, not a real
        // value (cef::Cookie's own has_expires-gates-expires contract, see
        // schema/tier3_cookies_001.sql's header) -- callers must check
        // has_expires, matching the round trip back in cef_cookie_to_stored.
        expires: Basetime {
            val: c.expires.unwrap_or(0),
        },
        same_site: same_site_from_i32(c.same_site),
        priority: priority_from_i32(c.priority),
        ..Default::default()
    }
}

fn cef_cookie_to_stored(c: &Cookie) -> StoredCookie {
    let has_expires = c.has_expires != 0;
    // CEF's raw enum value is unsigned on Linux and already i32 on Windows,
    // where the cast is a no-op that clippy flags (items.id=798).
    #[allow(clippy::unnecessary_cast)]
    let same_site = c.same_site.get_raw() as i32;
    StoredCookie {
        name: c.name.to_string(),
        value: c.value.to_string(),
        domain: c.domain.to_string(),
        path: c.path.to_string(),
        secure: c.secure != 0,
        httponly: c.httponly != 0,
        same_site,
        priority: c.priority.get_raw(),
        has_expires,
        expires: if has_expires {
            Some(c.expires.val)
        } else {
            None
        },
        creation: c.creation.val,
        last_access: c.last_access.val,
    }
}

// ---------------------------------------------------------------------------
// CEF callback/visitor wrappers
// ---------------------------------------------------------------------------

// Signals a oneshot the moment CEF's UI thread reports set_cookie's
// completion. Arc<Mutex<Option<..>>>, not a bare oneshot::Sender: the
// wrap_set_cookie_callback! macro requires Clone on every field (the
// generated CookieManager-facing wrapper is cloned internally by CEF's
// own ref-counting) -- oneshot::Sender itself is not Clone, Arc is.
// take()'d exactly once, defensively, even though SetCookieCallback's own
// contract (unlike CookieVisitor's) guarantees exactly one on_complete
// call.
wrap_set_cookie_callback! {
    struct SetCookieDone {
        tx: Arc<Mutex<Option<oneshot::Sender<bool>>>>,
    }

    impl SetCookieCallback {
        fn on_complete(&self, success: std::os::raw::c_int) {
            if let Some(tx) = lock_recover(&self.tx).take() {
                let _ = tx.send(success != 0);
            }
        }
    }
}

// Accumulates every cookie CEF's UI thread delivers for a
// visit_url_cookies() call, signaling `done_tx` once (on the last cookie,
// count == total - 1) -- see COOKIE_OP_TIMEOUT's doc on why the caller
// still needs a bounded wait rather than relying on this signal alone
// (the zero-cookies case never calls `visit` at all).
//
// Buffers StoredCookie, not cef::Cookie: cef::Cookie's CefString fields
// wrap a raw, non-Send pointer (confirmed at compile time -- an earlier
// version of this buffer held `Cookie` directly and every #[tauri::command]
// using it failed to build, "future cannot be sent between threads
// safely... within `NonNull<_cef_string_utf16_t>`"). Converting inside
// `visit` itself -- a synchronous call on CEF's UI thread, nothing async
// about it -- means the buffer this async fn actually holds across its
// own `.await` is plain owned Strings/ints, which are Send.
wrap_cookie_visitor! {
    struct CollectCookiesVisitor {
        cookies: Arc<Mutex<Vec<StoredCookie>>>,
        done_tx: Arc<Mutex<Option<oneshot::Sender<()>>>>,
    }

    impl CookieVisitor {
        fn visit(
            &self,
            cookie: Option<&Cookie>,
            count: std::os::raw::c_int,
            total: std::os::raw::c_int,
            _delete_cookie: Option<&mut std::os::raw::c_int>,
        ) -> std::os::raw::c_int {
            if let Some(cookie) = cookie {
                lock_recover(&self.cookies).push(cef_cookie_to_stored(cookie));
            }
            if count + 1 >= total {
                if let Some(tx) = lock_recover(&self.done_tx).take() {
                    let _ = tx.send(());
                }
            }
            1 // continue visiting; never request deletion
        }
    }
}

// ---------------------------------------------------------------------------
// Cookie restore/persist helpers
// ---------------------------------------------------------------------------

/// Loads provider_id's stored cookies (cloud_chat_cookie_store) into CEF's one
/// global jar, scoped to `launch_url`. Best-effort per cookie: a rejected
/// or timed-out set_cookie is logged and skipped, never aborts the batch --
/// a partially-restored session (or none at all) is still a working pane,
/// just possibly logged out.
async fn restore_cookies_into_jar(
    user_id: &str,
    key_hex_str: &str,
    provider_id: &str,
    launch_url: &str,
) {
    let stored =
        match cloud_chat_cookie_store::list_cookies(user_id, key_hex_str, provider_id).await {
            Ok(c) => c,
            Err(e) => {
                log::warn!(
                "cloud_chat_pane: could not read stored cookies for provider={provider_id}: {e} \
                 -- opening pane without cookie restore"
            );
                return;
            }
        };
    if stored.is_empty() {
        return;
    }

    let Some(manager) = cef::cookie_manager_get_global_manager(None) else {
        log::warn!(
            "cloud_chat_pane: CEF's global cookie manager unavailable -- cannot restore \
             cookies for provider={provider_id}"
        );
        return;
    };

    let launch_host = launch_host_of(launch_url);
    let to_restore = without_shadowing_domain_rows(&stored, &launch_host);
    if to_restore.len() != stored.len() {
        log::info!(
            "cloud_chat_pane: provider={provider_id} store holds {} shadowed domain-form \
             cookie(s), restoring the host-only rows only",
            stored.len() - to_restore.len()
        );
    }
    for cookie in to_restore {
        let (tx, rx) = oneshot::channel();
        let mut callback = SetCookieDone::new(Arc::new(Mutex::new(Some(tx))));

        // Scoped block: CefString/Cookie wrap a non-Send raw pointer (see
        // CollectCookiesVisitor's doc) -- both must be constructed AND
        // dropped before the `.await` below, not held across it.
        let dispatched = {
            let url = CefString::from(launch_url);
            let cef_cookie = stored_cookie_to_cef(cookie, &launch_host);
            manager.set_cookie(Some(&url), Some(&cef_cookie), Some(&mut callback))
        };
        if dispatched == 0 {
            log::warn!(
                "cloud_chat_pane: set_cookie rejected for provider={provider_id} name={} \
                 (invalid URL or cookies inaccessible)",
                cookie.name
            );
            continue;
        }

        match tokio::time::timeout(COOKIE_OP_TIMEOUT, rx).await {
            Ok(Ok(true)) => {}
            Ok(Ok(false)) => log::warn!(
                "cloud_chat_pane: CEF reported failure restoring cookie provider={provider_id} name={}",
                cookie.name
            ),
            Ok(Err(_)) | Err(_) => log::warn!(
                "cloud_chat_pane: timed out waiting for set_cookie completion, \
                 provider={provider_id} name={}",
                cookie.name
            ),
        }
    }
}

/// How the bounded wait on `visit_url_cookies`' last-cookie signal ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CookieVisitOutcome {
    /// The visitor saw the last cookie and signalled.
    Completed,
    /// COOKIE_OP_TIMEOUT elapsed first: a slow visit or an empty jar.
    TimedOut,
    /// The visitor's sender was dropped without signalling.
    ChannelClosed,
}

/// Whether a cookie visit's result may replace the stored set. Only a visit
/// that was dispatched and reported completion is trusted: the store write is
/// a full replace, and an empty or partial collection from a slow visit would
/// erase the saved session (items.id=646). `outcome` is `None` when nothing
/// was dispatched (no wait happened).
fn should_persist(dispatched: bool, outcome: Option<CookieVisitOutcome>) -> bool {
    dispatched && outcome == Some(CookieVisitOutcome::Completed)
}

/// Reads back every cookie CEF's jar currently holds for `launch_url` and
/// persists them (full-replace) via cloud_chat_cookie_store. Best-effort: a
/// failure here is logged, never propagated as a reason the pane can't
/// close.
///
/// items.id=622: runs under the jar gate (`jar`), which hands out the jar
/// epoch. The key was read after the guard was taken; if a key has left since,
/// the jar no longer belongs to `user_id` and nothing is written.
async fn persist_cookies_from_jar(
    user_id: &str,
    key_hex_str: &str,
    provider_id: &str,
    launch_url: &str,
    jar: &JarGuard<'_>,
) {
    let Some(manager) = cef::cookie_manager_get_global_manager(None) else {
        log::warn!(
            "cloud_chat_pane: CEF's global cookie manager unavailable -- cannot persist \
             cookies for provider={provider_id}"
        );
        return;
    };

    let cookies: Arc<Mutex<Vec<StoredCookie>>> = Arc::new(Mutex::new(Vec::new()));
    let (tx, rx) = oneshot::channel();
    let mut visitor = CollectCookiesVisitor::new(cookies.clone(), Arc::new(Mutex::new(Some(tx))));

    // Scoped block: CefString wraps a non-Send raw pointer (see
    // CollectCookiesVisitor's doc) -- must not be held across the `.await`
    // below.
    let dispatched = {
        let url = CefString::from(launch_url);
        manager.visit_url_cookies(Some(&url), 1, Some(&mut visitor))
    } != 0;

    let outcome = if dispatched {
        // Timeout, not just await: visit() "may never be called if no
        // cookies are found" (visit_url_cookies' own doc, confirmed
        // against the vendored cef crate) -- an empty jar for this
        // provider would otherwise hang here forever.
        Some(match tokio::time::timeout(COOKIE_OP_TIMEOUT, rx).await {
            Ok(Ok(())) => CookieVisitOutcome::Completed,
            Ok(Err(_)) => CookieVisitOutcome::ChannelClosed,
            Err(_) => CookieVisitOutcome::TimedOut,
        })
    } else {
        None
    };

    // items.id=646: the upsert below is a full replace, so a visit that did
    // not report completion (slow, or an empty jar -- indistinguishable by
    // timeout alone) must leave the stored session alone, not wipe it.
    if !should_persist(dispatched, outcome) {
        log::warn!(
            "cloud_chat_pane: cookie visit did not complete for provider={provider_id} \
             ({}) -- keeping the stored cookies",
            match outcome {
                None => "visit_url_cookies rejected",
                Some(CookieVisitOutcome::TimedOut) => "timed out",
                Some(CookieVisitOutcome::ChannelClosed) => "visitor released without completing",
                Some(CookieVisitOutcome::Completed) => "completed",
            }
        );
        return;
    }

    let collected: Vec<StoredCookie> = lock_recover(&cookies).clone();

    if !jar.still_current() {
        log::warn!(
            "cloud_chat_pane: a key left while the cookies of provider={provider_id} were read -- \
             not writing them to the store"
        );
        return;
    }

    if let Err(e) =
        cloud_chat_cookie_store::upsert_cookies(user_id, key_hex_str, provider_id, &collected).await
    {
        log::warn!("cloud_chat_pane: could not persist cookies for provider={provider_id}: {e}");
    }
}

/// items.id=622: writes every open provider's cookies into the signed-in
/// account's encrypted store, so a lock (which deletes the jar and cannot wait
/// for CEF) loses at most one snapshot interval. Skips quietly when nobody is
/// signed in, a rotation holds the writer gate, or a sign-out's cleanup is
/// pending.
pub(crate) async fn snapshot_open_panes(app: &tauri::AppHandle) {
    let provider_ids = session_hygiene::open_ids();
    if provider_ids.is_empty() {
        return;
    }
    let key_registry = app.state::<KeyRegistry>();
    let pool = app.state::<sqlx::SqlitePool>();
    let Ok(_lease) = crate::auth::writer_gate::command(&key_registry).await else {
        return;
    };
    let Some(jar) = session_hygiene::acquire_jar().await else {
        return;
    };
    let Some((user_id, key_hex_str)) = key_registry
        .with_key(|k| (k.user_id.clone(), key_hex(&k.data_key)))
        .await
    else {
        return;
    };
    for provider_id in provider_ids {
        match provider_store::get_provider(&pool, &provider_id).await {
            Ok(Some(provider)) => {
                if let Some(launch_url) = provider.launch_url {
                    persist_cookies_from_jar(
                        &user_id,
                        &key_hex_str,
                        &provider_id,
                        &launch_url,
                        &jar,
                    )
                    .await;
                }
            }
            Ok(None) => {}
            Err(e) => log::warn!(
                "cloud_chat_pane: snapshot could not resolve provider={provider_id}: {e}"
            ),
        }
    }
}

// ---------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------

/// The selector screen's primary read path (TIER3_ACCESS_MODEL.md State 3,
/// items.id=202 piece 1's remaining wiring) -- replaces
/// cloudChatAccessConfig.ts's PLACEHOLDER_PROVIDERS stand-in array.
///
/// items.id=488: provider_store::list_active_providers() returns every
/// activation_status='active' row regardless of provider_type -- correct
/// for that function's other caller (focus_provider_criteria_store's
/// eligible_providers_for_focus, which deliberately wants the full active
/// pool including cloud_inference_api rows -- that function is not on the live
/// execution path; ceiling-aware selection lives in
/// conductor::provider_selection), but wrong here. This screen is
/// the Cloud Chat pane selector specifically, so it must only surface
/// the two provider_type shapes lane_str() knows how to label
/// ('split_screen_web' -> cloud_anonymous, 'external_service' ->
/// cloud_frontier) -- filtered out here rather than in the shared store
/// function, so cloud_inference_api (qr_hosted) and
/// local_model rows never reach this list.
///
/// items.id=539: also filters to preference_tier='preferred' -- shared_018.sql
/// added preference_tier specifically so 'supported' rows (vetted and
/// usable, but not QR-recommended) stay
/// hidden from this screen "unless a user specifically requests it." That
/// reveal mechanism doesn't exist yet (deferred to a future onboarding/
/// settings design session per shared_018.sql's own header), so until it
/// does, this screen must default to 'preferred' only -- this filter was
/// simply never wired up when the column was added.
#[tauri::command]
#[specta::specta]
pub async fn list_active_providers(
    key_registry: tauri::State<'_, crate::auth::registry::KeyRegistry>,
    pool: State<'_, sqlx::SqlitePool>,
) -> Result<Vec<CloudChatProviderSummary>, String> {
    // items.id=638: the session guard, before anything else.
    crate::auth::session::require_session(&key_registry).await?;
    let providers = provider_store::list_active_providers(&pool)
        .await
        .map_err(|e| e.to_string())?;

    Ok(providers
        .into_iter()
        .filter(is_rail_visible)
        .filter_map(summarize_for_rail)
        .collect())
}

/// Rail membership: the two Cloud Chat provider shapes, 'preferred' tier only.
/// Deliberately takes no external-access ceiling: Cloud Chat panes are
/// user-driven and not gated by a Focus's ceiling (decisions.id=680), and the
/// ceiling's anonymity rule (items.id=692) applies only to QR's own hosted API
/// calls (conductor::provider_selection) -- so non-anonymous providers
/// (claude, chatgpt, ...) stay visible here at every ceiling.
pub(crate) fn is_rail_visible(p: &provider_store::Provider) -> bool {
    matches!(
        p.provider_type.as_str(),
        "split_screen_web" | "external_service"
    ) && p.preference_tier == "preferred"
}

/// items.id=603: maps a provider row to its rail summary, or None (logged)
/// when it has no privacy_guardian_default_level -- defensive only, since
/// the catalog invariant (provider_store's every_rail_visible_provider_has_a_level
/// test) means no rail row should ever lack one.
fn summarize_for_rail(p: provider_store::Provider) -> Option<CloudChatProviderSummary> {
    let Some(level) = p.privacy_guardian_default_level else {
        log::error!(
            "cloud_chat_pane: skipping rail provider '{}' -- no privacy_guardian_default_level",
            p.id
        );
        return None;
    };
    Some(CloudChatProviderSummary {
        id: p.id,
        display_name: p.display_name,
        lane: lane_str(&p.provider_type).to_string(),
        login_required: p.login_required,
        is_anonymous: p.is_anonymous,
        privacy_guardian_default_level: level,
        qr_recommended: p.qr_recommended,
        performance_profile: p.performance_profile.map(|v| v.to_string()),
        privacy_commitment_basis: p.privacy_commitment_basis,
    })
}

/// Opens one pane per confirmed provider selection (items.id=223's actual
/// trigger -- nothing in cloud_chat_gpu_pane/ creates a pane except in response to
/// this). `launch_url` is looked up server-side; the frontend only ever
/// passes provider IDs. Best-effort across the batch: the first provider
/// that fails to resolve or send aborts the remaining opens rather than
/// silently skipping them, since a partial open would leave the selector's
/// own "confirmed" state and the actual open panes disagreeing about what's
/// open. Cookie restore (items.id=224 resolution) is a separate, narrower
/// best-effort layer within each iteration -- see restore_cookies_into_jar's
/// own doc on why that failure mode does NOT abort the batch the same way.
///
/// Dispatch is a single `AppHandle::run_on_main_thread` call per provider
/// (items.id=202 real positioning fix, 2026-08-07) -- unlike the old
/// `EventLoopProxy::send_event`, this both queues the work AND guarantees it
/// runs promptly: `run_on_main_thread` is Tauri/tao's own main-thread
/// dispatch queue, serviced as part of GTK's ordinary main-loop operation,
/// not a queue that needed a *separate* explicit wake call to be noticed
/// (see the old design's now-deleted note here about a real, empirically
/// confirmed dispatch-delay bug that required exactly that workaround).
#[tauri::command]
#[specta::specta]
pub async fn open_cloud_chat_panes(
    provider_ids: Vec<String>,
    key_registry: State<'_, KeyRegistry>,
    app_handle: tauri::AppHandle,
    pool: State<'_, sqlx::SqlitePool>,
) -> Result<(), String> {
    // items.id=638: the session guard, before anything else. The webview opens
    // panes only when signed in; the logged-out open below is the rig's.
    crate::auth::session::require_session(&key_registry).await?;
    open_cloud_chat_panes_unguarded(provider_ids, key_registry, app_handle, pool).await
}

/// items.id=873: the row's login hosts, a snapshot for one pane. A read failure
/// fails OPEN to an unrestricted pane (cloud_chat_gpu_pane/nav_hosts.rs), as a
/// bad value does. A row that is not there refuses the open (items.id=1093): it
/// was read a moment before, and a provider with no row has no rule to open
/// under.
async fn read_login_hosts(pool: &sqlx::SqlitePool, provider_id: &str) -> Result<String, String> {
    match provider_store::get_login_hosts(pool, provider_id).await {
        Ok(Some(json)) => Ok(json),
        Ok(None) => Err("a requested provider is not in the catalog".to_string()),
        Err(e) => {
            log::warn!(
                "cloud_chat_pane: could not read login_hosts for provider={provider_id}: {e} \
                 -- opening the pane unrestricted"
            );
            Ok("[]".to_string())
        }
    }
}

/// The body of `open_cloud_chat_panes` without the session guard: for the
/// debug-only verification rig (rig_hooks.rs), which opens panes logged out.
pub(crate) async fn open_cloud_chat_panes_unguarded(
    provider_ids: Vec<String>,
    key_registry: State<'_, KeyRegistry>,
    app_handle: tauri::AppHandle,
    pool: State<'_, sqlx::SqlitePool>,
) -> Result<(), String> {
    ensure_cef_available()?;
    // items.id=778: the cookie restore reads the account's cookie store, so
    // it holds a lease. Not logged in is not an error here (see below); a
    // rotation under way is.
    let _lease = match crate::auth::writer_gate::command(&key_registry).await {
        Ok(lease) => Some(lease),
        Err(crate::auth::writer_gate::GateError::NotLoggedIn) => None,
        Err(e) => return Err(e.into()),
    };
    // Not logged in => no per-provider cookie store to restore from at all
    // -- treated the same as "no stored cookies" (log + proceed), not a
    // reason to refuse opening the pane, matching restore_cookies_into_jar's
    // own best-effort framing.
    // items.id=622: the restore writes into the one global jar, so it takes the
    // jar gate, which refuses while a sign-out is still being cleaned up (that
    // cleanup would wipe what is restored here) and orders this against a
    // snapshot or persist. The key is read only after the gate is held.
    let Some(_jar) = session_hygiene::acquire_jar().await else {
        return Err(
            "The previous session is still being cleaned up. Try again in a moment.".to_string(),
        );
    };
    let session = key_registry
        .with_key(|k| (k.user_id.clone(), key_hex(&k.data_key)))
        .await;

    for provider_id in provider_ids {
        let provider = provider_store::get_provider(&pool, &provider_id)
            .await
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "a requested provider is not in the catalog".to_string())?;
        let display_name = provider.display_name.clone();
        let Some(launch_url) = provider.launch_url else {
            return Err(format!(
                "provider '{display_name}' has no launch_url -- cannot open a pane for it"
            ));
        };
        // items.id=1076, debug builds only: a made-up page on this computer
        // instead of the provider's, for the hand check (scripts/rig).
        #[cfg(debug_assertions)]
        let launch_url = crate::rig_hooks::pane_page().unwrap_or(launch_url);

        let login_hosts_json = read_login_hosts(&pool, &provider_id).await?;
        let login_hosts =
            std::sync::Arc::new(crate::cloud_chat_gpu_pane::nav_hosts::HostSet::from_row(
                &provider_id,
                &launch_url,
                &login_hosts_json,
            ));

        if let Some((user_id, key_hex_str)) = session.as_ref() {
            restore_cookies_into_jar(user_id, key_hex_str, &provider_id, &launch_url).await;
        } else {
            log::warn!(
                "cloud_chat_pane: no resident session key -- opening provider={provider_id} \
                 without cookie restore"
            );
        }

        // items.id=622: remembered for the periodic cookie snapshot and for
        // clearing this provider's site data when the pane goes.
        session_hygiene::note_open(&provider_id);
        // items.id=1026 (PANE-11): the open reports back, so a pane that did
        // not open is not shown as open.
        let (opened_tx, opened_rx) = tokio::sync::oneshot::channel();
        let key = provider_id.clone();
        app_handle
            .run_on_main_thread(move || {
                // A send error means this command is gone: nothing to tell.
                let _ = opened_tx.send(pane_host::open(key, launch_url, login_hosts));
            })
            .map_err(|e| e.to_string())?;
        let opened = opened_rx.await.map_err(|e| e.to_string()).and_then(|r| r);
        if let Err(e) = opened {
            session_hygiene::note_closed(&provider_id);
            return Err(e);
        }
    }
    Ok(())
}

/// Closes one pane by provider ID. A no-op (not an error) if that provider
/// has no open pane -- `PaneManager::close_pane` already tolerates this
/// (pane_host.rs), and a caller racing a close against an already-closed
/// pane is a normal condition, not a failure. See open_cloud_chat_panes' doc on
/// why a single `run_on_main_thread` call is dispatch and guaranteed-prompt
/// delivery in one step now.
///
/// items.id=330: the close dispatch runs FIRST, cookie persist (items.id=224
/// resolution) after -- confirmed live this session (visible ~1s delay
/// before a closed pane actually stopped compositing on a newly-navigated-to
/// tab) that the previous persist-then-close ordering held the pane
/// on-screen for however long `persist_cookies_from_jar`'s cookie-jar round
/// trip took (up to `COOKIE_OP_TIMEOUT`, 500ms, per pane). Safe to reorder:
/// `persist_cookies_from_jar` reads CEF's *global* cookie manager by URL
/// (`cookie_manager_get_global_manager`), not anything tied to this specific
/// pane's `Browser` instance, so it works identically whether the browser
/// has already been torn down or not. Its failure is still only ever
/// logged, never a reason this command returns an error.
#[tauri::command]
#[specta::specta]
pub async fn close_cloud_chat_pane(
    provider_id: String,
    key_registry: State<'_, KeyRegistry>,
    app_handle: tauri::AppHandle,
    pool: State<'_, sqlx::SqlitePool>,
) -> Result<(), String> {
    // items.id=646: nothing can be open when CEF never started, so there is
    // nothing to close or persist; not an error.
    if !cef_available() {
        log::debug!("cloud_chat_pane: close ignored, CEF is unavailable");
        return Ok(());
    }
    {
        let provider_id = provider_id.clone();
        app_handle
            .run_on_main_thread(move || {
                pane_host::dispatch(PaneCommand::Close { key: provider_id })
            })
            .map_err(|e| e.to_string())?;
    }

    session_hygiene::note_closed(&provider_id);

    // items.id=778: closing the pane itself never waits for a rotation; the
    // cookie save does. When the gate refuses (a rotation under way) the
    // cookies are not saved this time and the pane closes regardless.
    let lease = match crate::auth::writer_gate::command(&key_registry).await {
        Ok(lease) => Some(lease),
        Err(e) => {
            log::warn!("cloud_chat_pane: cookies not saved on close, {e}");
            None
        }
    };
    // items.id=622: the same jar gate as the restore. If a sign-out's cleanup
    // is pending or runs long, the persist is skipped, never raced against the wipe.
    let jar = if lease.is_some() {
        let jar = session_hygiene::acquire_jar().await;
        if jar.is_none() {
            log::warn!("cloud_chat_pane: cookies not saved on close, the jar is being cleared");
        }
        jar
    } else {
        None
    };
    let session = if lease.is_some() && jar.is_some() {
        key_registry
            .with_key(|k| (k.user_id.clone(), key_hex(&k.data_key)))
            .await
    } else {
        None
    };

    match (
        session,
        provider_store::get_provider(&pool, &provider_id).await,
    ) {
        (Some((user_id, key_hex_str)), Ok(Some(provider))) => {
            if let (Some(launch_url), Some(jar)) = (provider.launch_url, jar.as_ref()) {
                persist_cookies_from_jar(&user_id, &key_hex_str, &provider_id, &launch_url, jar)
                    .await;
            }
        }
        (None, _) => log::warn!(
            "cloud_chat_pane: no resident session key -- closed provider={provider_id} \
             without cookie persist"
        ),
        (_, Ok(None)) => log::warn!(
            "cloud_chat_pane: provider={provider_id} not found in catalog -- closed without \
             cookie persist"
        ),
        (_, Err(e)) => log::warn!(
            "cloud_chat_pane: could not resolve provider={provider_id} for cookie persist: {e}"
        ),
    }

    Ok(())
}

/// items.id=359 pieces 4/5: makes `provider_id` (or none, to collapse to
/// the empty state) the one pane actually composited in the content
/// pane -- the rail+content-pane model's core mechanic. `None` no-ops if
/// nothing is active; a `provider_id` naming a pane that isn't currently
/// open (e.g. a race against a just-closed pane) is likewise a no-op at
/// the `pane_host::PaneManager::set_active_pane` layer (`panes.get_mut`
/// simply finds nothing), not an error -- same "a stale reference to a
/// pane is a normal race, not a failure" framing `close_cloud_chat_pane`
/// already documents.
#[tauri::command]
#[specta::specta]
pub async fn set_active_pane(
    key_registry: tauri::State<'_, crate::auth::registry::KeyRegistry>,
    provider_id: Option<String>,
    app_handle: tauri::AppHandle,
) -> Result<(), String> {
    // items.id=638: the session guard, before anything else.
    crate::auth::session::require_session(&key_registry).await?;
    set_active_pane_unguarded(provider_id, app_handle).await
}

/// The body of `set_active_pane` without the session guard: for the debug-only
/// verification rig (rig_hooks.rs), which drives panes logged out.
pub(crate) async fn set_active_pane_unguarded(
    provider_id: Option<String>,
    app_handle: tauri::AppHandle,
) -> Result<(), String> {
    ensure_cef_available()?;
    app_handle
        .run_on_main_thread(move || {
            pane_host::dispatch(PaneCommand::SetActivePane { key: provider_id })
        })
        .map_err(|e| e.to_string())
}

/// items.id=202 piece 4, real positioning fix 2026-08-07 -- stores the
/// frontend's live layout fractions (unchanged `PaneRectFraction` semantics:
/// fraction of the whole window's content area) and requests a redraw so the
/// GLArea's own `render` callback (pane_host.rs) picks up the new layout on
/// its very next tick. Called whenever the frontend's pane-dock region
/// resizes or `openPaneIds` changes (a different pane count changes the
/// column split even at the same dock size), and when the webview's
/// `devicePixelRatio` changes.
///
/// `device_pixel_ratio` is that value (items.id=1006): the pane scale every
/// pane's page zoom, input position and popup size follow. See
/// `cloud_chat_gpu_pane/pane_scale.rs`.
///
/// No window-geometry query here anymore. The old version queried
/// `window.inner_position()`/`inner_size()` to build an absolute
/// `PhysicalRect` for a separate OS window to sync against -- confirmed
/// broken on Wayland (pinned, wrong origin/size on this dev machine's
/// KDE/Wayland session) and the exact code this rewrite deletes rather than
/// patches. Under single-window compositing every pane's target is already
/// expressed relative to the GLArea's own size (render.rs's `render()`
/// reads `PaneLayoutState` directly), so there is nothing left to query.
#[tauri::command]
#[specta::specta]
pub async fn set_pane_layout(
    key_registry: tauri::State<'_, crate::auth::registry::KeyRegistry>,
    layout: Vec<PaneLayoutEntry>,
    device_pixel_ratio: f64,
    layout_state: State<'_, PaneLayoutState>,
    app_handle: tauri::AppHandle,
) -> Result<(), String> {
    // items.id=638: the session guard, before anything else.
    crate::auth::session::require_session(&key_registry).await?;
    set_pane_layout_unguarded(layout, device_pixel_ratio, layout_state, app_handle).await
}

/// The body of `set_pane_layout` without the session guard: for the debug-only
/// verification rig (rig_hooks.rs), which drives panes logged out.
pub(crate) async fn set_pane_layout_unguarded(
    layout: Vec<PaneLayoutEntry>,
    device_pixel_ratio: f64,
    layout_state: State<'_, PaneLayoutState>,
    app_handle: tauri::AppHandle,
) -> Result<(), String> {
    ensure_cef_available()?;
    // items.id=1006: stored before the redraw below, which reads it.
    pane_host::report_webview_scale(device_pixel_ratio);
    {
        let mut map = layout_state.0.lock().unwrap();
        map.clear();
        for entry in layout {
            map.insert(entry.provider_id, entry.rect);
        }
    }

    app_handle
        .run_on_main_thread(pane_host::queue_draw)
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// Forwards one mouse-button transition inside an open pane's on-screen
/// rect, hit-tested natively by the browser's own DOM (items.id=257 Path
/// B) -- the frontend's invisible per-pane hit-layer, one
/// absolutely-positioned `<div>` per open pane, kept in sync with the exact
/// same `PaneRectFraction` geometry `set_pane_layout` already reports (see
/// `paneLayout.ts`). Replaces the GDK input-shape click-routing mechanism
/// (items.id=257 Path A), which froze the whole client's Wayland pointer
/// input the moment it was given a non-empty region -- root-caused this
/// session (see pane_host.rs's module doc) to GDK's non-native child
/// windows never getting a real Wayland compositor surface to route input
/// to.
///
/// `x`/`y` arrive already pane-local, in the pane hit-div's own CSS pixel
/// space (`PointerEvent.offsetX`/`offsetY`). No origin subtraction is needed:
/// the browser's own hit-testing already did the pane-scoping a GDK-side
/// `hit_test_pane` used to be needed for. These are not CEF's units: the pane
/// host multiplies them by the pane scale `k` to get view coordinates
/// (`PaneHost::dom_pixels_to_cef`, items.id=1006), and does the same for the
/// move, wheel and popup commands.
///
/// A no-op (not an error) if `provider_id` names a pane that has already
/// closed by the time this arrives -- an event racing a close is expected,
/// not a failure, matching `close_cloud_chat_pane`'s own framing.
#[tauri::command]
#[specta::specta]
// IPC command signature mirrors the DOM event shape 1:1 (see doc above) --
// a wrapper struct would just move the sprawl, and would also touch the
// frontend's paneLayout.ts call site for no readability gain.
#[allow(clippy::too_many_arguments)]
pub async fn forward_pane_mouse_click(
    key_registry: tauri::State<'_, crate::auth::registry::KeyRegistry>,
    provider_id: String,
    x: f64,
    y: f64,
    button: PaneMouseButton,
    mouseup: bool,
    click_count: i32,
    buttons: u16,
    modifiers: PaneEventModifiers,
    app_handle: tauri::AppHandle,
) -> Result<(), String> {
    // items.id=638: the session guard, before anything else.
    crate::auth::session::require_session(&key_registry).await?;
    ensure_cef_available()?;
    app_handle
        .run_on_main_thread(move || {
            pane_host::dispatch(PaneCommand::MouseClick {
                key: provider_id,
                x,
                y,
                button,
                mouseup,
                click_count,
                buttons,
                modifiers,
            })
        })
        .map_err(|e| e.to_string())
}

/// Forwards a pointer move (or leave) inside an open pane's on-screen rect.
/// See `forward_pane_mouse_click`'s doc for the coordinate/no-op contract,
/// which this shares. The frontend coalesces these to at most one per
/// animation frame before sending -- the native GDK path this replaces ran
/// in-process at whatever rate the OS reported; this path crosses an IPC
/// boundary per call, so batching to the frame rate the compositor can
/// actually show avoids flooding it without a perceptible behavior change.
#[allow(clippy::too_many_arguments)]
#[tauri::command]
#[specta::specta]
pub async fn forward_pane_mouse_move(
    key_registry: tauri::State<'_, crate::auth::registry::KeyRegistry>,
    provider_id: String,
    x: f64,
    y: f64,
    leaving: bool,
    buttons: u16,
    modifiers: PaneEventModifiers,
    app_handle: tauri::AppHandle,
) -> Result<(), String> {
    // items.id=638: the session guard, before anything else.
    crate::auth::session::require_session(&key_registry).await?;
    ensure_cef_available()?;
    app_handle
        .run_on_main_thread(move || {
            pane_host::dispatch(PaneCommand::MouseMove {
                key: provider_id,
                x,
                y,
                leaving,
                buttons,
                modifiers,
            })
        })
        .map_err(|e| e.to_string())
}

/// Forwards a wheel/scroll event inside an open pane's on-screen rect. See
/// `forward_pane_mouse_click`'s doc for the coordinate/no-op contract.
/// Unlike mouse-move, not throttled by the frontend -- CEF's own
/// scroll-momentum handling needs per-event delta fidelity, the same reason
/// the deleted GDK scroll handler forwarded every `scroll-event` unthrottled.
#[allow(clippy::too_many_arguments)]
#[tauri::command]
#[specta::specta]
pub async fn forward_pane_mouse_wheel(
    key_registry: tauri::State<'_, crate::auth::registry::KeyRegistry>,
    provider_id: String,
    x: f64,
    y: f64,
    delta_x: f64,
    delta_y: f64,
    modifiers: PaneEventModifiers,
    app_handle: tauri::AppHandle,
) -> Result<(), String> {
    // items.id=638: the session guard, before anything else.
    crate::auth::session::require_session(&key_registry).await?;
    ensure_cef_available()?;
    app_handle
        .run_on_main_thread(move || {
            pane_host::dispatch(PaneCommand::MouseWheel {
                key: provider_id,
                x,
                y,
                delta_x,
                delta_y,
                modifiers,
            })
        })
        .map_err(|e| e.to_string())
}

/// Forwards one keyboard event into an open pane's CEF browser, once it has
/// DOM focus (`PaneHitLayer.tsx`'s per-pane hit-div already claims focus on
/// pointerdown, same element `forward_pane_mouse_click` fires from -- no
/// separate focus IPC call needed on the frontend side).
///
/// `windows_key_code` comes from the DOM `KeyboardEvent.keyCode` -- despite
/// being deprecated, it still follows the long-standing web-platform
/// convention of matching Windows virtual-key codes across engines, which is
/// exactly what CEF's `KeyEvent::windows_key_code` expects regardless of
/// platform. `dom_code` is the DOM `KeyboardEvent.code`; the platform host
/// turns it into CEF's `native_key_code` (`PaneSurface::native_key_code`,
/// items.id=1076), from which the page's `event.code` comes. Neither it nor
/// `character` is ever logged.
///
/// `character` is 0 for non-printable keys (arrows, Enter, Backspace, ...)
/// and the key's single UTF-16 code unit otherwise -- the frontend sends a
/// `RawKeyDown` for every keydown, followed by a `Char` call only when
/// `character != 0`, mirroring CEF's own RAWKEYDOWN-then-CHAR convention for
/// text input.
///
/// Same no-op-on-already-closed-pane contract as `forward_pane_mouse_click`.
#[tauri::command]
#[specta::specta]
// Same rationale as forward_pane_mouse_click's own allow.
#[allow(clippy::too_many_arguments)]
pub async fn forward_pane_key(
    key_registry: tauri::State<'_, crate::auth::registry::KeyRegistry>,
    provider_id: String,
    event_type: PaneKeyEventType,
    windows_key_code: i32,
    dom_code: String,
    character: u16,
    modifiers: PaneEventModifiers,
    app_handle: tauri::AppHandle,
) -> Result<(), String> {
    // items.id=638: the session guard, before anything else.
    crate::auth::session::require_session(&key_registry).await?;
    ensure_cef_available()?;
    app_handle
        .run_on_main_thread(move || {
            pane_host::dispatch(PaneCommand::KeyEvent {
                key: provider_id,
                event_type,
                windows_key_code,
                dom_code,
                character,
                modifiers,
            })
        })
        .map_err(|e| e.to_string())
}

/// items.id=1076: composed text for a pane, in the order the input method
/// reported it (`key_input::TextInput`). Keys go to `forward_pane_key`.
#[tauri::command]
#[specta::specta]
pub async fn forward_pane_text(
    key_registry: tauri::State<'_, crate::auth::registry::KeyRegistry>,
    provider_id: String,
    input: TextInput,
    app_handle: tauri::AppHandle,
) -> Result<(), String> {
    // items.id=638: the session guard, before anything else.
    crate::auth::session::require_session(&key_registry).await?;
    ensure_cef_available()?;
    app_handle
        .run_on_main_thread(move || {
            pane_host::dispatch(PaneCommand::PaneText {
                key: provider_id,
                input,
            })
        })
        .map_err(|e| e.to_string())
}

/// items.id=1076: `forward_pane_text` for the pane's popup; `provider_id` is
/// the parent pane's.
#[tauri::command]
#[specta::specta]
pub async fn forward_popup_text(
    key_registry: tauri::State<'_, crate::auth::registry::KeyRegistry>,
    provider_id: String,
    input: TextInput,
    app_handle: tauri::AppHandle,
) -> Result<(), String> {
    // items.id=638: the session guard, before anything else.
    crate::auth::session::require_session(&key_registry).await?;
    ensure_cef_available()?;
    app_handle
        .run_on_main_thread(move || {
            pane_host::dispatch(PaneCommand::PopupText {
                key: provider_id,
                input,
            })
        })
        .map_err(|e| e.to_string())
}

/// items.id=364: steps an open pane's CEF zoom level up/down/reset (a
/// per-pane `f64` tracked in `PaneState`, see `pane_host.rs`) by forwarding
/// straight to `BrowserHost::set_zoom_level` -- the same mechanism a normal
/// browser's own Ctrl+=/Ctrl+-/Ctrl+0 accelerator would use, just driven from
/// this app's own frontend since CEF's Chrome-runtime browser has no browser
/// chrome of its own to bind that accelerator (see `ZoomDirection`'s own
/// doc). The pane's open popup, if any, takes the same level: pane_host.rs's
/// `PaneManager::apply_zoom` sets both, and sets them again after a main frame
/// loads and when the pane scale changes (items.id=1006).
#[tauri::command]
#[specta::specta]
pub async fn adjust_pane_zoom(
    key_registry: tauri::State<'_, crate::auth::registry::KeyRegistry>,
    provider_id: String,
    direction: ZoomDirection,
    app_handle: tauri::AppHandle,
) -> Result<(), String> {
    // items.id=638: the session guard, before anything else.
    crate::auth::session::require_session(&key_registry).await?;
    ensure_cef_available()?;
    app_handle
        .run_on_main_thread(move || {
            pane_host::dispatch(PaneCommand::AdjustZoom {
                key: provider_id,
                direction,
            })
        })
        .map_err(|e| e.to_string())
}

/// items.id=367: popup counterpart to `forward_pane_key` -- same
/// windows_key_code/dom_code/character/RawKeyDown-then-Char contract, see that
/// command's own doc. Missing entirely until now: `PopupHitLayer.tsx` only
/// ever forwarded mouse click/move/wheel (items.id=234's original scope),
/// so a popup could be clicked into and focused but never actually typed
/// into -- confirmed by Jason live, 2026-08-30 (Claude's Google sign-in
/// popup accepted focus/clicks but no keystrokes reached it, reproducing
/// even via a plain in-app pane switch away and back, not just after an
/// OS-level focus round-trip).
#[tauri::command]
#[specta::specta]
// Same rationale as forward_pane_mouse_click's own allow.
#[allow(clippy::too_many_arguments)]
pub async fn forward_popup_key(
    key_registry: tauri::State<'_, crate::auth::registry::KeyRegistry>,
    provider_id: String,
    event_type: PaneKeyEventType,
    windows_key_code: i32,
    dom_code: String,
    character: u16,
    modifiers: PaneEventModifiers,
    app_handle: tauri::AppHandle,
) -> Result<(), String> {
    // items.id=638: the session guard, before anything else.
    crate::auth::session::require_session(&key_registry).await?;
    ensure_cef_available()?;
    app_handle
        .run_on_main_thread(move || {
            pane_host::dispatch(PaneCommand::PopupKeyEvent {
                key: provider_id,
                event_type,
                windows_key_code,
                dom_code,
                character,
                modifiers,
            })
        })
        .map_err(|e| e.to_string())
}

/// items.id=234: popup counterpart to `forward_pane_mouse_click` -- same
/// coordinate/no-op contract, except `x`/`y` are local to the popup's own
/// on-screen rect (`cloud-chat-popup-opened`'s reported `rect`), not the parent
/// pane's. `provider_id` names the *parent* pane (popups have no separate
/// id-keyspace, see `PaneManager.popups`'s own doc, pane_host.rs).
#[tauri::command]
#[specta::specta]
// Same rationale as forward_pane_mouse_click's own allow: signature mirrors
// the DOM event shape 1:1, a wrapper struct would just move the sprawl.
#[allow(clippy::too_many_arguments)]
pub async fn forward_popup_mouse_click(
    key_registry: tauri::State<'_, crate::auth::registry::KeyRegistry>,
    provider_id: String,
    x: f64,
    y: f64,
    button: PaneMouseButton,
    mouseup: bool,
    click_count: i32,
    buttons: u16,
    modifiers: PaneEventModifiers,
    app_handle: tauri::AppHandle,
) -> Result<(), String> {
    // items.id=638: the session guard, before anything else.
    crate::auth::session::require_session(&key_registry).await?;
    ensure_cef_available()?;
    app_handle
        .run_on_main_thread(move || {
            pane_host::dispatch(PaneCommand::PopupMouseClick {
                key: provider_id,
                x,
                y,
                button,
                mouseup,
                click_count,
                buttons,
                modifiers,
            })
        })
        .map_err(|e| e.to_string())
}

/// items.id=234: popup counterpart to `forward_pane_mouse_move`.
#[allow(clippy::too_many_arguments)]
#[tauri::command]
#[specta::specta]
pub async fn forward_popup_mouse_move(
    key_registry: tauri::State<'_, crate::auth::registry::KeyRegistry>,
    provider_id: String,
    x: f64,
    y: f64,
    leaving: bool,
    buttons: u16,
    modifiers: PaneEventModifiers,
    app_handle: tauri::AppHandle,
) -> Result<(), String> {
    // items.id=638: the session guard, before anything else.
    crate::auth::session::require_session(&key_registry).await?;
    ensure_cef_available()?;
    app_handle
        .run_on_main_thread(move || {
            pane_host::dispatch(PaneCommand::PopupMouseMove {
                key: provider_id,
                x,
                y,
                leaving,
                buttons,
                modifiers,
            })
        })
        .map_err(|e| e.to_string())
}

/// items.id=234: popup counterpart to `forward_pane_mouse_wheel`.
#[allow(clippy::too_many_arguments)]
#[tauri::command]
#[specta::specta]
pub async fn forward_popup_mouse_wheel(
    key_registry: tauri::State<'_, crate::auth::registry::KeyRegistry>,
    provider_id: String,
    x: f64,
    y: f64,
    delta_x: f64,
    delta_y: f64,
    modifiers: PaneEventModifiers,
    app_handle: tauri::AppHandle,
) -> Result<(), String> {
    // items.id=638: the session guard, before anything else.
    crate::auth::session::require_session(&key_registry).await?;
    ensure_cef_available()?;
    app_handle
        .run_on_main_thread(move || {
            pane_host::dispatch(PaneCommand::PopupMouseWheel {
                key: provider_id,
                x,
                y,
                delta_x,
                delta_y,
                modifiers,
            })
        })
        .map_err(|e| e.to_string())
}

/// items.id=853: the user closes `provider_id`'s popup (the content-head
/// "Close popup" button, or Ctrl+W while one is open). `provider_id` names the
/// *parent* pane, as for the other popup commands. A no-op, not an error, when
/// that pane has no popup (it may have closed itself first): the pane host
/// only closes a popup it still tracks. The popup's own page sees a closed
/// window (`close_browser(true)`, no unload prompt), the same as a user closing
/// a browser popup, so a provider's OAuth code treats it as a cancelled
/// sign-in. The pane itself is untouched.
#[tauri::command]
#[specta::specta]
pub async fn close_cloud_chat_popup(
    provider_id: String,
    app_handle: tauri::AppHandle,
) -> Result<(), String> {
    ensure_cef_available()?;
    app_handle
        .run_on_main_thread(move || {
            pane_host::dispatch(PaneCommand::ClosePopup { key: provider_id })
        })
        .map_err(|e| e.to_string())
}

/// items.id=1026 (PANE-10): the popups open now, for a view that mounts after
/// their `cloud-chat-popup-opened` events. Empty where Cloud Chat is
/// unavailable.
#[tauri::command]
#[specta::specta]
pub async fn list_pane_popups(
    key_registry: tauri::State<'_, crate::auth::registry::KeyRegistry>,
    app_handle: tauri::AppHandle,
) -> Result<Vec<PopupOpenedPayload>, String> {
    // items.id=638: the session guard, before anything else.
    crate::auth::session::require_session(&key_registry).await?;
    if ensure_cef_available().is_err() {
        return Ok(Vec::new());
    }
    let (tx, rx) = tokio::sync::oneshot::channel();
    app_handle
        .run_on_main_thread(move || {
            // A send error means this command is gone: nothing to tell.
            let _ = tx.send(pane_host::popups());
        })
        .map_err(|e| e.to_string())?;
    let popups = rx.await.map_err(|e| e.to_string())?;
    Ok(popups
        .into_iter()
        .map(|(provider_id, rect)| PopupOpenedPayload { provider_id, rect })
        .collect())
}

/// items.id=1093: the panes whose page was not loaded, for a view that mounts
/// after their `cloud-chat-pane-not-loaded` events. Empty where Cloud Chat is
/// unavailable.
#[tauri::command]
#[specta::specta]
pub async fn list_unloaded_panes(
    key_registry: tauri::State<'_, crate::auth::registry::KeyRegistry>,
    app_handle: tauri::AppHandle,
) -> Result<Vec<String>, String> {
    // items.id=638: the session guard, before anything else.
    crate::auth::session::require_session(&key_registry).await?;
    if ensure_cef_available().is_err() {
        return Ok(Vec::new());
    }
    let (tx, rx) = tokio::sync::oneshot::channel();
    app_handle
        .run_on_main_thread(move || {
            // A send error means this command is gone: nothing to tell.
            let _ = tx.send(pane_host::unloaded());
        })
        .map_err(|e| e.to_string())?;
    rx.await.map_err(|e| e.to_string())
}

/// items.id=1076: the kind now, for a view that mounts after the last
/// `cloud-chat-field-kind` event.
#[tauri::command]
#[specta::specta]
pub async fn pane_field_kind(
    provider_id: String,
    popup: bool,
    key_registry: tauri::State<'_, crate::auth::registry::KeyRegistry>,
) -> Result<PaneFieldKindPayload, String> {
    // items.id=638: the session guard, before anything else.
    crate::auth::session::require_session(&key_registry).await?;
    #[cfg(target_os = "linux")]
    return Ok(crate::cloud_chat_gpu_pane::field_kind::current(
        &provider_id,
        popup,
    ));
    #[cfg(not(target_os = "linux"))]
    Ok(PaneFieldKindPayload {
        provider_id,
        popup,
        kind: FieldKind::Sensitive,
        seq: 0,
    })
}

/// items.id=1076: how a sensitive box is typed on this computer. `Off` when it
/// cannot be told.
#[tauri::command]
#[specta::specta]
pub async fn pane_password_route(
    key_registry: tauri::State<'_, crate::auth::registry::KeyRegistry>,
    app_handle: tauri::AppHandle,
) -> Result<PasswordRoute, String> {
    // items.id=638: the session guard, before anything else.
    crate::auth::session::require_session(&key_registry).await?;
    #[cfg(target_os = "linux")]
    {
        let Some(window) = app_handle.get_webview_window("main") else {
            return Ok(PasswordRoute::Off);
        };
        let (tx, rx) = tokio::sync::oneshot::channel();
        crate::webview_preedit::ask_if_passwords_are_marked(&window, move |marked| {
            // A send error means this command is gone: nothing to tell.
            let _ = tx.send(marked);
        })
        .map_err(|e| e.to_string())?;
        Ok(match rx.await {
            Ok(true) => PasswordRoute::Field,
            _ => PasswordRoute::Off,
        })
    }
    #[cfg(not(target_os = "linux"))]
    {
        // Windows and macOS webviews mark a password box themselves (not run).
        let _ = app_handle;
        Ok(PasswordRoute::Field)
    }
}

#[cfg(test)]
mod rail_summary_tests {
    use super::*;

    /// items.id=1093: no row refuses; every seeded provider still opens.
    #[tokio::test]
    async fn a_provider_with_no_row_is_not_opened_and_every_seeded_one_is() {
        let pool = seeded_pool().await;
        assert!(read_login_hosts(&pool, "no-such-provider").await.is_err());
        let ids: Vec<String> = sqlx::query_scalar("SELECT id FROM providers")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert!(ids.iter().any(|id| id == "gemini"));
        for id in ids {
            let json = read_login_hosts(&pool, &id).await.unwrap();
            assert_eq!(json != "[]", id == "gemini", "{id}");
        }
    }

    async fn seeded_pool() -> sqlx::SqlitePool {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("in-memory pool");
        {
            let mut conn = pool.acquire().await.unwrap();
            crate::persistence::migrations::run_migrations(&mut conn, "shared", None)
                .await
                .expect("run shared migrations");
        }
        pool
    }

    async fn seeded_provider(id: &str) -> provider_store::Provider {
        let pool = seeded_pool().await;
        provider_store::get_provider(&pool, id)
            .await
            .expect("get_provider")
            .expect("seeded provider exists")
    }

    /// A seeded hosted API row, chosen by field so no test names a provider.
    async fn seeded_hosted_provider() -> provider_store::Provider {
        let pool = seeded_pool().await;
        provider_store::list_providers_by_type(&pool, "cloud_inference_api")
            .await
            .expect("list_providers_by_type")
            .into_iter()
            .next()
            .expect("a seeded hosted row exists")
    }

    /// items.id=603: a rail row without a level is skipped, never rendered
    /// as an "unrated" row.
    #[tokio::test]
    async fn rail_row_without_a_level_is_skipped() {
        let mut p = seeded_provider("claude").await;
        assert!(summarize_for_rail(p.clone()).is_some());
        p.privacy_guardian_default_level = None;
        assert!(summarize_for_rail(p).is_none());
    }

    #[tokio::test]
    async fn summary_carries_level() {
        let p = seeded_provider("claude").await;
        let s = summarize_for_rail(p.clone()).expect("claude has a level");
        assert_eq!(
            Some(s.privacy_guardian_default_level),
            p.privacy_guardian_default_level
        );
    }

    /// items.id=692 / decisions.id=680: the ceiling's anonymity rule gates
    /// QR's own hosted API calls only. A non-anonymous Cloud Chat provider
    /// stays on the rail (the rail takes no ceiling input at all), and the
    /// hosted API providers the ceiling does gate never appear on it.
    #[tokio::test]
    async fn rail_is_not_gated_by_the_anonymity_rule() {
        let claude = seeded_provider("claude").await;
        assert!(!claude.is_anonymous, "claude is a non-anonymous provider");
        assert!(is_rail_visible(&claude));

        let hosted = seeded_hosted_provider().await;
        assert!(!hosted.is_anonymous);
        assert!(
            !is_rail_visible(&hosted),
            "hosted API rows never join the rail"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stored(name: &str, domain: &str) -> StoredCookie {
        StoredCookie {
            name: name.to_owned(),
            value: "v".to_owned(),
            domain: domain.to_owned(),
            path: "/".to_owned(),
            secure: true,
            httponly: true,
            same_site: 0,
            priority: 0,
            has_expires: false,
            expires: None,
            creation: 0,
            last_access: 0,
        }
    }

    // items.id=873 Part B: a host-only cookie must not come back as a domain cookie.
    #[test]
    fn a_domain_cookie_keeps_its_leading_dot() {
        assert_eq!(
            restore_domain(".google.com", "gemini.google.com"),
            ".google.com"
        );
        assert_eq!(
            restore_domain(".gemini.google.com", "gemini.google.com"),
            ".gemini.google.com"
        );
    }

    #[test]
    fn a_host_only_cookie_of_the_launch_host_is_restored_with_an_empty_domain() {
        assert_eq!(restore_domain("gemini.google.com", "gemini.google.com"), "");
        // Case and one trailing dot do not change that.
        assert_eq!(restore_domain("Gemini.Google.com", "gemini.google.com"), "");
        assert_eq!(
            restore_domain("gemini.google.com.", "gemini.google.com"),
            ""
        );
    }

    #[test]
    fn a_dotless_domain_that_is_not_the_launch_host_is_kept_as_stored() {
        assert_eq!(
            restore_domain("accounts.google.com", "gemini.google.com"),
            "accounts.google.com"
        );
        assert_eq!(
            restore_domain("evilgemini.google.com", "gemini.google.com"),
            "evilgemini.google.com"
        );
        // No launch host known: nothing is rewritten.
        assert_eq!(restore_domain("gemini.google.com", ""), "gemini.google.com");
        // An empty stored domain stays empty.
        assert_eq!(restore_domain("", "gemini.google.com"), "");
    }

    fn row(name: &str, domain: &str, path: &str) -> StoredCookie {
        let mut c = stored(name, domain);
        c.path = path.to_owned();
        c
    }

    fn kept(rows: &[StoredCookie]) -> Vec<(String, String, String)> {
        without_shadowing_domain_rows(rows, "gemini.google.com")
            .into_iter()
            .map(|c| (c.name.clone(), c.domain.clone(), c.path.clone()))
            .collect()
    }

    fn t(name: &str, domain: &str, path: &str) -> (String, String, String) {
        (name.to_owned(), domain.to_owned(), path.to_owned())
    }

    // Stores written before the fix can hold both forms of one cookie.
    #[test]
    fn a_duplicate_pair_restores_the_host_only_row_only() {
        let rows = [
            row("OSID", ".gemini.google.com", "/"),
            row("OSID", "gemini.google.com", "/"),
            row("COMPASS", "gemini.google.com", "/"),
            row("COMPASS", ".gemini.google.com", "/"),
        ];
        assert_eq!(
            kept(&rows),
            vec![
                t("OSID", "gemini.google.com", "/"),
                t("COMPASS", "gemini.google.com", "/")
            ]
        );
    }

    #[test]
    fn a_domain_row_with_no_host_only_twin_is_kept() {
        let rows = [row("OSID", ".gemini.google.com", "/")];
        assert_eq!(kept(&rows), vec![t("OSID", ".gemini.google.com", "/")]);
    }

    #[test]
    fn a_host_only_row_with_no_domain_twin_is_kept() {
        let rows = [row("OSID", "gemini.google.com", "/")];
        assert_eq!(kept(&rows), vec![t("OSID", "gemini.google.com", "/")]);
    }

    #[test]
    fn the_same_name_on_a_different_path_is_a_different_cookie() {
        let rows = [
            row("OSID", "gemini.google.com", "/a"),
            row("OSID", ".gemini.google.com", "/b"),
        ];
        assert_eq!(
            kept(&rows),
            vec![
                t("OSID", "gemini.google.com", "/a"),
                t("OSID", ".gemini.google.com", "/b")
            ]
        );
    }

    #[test]
    fn other_domains_are_never_dropped_and_matching_ignores_case() {
        let rows = [
            row("SID", ".google.com", "/"),
            row("SID", "gemini.google.com", "/"),
            row("OSID", "Gemini.Google.com", "/"),
            row("OSID", ".GEMINI.google.com", "/"),
        ];
        assert_eq!(
            kept(&rows),
            vec![
                t("SID", ".google.com", "/"),
                t("SID", "gemini.google.com", "/"),
                t("OSID", "Gemini.Google.com", "/"),
            ]
        );
        // No launch host known: nothing is dropped.
        assert_eq!(without_shadowing_domain_rows(&rows, "").len(), rows.len());
    }

    #[test]
    fn the_launch_host_is_read_lowercase_from_the_launch_url() {
        assert_eq!(
            launch_host_of("https://Gemini.Google.com/app?x=1"),
            "gemini.google.com"
        );
        assert_eq!(launch_host_of("not a url"), "");
        assert_eq!(launch_host_of(""), "");
    }

    #[test]
    fn the_cef_cookie_carries_the_restored_domain_and_nothing_else_changes() {
        let host_only =
            stored_cookie_to_cef(&stored("OSID", "gemini.google.com"), "gemini.google.com");
        assert_eq!(host_only.domain.to_string(), "");
        assert_eq!(host_only.name.to_string(), "OSID");
        assert_eq!(host_only.path.to_string(), "/");
        assert_eq!(host_only.secure, 1);
        assert_eq!(host_only.httponly, 1);
        let domain = stored_cookie_to_cef(&stored("SID", ".google.com"), "gemini.google.com");
        assert_eq!(domain.domain.to_string(), ".google.com");
        assert_eq!(domain.name.to_string(), "SID");
    }

    // The persist side keeps the host/domain distinction in what it stores (the stored
    // domain is CEF's own string), which is what restore_domain reads back.
    #[test]
    fn stored_domains_round_trip_through_the_cef_cookie_struct() {
        let c = stored_cookie_to_cef(
            &stored("COMPASS", ".gemini.google.com"),
            "gemini.google.com",
        );
        assert_eq!(cef_cookie_to_stored(&c).domain, ".gemini.google.com");
    }

    #[test]
    fn should_persist_not_dispatched() {
        assert!(!should_persist(false, None));
    }

    #[test]
    fn should_persist_timed_out() {
        assert!(!should_persist(true, Some(CookieVisitOutcome::TimedOut)));
    }

    #[test]
    fn should_persist_channel_closed() {
        assert!(!should_persist(
            true,
            Some(CookieVisitOutcome::ChannelClosed)
        ));
    }

    #[test]
    fn should_persist_completed() {
        assert!(should_persist(true, Some(CookieVisitOutcome::Completed)));
    }
}
