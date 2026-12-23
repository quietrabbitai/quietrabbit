// src-tauri/tests/cef_key_input.rs
//
// items.id=1026: what a forwarded key does on a real CEF 158 off-screen
// browser, built by the app's own `key_input::cef_key_event`; and that a
// browser whose pane closed during its creation does not stay alive
// (mailbox.rs, PANE-3). Panes and popups share that receiver.
//
// The strokes are the ones frontend/src/cloudChatAccess/paneKeys.ts sends
// (paneKeys.test.ts pins those). Headless, no sandbox, no GPU: the clipboard
// is the headless platform's own, never the desktop's, and the profile is a
// temporary directory. Child processes run qr-cef-helper, as in the app, so the
// default test harness does. CEF can start only once in a process: this file
// holds exactly one test.
#![cfg(target_os = "linux")]

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cef::*;
use quietrabbit_lib::cloud_chat_gpu_pane::key_input::{cef_key_event, chord, Chord, KeyInput};
use quietrabbit_lib::cloud_chat_gpu_pane::mailbox::{mailbox, MailSender};
use quietrabbit_lib::commands::cloud_chat_pane::{PaneEventModifiers, PaneKeyEventType};

const DEADLINE: Duration = Duration::from_secs(90);
const PAGE: &str = "<!doctype html><textarea id=t></textarea>\
<form onsubmit=\"console.log('submitted');return false\"><input id=f></form>";

#[derive(Clone)]
struct Seen {
    console: Arc<Mutex<Vec<String>>>,
    loaded: Arc<Mutex<bool>>,
    closed: Arc<Mutex<bool>>,
    /// Where `on_after_created` delivers the browser, as the app's does.
    created: MailSender<Browser>,
}

impl Seen {
    fn new(created: MailSender<Browser>) -> Self {
        Self {
            console: Arc::default(),
            loaded: Arc::default(),
            closed: Arc::default(),
            created,
        }
    }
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
                rect.width = 800;
                rect.height = 600;
            }
        }
    }
}

wrap_load_handler! {
    struct Load { seen: Seen, }
    impl LoadHandler {
        fn on_load_end(&self, _browser: Option<&mut Browser>, _frame: Option<&mut Frame>, _code: std::os::raw::c_int) {
            *self.seen.loaded.lock().unwrap() = true;
        }
    }
}

wrap_display_handler! {
    struct Display { seen: Seen, }
    impl DisplayHandler {
        fn on_console_message(
            &self,
            _browser: Option<&mut Browser>,
            _level: LogSeverity,
            message: Option<&CefString>,
            _source: Option<&CefString>,
            _line: std::os::raw::c_int,
        ) -> std::os::raw::c_int {
            if let Some(message) = message {
                self.seen.console.lock().unwrap().push(message.to_string());
            }
            1
        }
    }
}

wrap_life_span_handler! {
    struct Life { seen: Seen, }
    impl LifeSpanHandler {
        fn on_after_created(&self, browser: Option<&mut Browser>) {
            if let Some(browser) = browser {
                self.seen.created.send(browser.clone());
            }
        }
        fn on_before_close(&self, _browser: Option<&mut Browser>) {
            *self.seen.closed.lock().unwrap() = true;
        }
    }
}

wrap_client! {
    struct TestClient { seen: Seen, }
    impl Client {
        fn render_handler(&self) -> Option<RenderHandler> { Some(Render::new(())) }
        fn load_handler(&self) -> Option<LoadHandler> { Some(Load::new(self.seen.clone())) }
        fn display_handler(&self) -> Option<DisplayHandler> { Some(Display::new(self.seen.clone())) }
        fn life_span_handler(&self) -> Option<LifeSpanHandler> { Some(Life::new(self.seen.clone())) }
    }
}

fn pump(ms: u64) {
    let start = Instant::now();
    while start.elapsed() < Duration::from_millis(ms) {
        do_message_loop_work();
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn pump_until(what: &str, done: impl Fn() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(
            start.elapsed() < DEADLINE,
            "CEF: no {what} within {DEADLINE:?}"
        );
        pump(20);
    }
}

fn create(url: &str, seen: &Seen) {
    let window = WindowInfo {
        windowless_rendering_enabled: 1,
        ..Default::default()
    };
    let created = browser_host_create_browser(
        Some(&window),
        Some(&mut TestClient::new(seen.clone())),
        Some(&CefString::from(url)),
        Some(&BrowserSettings::default()),
        None,
        None,
    );
    assert_eq!(created, 1, "CEF refused to create a browser");
}

struct Page {
    seen: Seen,
    host: BrowserHost,
    frame: Frame,
}

impl Page {
    fn js(&self, code: &str) {
        self.frame
            .execute_java_script(Some(&CefString::from(code)), None, 0);
        pump(250);
    }

    fn key(
        &self,
        event_type: PaneKeyEventType,
        code: i32,
        character: u16,
        ctrl: bool,
        shift: bool,
    ) {
        let input = KeyInput {
            event_type,
            windows_key_code: code,
            character,
            modifiers: PaneEventModifiers {
                shift,
                ctrl,
                alt: false,
                meta: false,
            },
        };
        self.host.send_key_event(Some(&cef_key_event(&input, code)));
        pump(60);
    }

    fn enter(&self, shift: bool) {
        use PaneKeyEventType::{Char, KeyUp, RawKeyDown};
        self.key(RawKeyDown, 13, 0, false, shift);
        self.key(Char, 13, 13, false, shift);
        self.key(KeyUp, 13, 0, false, shift);
    }

    fn insert(&self, text: &str) {
        let replace = Range {
            from: u32::MAX,
            to: u32::MAX,
        };
        self.host
            .ime_commit_text(Some(&CefString::from(text)), Some(&replace), 0);
        pump(150);
    }

    /// Empties and focuses `element`, runs `act`, and returns its value.
    fn typed(&self, element: &str, act: impl FnOnce(&Self)) -> String {
        self.js(&format!("{element}.value='';{element}.focus()"));
        self.seen.console.lock().unwrap().clear();
        act(self);
        pump(250);
        self.js(&format!(
            "console.log('value '+JSON.stringify({element}.value))"
        ));
        let console = self.seen.console.lock().unwrap();
        let line = console.iter().rev().find(|l| l.starts_with("value "));
        serde_json::from_str(&line.expect("the page's value")[6..]).unwrap()
    }
}

fn keys_behave(url: &str) {
    use PaneKeyEventType::{KeyUp, RawKeyDown};
    let (created_tx, created_rx) = mailbox();
    let seen = Seen::new(created_tx);
    create(url, &seen);
    pump_until("page load", || *seen.loaded.lock().unwrap());
    let browser = created_rx.try_recv().expect("the browser was delivered");
    let page = Page {
        seen: seen.clone(),
        host: browser.host().expect("host"),
        frame: browser.main_frame().expect("frame"),
    };
    page.host.set_focus(1);
    pump(300);

    // The headless platform's clipboard.
    page.js("t.value='CLIP';t.focus();t.select()");
    page.frame.copy();
    pump(400);

    let shift_enter = page.typed("t", |p| {
        p.insert("a");
        p.enter(true);
        p.insert("b");
    });
    assert_eq!(shift_enter, "a\nb", "Shift+Enter types a line break");

    page.typed("f", |p| p.enter(false));
    assert!(
        seen.console
            .lock()
            .unwrap()
            .iter()
            .any(|l| l == "submitted"),
        "Enter submits a form"
    );

    // Why a paste chord is held back: CEF pastes on the key-down by itself.
    // This is also the path an image paste takes.
    let by_cef = page.typed("t", |p| {
        p.key(RawKeyDown, 0x56, 0, true, false);
        p.key(KeyUp, 0x56, 0, true, false);
    });
    assert_eq!(by_cef, "CLIP", "CEF's own paste on Ctrl+V");

    // So QR inserts the text and does not send the key-down: one copy.
    assert_eq!(chord(RawKeyDown, true, 0x56), Chord::Paste);
    let by_qr = page.typed("t", |p| {
        p.insert("CLIP");
        p.key(KeyUp, 0x56, 0, true, false);
    });
    assert_eq!(by_qr, "CLIP", "one paste");

    page.host.close_browser(1);
    pump_until("close", || *seen.closed.lock().unwrap());
}

fn closed_during_creation_leaves_no_browser(url: &str) {
    let (created_tx, created_rx) = mailbox::<Browser>();
    let seen = Seen::new(created_tx);
    create(url, &seen);
    // The pane closes before CEF has delivered the browser.
    drop(created_rx);
    pump_until("close of the abandoned browser", || {
        *seen.closed.lock().unwrap()
    });
}

#[test]
fn forwarded_keys_and_abandoned_browsers_on_real_cef() {
    let _ = api_hash(sys::CEF_API_VERSION_LAST, 0);
    let args = args::Args::new();
    let profile = tempfile::tempdir().expect("temporary profile");
    let page = profile.path().join("page.html");
    std::fs::write(&page, PAGE).unwrap();
    let url = format!("file://{}", page.display());
    let settings = Settings {
        windowless_rendering_enabled: 1,
        no_sandbox: 1,
        root_cache_path: CefString::from(profile.path().join("cef").to_str().unwrap()),
        browser_subprocess_path: CefString::from(env!("CARGO_BIN_EXE_qr-cef-helper")),
        log_severity: LogSeverity::WARNING,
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
    pump(1000);

    keys_behave(&url);
    closed_during_creation_leaves_no_browser(&url);

    shutdown();
}
