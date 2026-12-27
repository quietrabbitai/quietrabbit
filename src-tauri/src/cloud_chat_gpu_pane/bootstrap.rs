//! CEF process bootstrap: subprocess dispatch and initialization.
//!
//! # Why this exists as a separate, first-called module
//! CEF's multi-process architecture spawns renderer/GPU/utility helper
//! processes by re-executing the same binary with a `--type=...` flag.
//! `cef::execute_process` is how the CEF-Rust binding intercepts those
//! re-invocations: for a helper-process invocation it runs CEF's own
//! subprocess entry point and the calling process should exit immediately
//! after; for the real browser-process invocation it returns and normal
//! startup continues.
//!
//! This MUST run before Tokio (or any other runtime/threading machinery)
//! initializes anything in the process. Per Tokio's own documentation
//! (tokio::runtime module docs): forking without an immediate exec is only
//! supported "before the parent process has used Tokio in any way" -- and
//! CEF's subprocess spawn is exactly this kind of fork+exec on Linux.
//! `#[tokio::main] async fn main()` enters the Tokio runtime as the first
//! thing that happens in the function body, before any other code runs --
//! incompatible with this requirement. This is why `main.rs` was restructured
//! (2026-08-01) to a plain `fn main()` that calls
//! `dispatch_cef_subprocess()` first and only then constructs and enters a
//! Tokio runtime manually for the browser-process path.
//!
//! Reuses the proven config from the retained spike
//! (qr-spike-192/cef-rs/examples/osr_popup_views_test/src/main.rs and
//! webrender.rs), items.id=192-201: the SoftNavigationDetection crash
//! workaround, `root_cache_path` for persistent RequestContext isolation,
//! `external_message_pump` for host-loop interleaving (see mod.rs docs).

use cef::{self, args::Args, *};

use super::command_line;
use super::page_field;
use super::sandbox;

/// Runs CEF's own subprocess entry point if this invocation of the QR
/// binary is a CEF-spawned helper process (renderer, GPU, utility, etc).
///
/// Returns `true` if this call handled a subprocess invocation and the
/// caller (`main.rs`) must return immediately without doing anything else
/// -- no Tokio runtime, no Tauri, nothing. Returns `false` if this is the
/// real browser-process invocation and normal startup should continue.
///
/// Must be the first thing called in `main()`, before any other code --
/// see module docs for why.
pub fn dispatch_cef_subprocess() -> bool {
    // MUST be the first CEF API call in the process -- every proven spike
    // example (qr-spike-192/cef-rs/examples/*) calls this before Args::new().
    // Found the hard way, 2026-08-01: omitting it causes an immediate abort
    // inside cef_command_line_create() (Chromium's IMMEDIATE_CRASH(),
    // confirmed via coredumpctl backtrace, not a segfault/memory bug) --
    // CEF enforces that API version negotiation happens before any other
    // CEF API touch, including Args::new()/as_cmd_line().
    let _ = cef::api_hash(cef::sys::CEF_API_VERSION_LAST, 0);

    let args = Args::new();
    let cmd = args.as_cmd_line().expect(
        "cloud_chat_gpu_pane::bootstrap: CEF could not parse this process's command line -- \
         cannot safely determine subprocess vs. browser-process invocation",
    );

    let type_switch = cef::CefString::from("type");
    let is_browser_process = cmd.has_switch(Some(&type_switch)) != 1;

    let mut app = AppBuilder::build(CloudChatGpuPaneApp::new());
    let ret = cef::execute_process(
        Some(args.as_main_args()),
        Some(&mut app),
        std::ptr::null_mut(),
    );

    if is_browser_process {
        // Per every CEF-Rust example in the retained spike: execute_process
        // returns -1 for the actual browser-process invocation (it did not
        // dispatch to a subprocess entry point because there was none to
        // dispatch to). Any other return value here means CEF is confused
        // about which process this is -- a startup-time invariant violation,
        // not a recoverable runtime condition.
        assert_eq!(
            ret, -1,
            "cloud_chat_gpu_pane::bootstrap: execute_process returned {ret} for what CEF's own \
             command-line parse identified as the browser process -- expected -1"
        );
        false
    } else {
        log::info!("cloud_chat_gpu_pane::bootstrap: dispatched CEF subprocess, exit_code={ret}");
        true
    }
}

/// Initializes CEF for the browser process. Must be called exactly once,
/// after `dispatch_cef_subprocess()` has returned `false` (i.e. this is
/// confirmed to be the browser-process invocation), and before any browser
/// instance is created.
///
/// `root_cache_path` is CEF's global `Settings.root_cache_path`. CEF's (151, and
/// 156 per items.id=872) Chrome runtime keeps a full browser profile there
/// whatever `cache_path` says, so the caller (main.rs) passes this run's own
/// directory on a tmpfs from `profile_dir::init_run_dir` and deletes it at exit
/// (items.id=622).
/// Per-user cookie persistence is QR's own encrypted store, not this directory
/// (items.id=224 resolution, decisions.id=711).
///
/// Returns the shared flag CEF's `OnScheduleMessagePumpWork` callback
/// writes to -- the host loop (Tauri's `RunEvent::MainEventsCleared`, see
/// mod.rs) polls this each iteration to decide whether to call
/// `cef::do_message_loop_work()`. Mirrors items.id=200's fix: a `Mutex`
/// (not `RefCell`/`Rc`) because CEF documents this callback as callable
/// "on any thread" -- confirmed the hard way in the spike (RefCell panicked
/// with "already borrowed" under real cross-thread contention).
///
/// Returns `Err` when `cef::initialize` reports failure (items.id=646), e.g.
/// the cache directory is held by another process, and on Linux, without
/// calling it, when the Chromium sandbox cannot be used or a switch that
/// disables it was passed (items.id=647, see `sandbox`). The caller must then
/// treat CEF as unavailable: `cef_available()` stays false, and neither
/// `cef::shutdown()` nor any other CEF call is safe.
pub fn initialize_cef(root_cache_path: &std::path::Path) -> Result<CefInitResult, CefInitError> {
    initialize_cef_with_pump_setting(root_cache_path, true)
}

/// Why `initialize_cef()` failed.
#[derive(Debug, thiserror::Error)]
pub enum CefInitError {
    #[error("cef::initialize failed (returned {0})")]
    InitializeFailed(i32),
    #[error("the command-line switch --{0} turns off or weakens the browser sandbox")]
    SandboxSwitch(&'static str),
    #[error("the command-line switch --{0} is not accepted by a release build")]
    ReleaseSwitch(&'static str),
    #[cfg(target_os = "linux")]
    #[error("the browser sandbox cannot start on this system: {0}")]
    SandboxUnavailable(#[from] sandbox::ProbeFailure),
    #[cfg(target_os = "linux")]
    #[error("the browser helper program {HELPER_NAME} is not beside the app")]
    HelperMissing,
}

/// The CEF subprocess helper (src/cef_helper.rs, items.id=1010), which every
/// package installs beside the app binary.
#[cfg(target_os = "linux")]
const HELPER_NAME: &str = "qr-cef-helper";

/// What to set as `Settings.browser_subprocess_path`: the helper beside `exe`.
/// A release build without it refuses CEF, because starting children from the
/// app binary traps where WebKitGTK starts a thread at load. A debug build
/// falls back to that (`None`): `cargo tauri dev` builds the app binary alone.
#[cfg(target_os = "linux")]
fn subprocess_helper(
    exe: Option<&std::path::Path>,
    release: bool,
) -> Result<Option<std::path::PathBuf>, CefInitError> {
    let helper = exe
        .and_then(std::path::Path::parent)
        .map(|dir| dir.join(HELPER_NAME))
        .filter(|path| path.is_file());
    match helper {
        None if release => Err(CefInitError::HelperMissing),
        found => Ok(found),
    }
}

/// items.id=1091: a release build does not start CEF when the command line
/// asks for remote debugging or turns off web security or certificate checks
/// (see `sandbox::refused_release_switch`). Every platform.
fn release_switch_check(
    args: impl IntoIterator<Item = std::ffi::OsString>,
    release: bool,
) -> Result<(), CefInitError> {
    match sandbox::refused_release_switch(args, release, cfg!(windows)) {
        Some(name) => Err(CefInitError::ReleaseSwitch(name)),
        None => Ok(()),
    }
}

/// What has to hold before `cef::initialize` may be called on Linux: Chromium
/// aborts the process where this fails (items.id=647, decisions.id=984).
#[cfg(target_os = "linux")]
fn sandbox_preflight(
    args: impl IntoIterator<Item = std::ffi::OsString>,
    probe: impl FnOnce() -> Result<(), sandbox::ProbeFailure>,
) -> Result<(), CefInitError> {
    if let Some(name) = sandbox::refused_switch(args) {
        return Err(CefInitError::SandboxSwitch(name));
    }
    probe()?;
    Ok(())
}

/// `CefSettings.no_sandbox`. Linux runs sandboxed (decisions.id=860); Windows
/// and macOS keep the old value until items.id=648 builds their sandbox.
const NO_SANDBOX: i32 = if cfg!(target_os = "linux") { 0 } else { 1 };

/// True only after `initialize_cef*` returned `Ok` in this process, so a
/// failed or never-run init reads as unavailable. Process-wide, like
/// CEF itself.
static CEF_AVAILABLE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether CEF initialised in this process (items.id=646). Gate every CEF
/// touch point on this: the Cloud Chat pane commands, the pane host install,
/// and `cef::shutdown()`.
pub fn cef_available() -> bool {
    CEF_AVAILABLE.load(std::sync::atomic::Ordering::Acquire)
}

/// Returned by the Cloud Chat pane commands when CEF is unavailable. Plain
/// text for the UI: no internals, no paths (those are in the log).
pub const CEF_UNAVAILABLE_MESSAGE: &str = "Cloud Chat is unavailable: the embedded browser failed \
to start. Restart Quiet Rabbit; if it keeps happening, check the log.";

/// Set when CEF is up but the pane host could not be installed safely
/// (items.id=1010). Separate from `CEF_AVAILABLE`: CEF still has to be shut
/// down and the sign-out cleanup still runs.
static PANE_HOST_SKIPPED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn mark_pane_host_skipped() {
    PANE_HOST_SKIPPED.store(true, std::sync::atomic::Ordering::Release);
}

pub fn pane_host_skipped() -> bool {
    PANE_HOST_SKIPPED.load(std::sync::atomic::Ordering::Acquire)
}

pub const PANE_HOST_SKIPPED_MESSAGE: &str = "Cloud Chat is unavailable: Quiet Rabbit could not \
set it up safely on this system. Check the log.";

/// Returned on a platform with no pane host (items.id=706, decisions.id=874).
pub const PLATFORM_UNAVAILABLE_MESSAGE: &str = "Cloud Chat is not available on this platform yet";

/// `Ok(())` when panes can be used, otherwise the message saying why not.
pub fn ensure_cef_available() -> Result<(), String> {
    pane_availability(
        cfg!(target_os = "linux"),
        pane_host_skipped(),
        cef_available(),
    )
    .map_err(str::to_string)
}

fn pane_availability(has_pane_host: bool, skipped: bool, cef: bool) -> Result<(), &'static str> {
    if !has_pane_host {
        Err(PLATFORM_UNAVAILABLE_MESSAGE)
    } else if skipped {
        Err(PANE_HOST_SKIPPED_MESSAGE)
    } else if cef {
        Ok(())
    } else {
        Err(CEF_UNAVAILABLE_MESSAGE)
    }
}

/// Result of `initialize_cef()`. `pending_work` is retained for
/// compatibility with the (now bypassed in multi_threaded_message_loop
/// mode) OnScheduleMessagePumpWork callback -- see module docs. Callers
/// running in multi_threaded_message_loop mode do not need to read it.
pub struct CefInitResult {
    pub pending_work: std::sync::Arc<std::sync::Mutex<Option<i64>>>,
}

/// The body of `initialize_cef()`, which is its only caller. Production code
/// calls that function; `root_cache_path` and the errors are documented there.
/// `_external_message_pump_ignored` has no effect: CEF is initialized with
/// `multi_threaded_message_loop`, so no external message pump is used.
pub fn initialize_cef_with_pump_setting(
    root_cache_path: &std::path::Path,
    _external_message_pump_ignored: bool,
) -> Result<CefInitResult, CefInitError> {
    release_switch_check(std::env::args_os(), !cfg!(debug_assertions)).inspect_err(|e| {
        log::error!("cloud_chat_gpu_pane::bootstrap: {e} -- Cloud Chat is unavailable this run");
    })?;

    // items.id=647: fail closed. cef::initialize is not reached, and the
    // sandbox is never turned off instead.
    #[cfg(target_os = "linux")]
    if let Err(e) = sandbox_preflight(std::env::args_os(), || {
        sandbox::check_user_namespaces(
            &sandbox::ProbeCommand::this_executable(),
            sandbox::PROBE_TIMEOUT,
        )
    }) {
        log::error!("cloud_chat_gpu_pane::bootstrap: {e} -- Cloud Chat is unavailable this run");
        return Err(e);
    }

    // items.id=1010: CEF's children run the helper, not this binary. The
    // command-line switch of the same name is refused (sandbox.rs).
    #[cfg(target_os = "linux")]
    let helper = subprocess_helper(
        std::env::current_exe().ok().as_deref(),
        !cfg!(debug_assertions),
    )
    .inspect_err(|e| {
        log::error!("cloud_chat_gpu_pane::bootstrap: {e} -- Cloud Chat is unavailable this run");
    })?;
    #[cfg(target_os = "linux")]
    if helper.is_none() {
        log::warn!(
            "cloud_chat_gpu_pane::bootstrap: no {HELPER_NAME} beside this debug build (run \
             `cargo build` to make it); CEF children run the app binary"
        );
    }
    #[cfg(not(target_os = "linux"))]
    let helper: Option<std::path::PathBuf> = None;

    // ROOT CAUSE + FIX HISTORY (2026-08-01, items.id=3 Phase A) --
    // read this before touching this function again.
    //
    // SYMPTOM: cef::initialize() alone (no browser, no pump call) pins the
    // main thread at 40-90%+ CPU. Confirmed via strace -k: call stack is
    // gtk_main_iteration_do -> g_main_context_iteration -> ppoll with a
    // zero timeout, ~37k calls/sec, on Tauri's own main/GTK thread.
    //
    // RULED OUT:
    //  - Our own pump()/render loop: instrumented, correctly throttled,
    //    sub-ms per call -- the busy-poll persists through multi-second
    //    gaps where pump() makes zero calls.
    //  - external_message_pump setting: tested true vs false, identical
    //    CPU behavior either way.
    //  - Pre-existing Tauri/GTK issue independent of CEF: bare-Tauri
    //    isolation test (no CEF code at all) sits under 1% CPU, sustained.
    //  - GMainContext thread-default isolation (glib::MainContext::new()
    //    + with_thread_default() wrapped around cef::initialize()):
    //    IMPLEMENTED AND TESTED, NO EFFECT. Identical call stack/CPU
    //    after the fix as before it. Root cause: per CEF's own Linux
    //    issue tracker (chromiumembedded/cef#2512, #3087), Chromium's
    //    MessagePumpGlib does not respect the embedder's thread-default
    //    context -- as of Chromium M86 it creates and manages its own
    //    GMainContext internally. Pushing a thread-default context before
    //    cef::initialize() has no effect on where CEF's GSource attaches,
    //    which is why this fix measured zero change.
    //
    // ACTUAL FIX: CefSettings.multi_threaded_message_loop = true. Per
    // CEF's own docs (chromiumembedded.github.io/cef/general_usage.html):
    // "This will cause CEF to run the browser UI thread on a separate
    // thread from the main application thread. With this approach neither
    // CefDoMessageLoopWork() nor CefRunMessageLoop() need to be called."
    // This is a structural fix, not a workaround: GTK's loop only ever
    // iterates sources on the thread it's running on (Tauri's main
    // thread); if CEF's UI thread is a genuinely different OS thread, GTK
    // never touches CEF's GLib sources regardless of which GMainContext
    // they're attached to -- no context-object trickery needed.
    //
    // Historical GTK2-era docs (cef#2512, 2018) describe extra manual
    // steps for this mode on Linux (XInitThreads, gdk_threads_init, a
    // hand-rolled GMainContext/GMainLoop pair, gdk_threads_enter/leave
    // around GTK calls). These are OBSOLETE for our case: cef#3087 (2021,
    // Chromium M86+) shows CEF's own GTK-side reference implementation
    // was simplified to just use the default GLib context once CEF
    // started managing its own context internally -- and separately, we
    // never touch GTK/GDK window handles for the CEF pane at all (it's
    // off-screen/windowless rendering, per decisions.id=699 Option 3b),
    // which is precisely the class of concern (GDK thread-safety, X11
    // window handle creation from a non-GTK thread) those old docs were
    // guarding against. Not yet verified whether any GDK-thread-safety
    // step is still needed for us specifically -- flagged as a thing to
    // watch for in testing, not assumed safe by this reasoning alone.
    //
    // pending_work / on_schedule_message_pump_work are effectively
    // unused in this mode (CEF drives its own loop internally and never
    // calls that callback when multi_threaded_message_loop is set), but
    // left wired for now rather than torn out, in case testing reveals
    // multi_threaded_message_loop doesn't fully eliminate the need for
    // it on this CEF version.
    let args = Args::new();
    let pending_work: std::sync::Arc<std::sync::Mutex<Option<i64>>> =
        std::sync::Arc::new(std::sync::Mutex::new(None));

    let mut app = AppBuilder::build(CloudChatGpuPaneApp::new_with_pump(pending_work.clone()));

    let root_cache_path_str = root_cache_path.to_string_lossy().into_owned();
    // Handoff 4 task 17 (audit M-14): Chromium's own log stays inside the
    // tmpfs profile, and release builds write none.
    let chromium_log = super::chromium_privacy::chromium_log_path(root_cache_path)
        .to_string_lossy()
        .into_owned();
    let log_severity = match super::chromium_privacy::chromium_log_level(!cfg!(debug_assertions)) {
        super::chromium_privacy::ChromiumLogLevel::Off => cef::LogSeverity::DISABLE,
        super::chromium_privacy::ChromiumLogLevel::Default => cef::LogSeverity::DEFAULT,
    };
    let settings = Settings {
        windowless_rendering_enabled: true as _,
        multi_threaded_message_loop: 1,
        no_sandbox: NO_SANDBOX,
        root_cache_path: cef::CefString::from(root_cache_path_str.as_str()),
        log_file: cef::CefString::from(chromium_log.as_str()),
        log_severity,
        // Empty means the app binary.
        browser_subprocess_path: helper
            .as_deref()
            .map(|path| cef::CefString::from(path.to_string_lossy().as_ref()))
            .unwrap_or_default(),
        ..Default::default()
    };

    let init_ret = cef::initialize(
        Some(args.as_main_args()),
        Some(&settings),
        Some(&mut app),
        std::ptr::null_mut(),
    );

    if init_ret != 1 {
        log::error!(
            "cloud_chat_gpu_pane::bootstrap: cef::initialize failed (returned {init_ret}), \
             root_cache_path={root_cache_path_str} -- Cloud Chat is unavailable this run"
        );
        return Err(CefInitError::InitializeFailed(init_ret));
    }

    CEF_AVAILABLE.store(true, std::sync::atomic::Ordering::Release);
    log::info!(
        "cloud_chat_gpu_pane::bootstrap: CEF initialized, root_cache_path={root_cache_path_str}, multi_threaded_message_loop=true"
    );
    Ok(CefInitResult { pending_work })
}

// --- App handling ---

//
// Two construction paths (`new` / `new_with_pump`) because
// dispatch_cef_subprocess() runs before the pump-scheduling flag exists
// (it's only needed by the browser process, not helper-process dispatch)
// -- avoids threading an Option through the subprocess-dispatch hot path
// for a value that's always None there.

#[derive(Clone)]
pub struct CloudChatGpuPaneApp {
    pending_work: Option<std::sync::Arc<std::sync::Mutex<Option<i64>>>>,
    /// items.id=1076: one memory for the process; CEF asks for the handler
    /// more than once.
    page_field: page_field::PageField,
}

impl CloudChatGpuPaneApp {
    fn new() -> Self {
        Self {
            pending_work: None,
            page_field: Default::default(),
        }
    }

    fn new_with_pump(pending_work: std::sync::Arc<std::sync::Mutex<Option<i64>>>) -> Self {
        Self {
            pending_work: Some(pending_work),
            page_field: Default::default(),
        }
    }
}

wrap_app! {
    pub(crate) struct AppBuilder {
        app: CloudChatGpuPaneApp,
    }

    impl App {
        fn on_before_command_line_processing(
            &self,
            _process_type: Option<&cef::CefStringUtf16>,
            command_line: Option<&mut cef::CommandLine>,
        ) {
            if let Some(command_line) = command_line {
                command_line::apply(command_line);
            }
        }

        fn browser_process_handler(&self) -> Option<cef::BrowserProcessHandler> {
            self.app.pending_work.clone().map(|pending_work| {
                BrowserProcessHandlerBuilder::build(CloudChatGpuPaneBrowserProcessHandler::new(pending_work))
            })
        }

        // items.id=1076: used where this executable is itself the page process
        // (not Linux, whose page processes are qr-cef-helper).
        fn render_process_handler(&self) -> Option<cef::RenderProcessHandler> {
            Some(page_field::handler(&self.app.page_field))
        }
    }
}

impl AppBuilder {
    pub(crate) fn build(app: CloudChatGpuPaneApp) -> cef::App {
        Self::new(app)
    }
}

#[derive(Clone)]
pub struct CloudChatGpuPaneBrowserProcessHandler {
    pending_work: std::sync::Arc<std::sync::Mutex<Option<i64>>>,
}

impl CloudChatGpuPaneBrowserProcessHandler {
    fn new(pending_work: std::sync::Arc<std::sync::Mutex<Option<i64>>>) -> Self {
        Self { pending_work }
    }
}

wrap_browser_process_handler! {
    pub(crate) struct BrowserProcessHandlerBuilder {
        handler: CloudChatGpuPaneBrowserProcessHandler,
    }

    impl BrowserProcessHandler {
        // Handoff 4 task 17: CEF's UI thread, once the global request context
        // (the one every pane and popup uses) exists.
        fn on_context_initialized(&self) {
            apply_profile_preferences();
        }

        fn on_schedule_message_pump_work(&self, delay_ms: i64) {
            // Called "on any thread" per CEF's own doc comment -- Mutex, not
            // RefCell/Rc (items.id=200's finding, confirmed the hard way).
            let mut pending = super::lock_recover(&self.handler.pending_work);
            *pending = Some(delay_ms);
        }
    }
}

impl BrowserProcessHandlerBuilder {
    pub(crate) fn build(handler: CloudChatGpuPaneBrowserProcessHandler) -> BrowserProcessHandler {
        Self::new(handler)
    }
}

/// What became of one profile preference at startup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrefOutcome {
    /// Set, and reading it back gives the value asked for.
    InForce,
    /// CEF says the preference cannot be set (unknown, or managed).
    CannotBeSet,
    /// `set_preference` answered false, with CEF's error text.
    Refused(String),
    /// Set without complaint, but reading it back gives another value.
    NotInForce,
}

/// An empty CEF string with storage behind it, for CEF to write an
/// out-parameter into.
///
/// items.id=1025 (handoff 8 task 44): `CefString::default()` holds no storage,
/// so the cef crate hands CEF a NULL `cef_string_t*` for it. CEF's C API checks
/// every required by-reference string (`error` of `set_preference` is one) and
/// returns false for NULL before the C++ method runs. That refused both
/// privacy preferences, with an empty error, on every start since 57b381a.
pub(crate) fn out_string() -> cef::CefString {
    cef::CefString::from("")
}

/// Sets `chromium_privacy::PROFILE_PREFERENCES` ("privacy_sandbox.m1.topics_enabled"
/// off, "webrtc.ip_handling_policy") on CEF's global request context, from
/// `BrowserProcessHandler::on_context_initialized`. CEF's UI thread only.
fn apply_profile_preferences() {
    let Some(context) = cef::request_context_get_global_context() else {
        log::error!(
            "cloud_chat_gpu_pane::bootstrap: no global request context; privacy preferences \
             not set"
        );
        return;
    };
    for (name, outcome) in apply_profile_preferences_to(&context) {
        match outcome {
            PrefOutcome::InForce => {
                log::info!("cloud_chat_gpu_pane::bootstrap: preference {name} set");
            }
            PrefOutcome::CannotBeSet => log::error!(
                "cloud_chat_gpu_pane::bootstrap: preference {name} cannot be set on this CEF; \
                 it is not in force"
            ),
            PrefOutcome::Refused(error) => log::error!(
                "cloud_chat_gpu_pane::bootstrap: preference {name} was refused: {error}"
            ),
            PrefOutcome::NotInForce => log::error!(
                "cloud_chat_gpu_pane::bootstrap: preference {name} was accepted but reads back \
                 another value; it is not in force"
            ),
        }
    }
}

/// Sets each of `PROFILE_PREFERENCES` on `context` and reads it back, so a
/// preference counts as in force only when CEF holds the value asked for.
/// CEF's UI thread only. Public for the real-CEF test
/// (tests/cef_profile_preferences.rs). Logs nothing itself; never handles a
/// value a page could have set.
pub fn apply_profile_preferences_to(
    context: &cef::RequestContext,
) -> Vec<(&'static str, PrefOutcome)> {
    use super::chromium_privacy::{PrefValue, PROFILE_PREFERENCES};
    use cef::{ImplPreferenceManager, ImplValue};

    let mut outcomes = Vec::with_capacity(PROFILE_PREFERENCES.len());
    for (name, value) in PROFILE_PREFERENCES {
        let key = cef::CefString::from(*name);
        if context.can_set_preference(Some(&key)) == 0 {
            outcomes.push((*name, PrefOutcome::CannotBeSet));
            continue;
        }
        let Some(mut cef_value) = cef::value_create() else {
            outcomes.push((*name, PrefOutcome::Refused("no CEF value".to_owned())));
            continue;
        };
        match value {
            PrefValue::Bool(b) => {
                cef_value.set_bool(*b as _);
            }
            PrefValue::Text(t) => {
                cef_value.set_string(Some(&cef::CefString::from(*t)));
            }
        }
        let mut error = out_string();
        if context.set_preference(Some(&key), Some(&mut cef_value), Some(&mut error)) == 0 {
            outcomes.push((*name, PrefOutcome::Refused(error.to_string())));
            continue;
        }
        let in_force = context
            .preference(Some(&key))
            .is_some_and(|now| holds(&now, *value));
        outcomes.push((
            *name,
            if in_force {
                PrefOutcome::InForce
            } else {
                PrefOutcome::NotInForce
            },
        ));
    }
    outcomes
}

/// Whether a preference value CEF read back is `want`.
fn holds(now: &cef::Value, want: super::chromium_privacy::PrefValue) -> bool {
    use super::chromium_privacy::PrefValue;
    use cef::ImplValue;
    match want {
        PrefValue::Bool(b) => now.get_type() == cef::ValueType::BOOL && (now.bool() != 0) == b,
        PrefValue::Text(t) => {
            now.get_type() == cef::ValueType::STRING
                && cef::CefString::from(&now.string()).to_string() == t
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// items.id=1025 (handoff 8 task 44): CEF's C API refuses a required
    /// by-reference string given as NULL, before the C++ method runs. The
    /// cef crate passes `CefString::default()` as NULL (that refused both
    /// privacy preferences with an empty error); `out_string()` has storage.
    #[test]
    fn the_error_out_parameter_reaches_cef_as_a_real_string() {
        let mut default = cef::CefString::default();
        let raw: *mut cef::sys::_cef_string_utf16_t = (&mut default).into();
        assert!(
            raw.is_null(),
            "the cef crate now passes CefString::default() as a real string; out_string() may \
             no longer be needed"
        );
        let mut out = out_string();
        let raw: *mut cef::sys::_cef_string_utf16_t = (&mut out).into();
        assert!(!raw.is_null(), "out_string() reaches CEF as NULL");
        assert_eq!(out.to_string(), "");
    }

    /// No out-parameter in the pane host is built from `CefString::default()`:
    /// CEF would get NULL and refuse the call (see out_string).
    #[test]
    fn no_cef_out_parameter_is_a_default_string() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/cloud_chat_gpu_pane");
        let mut found = Vec::new();
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_none_or(|e| e != "rs") {
                continue;
            }
            let text = std::fs::read_to_string(&path).unwrap();
            let production = text.split("#[cfg(test)]\nmod tests").next().unwrap();
            for (n, line) in production.lines().enumerate() {
                let line = line.trim_start();
                if line.starts_with("let mut")
                    && (line.contains("CefString::default()")
                        || line.contains("CefStringUtf16::default()"))
                {
                    found.push(format!("{}:{}", path.display(), n + 1));
                }
            }
        }
        assert!(
            found.is_empty(),
            "CEF out-parameters built from default(): {found:?}"
        );
        let text = std::fs::read_to_string(dir.join("bootstrap.rs")).unwrap();
        let apply = &text[text.find("pub fn apply_profile_preferences_to(").unwrap()..];
        let apply = &apply[..apply.find("\n}\n").unwrap()];
        assert!(apply.contains("let mut error = out_string();"));
    }

    #[test]
    fn a_platform_without_a_pane_host_says_so_whatever_cef_reports() {
        for skipped in [false, true] {
            for cef in [false, true] {
                assert_eq!(
                    pane_availability(false, skipped, cef),
                    Err("Cloud Chat is not available on this platform yet")
                );
            }
        }
    }

    #[test]
    fn with_a_pane_host_the_reason_follows_what_failed() {
        assert_eq!(pane_availability(true, false, true), Ok(()));
        assert_eq!(
            pane_availability(true, false, false),
            Err(CEF_UNAVAILABLE_MESSAGE)
        );
        for cef in [false, true] {
            assert_eq!(
                pane_availability(true, true, cef),
                Err(PANE_HOST_SKIPPED_MESSAGE)
            );
        }
    }

    #[test]
    fn the_disk_cache_cap_is_64_mib() {
        assert_eq!(command_line::DISK_CACHE_SIZE_BYTES, 67_108_864);
        // the tmpfs floor must leave room for the cache plus the profile
        #[cfg(target_os = "linux")]
        const _: () = assert!(
            super::super::profile_dir::MIN_FREE_BYTES > command_line::DISK_CACHE_SIZE_BYTES
        );
    }

    #[cfg(target_os = "linux")]
    fn os_args(args: &[&str]) -> Vec<std::ffi::OsString> {
        args.iter().map(std::ffi::OsString::from).collect()
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_helper_is_the_one_beside_the_app_and_a_release_requires_it() {
        let dir = std::env::temp_dir().join(format!("qr-helper-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("quietrabbit");

        assert!(matches!(
            subprocess_helper(Some(&exe), true),
            Err(CefInitError::HelperMissing)
        ));
        assert!(matches!(
            subprocess_helper(None, true),
            Err(CefInitError::HelperMissing)
        ));
        assert!(matches!(subprocess_helper(Some(&exe), false), Ok(None)));
        // A directory of that name is not a helper.
        std::fs::create_dir(dir.join(HELPER_NAME)).unwrap();
        assert!(subprocess_helper(Some(&exe), true).is_err());
        std::fs::remove_dir(dir.join(HELPER_NAME)).unwrap();

        std::fs::write(dir.join(HELPER_NAME), b"").unwrap();
        for release in [true, false] {
            assert_eq!(
                subprocess_helper(Some(&exe), release).unwrap(),
                Some(dir.join(HELPER_NAME))
            );
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_asks_cef_for_the_sandbox() {
        assert_eq!(NO_SANDBOX, 0);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_sandbox_switch_refuses_cef_without_running_the_probe() {
        let result = sandbox_preflight(os_args(&["quietrabbit", "--no-sandbox"]), || {
            panic!("the probe must not run")
        });
        assert!(matches!(
            result,
            Err(CefInitError::SandboxSwitch("no-sandbox"))
        ));
    }

    #[test]
    fn a_release_switch_refuses_cef_in_a_release_build_only() {
        let args = ["quietrabbit", "--remote-debugging-port=9222"];
        assert!(matches!(
            release_switch_check(args.map(Into::into), true),
            Err(CefInitError::ReleaseSwitch("remote-debugging-port"))
        ));
        assert!(release_switch_check(args.map(Into::into), false).is_ok());
    }

    /// The check runs on the process's own arguments, before cef::initialize.
    #[test]
    fn the_release_switch_check_comes_before_cef_initialize() {
        let src = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/src/cloud_chat_gpu_pane/bootstrap.rs"
        ))
        .unwrap();
        let src = &src[..src.find("#[cfg(test)]\nmod tests").unwrap()];
        let body = &src[src
            .find("pub fn initialize_cef_with_pump_setting(")
            .unwrap()..];
        let check = body
            .find("release_switch_check(std::env::args_os(), !cfg!(debug_assertions))")
            .expect("the check runs");
        assert!(check < body.find("cef::initialize(").unwrap());
        assert!(!body[..check].contains("#[cfg("), "on every platform");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_preflight_passes_only_when_the_probe_does() {
        assert!(sandbox_preflight(os_args(&["quietrabbit"]), || Ok(())).is_ok());
        let result = sandbox_preflight(os_args(&["quietrabbit"]), || {
            Err(sandbox::ProbeFailure::Timeout)
        });
        assert!(matches!(
            result,
            Err(CefInitError::SandboxUnavailable(
                sandbox::ProbeFailure::Timeout
            ))
        ));
    }

    // Off Linux `ensure_cef_available` answers PLATFORM_UNAVAILABLE_MESSAGE whatever the
    // state; `pane_availability` above covers that on every platform (items.id=700).
    /// Held by every test that reads `ensure_cef_available`'s message, because
    /// one of them sets the process-wide skip flag.
    #[cfg(target_os = "linux")]
    static AVAILABILITY: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[cfg(target_os = "linux")]
    fn availability() -> std::sync::MutexGuard<'static, ()> {
        AVAILABILITY.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_skipped_pane_host_makes_the_panes_unavailable() {
        let _guard = availability();
        mark_pane_host_skipped();
        let result = ensure_cef_available();
        PANE_HOST_SKIPPED.store(false, std::sync::atomic::Ordering::Release);
        assert_eq!(
            result.unwrap_err(),
            "Cloud Chat is unavailable: Quiet Rabbit could not set it up safely on this \
             system. Check the log."
        );
    }

    /// The real `initialize_cef`. Here /proc/self/exe is the test harness,
    /// which has no probe mode, so the probe fails: the items.id=646
    /// unavailable path, reached before any CEF call.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_failed_probe_leaves_cef_unavailable() {
        let _guard = availability();
        let result = initialize_cef(std::path::Path::new("/nonexistent"));
        assert!(matches!(result, Err(CefInitError::SandboxUnavailable(_))));
        assert!(!cef_available());
        assert_eq!(ensure_cef_available().unwrap_err(), CEF_UNAVAILABLE_MESSAGE);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn cef_is_unavailable_until_initialised() {
        // No test in this binary initialises CEF, so the default must deny.
        let _guard = availability();
        assert!(!cef_available());
        assert_eq!(ensure_cef_available().unwrap_err(), CEF_UNAVAILABLE_MESSAGE);
    }
}
