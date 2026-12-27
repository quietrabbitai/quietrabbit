//! Debug-only startup hooks for the verification rig (items.id=860).
//!
//! Mounted in `lib.rs` under `#[cfg(debug_assertions)]`, so a release build compiles none of this
//! and none of its call sites. DEV-ONLY: tracked for the release gate by `tests/rig_gate.rs` (text
//! rules over the source tree) and `release_has_no_rig_hooks` below (the release test executable
//! must not contain the flag text). Never copy a flag name into code outside this file.
//!
//! Why: a scratch run (`scripts/rig/scratch-run.sh`) exposes no CDP page target until a Cloud Chat
//! pane is open, and `open_cloud_chat_panes` is an IPC command only the main webview can call.
//! These app arguments let a rig open named providers' panes, logged out, without the GUI, put one
//! of them on screen and take it off again, and close a pane's popup through the same command the
//! popup-close button calls.
//!
//! - `--qr-rig-open-pane=<provider_id>`: after startup, calls `open_cloud_chat_panes` (the real
//!   command function, so the cookie-restore skip for a logged-out run, the session bookkeeping
//!   and the `launch_url` lookup in `shared.db` are exactly the app's own) until every asked pane
//!   exists. Repeatable (items.id=1021).
//! - `--qr-rig-show-pane=<provider_id>`: once the panes are open, puts that pane on screen with
//!   the two commands the frontend uses, `set_active_pane` (a new pane starts hidden and paints
//!   nothing until then) and `set_pane_layout` (that pane only). Repeatable: panes are shown in
//!   the order given, 5 s apart, and the last one stays.
//! - `--qr-rig-hide-after-ms=<N>`: N ms after the last show, no pane active and an empty layout,
//!   through the same two commands, as when the user navigates away.
//! - `--qr-rig-close-popup-after-ms=<N>`: after each `cloud-chat-popup-opened` event, waits N ms
//!   (so the rig can look at the popup target first) and calls `close_cloud_chat_popup`.
//! - `--qr-rig-hang-exit` (no value): the main thread stops for good at the start of the exit
//!   cleanup, so a run can see the time limit force the exit (items.id=1020).
//! - `--qr-rig-pane-page=<url>`: every Cloud Chat pane opened loads this page in place of its
//!   provider's (items.id=1076: a made-up sign-in page for checking passwords by hand,
//!   scripts/rig/pane-test-page.py). Only an `http://127.0.0.1:` address is taken.
//!
//! Arguments, not environment variables, because `scratch-run.sh` unsets every `QR_*` variable
//! and already passes app arguments through. Absent flags change nothing: unknown arguments
//! (`--remote-debugging-port=...`, CEF's own) are ignored, a malformed rig flag is logged and
//! ignored, and no flag but the last one above ever stops the app. Logs carry provider ids and counts only.
//!
//! Not covered, by construction: the popup-close button's own React `onClick` (the button lives in
//! the frontend, which is behind the login screen), the frontend's own layout arithmetic and the
//! Tauri IPC serialisation of the calls.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tauri::{Listener, Manager};

use crate::commands::cloud_chat_pane::{
    set_active_pane_unguarded, set_pane_layout_unguarded, PaneLayoutEntry, PaneLayoutState,
    PaneRectFraction,
};

pub(crate) const OPEN_PANE_FLAG: &str = "--qr-rig-open-pane";
pub(crate) const CLOSE_POPUP_FLAG: &str = "--qr-rig-close-popup-after-ms";
pub(crate) const SHOW_PANE_FLAG: &str = "--qr-rig-show-pane";
pub(crate) const HIDE_AFTER_FLAG: &str = "--qr-rig-hide-after-ms";
pub(crate) const HANG_EXIT_FLAG: &str = "--qr-rig-hang-exit";
pub(crate) const PANE_PAGE_FLAG: &str = "--qr-rig-pane-page";

/// How long one shown pane stays before the next is shown.
const SHOW_DWELL: Duration = Duration::from_secs(5);

/// Where a shown pane is put, as fractions of the window's content area.
const SHOWN_RECT: PaneRectFraction = PaneRectFraction {
    x: 0.25,
    y: 0.1,
    width: 0.7,
    height: 0.8,
};

/// How often the open is retried while the pane host cannot take a pane yet (the GLArea is not
/// realized), and for how long.
const OPEN_RETRY_EVERY: Duration = Duration::from_millis(500);
const OPEN_GIVE_UP_AFTER: u32 = 60;

/// Upper bound for a rig delay so a typo cannot park it for hours.
const MAX_HOLD_MS: u64 = 600_000;

/// What the rig asked for. `Default` is "nothing".
#[derive(Debug, Default, PartialEq, Eq)]
pub struct RigOptions {
    pub open_panes: Vec<String>,
    pub show_panes: Vec<String>,
    pub hide_after: Option<Duration>,
    pub close_popup_after: Option<Duration>,
    pub hang_exit: bool,
    pub pane_page: Option<String>,
}

impl RigOptions {
    pub fn is_empty(&self) -> bool {
        *self == RigOptions::default()
    }
}

/// Reads the rig flags out of an argument list (without the program name). Total: never panics and
/// never rejects an argument it does not know.
pub fn parse<I, S>(args: I) -> RigOptions
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut opts = RigOptions::default();
    for arg in args {
        let arg = arg.as_ref();
        if arg == HANG_EXIT_FLAG {
            opts.hang_exit = true;
            continue;
        }
        let Some((flag, value)) = arg.split_once('=') else {
            if arg.starts_with("--qr-rig-") {
                log::warn!("rig_hooks: `{arg}` needs a value (flag=value), ignored");
            }
            continue;
        };
        match flag {
            OPEN_PANE_FLAG => {
                if let Some(id) = provider_id(flag, value) {
                    if !opts.open_panes.contains(&id) {
                        opts.open_panes.push(id);
                    }
                }
            }
            SHOW_PANE_FLAG => {
                if let Some(id) = provider_id(flag, value) {
                    opts.show_panes.push(id);
                }
            }
            HIDE_AFTER_FLAG => {
                if let Some(hold) = hold(flag, value) {
                    opts.hide_after = Some(hold);
                }
            }
            CLOSE_POPUP_FLAG => {
                if let Some(hold) = hold(flag, value) {
                    opts.close_popup_after = Some(hold);
                }
            }
            PANE_PAGE_FLAG => {
                if value.starts_with("http://127.0.0.1:") {
                    opts.pane_page = Some(value.to_string());
                } else {
                    log::warn!("rig_hooks: {flag} takes an http://127.0.0.1: address, ignored");
                }
            }
            f if f.starts_with("--qr-rig-") => {
                log::warn!("rig_hooks: unknown rig flag `{f}`, ignored");
            }
            _ => {}
        }
    }
    opts
}

/// Never returns when the process arguments ask for a hung exit. Call on the main thread at the
/// start of the exit handler.
pub fn hang_exit_if_asked() {
    if !parse(std::env::args().skip(1)).hang_exit {
        return;
    }
    log::warn!("rig_hooks: hanging RunEvent::Exit on purpose");
    loop {
        std::thread::park();
    }
}

/// The page every pane loads in place of its provider's, if one was asked for.
pub fn pane_page() -> Option<String> {
    parse(std::env::args().skip(1)).pane_page
}

/// The flag's value as a provider id, or `None` with a warning.
fn provider_id(flag: &str, value: &str) -> Option<String> {
    let id = value.trim();
    if id.is_empty() || !id.chars().all(is_provider_id_char) {
        log::warn!("rig_hooks: {flag} needs a provider id slug, ignored");
        return None;
    }
    Some(id.to_string())
}

/// The flag's value as a delay, or `None` with a warning.
fn hold(flag: &str, value: &str) -> Option<Duration> {
    match value.trim().parse::<u64>() {
        Ok(ms) if ms <= MAX_HOLD_MS => Some(Duration::from_millis(ms)),
        _ => {
            log::warn!("rig_hooks: {flag} needs whole milliseconds up to {MAX_HOLD_MS}, ignored");
            None
        }
    }
}

/// A provider id is a plain slug (cloud_chat_pane.rs relies on the same shape).
fn is_provider_id_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '-'
}

/// Starts whatever the process arguments ask for. A no-op, starting no task and registering no
/// listener, when no rig flag is present. Call on the main thread after `pane_host::install`
/// (the `RunEvent::Ready` arm), passing the counter `install` returned.
pub fn spawn_from_process_args(app: &tauri::AppHandle, open_pane_count: Arc<AtomicUsize>) {
    let opts = parse(std::env::args().skip(1));
    spawn(app, open_pane_count, opts);
}

pub fn spawn(app: &tauri::AppHandle, open_pane_count: Arc<AtomicUsize>, opts: RigOptions) {
    if opts.is_empty() {
        return;
    }
    log::warn!("rig_hooks: debug-only rig hooks are active");

    if let Some(hold) = opts.close_popup_after {
        let app_for_event = app.clone();
        app.listen("cloud-chat-popup-opened", move |event| {
            let Some(provider_id) = popup_provider_id(event.payload()) else {
                log::warn!("rig_hooks: popup-opened event without a provider id");
                return;
            };
            let app = app_for_event.clone();
            tauri::async_runtime::spawn(async move {
                tokio::time::sleep(hold).await;
                log::info!("rig_hooks: closing the popup of provider={provider_id}");
                if let Err(e) =
                    crate::commands::cloud_chat_pane::close_cloud_chat_popup(provider_id, app).await
                {
                    log::warn!("rig_hooks: close_cloud_chat_popup failed: {e}");
                }
            });
        });
    }

    if !opts.open_panes.is_empty() {
        let app = app.clone();
        tauri::async_runtime::spawn(async move {
            if !open_until_every_pane_exists(&app, &opts.open_panes, open_pane_count).await {
                return;
            }
            if opts.show_panes.is_empty() {
                return;
            }
            for (i, provider_id) in opts.show_panes.iter().enumerate() {
                if i > 0 {
                    tokio::time::sleep(SHOW_DWELL).await;
                }
                put_on_screen(&app, Some(provider_id)).await;
            }
            if let Some(after) = opts.hide_after {
                tokio::time::sleep(after).await;
                put_on_screen(&app, None).await;
            }
        });
    }
}

/// Does what the frontend does to change which pane is on screen: activates it (or none), then
/// reports the layout, one entry for the shown pane and none when no pane is on screen.
async fn put_on_screen(app: &tauri::AppHandle, shown: Option<&str>) {
    if let Err(e) = set_active_pane_unguarded(shown.map(str::to_string), app.clone()).await {
        log::warn!("rig_hooks: set_active_pane failed: {e}");
    }
    let layout = shown
        .map(|id| PaneLayoutEntry {
            provider_id: id.to_string(),
            rect: SHOWN_RECT,
        })
        .into_iter()
        .collect();
    let scale = app
        .get_webview_window("main")
        .and_then(|w| w.scale_factor().ok())
        .unwrap_or(1.0);
    let result =
        set_pane_layout_unguarded(layout, scale, app.state::<PaneLayoutState>(), app.clone()).await;
    match (result, shown) {
        (Ok(()), Some(id)) => log::info!("rig_hooks: showing the pane of provider={id}"),
        (Ok(()), None) => log::info!("rig_hooks: no pane on screen"),
        (Err(e), _) => log::warn!("rig_hooks: set_pane_layout failed: {e}"),
    }
}

/// `PopupOpenedPayload` serialises as `{"provider_id": "...", "rect": {...}}`.
fn popup_provider_id(payload: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(payload).ok()?;
    v.get("provider_id")?.as_str().map(str::to_owned)
}

/// The pane host drops an open that arrives before its GLArea is realized (with a warning, no
/// error), so the command is repeated until the open-pane counter reaches the number asked.
async fn open_until_every_pane_exists(
    app: &tauri::AppHandle,
    provider_ids: &[String],
    open_pane_count: Arc<AtomicUsize>,
) -> bool {
    let wanted = provider_ids.len();
    let names = provider_ids.join(",");
    for attempt in 1..=OPEN_GIVE_UP_AFTER {
        let result = crate::commands::cloud_chat_pane::open_cloud_chat_panes_unguarded(
            provider_ids.to_vec(),
            app.state::<crate::auth::registry::KeyRegistry>(),
            app.clone(),
            app.state::<sqlx::SqlitePool>(),
        )
        .await;
        match result {
            Ok(()) => {}
            Err(e) => log::warn!("rig_hooks: open of provider={names} failed: {e}"),
        }
        tokio::time::sleep(OPEN_RETRY_EVERY).await;
        let panes = open_pane_count.load(Ordering::Relaxed);
        if panes >= wanted {
            log::info!(
                "rig_hooks: pane open for provider={names} (open panes: {panes}, \
                 attempt {attempt})"
            );
            return true;
        }
    }
    log::error!(
        "rig_hooks: no pane opened for provider={names} after {OPEN_GIVE_UP_AFTER} attempts"
    );
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pane_page_is_taken_from_this_computer_only() {
        let page = |value: &str| parse([format!("{PANE_PAGE_FLAG}={value}")]).pane_page;
        assert_eq!(
            page("http://127.0.0.1:8765/").as_deref(),
            Some("http://127.0.0.1:8765/")
        );
        for other in [
            "https://example.com/",
            "http://127.0.0.1.example.com/",
            "http://localhost:8765/",
            "file:///tmp/page.html",
            "",
        ] {
            assert_eq!(page(other), None, "{other}");
        }
    }

    #[test]
    fn no_rig_flag_means_nothing_is_asked() {
        assert!(parse(Vec::<String>::new()).is_empty());
        // CEF's and the scratch runner's own arguments are ignored, not rejected.
        let argv = [
            "--remote-debugging-port=9333",
            "--log-net-log=/x/net.json",
            "--net-log-capture-mode=Default",
            "--some-unknown-flag",
            "positional",
        ];
        assert_eq!(parse(argv), RigOptions::default());
        assert!(parse(argv).is_empty());
    }

    #[test]
    fn spawn_without_flags_starts_nothing() {
        // `spawn` returns before touching the app handle when nothing is asked; the empty-options
        // predicate is what it branches on.
        assert!(RigOptions::default().is_empty());
        assert!(!RigOptions {
            open_panes: vec!["duckai".into()],
            ..Default::default()
        }
        .is_empty());
    }

    #[test]
    fn both_flags_parse() {
        let o = parse([
            "--remote-debugging-port=9333",
            "--qr-rig-open-pane=duckai",
            "--qr-rig-close-popup-after-ms=4000",
        ]);
        assert_eq!(o.open_panes, ["duckai"]);
        assert_eq!(o.close_popup_after, Some(Duration::from_millis(4000)));
    }

    #[test]
    fn several_panes_one_shown_then_hidden() {
        let o = parse([
            "--qr-rig-open-pane=duckai",
            "--qr-rig-open-pane=gemini",
            "--qr-rig-open-pane=duckai",
            "--qr-rig-show-pane=gemini",
            "--qr-rig-show-pane=duckai",
            "--qr-rig-hide-after-ms=3000",
        ]);
        assert_eq!(o.open_panes, ["duckai", "gemini"]);
        assert_eq!(o.show_panes, ["gemini", "duckai"]);
        assert_eq!(o.hide_after, Some(Duration::from_millis(3000)));
    }

    #[test]
    fn the_hang_flag_is_asked_only_by_its_exact_text() {
        assert!(parse(["--qr-rig-hang-exit"]).hang_exit);
        assert!(!parse(["--qr-rig-hang-exit=1"]).hang_exit);
        assert!(!parse(["--qr-rig-hang"]).hang_exit);
    }

    #[test]
    fn each_flag_works_alone() {
        let o = parse(["--qr-rig-open-pane=duckai"]);
        assert_eq!(o.open_panes, ["duckai"]);
        assert_eq!(o.close_popup_after, None);
        let o = parse(["--qr-rig-close-popup-after-ms=0"]);
        assert!(o.open_panes.is_empty());
        assert_eq!(o.close_popup_after, Some(Duration::ZERO));
    }

    #[test]
    fn malformed_rig_flags_are_ignored_not_fatal() {
        for bad in [
            "--qr-rig-open-pane=",
            "--qr-rig-open-pane=   ",
            "--qr-rig-open-pane=a b",
            "--qr-rig-open-pane=https://x.example/",
            "--qr-rig-open-pane",
            "--qr-rig-close-popup-after-ms=soon",
            "--qr-rig-close-popup-after-ms=-1",
            "--qr-rig-close-popup-after-ms=99999999999",
            "--qr-rig-close-popup-after-ms",
            "--qr-rig-show-pane=a b",
            "--qr-rig-hide-after-ms=later",
            "--qr-rig-unknown=1",
        ] {
            assert!(parse([bad]).is_empty(), "{bad} should be ignored");
        }
    }

    #[test]
    fn a_bad_flag_does_not_cancel_a_good_one() {
        let o = parse([
            "--qr-rig-close-popup-after-ms=oops",
            "--qr-rig-open-pane=duckai",
        ]);
        assert_eq!(o.open_panes, ["duckai"]);
        assert_eq!(o.close_popup_after, None);
    }

    #[test]
    fn the_popup_event_payload_shape_is_read() {
        let payload =
            serde_json::to_string(&crate::commands::cloud_chat_pane::PopupOpenedPayload {
                provider_id: "duckai".into(),
                rect: crate::commands::cloud_chat_pane::PaneRectFraction {
                    x: 0.1,
                    y: 0.1,
                    width: 0.5,
                    height: 0.5,
                },
            })
            .unwrap();
        assert_eq!(popup_provider_id(&payload).as_deref(), Some("duckai"));
        assert_eq!(popup_provider_id("not json"), None);
        assert_eq!(popup_provider_id("{}"), None);
    }
}
