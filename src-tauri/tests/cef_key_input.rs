// src-tauri/tests/cef_key_input.rs
//
// items.id=1076: what the page sees as `event.code` and `event.key`, with the
// native key code taken from the app's own table (`keycodes::x11_keycode`,
// what the Linux host's `native_key_code` returns).
//
// items.id=1076: composed text through `key_input::send_text`, and the caret
// position the page's composition reports.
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
use quietrabbit_lib::cloud_chat_gpu_pane::key_input::{
    cef_key_event, chord, send_text, Chord, Composed, Compositions, KeyInput, TextInput,
};
use quietrabbit_lib::cloud_chat_gpu_pane::keycodes::{x11_keycode, X11_KEYCODES};
use quietrabbit_lib::cloud_chat_gpu_pane::mailbox::{mailbox, MailSender};
use quietrabbit_lib::commands::cloud_chat_pane::{
    PaneCaretPayload, PaneEventModifiers, PaneKeyEventType,
};

const DEADLINE: Duration = Duration::from_secs(90);
const PAGE: &str = "<!doctype html><textarea id=t></textarea>\
<form onsubmit=\"console.log('submitted');return false\"><input id=f></form>\
<script>addEventListener('keydown',e=>console.log('key '+JSON.stringify([e.code,e.key])),true)</script>";

#[derive(Clone)]
struct Seen {
    console: Arc<Mutex<Vec<String>>>,
    loaded: Arc<Mutex<bool>>,
    closed: Arc<Mutex<bool>>,
    /// The last caret the composition reported.
    caret: Arc<Mutex<Option<PaneCaretPayload>>>,
    /// Where `on_after_created` delivers the browser, as the app's does.
    created: MailSender<Browser>,
}

impl Seen {
    fn new(created: MailSender<Browser>) -> Self {
        Self {
            console: Arc::default(),
            loaded: Arc::default(),
            closed: Arc::default(),
            caret: Arc::default(),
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
    struct Render { seen: Seen, }
    impl RenderHandler {
        fn on_ime_composition_range_changed(
            &self,
            _browser: Option<&mut Browser>,
            _selected_range: Option<&Range>,
            character_bounds: Option<&[Rect]>,
        ) {
            if let Some(caret) = PaneCaretPayload::at_end_of("p", false, character_bounds) {
                *self.seen.caret.lock().unwrap() = Some(caret);
            }
        }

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
        fn render_handler(&self) -> Option<RenderHandler> { Some(Render::new(self.seen.clone())) }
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
        windows_key_code: i32,
        dom_code: &str,
        character: u16,
        ctrl: bool,
        shift: bool,
    ) {
        let input = KeyInput {
            event_type,
            windows_key_code,
            native_key_code: x11_keycode(dom_code),
            character,
            modifiers: PaneEventModifiers {
                shift,
                ctrl,
                alt: false,
                meta: false,
            },
        };
        self.host.send_key_event(Some(&cef_key_event(&input)));
        pump(60);
    }

    /// The strokes paneKeys.ts sends for one DOM key.
    fn stroke(&self, key: &str, windows_key_code: i32, dom_code: &str, shift: bool) {
        use PaneKeyEventType::{Char, KeyUp, RawKeyDown};
        let text = match key {
            "Enter" => "\r",
            k if k.chars().count() == 1 => k,
            _ => "",
        };
        let own = match key.encode_utf16().collect::<Vec<_>>()[..] {
            [unit] => unit,
            _ => 0,
        };
        self.key(RawKeyDown, windows_key_code, dom_code, own, false, shift);
        for unit in text.encode_utf16() {
            self.key(Char, windows_key_code, dom_code, unit, false, shift);
        }
        self.key(KeyUp, windows_key_code, dom_code, own, false, shift);
    }

    fn enter(&self, shift: bool) {
        use PaneKeyEventType::{KeyUp, RawKeyDown};
        if shift {
            self.key(RawKeyDown, 16, "ShiftLeft", 0, false, true);
        }
        self.stroke("Enter", 13, "Enter", shift);
        if shift {
            self.key(KeyUp, 16, "ShiftLeft", 0, false, false);
        }
    }

    /// `[event.code, event.key]` of each key-down since the last `typed`.
    fn key_downs(&self) -> Vec<(String, String)> {
        let console = self.seen.console.lock().unwrap();
        console
            .iter()
            .filter_map(|l| l.strip_prefix("key "))
            .map(|l| serde_json::from_str(l).expect("a key line"))
            .collect()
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

/// What the frontend sends for one composition, sent as the host sends it.
fn composed_text_reaches_the_page_once(page: &Page) {
    use TextInput::{Cancel, Commit, Finish};
    let compose = |t: &str| TextInput::Compose(Composed::new(t));
    let commit = |t: &str| Commit(Composed::new(t));
    let mut live = Compositions::<u8>::default();
    let mut send = |p: &Page, input: TextInput| {
        if live.admit(&1, 1, &input) {
            send_text(&p.host, &input);
            pump(120);
        }
    };
    for element in ["t", "f"] {
        let pinyin = page.typed(element, |p| {
            send(p, compose("n"));
            send(p, compose("ni"));
            send(p, commit("\u{4f60}"));
        });
        assert_eq!(pinyin, "\u{4f60}", "the composition is replaced");
        let korean = page.typed(element, |p| {
            send(p, compose("\u{d55c}"));
            send(p, commit("\u{d55c}"));
            send(p, compose("\u{ae00}"));
            send(p, Finish);
            send(p, Cancel);
        });
        assert_eq!(korean, "\u{d55c}\u{ae00}", "Finish keeps the text");
        let cancelled = page.typed(element, |p| {
            send(p, commit("a"));
            send(p, compose("ni"));
            send(p, Cancel);
        });
        assert_eq!(cancelled, "a", "Cancel leaves nothing");
    }

    // With nothing composing, a cancel would delete what is selected.
    let select = "t.value='kept';t.focus();t.select()";
    let value = |p: &Page| {
        p.js("console.log('now '+t.value)");
        let console = p.seen.console.lock().unwrap();
        let line = console.iter().rev().find(|l| l.starts_with("now "));
        line.expect("the value")[4..].to_owned()
    };
    for nothing_live in [Cancel, Finish, compose("")] {
        page.js(select);
        send(page, nothing_live);
        assert_eq!(value(page), "kept", "the selection is left alone");
    }
    page.js(select);
    send_text(&page.host, &compose(""));
    pump(200);
    assert_eq!(value(page), "", "what `Compositions` is there to prevent");

    // The caret follows the composition.
    let mut ends = Vec::new();
    page.typed("t", |p| {
        for text in ["mm", "mmmmmm"] {
            *p.seen.caret.lock().unwrap() = None;
            send(p, compose(text));
            pump(400);
            let caret = p.seen.caret.lock().unwrap().clone().expect("a caret");
            assert!(caret.width > 0 && caret.height > 0, "{caret:?}");
            ends.push(caret.x + caret.width);
        }
        send(p, Cancel);
    });
    assert!(ends[1] > ends[0], "the caret moved right: {ends:?}");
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
    assert_eq!(
        page.key_downs(),
        pairs(&[("ShiftLeft", "Shift"), ("Enter", "Enter")])
    );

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
        p.key(RawKeyDown, 0x56, "KeyV", 0, true, false);
        p.key(KeyUp, 0x56, "KeyV", 0, true, false);
    });
    assert_eq!(by_cef, "CLIP", "CEF's own paste on Ctrl+V");

    // So QR inserts the text and does not send the key-down: one copy.
    assert_eq!(chord(RawKeyDown, true, 0x56), Chord::Paste);
    let by_qr = page.typed("t", |p| {
        p.insert("CLIP");
        p.key(KeyUp, 0x56, "KeyV", 0, true, false);
    });
    assert_eq!(by_qr, "CLIP", "one paste");

    pages_see_the_key_pressed(&page);
    every_table_row_is_its_own_code(&page);
    composed_text_reaches_the_page_once(&page);

    page.host.close_browser(1);
    pump_until("close", || *seen.closed.lock().unwrap());
}

fn pairs(of: &[(&str, &str)]) -> Vec<(String, String)> {
    of.iter()
        .map(|(code, key)| (code.to_string(), key.to_string()))
        .collect()
}

/// (DOM key, DOM keyCode, DOM code, shift, `event.key` in the page, value).
/// The keyCode of each is what WebKitGTK gives for that key and layout.
const TYPED: &[(&str, i32, &str, bool, &str, &str)] = &[
    ("Enter", 13, "NumpadEnter", false, "Enter", "\n"),
    ("a", 65, "KeyA", false, "a", "a"),
    ("!", 49, "Digit1", true, "!", "!"),
    ("4", 52, "Digit4", false, "4", "4"),
    ("/", 191, "Slash", false, "/", "/"),
    (" ", 32, "Space", false, " ", " "),
    ("z", 90, "KeyY", false, "z", "z"),
    // German AltGr. QR forwards no Alt for it: WebKitGTK reports it as
    // AltGraph with altKey false.
    ("@", 50, "KeyQ", false, "2", "@"),
    ("\u{20ac}", 0, "KeyE", false, "\0", "\u{20ac}"),
    // A `code` outside the table gives no native key; the key still works.
    ("a", 65, "Unidentified", false, "a", "a"),
];

fn pages_see_the_key_pressed(page: &Page) {
    for &(key, keycode, code, shift, seen_key, value) in TYPED {
        let typed = page.typed("t", |p| p.stroke(key, keycode, code, shift));
        assert_eq!(typed, value, "{code} enters its text once");
        let seen_code = if code == "Unidentified" { "" } else { code };
        assert_eq!(page.key_downs(), pairs(&[(seen_code, seen_key)]), "{code}");
    }
    // AltGr itself, held around the character it types.
    let typed = page.typed("t", |p| {
        use PaneKeyEventType::{KeyUp, RawKeyDown};
        p.key(RawKeyDown, 0, "AltRight", 0, false, false);
        p.stroke("@", 50, "KeyQ", false);
        p.key(KeyUp, 0, "AltRight", 0, false, false);
    });
    assert_eq!(typed, "@", "AltGr+Q enters @ once");
    let codes: Vec<String> = page.key_downs().into_iter().map(|(c, _)| c).collect();
    assert_eq!(codes, ["AltRight", "KeyQ"]);
}

fn every_table_row_is_its_own_code(page: &Page) {
    use PaneKeyEventType::{KeyUp, RawKeyDown};
    page.typed("t", |p| {
        for (code, _) in X11_KEYCODES {
            p.key(RawKeyDown, 0, code, 0, false, false);
            p.key(KeyUp, 0, code, 0, false, false);
        }
    });
    let seen: Vec<String> = page.key_downs().into_iter().map(|(c, _)| c).collect();
    // Chromium's own names for the two Super keys.
    let expected: Vec<&str> = X11_KEYCODES
        .iter()
        .map(|(code, _)| match *code {
            "OSLeft" => "MetaLeft",
            "OSRight" => "MetaRight",
            other => other,
        })
        .collect();
    assert_eq!(seen, expected);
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
