// src-tauri/tests/cef_field_kind.rs
//
// items.id=1076: what the app is told about the box that has the focus, on a
// real CEF off-screen browser. The page process is qr-cef-helper running
// `page_field`, as in the app; the app side is the app's own `FieldSurface`,
// wired as render.rs wires it (tests/pane_field_scan.rs checks that wiring).
//
// Headless, no sandbox, no GPU, made-up pages from a loopback server that
// 127.0.0.1 and localhost both reach (two sites). CEF can start only once in a
// process: this file holds exactly one test.
#![cfg(target_os = "linux")]

use std::io::{Read, Write};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cef::*;
use quietrabbit_lib::cloud_chat_gpu_pane::field_kind::{self, FieldSurface, Sink};
use quietrabbit_lib::cloud_chat_gpu_pane::render::configure_popup;
use quietrabbit_lib::commands::cloud_chat_pane::FieldKind::{self, Ordinary, Sensitive};

const DEADLINE: Duration = Duration::from_secs(60);
/// How long a kind must then stay: a late message from another frame.
const SETTLE: Duration = Duration::from_millis(400);
const KEY: &str = "cef-field-kind";
const ROW: i32 = 30;

const STYLE: &str = "<style>body{margin:0}input,textarea,button,iframe,div{display:block;\
width:300px;height:30px;margin:0;border:0;padding:0;background:#eee}</style>";

/// The rows of the first page, top to bottom.
#[derive(Clone, Copy)]
enum At {
    Text,
    Password,
    Code,
    TextArea,
    Editable,
    NewPassword,
    CrossPassword,
    CrossText,
    ClosedShadow,
    SameText,
    PopupButton,
    Eye,
    Blank,
}

fn page(path: &str, port: u16) -> String {
    let there = format!("http://localhost:{port}");
    let body = match path {
        "/" => format!(
            "<input id=t><input id=p type=password><input autocomplete=one-time-code>\
<textarea></textarea><div contenteditable></div><input autocomplete='section-a new-password'>\
<iframe src='{there}/password'></iframe><iframe src='{there}/text'></iframe><div id=shadow></div>\
<iframe src='/text'></iframe>\
<button onclick=\"window.open('/popup','p','width=400,height=300')\">open</button>\
<button onclick=\"p.type=p.type=='password'?'text':'password'\">eye</button>\
<script>shadow.attachShadow({{mode:'closed'}}).innerHTML=\
'<input type=password style=\"width:300px;height:30px;border:0;padding:0\">'</script>"
        ),
        "/password" => "<input type=password>".to_owned(),
        // No script on these: what was remembered must go with the page all the
        // same.
        "/text" => "<input>".to_owned(),
        "/plain-login" => "<input type=password id=q>".to_owned(),
        "/same-names" => "<input id=p>".to_owned(),
        "/same-names-q" => "<input id=q>".to_owned(),
        "/nothing" => "<p>made up</p>".to_owned(),
        "/autofocus" => "<textarea autofocus></textarea>".to_owned(),
        "/popup" => "<input type=password><input>".to_owned(),
        _ => String::new(),
    };
    format!("<!doctype html>{STYLE}<body>{body}")
}

fn serve() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a loopback port");
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            std::thread::spawn(move || {
                let mut buffer = [0u8; 4096];
                let read = stream.read(&mut buffer).unwrap_or(0);
                let request = String::from_utf8_lossy(&buffer[..read]).into_owned();
                let body = page(request.split_whitespace().nth(1).unwrap_or("/"), port);
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\n\
                     Cache-Control: no-store\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            });
        }
    });
    port
}

#[derive(Clone)]
struct Seen {
    /// The pane's browser, then the popup's.
    browsers: Arc<Mutex<Vec<Browser>>>,
    /// Main-frame loads that ended, per browser identifier.
    loaded: Arc<Mutex<Vec<i32>>>,
    /// Every change told, with when.
    told: Arc<Mutex<Vec<(Instant, bool, FieldKind)>>>,
    ended: Arc<Mutex<u32>>,
    pane: FieldSurface,
    popup: FieldSurface,
}

impl Seen {
    fn new() -> Self {
        let told: Arc<Mutex<Vec<(Instant, bool, FieldKind)>>> = Arc::default();
        let surface = |popup: bool, generation: u64| {
            let told = told.clone();
            let sink: Sink =
                Arc::new(move |p| told.lock().unwrap().push((Instant::now(), p.popup, p.kind)));
            FieldSurface::new(KEY.to_owned(), popup, generation, sink)
        };
        Self {
            pane: surface(false, 1),
            popup: surface(true, 2),
            browsers: Arc::default(),
            loaded: Arc::default(),
            told,
            ended: Arc::default(),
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
                    "disable-popup-blocking", "site-per-process",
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
                rect.height = 450;
            }
        }
    }
}

wrap_load_handler! {
    struct Load { seen: Seen, field: FieldSurface, }
    impl LoadHandler {
        fn on_load_start(&self, _browser: Option<&mut Browser>, frame: Option<&mut Frame>, _transition: TransitionType) {
            self.field.on_load_start(frame);
        }

        fn on_load_end(&self, browser: Option<&mut Browser>, frame: Option<&mut Frame>, _code: std::os::raw::c_int) {
            if frame.is_some_and(|f| f.is_main() != 0) {
                if let Some(browser) = browser {
                    self.seen.loaded.lock().unwrap().push(browser.identifier());
                }
            }
        }
    }
}

wrap_request_handler! {
    struct Requests { seen: Seen, field: FieldSurface, }
    impl RequestHandler {
        fn on_render_process_terminated(
            &self,
            _browser: Option<&mut Browser>,
            _status: TerminationStatus,
            _error_code: std::os::raw::c_int,
            _error_string: Option<&CefString>,
        ) {
            self.field.reset();
            *self.seen.ended.lock().unwrap() += 1;
        }
    }
}

wrap_life_span_handler! {
    struct Life { seen: Seen, }
    impl LifeSpanHandler {
        fn on_after_created(&self, browser: Option<&mut Browser>) {
            if let Some(browser) = browser {
                self.seen.browsers.lock().unwrap().push(browser.clone());
            }
        }

        fn on_before_popup(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            _popup_id: std::os::raw::c_int,
            _target_url: Option<&CefString>,
            _target_frame_name: Option<&CefString>,
            _target_disposition: WindowOpenDisposition,
            _user_gesture: std::os::raw::c_int,
            _popup_features: Option<&PopupFeatures>,
            window_info: Option<&mut WindowInfo>,
            client: Option<&mut Option<Client>>,
            settings: Option<&mut BrowserSettings>,
            _extra_info: Option<&mut Option<DictionaryValue>>,
            _no_javascript_access: Option<&mut std::os::raw::c_int>,
        ) -> std::os::raw::c_int {
            configure_popup(window_info.expect("window info"), settings);
            *client.expect("a client slot") =
                Some(TestClient::new(self.seen.clone(), self.seen.popup.clone()));
            0
        }
    }
}

wrap_client! {
    struct TestClient { seen: Seen, field: FieldSurface, }
    impl Client {
        fn render_handler(&self) -> Option<RenderHandler> { Some(Render::new(())) }
        fn load_handler(&self) -> Option<LoadHandler> {
            Some(Load::new(self.seen.clone(), self.field.clone()))
        }
        fn request_handler(&self) -> Option<RequestHandler> {
            Some(Requests::new(self.seen.clone(), self.field.clone()))
        }
        fn life_span_handler(&self) -> Option<LifeSpanHandler> { Some(Life::new(self.seen.clone())) }
        fn on_process_message_received(
            &self,
            _browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            _source_process: ProcessId,
            message: Option<&mut ProcessMessage>,
        ) -> std::os::raw::c_int {
            self.field.on_message(frame, message) as _
        }
    }
}

struct Run {
    seen: Seen,
    /// From a click to the change it caused being told.
    times: Vec<Duration>,
    failed: Vec<String>,
}

impl Run {
    fn until(&self, what: &str, done: impl Fn() -> bool) {
        let start = Instant::now();
        while !done() {
            assert!(
                start.elapsed() < DEADLINE,
                "CEF: no {what} within {DEADLINE:?}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn browser(&self, popup: bool) -> Browser {
        self.seen.browsers.lock().unwrap()[popup as usize].clone()
    }

    fn click(&mut self, popup: bool, row: i32) {
        let host = self.browser(popup).host().expect("host");
        host.set_focus(1);
        let at = MouseEvent {
            x: 10,
            y: ROW * row + ROW / 2,
            modifiers: 0,
        };
        host.send_mouse_click_event(Some(&at), MouseButtonType::LEFT, 0, 1);
        host.send_mouse_click_event(Some(&at), MouseButtonType::LEFT, 1, 1);
    }

    /// Waits for `kind`, then holds it to it for `SETTLE`. A failure is kept,
    /// so that one run names every case.
    fn expect(&mut self, what: &str, popup: bool, kind: FieldKind) {
        let start = Instant::now();
        let now = || field_kind::current(KEY, popup).kind;
        while now() != kind && start.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(2));
        }
        std::thread::sleep(SETTLE);
        if now() != kind {
            self.failed
                .push(format!("{what}: {:?}, not {kind:?}", now()));
        }
    }

    fn box_is(&mut self, what: &str, at: At, kind: FieldKind) {
        // From the other kind, so that the answer is a change.
        let from = if kind == Ordinary {
            At::Password
        } else {
            At::Text
        };
        let other = if kind == Ordinary {
            Sensitive
        } else {
            Ordinary
        };
        self.click(false, from as i32);
        self.expect(&format!("{what} (before)"), false, other);
        let before = self.seen.told.lock().unwrap().len();
        let clicked = Instant::now();
        self.click(false, at as i32);
        self.expect(what, false, kind);
        if let Some((when, _, _)) = self.seen.told.lock().unwrap().get(before) {
            self.times.push(when.duration_since(clicked));
        }
    }

    fn load(&mut self, url: &str) {
        let browser = self.browser(false);
        let before = self.seen.loaded.lock().unwrap().len();
        browser
            .main_frame()
            .expect("a frame")
            .load_url(Some(&CefString::from(url)));
        self.until("load", || self.seen.loaded.lock().unwrap().len() > before);
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// The renderer processes under this one.
fn renderers() -> Vec<i32> {
    let mut parents = std::collections::HashMap::new();
    let mut renderers = Vec::new();
    for entry in std::fs::read_dir("/proc").unwrap().flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<i32>() else {
            continue;
        };
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            continue;
        };
        let after = stat.rsplit_once(") ").map(|(_, rest)| rest).unwrap_or("");
        if let Some(parent) = after.split(' ').nth(1).and_then(|p| p.parse::<i32>().ok()) {
            parents.insert(pid, parent);
        }
        let line = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
        if String::from_utf8_lossy(&line).contains("--type=renderer") {
            renderers.push(pid);
        }
    }
    let own = std::process::id() as i32;
    renderers.retain(|pid| {
        let mut at = *pid;
        while let Some(parent) = parents.get(&at) {
            if *parent == own {
                return true;
            }
            at = *parent;
        }
        false
    });
    renderers
}

#[test]
fn the_app_is_told_what_kind_of_box_has_the_focus_on_real_cef() {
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
    let port = serve();
    let here = format!("http://127.0.0.1:{port}");
    let seen = Seen::new();
    let mut run = Run {
        seen: seen.clone(),
        times: Vec::new(),
        failed: Vec::new(),
    };

    let window = WindowInfo {
        windowless_rendering_enabled: 1,
        ..Default::default()
    };
    let created = browser_host_create_browser(
        Some(&window),
        Some(&mut TestClient::new(seen.clone(), seen.pane.clone())),
        Some(&CefString::from(format!("{here}/").as_str())),
        Some(&BrowserSettings::default()),
        None,
        None,
    );
    assert_eq!(created, 1, "CEF refused to create a browser");
    run.until("page", || !seen.loaded.lock().unwrap().is_empty());
    std::thread::sleep(Duration::from_secs(1));
    run.expect("before any focus", false, Sensitive);

    run.box_is("text", At::Text, Ordinary);
    run.box_is("password", At::Password, Sensitive);
    run.box_is("one-time code", At::Code, Sensitive);
    run.box_is("textarea", At::TextArea, Ordinary);
    run.box_is("contenteditable", At::Editable, Ordinary);
    run.box_is("new-password text box", At::NewPassword, Sensitive);
    run.box_is("cross-site password", At::CrossPassword, Sensitive);
    run.box_is("cross-site text", At::CrossText, Ordinary);
    run.box_is("closed shadow password", At::ClosedShadow, Sensitive);
    run.box_is("same-site frame text", At::SameText, Ordinary);
    run.box_is("nothing", At::Blank, Sensitive);

    // From one frame straight to another: the frame left answers late.
    run.click(false, At::CrossPassword as i32);
    run.expect("in the password frame", false, Sensitive);
    run.click(false, At::CrossText as i32);
    run.expect("password frame to text frame", false, Ordinary);
    run.click(false, At::Text as i32);
    run.expect("text frame to the page", false, Ordinary);

    // The eye button turns the password box into a text box.
    run.click(false, At::Password as i32);
    run.expect("password before the eye button", false, Sensitive);
    run.click(false, At::Eye as i32);
    run.expect("the eye button", false, Sensitive);
    run.click(false, At::Password as i32);
    run.expect("the shown password", false, Sensitive);

    // A message no version of page_field sends, with arguments to ignore.
    run.click(false, At::Text as i32);
    run.expect("text before a forged message", false, Ordinary);
    let frame = run.browser(false).main_frame().expect("a frame");
    let forge = |name: &str| {
        let mut message = process_message_create(Some(&CefString::from(name))).unwrap();
        let list = message.argument_list().expect("arguments");
        list.set_string(0, Some(&CefString::from("x".repeat(1 << 20).as_str())));
        seen.pane
            .on_message(Some(&mut frame.clone()), Some(&mut message))
    };
    assert!(!forge("another.message"), "not this module's");
    run.expect("another module's message", false, Ordinary);
    assert!(forge("qr.field.ordinary!"));
    run.expect("an unknown field message", false, Sensitive);

    // The popup has its own surface. (A click in the box that already has the
    // focus says nothing: move away first.)
    run.click(false, At::Password as i32);
    run.expect("password before the popup", false, Sensitive);
    run.click(false, At::Text as i32);
    run.expect("text before the popup", false, Ordinary);
    run.click(false, At::PopupButton as i32);
    run.until("popup", || seen.browsers.lock().unwrap().len() == 2);
    let popup = run.browser(true).identifier();
    run.until("popup load", || {
        seen.loaded.lock().unwrap().contains(&popup)
    });
    std::thread::sleep(Duration::from_millis(500));
    run.expect("the pane's button", false, Sensitive);
    run.expect("a new popup", true, Sensitive);
    run.click(true, 1);
    run.expect("popup text", true, Ordinary);
    run.expect("the pane while the popup types", false, Sensitive);
    run.click(true, 0);
    run.expect("popup password", true, Sensitive);
    run.click(true, 1);
    run.expect("popup text again", true, Ordinary);
    // What render::forget_popup does when a popup closes.
    field_kind::forget(&KEY.to_owned(), true, 2);
    run.expect("a closed popup", true, Sensitive);
    let told = seen.told.lock().unwrap().len();
    run.click(true, 0);
    run.click(true, 1);
    std::thread::sleep(SETTLE);
    assert_eq!(
        seen.told.lock().unwrap().len(),
        told,
        "a closed popup was still heard"
    );
    run.browser(true).host().expect("host").close_browser(1);

    // A new page: nothing is known until it says so.
    run.click(false, At::Text as i32);
    run.expect("text before a new page", false, Ordinary);
    // To another site: CEF says nothing about the box that was left.
    run.load(&format!("http://localhost:{port}/nothing"));
    run.expect("a new page with no focus", false, Sensitive);
    run.load(&format!("{here}/autofocus"));
    run.expect("a new page that focuses its box", false, Ordinary);

    // What was remembered of a box does not reach the next page. (CEF gives
    // each page a new frame identity, so this cannot tell whether the memory
    // itself was emptied: tests/pane_field_scan.rs holds that.)
    run.load(&format!("{here}/"));
    run.box_is("password on the way out", At::Password, Sensitive);
    run.load(&format!("{here}/same-names"));
    run.click(false, At::Text as i32);
    run.expect("the same id on the next page", false, Ordinary);

    // The same after a page that ran no script.
    run.load(&format!("{here}/plain-login"));
    run.click(false, At::Text as i32);
    run.expect("a password box on a page without script", false, Sensitive);
    run.load(&format!("{here}/same-names-q"));
    run.click(false, At::Text as i32);
    run.expect("its id on the page after it", false, Ordinary);

    // The page process ends.
    let ended = renderers();
    assert!(!ended.is_empty(), "no renderer found");
    for pid in ended {
        let status = std::process::Command::new("kill")
            .args(["-9", &pid.to_string()])
            .status()
            .expect("kill");
        assert!(status.success(), "kill {pid}");
    }
    run.until("renderer end", || *seen.ended.lock().unwrap() > 0);
    run.expect("after the page process ended", false, Sensitive);

    let mut times = run.times.clone();
    times.sort();
    println!(
        "click to the app side: {} clicks, median {:?}, longest {:?}",
        times.len(),
        times.get(times.len() / 2),
        times.last()
    );

    run.browser(false).host().expect("host").close_browser(1);
    std::thread::sleep(Duration::from_secs(1));
    shutdown();
    assert!(run.failed.is_empty(), "{}", run.failed.join("\n"));
}
