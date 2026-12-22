// src-tauri/tests/cef_profile_preferences.rs
//
// items.id=1025 (handoff 8 task 44): the two privacy preferences, set through
// the app's own `apply_profile_preferences_to` on a real CEF 158 global
// request context, and read back. CEF 158 refused both with an empty error
// while the error out-parameter reached its C API as NULL; this test fails
// on that refusal, on any other refusal, and on a preference that is set but
// not in force. It also pins the list, so dropping or renaming a preference
// without a tested replacement fails here.
//
// harness = false: CEF can be initialised only once per process, and main()
// hands any child process to CEF before anything else. The child processes
// run the app's own helper (qr-cef-helper), as in the app. Headless, no sandbox, no GPU, no
// background networking; the profile is a temporary directory.
#[cfg(target_os = "linux")]
use cef::*;
#[cfg(target_os = "linux")]
use quietrabbit_lib::cloud_chat_gpu_pane::bootstrap::{apply_profile_preferences_to, PrefOutcome};
#[cfg(target_os = "linux")]
use std::sync::{Arc, Mutex};

#[cfg(target_os = "linux")]
/// None until the check has run; then what it found (None inside: CEF gave
/// no global request context).
type Result_ = Arc<Mutex<Option<Option<Vec<(String, PrefOutcome, String)>>>>>;

#[cfg(target_os = "linux")]
/// How long CEF gets to start and run the check before the test fails.
const DEADLINE: std::time::Duration = std::time::Duration::from_secs(90);

#[cfg(target_os = "linux")]
fn read_back(ctx: &RequestContext, name: &str) -> String {
    match ctx.preference(Some(&CefString::from(name))) {
        None => "<none>".into(),
        Some(v) => match v.get_type() {
            ValueType::BOOL => format!("bool {}", v.bool() != 0),
            ValueType::STRING => format!("string {}", CefString::from(&v.string())),
            t => format!("{t:?}"),
        },
    }
}

#[cfg(target_os = "linux")]
fn run_checks(out: &Result_) {
    let found = request_context_get_global_context().map(|ctx| {
        apply_profile_preferences_to(&ctx)
            .into_iter()
            .map(|(name, outcome)| (name.to_owned(), outcome, read_back(&ctx, name)))
            .collect()
    });
    *out.lock().unwrap() = Some(found);
}

#[cfg(target_os = "linux")]
#[derive(Clone)]
struct Checks(Result_);

#[cfg(target_os = "linux")]
wrap_browser_process_handler! {
    struct Handler { checks: Checks, }
    impl BrowserProcessHandler {
        fn on_context_initialized(&self) { run_checks(&self.checks.0); }
    }
}

#[cfg(target_os = "linux")]
wrap_app! {
    struct TestApp { checks: Checks, }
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
        fn browser_process_handler(&self) -> Option<BrowserProcessHandler> {
            Some(Handler::new(self.checks.clone()))
        }
    }
}

#[cfg(target_os = "linux")]
fn main() {
    let _ = api_hash(sys::CEF_API_VERSION_LAST, 0);
    let args = args::Args::new();
    let checks = Checks(Arc::new(Mutex::new(None)));
    let mut app = TestApp::new(checks.clone());
    let code = execute_process(
        Some(args.as_main_args()),
        Some(&mut app),
        std::ptr::null_mut(),
    );
    if code >= 0 {
        std::process::exit(code);
    }
    // libtest's own arguments (a filter, --list) mean nothing here.
    if std::env::args().any(|a| a == "--list") {
        println!("profile_preferences_are_in_force_on_real_cef: test");
        return;
    }

    let profile = tempfile::tempdir().expect("temporary profile");
    let settings = Settings {
        windowless_rendering_enabled: 1,
        no_sandbox: 1,
        root_cache_path: CefString::from(profile.path().to_str().unwrap()),
        browser_subprocess_path: CefString::from(env!("CARGO_BIN_EXE_qr-cef-helper")),
        log_severity: LogSeverity::WARNING,
        ..Default::default()
    };
    let init = initialize(
        Some(args.as_main_args()),
        Some(&settings),
        Some(&mut app),
        std::ptr::null_mut(),
    );
    assert_eq!(init, 1, "CEF did not start (initialize returned {init})");
    // Pump CEF from here until the check has run. quit_message_loop called
    // from on_context_initialized did not end run_message_loop on CEF 158 in
    // this container, and a test that hangs helps no one.
    let started = std::time::Instant::now();
    let ran = loop {
        do_message_loop_work();
        if let Some(found) = checks.0.lock().unwrap().take() {
            break Some(found);
        }
        if started.elapsed() > DEADLINE {
            break None;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    };
    shutdown();

    let ran =
        ran.unwrap_or_else(|| panic!("on_context_initialized did not run within {DEADLINE:?}"));
    let found = ran.expect("CEF gave no global request context");
    let want = [
        ("privacy_sandbox.m1.topics_enabled", "bool false"),
        (
            "webrtc.ip_handling_policy",
            "string default_public_interface_only",
        ),
    ];
    let mut failures = Vec::new();
    if found.len() != want.len() {
        failures.push(format!(
            "preferences applied: {:?}",
            found.iter().map(|f| &f.0).collect::<Vec<_>>()
        ));
    }
    for (name, value) in want {
        match found.iter().find(|f| f.0 == name) {
            None => failures.push(format!(
                "{name}: no longer applied, and no replacement is tested"
            )),
            Some((_, outcome, now)) => {
                if *outcome != PrefOutcome::InForce {
                    failures.push(format!("{name}: {outcome:?}"));
                }
                if now != value {
                    failures.push(format!("{name}: reads back {now}, want {value}"));
                }
            }
        }
    }
    assert!(
        failures.is_empty(),
        "profile preferences not in force on CEF: {failures:#?}"
    );
    println!("test profile_preferences_are_in_force_on_real_cef ... ok");
}

// Off Linux this target is empty: CEF's profile preferences are applied by the Linux pane
// host only, and a `harness = false` target still needs a `main` (items.id=700).
#[cfg(not(target_os = "linux"))]
fn main() {}
