// src-tauri/tests/cef_exit_wait.rs
//
// items.id=992: the exit's wait for browsers to close, on real CEF off-screen
// browsers, through the app's own `pane_host::wait_for_browsers_closed` and
// list. The calling thread does nothing but wait, as the app's main thread does,
// so a pass shows CEF needs nothing from it to finish a close. The app's own
// life span handlers need an `AppHandle`; the one here lists browsers the same
// way (live_browsers.rs pins that the app's do).
//
// Headless, no sandbox, no GPU, the message loop on its own thread as in the
// app, a blank page, a temporary profile. CEF can start only once in a process:
// this file holds exactly one test.
#![cfg(target_os = "linux")]

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cef::*;
use quietrabbit_lib::cloud_chat_gpu_pane::live_browsers::BROWSERS;
use quietrabbit_lib::cloud_chat_gpu_pane::mailbox::{mailbox, MailSender};
use quietrabbit_lib::cloud_chat_gpu_pane::pane_host::wait_for_browsers_closed;

const DEADLINE: Duration = Duration::from_secs(90);
/// Far longer than a close takes, so a slow machine does not fail the test.
const BOUND: Duration = Duration::from_secs(30);

#[derive(Clone)]
struct Seen {
    loaded: Arc<Mutex<u32>>,
    closed: Arc<Mutex<u32>>,
    /// Where `on_after_created` delivers the browser, as the app's does.
    created: MailSender<Browser>,
}

wrap_app! {
    struct TestApp { marker: (), }
    impl App {
        fn on_before_command_line_processing(
            &self,
            _process_type: Option<&CefStringUtf16>,
            command_line: Option<&mut CommandLine>,
        ) {
            if let Some(cl) = command_line {
                for s in [
                    "no-sandbox", "headless", "disable-gpu", "no-zygote", "disable-dev-shm-usage",
                    "disable-background-networking", "disable-component-update", "no-first-run",
                ] {
                    cl.append_switch(Some(&CefString::from(s)));
                }
                cl.append_switch_with_value(
                    Some(&CefString::from("ozone-platform")),
                    Some(&CefString::from("headless")),
                );
            }
        }
    }
}

wrap_render_handler! {
    struct Render { marker: (), }
    impl RenderHandler {
        fn view_rect(&self, _browser: Option<&mut Browser>, rect: Option<&mut Rect>) {
            if let Some(rect) = rect {
                rect.width = 400;
                rect.height = 300;
            }
        }
    }
}

wrap_load_handler! {
    struct Load { seen: Seen, }
    impl LoadHandler {
        fn on_load_end(&self, _browser: Option<&mut Browser>, _frame: Option<&mut Frame>, _code: std::os::raw::c_int) {
            *self.seen.loaded.lock().unwrap() += 1;
        }
    }
}

wrap_life_span_handler! {
    struct Life { seen: Seen, }
    impl LifeSpanHandler {
        fn on_after_created(&self, browser: Option<&mut Browser>) {
            if let Some(browser) = browser {
                BROWSERS.pane_created(browser.identifier(), browser.clone());
                self.seen.created.send(browser.clone());
            }
        }

        fn on_before_close(&self, browser: Option<&mut Browser>) {
            if let Some(browser) = browser {
                *self.seen.closed.lock().unwrap() += 1;
                BROWSERS.closed(browser.identifier());
            }
        }
    }
}

wrap_client! {
    struct TestClient { seen: Seen, }
    impl Client {
        fn render_handler(&self) -> Option<RenderHandler> { Some(Render::new(())) }
        fn load_handler(&self) -> Option<LoadHandler> { Some(Load::new(self.seen.clone())) }
        fn life_span_handler(&self) -> Option<LifeSpanHandler> { Some(Life::new(self.seen.clone())) }
    }
}

fn create(seen: &Seen) {
    let window = WindowInfo {
        windowless_rendering_enabled: 1,
        external_begin_frame_enabled: 1,
        ..Default::default()
    };
    BROWSERS.asked();
    let created = browser_host_create_browser(
        Some(&window),
        Some(&mut TestClient::new(seen.clone())),
        Some(&CefString::from("about:blank")),
        Some(&BrowserSettings::default()),
        None,
        None,
    );
    assert_eq!(created, 1, "CEF refused to create a browser");
}

fn until(what: &str, done: impl Fn() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(
            start.elapsed() < DEADLINE,
            "CEF: no {what} within {DEADLINE:?}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn waits_out(closes: u32, seen: &Seen, what: &str) {
    let start = Instant::now();
    assert_eq!(wait_for_browsers_closed(BOUND), 0, "{what}");
    assert!(start.elapsed() < BOUND, "{what}");
    assert_eq!(*seen.closed.lock().unwrap(), closes, "{what}");
}

#[test]
fn the_exit_wait_sees_every_browser_closed_on_real_cef() {
    let _ = api_hash(sys::CEF_API_VERSION_LAST, 0);
    let args = args::Args::new();
    let profile = tempfile::tempdir().expect("temporary profile");
    let settings = Settings {
        windowless_rendering_enabled: 1,
        multi_threaded_message_loop: 1,
        no_sandbox: 1,
        root_cache_path: CefString::from(profile.path().join("cef").to_str().unwrap()),
        browser_subprocess_path: CefString::from(env!("CARGO_BIN_EXE_qr-cef-helper")),
        log_severity: LogSeverity::FATAL,
        ..Default::default()
    };
    let mut app = TestApp::new(());
    let init = initialize(
        Some(args.as_main_args()),
        Some(&settings),
        Some(&mut app),
        std::ptr::null_mut(),
    );
    assert_eq!(init, 1, "CEF did not start (initialize returned {init})");

    let (tx, rx) = mailbox();
    let seen = Seen {
        loaded: Arc::default(),
        closed: Arc::default(),
        created: tx,
    };

    // Two panes as `close_all_panes` leaves them: asked to close, then waited
    // for. The second is left for the wait itself to ask, as a browser whose
    // site-data clear is still pending is.
    create(&seen);
    create(&seen);
    until("two pages", || *seen.loaded.lock().unwrap() == 2);
    let first = rx.try_recv().expect("a browser");
    let second = rx.try_recv().expect("a browser");
    assert_eq!(BROWSERS.open().len(), 2);
    first.host().expect("host").close_browser(1);
    drop(first);
    drop(second);
    waits_out(2, &seen, "open panes");

    // A pane closed while its browser is still being created: its mailbox is
    // gone, so the browser is closed as it arrives, and the wait covers it.
    let (tx, rx) = mailbox();
    drop(rx);
    let late = Seen {
        created: tx,
        ..seen.clone()
    };
    create(&late);
    waits_out(3, &late, "a browser still being created");

    shutdown();
}
