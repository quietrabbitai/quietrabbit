// src-tauri/tests/cef_popup_frames.rs
//
// items.id=1076: a Cloud Chat popup keeps getting frames after it navigates to
// another site and back, on a real CEF off-screen browser set up by the app's
// own `render::configure_popup`. Paced by QR instead, the popup stops for good
// when it returns into the renderer its opener uses: that is what a Google
// sign-in did after its passkey step.
//
// Headless, no sandbox, SwiftShader in place of a GPU, the message loop on its
// own thread as in the app, pages from a loopback server that 127.0.0.1 and
// localhost both reach (two sites). CEF can start only once in a process: this
// file holds exactly one test.
#![cfg(target_os = "linux")]

use std::io::{Read, Write};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cef::*;
use quietrabbit_lib::cloud_chat_gpu_pane::render::{configure_popup, WINDOWLESS_FRAME_RATE};

const DEADLINE: Duration = Duration::from_secs(90);
const PAGE: &str = "<!doctype html><body>page</body>";

#[derive(Clone, Default)]
struct Seen {
    console: Arc<Mutex<Vec<String>>>,
    browsers: Arc<Mutex<Vec<Browser>>>,
    closed: Arc<Mutex<Vec<i32>>>,
    /// Paints of popups.
    popup_paints: Arc<Mutex<u32>>,
    /// A popup's frame rate, readable only on CEF's UI thread.
    popup_rate: Arc<Mutex<i32>>,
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
                    "no-sandbox", "headless", "no-zygote", "disable-dev-shm-usage",
                    "disable-background-networking", "disable-component-update", "no-first-run",
                    "disable-popup-blocking", "enable-unsafe-swiftshader",
                ] {
                    cl.append_switch(Some(&CefString::from(s)));
                }
                for (name, value) in [("ozone-platform", "headless"), ("use-angle", "swiftshader")] {
                    cl.append_switch_with_value(
                        Some(&CefString::from(name)),
                        Some(&CefString::from(value)),
                    );
                }
            }
        }
    }
}

wrap_render_handler! {
    struct Render { seen: Seen, }
    impl RenderHandler {
        fn view_rect(&self, _browser: Option<&mut Browser>, rect: Option<&mut Rect>) {
            if let Some(rect) = rect {
                rect.width = 400;
                rect.height = 300;
            }
        }

        fn on_paint(
            &self,
            browser: Option<&mut Browser>,
            _type_: PaintElementType,
            _dirty_rects: Option<&[Rect]>,
            _buffer: *const u8,
            _width: std::os::raw::c_int,
            _height: std::os::raw::c_int,
        ) {
            if browser.is_some_and(|b| b.is_popup() != 0) {
                *self.seen.popup_paints.lock().unwrap() += 1;
            }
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
                if browser.is_popup() != 0 {
                    if let Some(host) = browser.host() {
                        *self.seen.popup_rate.lock().unwrap() = host.windowless_frame_rate();
                    }
                }
                self.seen.browsers.lock().unwrap().push(browser.clone());
            }
        }

        fn on_before_close(&self, browser: Option<&mut Browser>) {
            if let Some(browser) = browser {
                self.seen.closed.lock().unwrap().push(browser.identifier());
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
            _client: Option<&mut Option<Client>>,
            settings: Option<&mut BrowserSettings>,
            _extra_info: Option<&mut Option<DictionaryValue>>,
            _no_javascript_access: Option<&mut std::os::raw::c_int>,
        ) -> std::os::raw::c_int {
            configure_popup(window_info.expect("window info"), settings);
            0
        }
    }
}

wrap_client! {
    struct TestClient { seen: Seen, }
    impl Client {
        fn render_handler(&self) -> Option<RenderHandler> { Some(Render::new(self.seen.clone())) }
        fn display_handler(&self) -> Option<DisplayHandler> { Some(Display::new(self.seen.clone())) }
        fn life_span_handler(&self) -> Option<LifeSpanHandler> { Some(Life::new(self.seen.clone())) }
    }
}

/// Answers every request with `PAGE`.
fn serve() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a loopback port");
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            std::thread::spawn(move || {
                let _ = stream.read(&mut [0u8; 4096]);
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\n\
                     Connection: close\r\n\r\n{PAGE}",
                    PAGE.len()
                );
            });
        }
    });
    port
}

struct Run {
    seen: Seen,
    /// Whether the popup is sent frames too, as QR did before items.id=1076.
    pump_popup: bool,
}

impl Run {
    /// The app's render tick: a frame for the pane, about 60 times a second.
    fn tick(&self, for_how_long: Duration) {
        let start = Instant::now();
        while start.elapsed() < for_how_long {
            let browsers = self.seen.browsers.lock().unwrap().clone();
            for browser in browsers {
                if self.pump_popup || browser.is_popup() == 0 {
                    if let Some(host) = browser.host() {
                        host.send_external_begin_frame();
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(16));
        }
    }

    fn until(&self, what: &str, done: impl Fn() -> bool) {
        let start = Instant::now();
        while !done() {
            assert!(
                start.elapsed() < DEADLINE,
                "CEF: no {what} within {DEADLINE:?}"
            );
            self.tick(Duration::from_millis(50));
        }
    }

    fn js(&self, browser: &Browser, code: &str) {
        browser.main_frame().expect("a frame").execute_java_script(
            Some(&CefString::from(code)),
            None,
            0,
        );
    }

    /// Animation frames the page gets in one second.
    fn frames(&self, browser: &Browser) -> u32 {
        self.seen.console.lock().unwrap().clear();
        self.js(
            browser,
            "(()=>{let n=0,end=performance.now()+1000;(function f(){n++;\
             document.body.style.background=n%2?'#eee':'#ddd';\
             if(performance.now()<end)requestAnimationFrame(f)})();\
             setTimeout(()=>console.log('frames '+n),1100)})()",
        );
        let answer = || {
            let console = self.seen.console.lock().unwrap();
            console
                .iter()
                .find_map(|l| l.strip_prefix("frames ")?.parse().ok())
        };
        self.until("frame count", || answer().is_some());
        answer().unwrap()
    }

    /// Navigates while the page is animating, so a frame is outstanding when
    /// its renderer is left.
    fn go(&self, browser: &Browser, url: &str) {
        self.js(
            browser,
            &format!(
                "(function f(){{document.body.style.background='#'+(Math.random()*999|0);\
                 requestAnimationFrame(f)}})();setTimeout(()=>location.href='{url}',60)"
            ),
        );
        let at = || {
            let frame = browser.main_frame().expect("a frame");
            CefString::from(&frame.url()).to_string()
        };
        self.until("navigation", || at() == url && browser.is_loading() == 0);
        self.tick(Duration::from_millis(500));
    }

    fn popup_paints_over(&self, for_how_long: Duration) -> u32 {
        let before = *self.seen.popup_paints.lock().unwrap();
        self.tick(for_how_long);
        *self.seen.popup_paints.lock().unwrap() - before
    }
}

fn a_popup_keeps_its_frames(run: &mut Run, pane: &Browser, port: u16) {
    let here = format!("http://127.0.0.1:{port}");
    let there = format!("http://localhost:{port}");
    run.js(
        pane,
        &format!("window.open('{here}/popup','p','width=400,height=300')"),
    );
    run.until("popup", || run.seen.browsers.lock().unwrap().len() == 2);
    let popup = run.seen.browsers.lock().unwrap()[1].clone();
    let host = popup.host().expect("host");
    assert_eq!(*run.seen.popup_rate.lock().unwrap(), WINDOWLESS_FRAME_RATE);
    run.until("popup load", || popup.is_loading() == 0);
    run.tick(Duration::from_millis(500));

    // Away and back, into the renderer the opener is using. The first round
    // sends the popup frames as QR used to, which is what froze it.
    for (round, pump_popup) in [true, true, false].into_iter().enumerate() {
        run.pump_popup = pump_popup;
        for url in [format!("{there}/{round}"), format!("{here}/{round}")] {
            run.go(&popup, &url);
            let frames = run.frames(&popup);
            assert!(frames >= 20, "{url} pumped={pump_popup}: {frames} frames");
        }
    }
    assert!(run.popup_paints_over(Duration::from_secs(1)) == 0, "idle");
    run.js(
        &popup,
        "(function f(){document.body.style.background='#'+(Math.random()*999|0);\
         requestAnimationFrame(f)})()",
    );
    assert!(
        run.popup_paints_over(Duration::from_secs(1)) >= 20,
        "painting"
    );

    // items.id=361, 368: a hidden popup stops painting and paints when shown.
    host.was_hidden(1);
    run.tick(Duration::from_millis(500));
    assert_eq!(run.popup_paints_over(Duration::from_secs(1)), 0, "hidden");
    host.was_hidden(0);
    assert!(run.popup_paints_over(Duration::from_secs(1)) >= 20, "shown");

    host.close_browser(1);
    let id = popup.identifier();
    run.until("popup close", || {
        run.seen.closed.lock().unwrap().contains(&id)
    });
    assert_eq!(run.popup_paints_over(Duration::from_secs(1)), 0, "closed");
}

#[test]
fn a_popup_gets_frames_after_cross_site_navigations_on_real_cef() {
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
    let mut run = Run {
        seen: Seen::default(),
        pump_popup: false,
    };
    run.tick(Duration::from_secs(1));

    // The opener, set up as a pane is.
    let window = WindowInfo {
        windowless_rendering_enabled: 1,
        external_begin_frame_enabled: 1,
        ..Default::default()
    };
    let browser_settings = BrowserSettings {
        windowless_frame_rate: WINDOWLESS_FRAME_RATE,
        ..Default::default()
    };
    let created = browser_host_create_browser(
        Some(&window),
        Some(&mut TestClient::new(run.seen.clone())),
        Some(&CefString::from(
            format!("http://127.0.0.1:{port}/pane").as_str(),
        )),
        Some(&browser_settings),
        None,
        None,
    );
    assert_eq!(created, 1, "CEF refused to create a browser");
    run.until("pane", || run.seen.browsers.lock().unwrap().len() == 1);
    let pane = run.seen.browsers.lock().unwrap()[0].clone();
    run.until("pane load", || pane.is_loading() == 0);

    a_popup_keeps_its_frames(&mut run, &pane, port);

    pane.host().expect("host").close_browser(1);
    let id = pane.identifier();
    run.until("pane close", || {
        run.seen.closed.lock().unwrap().contains(&id)
    });
    shutdown();
}
