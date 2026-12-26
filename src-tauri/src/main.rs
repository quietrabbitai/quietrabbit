#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::sync::Arc;

use tauri::{Emitter, Manager};
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};
use tokio::sync::{Mutex, RwLock};

use quietrabbit_lib::commands::model_install::PullCancellationRegistry;
use quietrabbit_lib::conductor::concurrency::ConductorScheduler;
use quietrabbit_lib::conductor::lifecycle;
use quietrabbit_lib::conductor::privacy::privacy_filter;
use quietrabbit_lib::ipc::specta_builder;
use quietrabbit_lib::ollama_sidecar::{OllamaSidecar, OllamaSource, SidecarStartup};
use quietrabbit_lib::providers::ollama_client::OllamaClient;

const NEEDS_DATA_DIRECTORY: &str =
    "Quiet Rabbit cannot start without a data directory it can write to.";

/// Stops startup visibly when the data directory cannot be set up
/// (items.id=663). Returning `Err` from `setup()` would only make Tauri panic
/// inside the event loop with a generic message, which a desktop-launched
/// (and, on Windows, console-less) user never sees. Instead: log it, hide the
/// window so the frontend cannot be driven against a missing data root, show
/// a native error dialog, and exit nonzero when it is dismissed.
///
/// Non-blocking `show`: `setup()` runs on the main thread, where the dialog
/// plugin's `blocking_show` would freeze the app. The caller returns `Ok(())`
/// right after this so the event loop can draw the dialog. `_exit` rather than
/// `process::exit` for the reason given at the `RunEvent::Exit` handler below
/// (items.id=315: the atexit chain segfaults once CEF is initialized).
fn abort_startup(app: &tauri::AppHandle, message: &str, consequence: &str) {
    log::error!("main: {message} -- aborting startup");
    eprintln!("quietrabbit: {message} -- aborting startup");
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.hide();
    }
    app.dialog()
        .message(quietrabbit_lib::support::startup_message(
            message,
            consequence,
        ))
        .title("Quiet Rabbit could not start")
        .kind(MessageDialogKind::Error)
        // "Get help" is the first button: on Linux, closing the box counts as
        // the second one (items.id=1083).
        .buttons(MessageDialogButtons::OkCancelCustom(
            "Get help".into(),
            "Close".into(),
        ))
        .show(|help| {
            quietrabbit_lib::support::answer_startup_message(
                help,
                &quietrabbit_lib::provider_credentials::opener::SystemOpener,
            );
            // SAFETY: _exit only terminates the process; nothing here depends
            // on destructors or atexit handlers running.
            unsafe {
                libc::_exit(1);
            }
        });
}

/// Callback of the single-instance guard (items.id=667): a second launch
/// reached the first process, which brings its main window forward. Release
/// builds only, like the guard itself, so a debug build has no dead code here.
///
/// The work is queued onto the main thread rather than done on the plugin's
/// D-Bus thread: the second process waits for this call to return, and the
/// first instance's main thread can be busy for seconds inside `setup()`
/// (migrations), so a blocking window call here would stall the second
/// launch's exit. The window is created at `RunEvent::Ready`; if it does not
/// exist yet (first instance still starting) this logs and returns, and the
/// user's relaunch is simply lost. Nothing here panics.
///
/// `show()` and `set_focus()` change neither the size nor the maximized state.
/// `unminimize()` runs only for a minimized window: on Windows an unconditional
/// restore would un-maximize a maximized one. On Wayland a focus request
/// without an activation token may only mark the window as demanding attention.
#[cfg(not(debug_assertions))]
fn raise_main_window(app: &tauri::AppHandle) {
    let handle = app.clone();
    if let Err(e) = app.run_on_main_thread(move || {
        let Some(window) = handle.get_webview_window("main") else {
            log::info!("main: second launch before the main window exists -- nothing to raise");
            return;
        };
        if let Err(e) = window.show() {
            log::warn!("main: second launch: could not show the main window: {e}");
        }
        if window.is_minimized().unwrap_or(false) {
            if let Err(e) = window.unminimize() {
                log::warn!("main: second launch: could not unminimize the main window: {e}");
            }
        }
        if let Err(e) = window.set_focus() {
            log::warn!("main: second launch: could not focus the main window: {e}");
        }
    }) {
        log::error!("main: second launch: could not queue raising the main window: {e}");
    }
}

/// items.id=1020: takes the main window off the screen at the start of the exit
/// handler, which then holds the GTK thread for about 1.8 s of cleanup. On a
/// window close the window is already destroyed here, but the request has not
/// reached the compositor, so without the flush it stays up, frozen, until the
/// process ends. On a signal exit the window still exists and is hidden first.
#[cfg(target_os = "linux")]
fn take_main_window_off_screen(app_handle: &tauri::AppHandle) {
    use gtk::prelude::*;

    if let Some(window) = app_handle.get_webview_window("main") {
        if let Ok(gtk_window) = window.gtk_window() {
            gtk_window.hide();
        }
    }
    if let Some(display) = gtk::gdk::Display::default() {
        display.flush();
    }
}

/// Plain, synchronous entry point -- NOT `#[tokio::main]`.
///
/// CEF's subprocess dispatch (`cloud_chat_gpu_pane::dispatch_cef_subprocess`) must
/// run before Tokio initializes anything in this process. Per Tokio's own
/// documentation, forking without an immediate exec is only supported
/// "before the parent process has used Tokio in any way" -- and CEF's
/// multi-process architecture forks+execs helper processes internally.
/// `#[tokio::main] async fn main()` would enter the Tokio runtime as the
/// first thing that happens, before this dispatch could run. See
/// cloud_chat_gpu_pane::bootstrap module docs for the full rationale.
///
/// Restructured 2026-08-01 for items.id=3 States 4-5 (Phase A), approved by
/// Jason -- the async body that used to be the whole of `main()` is now
/// `async_main()`, entered via a manually-constructed Tokio runtime only
/// after CEF subprocess dispatch has confirmed this is the real
/// browser-process invocation.
fn main() {
    // items.id=837: the document-text parser child (the parent re-invokes this
    // binary with doc_parse::PARSE_ARG). Must stay the first statement: before
    // logging, CEF, Tokio, Tauri, the key registry or any database, and before
    // any single-instance check (items.id=667). Returns at once unless this
    // process was started in parse mode, in which case it never returns.
    quietrabbit_lib::doc_parse::dispatch_parse_mode();

    // items.id=647: the sandbox probe child (cloud_chat_gpu_pane::sandbox).
    // Before any thread: it creates user namespaces, as Chromium will. Returns
    // at once unless this process was started as the probe.
    #[cfg(target_os = "linux")]
    quietrabbit_lib::cloud_chat_gpu_pane::sandbox::dispatch_probe_mode();

    // items.id=1080: the interrupted-run recovery at sign-in takes every run
    // left live that started before this moment.
    quietrabbit_lib::providers::utils::record_process_start();

    // Audit M-9: nothing QR writes is readable by another local user. umask
    // 077 before any thread, file or child process, so the data root, the
    // databases and their -wal/-shm files, logs, model downloads and every
    // helper process get owner-only modes. After the two dispatches above,
    // whose children set up their own state; the data root's existing modes
    // are repaired in setup() (data_dir_mode::prepare_data_root).
    #[cfg(unix)]
    {
        quietrabbit_lib::data_dir_mode::restrict_umask();
    }

    // items.id=1012 U2: release builds store no core file (core_limit.rs for
    // why, and for what is still recorded). Before any thread or child so every
    // process of the app inherits it. Debug builds keep their cores, which hold
    // the backtrace coredumpctl shows, and CI test runs capture theirs
    // (items.id=800).
    #[cfg(not(debug_assertions))]
    {
        if let Err(error) = quietrabbit_lib::core_limit::disable_core_dumps() {
            eprintln!("quietrabbit: could not disable core dumps: {error}");
        }
    }

    // Diagnostic-only for Phase A verification -- pre-existing log:: calls
    // in this codebase (e.g. ollama_sidecar.rs) had no registered backend
    // before this, confirmed by an empty log file during the first Phase A
    // run despite RUST_LOG being set. Not evaluating whether this should
    // become the project's permanent logging setup -- flagged to Chat-PM
    // rather than decided here.
    //
    // items.id=319: dev builds emitted almost no logging because RUST_LOG
    // was unset and env_logger defaults to silent with no directive. Give
    // debug builds a sane default filter (crate name is quietrabbit_lib --
    // see src-tauri/Cargo.toml's [lib] section -- since that's where the
    // log:: call sites actually live) so a manual-verification session
    // doesn't have to rediscover this. RUST_LOG, when set, still wins.
    // Release builds are untouched -- silent unless RUST_LOG is set.
    if cfg!(debug_assertions) {
        env_logger::Builder::from_env(
            env_logger::Env::default().default_filter_or("info,quietrabbit_lib=debug"),
        )
        .init();
    } else {
        env_logger::init();
    }

    #[cfg(target_os = "linux")]
    if quietrabbit_lib::cloud_chat_gpu_pane::dispatch_cef_subprocess() {
        // This invocation was a CEF-spawned helper process (renderer, GPU,
        // utility, etc). CEF's own subprocess entry point has already run
        // to completion inside dispatch_cef_subprocess(). Nothing else in
        // this binary -- no Tokio, no Tauri -- should run for this
        // invocation.
        return;
    }

    // items.id=1001, decisions.id=983 point 5. FAIL CLOSED: a plain SQLite
    // would take a key without an error and write plaintext, so the app does
    // not start unless the linked library says it is SQLCipher. Here no
    // database has been opened yet (the first is migrate_shared_db() in
    // setup()), the process is still single-threaded, and a CEF helper has
    // already returned above. One line, no dialog, nonzero exit. eprintln!,
    // not log::, because a release build logs nothing unless RUST_LOG is set.
    if let Err(e) = quietrabbit_lib::persistence::sqlcipher_guard::ensure_sqlcipher() {
        eprintln!("quietrabbit: {e} -- Quiet Rabbit cannot start");
        std::process::exit(1);
    }

    tokio::runtime::Runtime::new()
        .expect("quietrabbit: failed to build Tokio runtime")
        .block_on(async_main());
}

async fn async_main() {
    let scheduler = Arc::new(ConductorScheduler::new());
    // OllamaClient is stateless (three reqwest::Client instances, no mutable
    // state). Tauri State provides shared immutable access -- no Arc wrapping
    // needed beyond what Tauri already does internally.
    let ollama_client = OllamaClient::new();

    // tauri-specta command surface (items.id=27). The command list itself
    // lives in quietrabbit_lib::ipc so the binding-export drift test can run
    // under `cargo test --lib`. TypeScript bindings are generated by that
    // test, not at runtime -- there is no frontend to consume them yet.
    let builder = specta_builder();

    // Single-instance guard (items.id=667, decisions.id=863): a second launch
    // raises the first window and exits. Registered FIRST, so its setup runs
    // before every other plugin and before the app's own setup(); the plugin
    // initialises inside `.build()`, ahead of CEF init, the data directory,
    // migrations and the sidecar, so a second process starts none of them.
    // Both re-invocation paths -- the document parse child
    // (doc_parse::dispatch_parse_mode) and CEF's helper processes -- are the
    // same binary and are handled in main() before this builder exists; a
    // test below pins that order. Release builds only: a dev run must not
    // hand over to an installed copy. There is deliberately no environment
    // variable, feature or flag to disable it in a shipped build.
    //
    // Scope: one D-Bus session bus, i.e. one login session of one OS user.
    // The lock is the bus name derived from the tauri.conf.json identifier,
    // so it ignores HOME and XDG_*: an XDG-isolated profile does not isolate
    // it. Two OS users, or a separate bus, are not covered (items.id=668's
    // port fallback covers their sidecars). With no usable session bus the
    // guard FAILS OPEN and a second instance starts, silently (the plugin
    // logs nothing in 2.4.5); a malformed DBUS_SESSION_BUS_ADDRESS panics
    // plugin 2.4.5 at launch. Both are accepted limitations (CLAUDE.md).
    let tauri_builder = tauri::Builder::default();
    #[cfg(not(debug_assertions))]
    let tauri_builder =
        tauri_builder.plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            raise_main_window(app)
        }));

    // PaneHost (GTK objects throughout) is deliberately NOT stored via
    // Tauri's .manage()/.state() -- Tauri's Manager::state<T>() requires
    // T: Send + Sync, and GTK types aren't (same class of constraint
    // winit's X11 IME pointers used to impose here). PaneHost instead lives
    // in a main-thread-only thread-local (see cloud_chat_gpu_pane::pane_host's own
    // module docs on why, and how commands::cloud_chat_pane reaches it via
    // AppHandle::run_on_main_thread instead of Tauri-managed state).
    let app = tauri_builder
        .plugin(tauri_plugin_clipboard_manager::init())
        .plugin(tauri_plugin_dialog::init())
        .manage(scheduler)
        .manage(ollama_client)
        .manage(quietrabbit_lib::commands::cloud_chat_pane::PaneLayoutState::default())
        // SidecarStartup: initialized to Unavailable/no-contention; the
        // setup task writes the real value once ensure_available()
        // completes. get_health() reads via read lock — zero contention
        // after the first ~2 s of startup.
        .manage(RwLock::new(SidecarStartup {
            source: OllamaSource::Unavailable,
            system_ollama_contention: false,
        }))
        // OllamaSidecar: holds the child process if a sidecar was started.
        // Mutex required because tokio::process::Child is not Sync.
        // Lock is held across ensure_available() (~0–7 s at startup only).
        .manage(Mutex::new(OllamaSidecar::new()))
        // PullCancellationRegistry (items.id=436): CancellationTokens for
        // in-flight local-model pulls, keyed by task_id. Mutex<HashMap<...>>
        // -- lock is only ever held for the brief insert/remove/lookup, not
        // across the pull itself.
        .manage(Mutex::new(PullCancellationRegistry::default()))
        // ChatStreamRegistry (items.id=715): run id -> CancellationToken for
        // streamed chat replies in flight, owner-checked; entries are removed
        // when the run's handle drops.
        .manage(quietrabbit_lib::chat_stream::ChatStreamRegistry::default())
        // ReviewRegistry (items.id=716): outbound API Chat reviews waiting for
        // the user's answers. Offsets and a text hash only, never message
        // text; single use, bound to user, Persona and conversation, expiring.
        .manage(quietrabbit_lib::api_chat::review::ReviewRegistry::default())
        // PlanMemory (items.id=901): the run plan's memory-only home -- approvals of
        // a latched or chatless run, the duplicate-turn marker. Never persisted,
        // serialized or logged; cleared when the key leaves (setup() below) and when
        // a chat is archived.
        .manage(quietrabbit_lib::conductor::plan_memory::PlanMemory::default())
        // items.id=903: the one-document ceiling raise challenges (memory only).
        .manage(quietrabbit_lib::conductor::document_raise::RaiseChallenges::default())
        // KeyRegistry: single-slot in-memory master-key registry (items.id=
        // 205, Architecture/AUTH_MULTIUSER_ARCHITECTURE.md Section 4.2).
        // Encapsulated type -- its own internal Mutex is not exposed
        // directly (see auth::registry module header). Default::default()
        // starts with an empty slot; login() (a later step) populates it.
        .manage(quietrabbit_lib::auth::registry::KeyRegistry::default())
        // ConnectSessions (items.id=714): the in-memory "connect dialog is
        // open" state for credential capture; nothing here is persisted.
        .manage(quietrabbit_lib::provider_credentials::session::ConnectSessions::default())
        // GroupKeyRegistry: multi-key group registry (items.id=283,
        // Working/GROUP_DB_DESIGN_20260802.md Section 2.1), alongside the
        // single-slot KeyRegistry above, not a replacement for it. Same
        // encapsulation discipline -- see auth::registry module header.
        // Default::default() starts empty; a later item's invitation-accept
        // / group-unlock path populates entries.
        .manage(quietrabbit_lib::auth::registry::GroupKeyRegistry::default())
        .setup(|app| {
            // items.id=901: nothing the run plan holds in memory outlives the account's
            // key (logout, an idle or ceiling lock, a changed account).
            {
                let memory = app
                    .state::<quietrabbit_lib::conductor::plan_memory::PlanMemory>()
                    .inner()
                    .clone();
                app.state::<quietrabbit_lib::auth::registry::KeyRegistry>()
                    .on_key_leave(move |left| memory.clear_user(&left.user_id));
                // items.id=1080: nor is any word of a reply sent to the window.
                // The reply itself finishes and is saved as before (items.id=576).
                let streams = app
                    .state::<quietrabbit_lib::chat_stream::ChatStreamRegistry>()
                    .inner()
                    .clone();
                app.state::<quietrabbit_lib::auth::registry::KeyRegistry>()
                    .on_key_leave(move |left| streams.mute_user(&left.user_id));
                // items.id=903: and no raise challenge outlives it either.
                let challenges = app
                    .state::<quietrabbit_lib::conductor::document_raise::RaiseChallenges>()
                    .inner()
                    .clone();
                app.state::<quietrabbit_lib::auth::registry::KeyRegistry>()
                    .on_key_leave(move |left| challenges.clear_user(&left.user_id));
                // Efficiency review item 5: nor do the local models' loaded
                // contexts (the KV cache holding the last prompts). Ollama
                // keeps a model loaded for 5 minutes after its last use; this
                // unloads them at once. The observer may not block, so the
                // requests run on a task.
                let unload_handle = app.handle().clone();
                app.state::<quietrabbit_lib::auth::registry::KeyRegistry>()
                    .on_key_leave(move |left| {
                        let handle = unload_handle.clone();
                        let user_id = left.user_id.clone();
                        tauri::async_runtime::spawn(async move {
                            let keys = handle.state::<quietrabbit_lib::auth::registry::KeyRegistry>();
                            let unloaded = handle
                                .state::<OllamaClient>()
                                .unload_when_key_left(
                                    &keys,
                                    &user_id,
                                    std::time::Duration::from_secs(2),
                                )
                                .await;
                            log::info!("main: key left, {unloaded} local model unload(s) sent");
                        });
                    });
            }
            // items.id=715, 1080: reply words go to the main window only.
            {
                let handle = app.handle().clone();
                app.state::<quietrabbit_lib::chat_stream::ChatStreamRegistry>()
                    .set_emitter(move |payload| {
                        if let Err(e) = handle.emit_to(
                            "main",
                            quietrabbit_lib::chat_stream::MESSAGE_DELTA_EVENT,
                            payload,
                        ) {
                            log::warn!("main: a reply event was not sent: {e}");
                        }
                    });
            }
            // items.id=630: data-key rotation progress goes to the webview on
            // the shared task-progress event (kind key_rotation).
            quietrabbit_lib::commands::key_rotation::install_progress_sink(app.handle().clone());
            // Must run synchronously here, before any command handler could
            // touch persistence::migrations::get_data_root(). Every prior
            // caller of that function was test code, which points
            // QR_DATA_ROOT at a tempdir itself (see test_support.rs); nothing
            // in the real app ever set it, so any real IPC call that touched
            // the DB layer (get_health, listActiveProviders, ...) panicked on
            // a tokio worker thread the first time this app was actually
            // driven end-to-end through a live window (found via
            // WAYLAND_DEBUG repro session, 2026-08-08 -- see items.id=227
            // investigation). data_root_dir is what the CEF setup below uses
            // too, so both land under the same per-install data directory
            // (LocalAppData on Windows, decisions.id=992).
            //
            // items.id=663: recorded with set_data_root(), not an environment
            // variable (std::env::set_var here raced concurrent env reads from
            // the runtime's threads). If the directory cannot be resolved or
            // created, startup stops visibly -- see abort_startup().
            match quietrabbit_lib::data_dir_mode::data_root_dir(app) {
                Ok(dir) => {
                    // Audit M-9: made 0700, and an existing root or instance
                    // directory left open by an earlier version is repaired.
                    let prepared = quietrabbit_lib::data_dir_mode::prepare_data_root(&dir);
                    if let Ok(warnings) = &prepared {
                        for warning in warnings {
                            log::warn!("main: {warning}");
                        }
                    }
                    if let Err(e) = prepared {
                        log::error!("main: the data directory {dir:?} could not be created: {e}");
                        abort_startup(
                            app.handle(),
                            "Could not create the data directory.",
                            NEEDS_DATA_DIRECTORY,
                        );
                        return Ok(());
                    } else {
                        quietrabbit_lib::providers::utils::set_data_root(dir);

                        // items.id=275: instance/shared.db is never created
                        // outside test code -- every prior caller of
                        // migrate_shared_db() is inside a #[cfg(test)]
                        // module, which points QR_DATA_ROOT at its own
                        // tempdir. Nothing in the real startup path ever
                        // created/migrated it, so login()'s bootstrap check
                        // (user_store::has_any_users(), which opens
                        // shared.db with create_if_missing(false)) failed
                        // hard on any real, fresh install. Must run here,
                        // synchronously, after set_data_root above and before any command
                        // handler could touch the DB layer -- same reasoning
                        // as the QR_DATA_ROOT fix itself.
                        //
                        // tauri::async_runtime::block_on() is deliberately
                        // NOT used here: this closure already runs nested
                        // inside main()'s own
                        // `Runtime::new().block_on(async_main())`, and
                        // calling block_on() again -- even on tauri's own
                        // separate, lazily-created global runtime --
                        // panics ("Cannot start a runtime from within a
                        // runtime"). Tokio's nested-block_on check is
                        // thread-local, not tied to which Runtime instance
                        // is entered; commands/qr_hosted.rs's own test module
                        // already documents hitting this exact panic for
                        // the analogous #[tokio::test] case.
                        // block_in_place() + Handle::current().block_on()
                        // is Tokio's documented pattern for calling async
                        // code synchronously from sync code inside an async
                        // fn on a multi-thread runtime (this project's
                        // tokio dependency uses the "full" feature set,
                        // which includes rt-multi-thread).
                        // items.id=1083: before the migration creates or
                        // touches shared.db.
                        let recovered = tokio::task::block_in_place(|| {
                            tokio::runtime::Handle::current().block_on(
                                quietrabbit_lib::persistence::shared_spare::recover(
                                    &quietrabbit_lib::providers::utils::get_data_root(),
                                ),
                            )
                        });
                        use quietrabbit_lib::persistence::shared_spare::Outcome;
                        let wrong = match recovered {
                            Ok(Outcome::Fine | Outcome::Restored) => None,
                            Ok(Outcome::DamagedNoSpare) => Some(
                                "Quiet Rabbit's main file is damaged and there is no spare copy.",
                            ),
                            Ok(Outcome::MissingNoSpare) => Some(
                                "Quiet Rabbit's main file is missing and there is no spare copy, \
                                 but there are accounts on this computer.",
                            ),
                            Err(e) => {
                                log::error!("main: couldn't use the spare copy: {e}");
                                Some("Quiet Rabbit couldn't restore its main file from the spare copy.")
                            }
                        };
                        if let Some(message) = wrong {
                            abort_startup(
                                app.handle(),
                                message,
                                "Don't delete anything.",
                            );
                            return Ok(());
                        }
                        let migration_result = tokio::task::block_in_place(|| {
                            tokio::runtime::Handle::current().block_on(
                                quietrabbit_lib::persistence::migrations::migrate_shared_db(),
                            )
                        });
                        match migration_result {
                            Ok(applied) => log::info!(
                                "main: shared.db migration complete ({applied} pending \
                                 migration(s) applied)"
                            ),
                            Err(e) => log::error!(
                                "main: shared.db migration failed: {e} — login will fail \
                                 until this is resolved"
                            ),
                        }

                        // items.id=483: pooled connection for shared.db only
                        // (genuinely unencrypted -- every other DB in this
                        // topology is SQLCipher-keyed and stays one-
                        // connection-per-call, see providers/utils.rs's own
                        // module header and CLAUDE.md's SQLCipher section for
                        // why pooling those would extend decrypted access
                        // past KeyRegistry's clear() boundary). Built here,
                        // same block_in_place + Handle::current().block_on()
                        // pattern as migrate_shared_db() just above, for the
                        // same reason: this setup() closure is sync.
                        let shared_db_path = quietrabbit_lib::providers::utils::db_path_shared();
                        let pool_result = tokio::task::block_in_place(|| {
                            tokio::runtime::Handle::current().block_on(
                                quietrabbit_lib::providers::utils::shared_pool_options()
                                    .connect_with(
                                    quietrabbit_lib::providers::utils::connect_options_unencrypted(
                                        &shared_db_path,
                                    ),
                                ),
                            )
                        });
                        match pool_result {
                            Ok(pool) => {
                                // items.id=661: say so at startup if this data
                                // directory predates the move of private metadata out
                                // of shared.db. Login refuses it with a message; this
                                // names what was found (table and column names only).
                                let legacy_pool = pool.clone();
                                let legacy = tokio::task::block_in_place(|| {
                                    tokio::runtime::Handle::current().block_on(
                                        quietrabbit_lib::persistence::legacy_shape::legacy_plaintext_objects(
                                            &legacy_pool,
                                        ),
                                    )
                                });
                                match legacy {
                                    Ok(found) if !found.is_empty() => log::error!(
                                        "main: shared.db predates items.id=661 ({}); \
                                         login will refuse it until the data directory is reset",
                                        found.join(", ")
                                    ),
                                    Ok(_) => {}
                                    Err(e) => log::warn!(
                                        "main: could not check shared.db for pre-items.id=661 \
                                         objects: {e}"
                                    ),
                                }

                                // items.id=713: if a signed catalog update was
                                // applied earlier, put it back over whatever the
                                // migrations just wrote. Local only: no network,
                                // and it applies nothing the user has not already
                                // applied.
                                let reconcile_pool = pool.clone();
                                let reconciled = tokio::task::block_in_place(|| {
                                    tokio::runtime::Handle::current().block_on(
                                        quietrabbit_lib::provider_catalog::flow::reconcile_after_migration(
                                            &reconcile_pool,
                                            quietrabbit_lib::provider_catalog::verify::TRUSTED_PUBLIC_KEYS,
                                            chrono::Local::now().date_naive(),
                                        ),
                                    )
                                });
                                match reconciled {
                                    Ok(r) => log::info!("main: provider catalog reconcile: {r:?}"),
                                    Err(f) => log::warn!(
                                        "main: provider catalog reconcile failed: {}",
                                        f.code
                                    ),
                                }
                                // Efficiency 1 Fix A: the key epoch check of every
                                // store open reads through this pool.
                                quietrabbit_lib::auth::epoch_guard::register_shared_pool(&pool);
                                tokio::task::block_in_place(|| {
                                    tokio::runtime::Handle::current().block_on(
                                        quietrabbit_lib::persistence::shared_spare::refresh(&pool),
                                    )
                                });
                                app.manage(pool);
                            }
                            // PROC-8: without the pool every command and sweep
                            // that touches shared.db panics, and the restarted
                            // sweeps panic again; stop startup visibly instead.
                            Err(e) => {
                                log::error!("main: the shared database could not be opened: {e}");
                                abort_startup(
                                    app.handle(),
                                    "Could not open the shared database.",
                                    "Quiet Rabbit cannot start without it.",
                                );
                                return Ok(());
                            }
                        }
                    }
                }
                Err(e) => {
                    log::error!("main: the data directory could not be resolved: {e}");
                    abort_startup(
                        app.handle(),
                        "Could not find the data directory.",
                        NEEDS_DATA_DIRECTORY,
                    );
                    return Ok(());
                }
            }

            // Must run synchronously here, before any command handler could
            // trigger gate3's first Privacy Filter classification — ggml's
            // backend loader (see privacy_filter.rs) runs once, lazily, on
            // first use, and is cached for the process lifetime. Ollama
            // detection below is spawned async since it's not similarly
            // latch-once; this call is cheap and must not race it.
            match app.path().resource_dir() {
                Ok(dir) => privacy_filter::set_backend_dir(dir.join("ggml-backends")),
                // items.id=998: with no directory a release build does not
                // load the filter (privacy_filter::backend_dir).
                Err(e) => log::error!(
                    "main: could not resolve resource_dir for the Privacy Filter \
                     backend dir: {e} -- a release build reports the privacy check \
                     as unavailable; a debug build uses its build directory"
                ),
            }

            // items.id=678: the Privacy Filter model setup. Needs the data root
            // recorded above and the app handle for its progress events; it
            // starts nothing here -- each login starts it
            // (commands::auth::finish_login).
            quietrabbit_lib::privacy_model::runtime::init(Some(
                quietrabbit_lib::privacy_model::runtime::tauri_sink(app.handle().clone()),
            ));

            // The bundled core Focus files (bundle.resources maps
            // app/core_artifacts/focuses/*.focus into core_artifacts/focuses/,
            // items.id=617). Debug builds fall back to the source tree, so a
            // failure here only matters in a packaged build.
            match app.path().resource_dir() {
                Ok(dir) => lifecycle::set_focus_dir(dir.join("core_artifacts/focuses")),
                Err(e) => log::warn!(
                    "main: could not resolve resource_dir for the bundled Focus \
                     directory: {e} -- bundled Focus files will not be found"
                ),
            }

            // Sidecar startup runs in a spawned task — setup() is
            // synchronous. SidecarStartup stays at its Unavailable/
            // no-contention default until the first start completes
            // (typically < 2 s on Garuda). run_sidecar then watches the
            // sidecar and starts it again, a bounded number of times, when
            // it dies (PROC-7). Supervised (items.id=476): no restart of the
            // task itself on panic -- just a loud log instead of
            // SidecarStartup silently staying at its default forever with
            // no trace of why. ensure_available() always starts QR's own
            // sidecar now (decisions.id=840) -- it no longer branches on
            // whether a system Ollama is detected, only warns about it.
            let handle = app.handle().clone();
            quietrabbit_lib::task_supervision::spawn_supervised(
                "ollama_detection",
                false,
                move || {
                    let handle = handle.clone();
                    async move {
                        let resource_dir = match handle.path().resource_dir() {
                            Ok(p) => p,
                            Err(e) => {
                                log::warn!("main: could not resolve resource_dir: {e}");
                                return;
                            }
                        };

                        let sidecar_state = handle.state::<Mutex<OllamaSidecar>>();
                        let startup_state = handle.state::<RwLock<SidecarStartup>>();
                        // items.id=598: each time the sidecar comes up, make the
                        // local models' installed flags agree with what it lists.
                        // Spawned, so the watch loop is not held up.
                        let reconcile_handle = handle.clone();
                        let on_up = move || {
                            let handle = reconcile_handle.clone();
                            quietrabbit_lib::task_supervision::spawn_supervised(
                                "local_model_reconcile",
                                false,
                                move || {
                                    let handle = handle.clone();
                                    async move {
                                        let Some(pool) = handle.try_state::<sqlx::SqlitePool>()
                                        else {
                                            log::warn!(
                                                "main: no shared.db pool; the local models' \
                                                 installed flags were not reconciled"
                                            );
                                            return;
                                        };
                                        let client = handle.state::<OllamaClient>();
                                        quietrabbit_lib::providers::local_model_reconcile::reconcile_with_sidecar(
                                            &pool, &client,
                                        )
                                        .await;
                                    }
                                },
                            );
                        };
                        quietrabbit_lib::ollama_sidecar::run_sidecar_with(
                            &sidecar_state,
                            &startup_state,
                            &resource_dir,
                            quietrabbit_lib::ollama_sidecar::SupervisePolicy::default(),
                            &on_up,
                        )
                        .await;
                    }
                },
            );

            // items.id=287 (group.db 266e): folder-sync periodic pull.
            // Pattern-matched off the Ollama detection spawn immediately
            // above -- a second tauri::async_runtime::spawn, this one
            // holding a tokio::time::interval loop (the first in this
            // codebase). Pull cadence confirmed with Jason: app-start (per-
            // group, the moment a group's key becomes resident -- see
            // auth::group_invitations::accept_invitation's own immediate
            // pull call) plus this steady periodic sweep while the app is
            // open. Every 5 minutes is arbitrary but small relative to the
            // cost (a cheap folder scan per resident group key, not a
            // heavy operation) -- no source specifies an exact interval.
            //
            // resident_keys() is the only way to know what to poll: there
            // is no durable group-membership table yet (items.id=290), so
            // this can only ever poll groups whose key is currently
            // resident in GroupKeyRegistry this session, never "all groups
            // this persona belongs to". Known, accepted scope limit.
            // Supervised (items.id=476): restart=true -- if a panic ever
            // takes this sweep down (e.g. a bug in apply_pending_rotations
            // or a sync engine), it's logged loudly AND respawned, rather
            // than group/persona sync silently going dark with no visible
            // symptom until someone notices stale shared state.
            let pull_handle = app.handle().clone();
            quietrabbit_lib::task_supervision::spawn_supervised(
                "group_persona_sync_sweep",
                true,
                move || {
                    let pull_handle = pull_handle.clone();
                    async move {
                        let mut ticker = tokio::time::interval(std::time::Duration::from_secs(300));
                        loop {
                            ticker.tick().await;
                            // items.id=630, items.id=778: no scheduled or
                            // background work while a data-key rotation is
                            // running or being prepared. The tick holds a sweep
                            // lease for the account that is unlocked (the
                            // persona-share sweeps below take their own).
                            // Nobody unlocked: nothing below has a key to use.
                            let sweep_user = pull_handle
                                .state::<quietrabbit_lib::auth::registry::KeyRegistry>()
                                .user_id()
                                .await;
                            let _group_sweep_lease = match sweep_user.as_deref() {
                                Some(user_id) => {
                                    match quietrabbit_lib::auth::writer_gate::acquire(
                                        user_id,
                                        quietrabbit_lib::auth::writer_gate::Kind::Sweep,
                                    ) {
                                        Ok(lease) => Some(lease),
                                        Err(_) => continue,
                                    }
                                }
                                None => None,
                            };
                            let registry = pull_handle
                                .state::<quietrabbit_lib::auth::registry::GroupKeyRegistry>(
                            );
                            let pool = pull_handle.state::<sqlx::SqlitePool>();

                            // items.id=288 (group.db 266f): apply any pending key
                            // rotations before this tick's pull sweep below -- a
                            // rotation must land before a pull can usefully decrypt
                            // anything pushed under the new key. Same
                            // resident-keys-only limitation as the pull sweep: a
                            // rotation for a persona whose OLD key isn't currently
                            // resident is skipped by apply_pending_rotations itself
                            // and retried next tick -- items.id=290/decisions.id=718
                            // closes the common restart case of this (rehydrated at
                            // login), see group_membership.rs's own header for
                            // remaining caveats. sharing_private_key AND
                            // personal_key_hex are both per-ACCOUNT (KeyRegistry's
                            // single slot), not per-persona -- fetched once per tick
                            // and reused for every resident persona, since at most
                            // one account is ever unlocked in this process (Section
                            // 4.2's single-slot model). personal_key_hex feeds
                            // apply_pending_rotations' own items.id=290 durable-write
                            // step (group_key_store::save_group_key).
                            let key_registry =
                                pull_handle.state::<quietrabbit_lib::auth::registry::KeyRegistry>();
                            let sharing_private_key_opt = key_registry.sharing_private_key().await;
                            let personal_key_hex_opt = key_registry.personal_key_hex().await;
                            if let (Some(sharing_private_key_bytes), Some(personal_key_hex)) =
                                (sharing_private_key_opt, personal_key_hex_opt)
                            {
                                let sharing_private_key =
                                    x25519_dalek::StaticSecret::from(*sharing_private_key_bytes);
                                let resident_personas: std::collections::HashSet<String> = registry
                                    .resident_keys()
                                    .await
                                    .into_iter()
                                    .map(|(persona_id, _group_id)| persona_id)
                                    .collect();
                                for persona_id in resident_personas {
                                    if let Err(e) =
                                quietrabbit_lib::auth::group_membership::apply_pending_rotations(
                                    &pool,
                                    &persona_id,
                                    &registry,
                                    &sharing_private_key,
                                    &personal_key_hex,
                                )
                                .await
                            {
                                log::warn!(
                                    "main: periodic key-rotation apply failed for \
                                     persona={persona_id}: {e}"
                                );
                            }
                                }
                            }

                            // The sync settings are in the unlocked user's encrypted
                            // integration_keys.db (items.id=661), so the pulls need the
                            // account's id and DATA key. With nobody unlocked there is
                            // nothing to poll (resident group keys are cleared at lock).
                            let group_sync_account = match (
                                key_registry.user_id().await,
                                key_registry.personal_key_hex().await,
                            ) {
                                (Some(user_id), Some(data_key_hex)) => Some((user_id, data_key_hex)),
                                _ => None,
                            };
                            for (persona_id, group_id) in registry.resident_keys().await {
                                let Some((sync_user_id, sync_data_key_hex)) =
                                    group_sync_account.as_ref()
                                else {
                                    break;
                                };
                                let sync_ctx = quietrabbit_lib::group_sync::settings_store::GroupSyncCtx {
                                    user_id: sync_user_id,
                                    data_key_hex: sync_data_key_hex,
                                };
                                let key_hex_opt =
                                    registry.key_hex_for(&persona_id, &group_id).await;
                                let Some(key_hex_str) = key_hex_opt else {
                                    // Evicted between resident_keys() and with_key()
                                    // -- nothing to poll for this pair this tick.
                                    continue;
                                };
                                if let Err(e) = quietrabbit_lib::group_sync::engine::pull_if_newer(
                                    &sync_ctx,
                                    &persona_id,
                                    &group_id,
                                    &key_hex_str,
                                )
                                .await
                                {
                                    log::warn!(
                                        "main: periodic group_sync pull failed for \
                                 persona={persona_id} group={group_id}: {e}"
                                    );
                                }
                                if let Err(e) =
                                    quietrabbit_lib::group_sync::engine::pull_permissions_if_newer(
                                        &sync_ctx,
                                        &persona_id,
                                        &group_id,
                                        &key_hex_str,
                                    )
                                    .await
                                {
                                    log::warn!(
                                        "main: periodic group_sync permissions pull failed for \
                                 persona={persona_id} group={group_id}: {e}"
                                    );
                                }
                            }

                            // items.id=303 (decisions.id=722): persona-share sync
                            // periodic push + pull, same timer as group.db's pull
                            // above -- Jason's direction, narrowing decisions.id=722's
                            // "push-on-save" to a periodic sweep (persona content has
                            // no single save-hook choke point the way group.db's
                            // one-document-one-save-function shape does; see
                            // persona_sync::engine's own module header). Account-
                            // scoped, not per-resident-group-key like the loop above
                            // -- run once per tick for whichever account is
                            // currently logged in (a no-op if nobody is).
                            quietrabbit_lib::persona_sync::engine::run_periodic_sweep(
                                &pool,
                                &key_registry,
                            )
                            .await;

                            // items.id=304 (decisions.id=723): VIEW-ONLY persona-share
                            // sync periodic push + pull, same timer tick, same
                            // content-hash-gating mechanism as the SYNCED sweep above
                            // -- a separate sibling call, not folded into that
                            // function's body, since VIEW-ONLY's push/pull are a
                            // parallel module with no provisioning/reconciliation
                            // concerns of their own (see persona_view_sync::engine's
                            // own module header).
                            quietrabbit_lib::persona_view_sync::engine::run_periodic_sweep(
                                &pool,
                                &key_registry,
                            )
                            .await;
                        }
                    }
                },
            );

            // items.id=311: idle-timeout enforcement. A separate spawn +
            // interval from the 300s sweep loop just above, deliberately --
            // users.idle_timeout_minutes can be set as low as 5 minutes, and
            // sharing that 300s cadence could let a 5-minute setting run up
            // to 2x over before firing. Isolating it here also means a
            // panic in this check can't take the persona_sync/group_sync
            // sweeps above down with it (tauri::async_runtime::spawn is
            // fire-and-forget with no supervisor -- see
            // auth::idle_timeout's own module header).
            //
            // Also supervised (items.id=476), same restart=true rationale
            // as the sweep above -- idle-timeout enforcement silently dying
            // would mean sessions never auto-lock, a security-relevant
            // regression with no visible symptom until someone notices.
            let idle_handle = app.handle().clone();
            quietrabbit_lib::task_supervision::spawn_supervised(
                "idle_timeout_check",
                true,
                move || {
                    let idle_handle = idle_handle.clone();
                    async move {
                        let mut ticker = tokio::time::interval(std::time::Duration::from_secs(60));
                        loop {
                            ticker.tick().await;
                            let key_registry =
                                idle_handle.state::<quietrabbit_lib::auth::registry::KeyRegistry>();
                            let group_key_registry =
                                idle_handle
                                    .state::<quietrabbit_lib::auth::registry::GroupKeyRegistry>();
                            let pool = idle_handle.state::<sqlx::SqlitePool>();
                            let connect_sessions = idle_handle
                                .state::<quietrabbit_lib::provider_credentials::session::ConnectSessions>();
                            // items.id=775: a lock tells the webview, which
                            // returns to the login screen with the reason.
                            if let Some(reason) =
                                quietrabbit_lib::auth::idle_timeout::run_periodic_check(
                                    &pool,
                                    &key_registry,
                                    &group_key_registry,
                                    &connect_sessions,
                                )
                                .await
                            {
                                quietrabbit_lib::auth::idle_timeout::emit_session_locked(
                                    &idle_handle,
                                    reason,
                                );
                            }
                        }
                    }
                },
            );

            // items.id=496: the scheduled-trigger firing mechanism's other
            // half. A composition-authored step's schedule_trigger parks
            // its run at 'awaiting_schedule' (conductor::lifecycle
            // execute()'s gate); this sweep notices when the trigger's
            // resolved fire time has passed and nudges the run forward via
            // resume_run's own internal path (rehydrate_focus_run +
            // resume_execution) -- not a bypass of FocusRun. 300s cadence,
            // same as the persona/group sync sweep above: missing a
            // one-shot trigger by a few minutes is not security-relevant
            // the way idle-timeout is, so this doesn't need that sweep's
            // tighter 60s isolation. Supervised (restart=true) for the same
            // "silent death has no visible symptom" reasoning as every
            // other periodic checker here.
            let scheduled_sweep_handle = app.handle().clone();
            quietrabbit_lib::task_supervision::spawn_supervised(
                "scheduled_step_sweep",
                true,
                move || {
                    let scheduled_sweep_handle = scheduled_sweep_handle.clone();
                    async move {
                        let mut ticker = tokio::time::interval(std::time::Duration::from_secs(300));
                        loop {
                            ticker.tick().await;
                            let key_registry = scheduled_sweep_handle
                                .state::<quietrabbit_lib::auth::registry::KeyRegistry>(
                            );
                            let pool = scheduled_sweep_handle.state::<sqlx::SqlitePool>();
                            let scheduler =
                                scheduled_sweep_handle.state::<Arc<
                                    quietrabbit_lib::conductor::concurrency::ConductorScheduler,
                                >>();
                            quietrabbit_lib::conductor::scheduled_sweep::run_periodic_sweep(
                                &pool,
                                &key_registry,
                                &scheduler,
                                Some(scheduled_sweep_handle.clone()),
                            )
                            .await;
                        }
                    }
                },
            );

            // items.id=681 (decisions.id=865): expiry of parked runs' snapshots.
            // Only does anything while the owner's key is resident (decisions.id=847);
            // the login recovery also runs one pass. Hourly: the periods are 30 days.
            let run_expiry_handle = app.handle().clone();
            quietrabbit_lib::task_supervision::spawn_supervised(
                "parked_run_expiry",
                true,
                move || {
                    let run_expiry_handle = run_expiry_handle.clone();
                    async move {
                        let mut ticker =
                            tokio::time::interval(std::time::Duration::from_secs(3600));
                        loop {
                            ticker.tick().await;
                            let key_registry = run_expiry_handle
                                .state::<quietrabbit_lib::auth::registry::KeyRegistry>();
                            let pool = run_expiry_handle.state::<sqlx::SqlitePool>();
                            quietrabbit_lib::conductor::run_retention::run_expiry_tick(
                                &pool,
                                &key_registry,
                                Some(run_expiry_handle.clone()),
                            )
                            .await;
                        }
                    }
                },
            );

            // items.id=52 Part 1: nightly batch runner infrastructure. Fixed
            // local-clock schedule, not idle-detection -- auth/idle_timeout.rs's
            // own doc comment already concluded no reliable cross-platform
            // sleep/suspend hook exists on this app's desktop targets.
            // Configurable via instance_config.nightly_batch_hour (default 2,
            // i.e. 2am local). Wall-clock gated the same way idle_timeout_check
            // is -- a persisted last-run timestamp compared against a freshly
            // computed boundary each tick, not tick-counting -- so it survives
            // sleep/suspend and self-heals if QR wasn't running at the
            // scheduled hour. 300s cadence: missing the top of the hour by a
            // few minutes isn't time-sensitive the way idle-timeout is, same
            // reasoning as group_persona_sync_sweep/scheduled_step_sweep's
            // shared 300s cadence. Own isolated timer, same "one panic
            // shouldn't take down other sweeps" precedent. Part 1 only
            // resolves qr-admin.focus's identity as a self-check; it writes no
            // Topic/output rows -- that's items.id=52 Part 3+ once real
            // findings exist to attach. items.id=593 (Part 2) adds the nightly
            // quality pass to the same tick; it takes its own Sweep leases.
            let nightly_batch_handle = app.handle().clone();
            quietrabbit_lib::task_supervision::spawn_supervised(
                "nightly_batch_sweep",
                true,
                move || {
                    let nightly_batch_handle = nightly_batch_handle.clone();
                    async move {
                        use quietrabbit_lib::conductor::nightly_quality;
                        // items.id=593: the nightly quality pass asks on the same
                        // tick. Its judge has its own local-only client (one
                        // owner, as OllamaClient asks); run_tick returns quietly
                        // unless every condition holds (nightly_quality.rs).
                        let judge = nightly_quality::OllamaJudge(OllamaClient::new());
                        let mut ticker = tokio::time::interval(std::time::Duration::from_secs(300));
                        loop {
                            ticker.tick().await;
                            let pool = nightly_batch_handle.state::<sqlx::SqlitePool>();
                            quietrabbit_lib::conductor::nightly_batch::run_periodic_sweep(&pool)
                                .await;
                            let keys = nightly_batch_handle
                                .state::<quietrabbit_lib::auth::registry::KeyRegistry>();
                            let scheduler = nightly_batch_handle.state::<Arc<ConductorScheduler>>();
                            let account = nightly_quality::resident_account(&keys).await;
                            let _ = nightly_quality::run_tick(
                                &pool,
                                account.as_ref(),
                                &scheduler,
                                &judge,
                                chrono::Utc::now(),
                            )
                            .await;
                        }
                    }
                },
            );

            // items.id=1098: gives past messages the vectors search by meaning
            // compares, when nothing else runs (chat_search/indexer.rs).
            let chat_index_handle = app.handle().clone();
            quietrabbit_lib::task_supervision::spawn_supervised(
                "chat_search_index",
                true,
                move || quietrabbit_lib::chat_search::indexer::run(chat_index_handle.clone()),
            );

            // items.id=1090: reads the text of imported images, once the image
            // reader is installed and nothing else runs (image_text.rs).
            let image_text_handle = app.handle().clone();
            quietrabbit_lib::task_supervision::spawn_supervised("image_text", true, move || {
                quietrabbit_lib::image_text::run(image_text_handle.clone())
            });

            Ok(())
        })
        // No Moved/Resized handling here anymore (items.id=202 real
        // positioning fix, 2026-08-07): that handler used to query
        // window.inner_position()/inner_size() and push the result through
        // a channel to re-sync each pane's separate OS window -- confirmed
        // broken on Wayland (pinned x=0,y=0 plus a wrong size on this dev
        // machine's KDE/Wayland session, consistent with
        // tauri-apps/tauri#12411/tao#566), and the exact code path this
        // rewrite deletes rather than patches. Every open pane now lives
        // inside GTK's own GLArea widget, in the SAME window -- GTK
        // relayouts it for free on window move/resize, no Rust-side
        // geometry query needed.
        .on_window_event(move |window, event| match event {
            tauri::WindowEvent::CloseRequested { .. } => {
                // Stop the sidecar on window close. kill_on_drop(true) is the
                // crash-exit safety net; this provides the graceful path with
                // logging. Spawned without await. RunEvent::Exit (below, in
                // app.run()'s closure) follows at once, takes the window off
                // the screen (items.id=1020) and does the rest of the cleanup.
                log::info!("main: window close requested — stopping Ollama sidecar");
                let handle = window.app_handle().clone();
                tauri::async_runtime::spawn(async move {
                    let sidecar_state = handle.state::<Mutex<OllamaSidecar>>();
                    let mut sidecar = sidecar_state.lock().await;
                    sidecar.stop().await;
                });
            }
            // items.id=368: reasserts activation on whichever pane/popup
            // last held focus after the whole app's OS-level window regains
            // focus -- see PaneCommand::ReassertOsFocus's own doc
            // (pane_host.rs) for why this is needed. on_window_event
            // callbacks run on the same GTK main thread dispatch()'s
            // thread-local HOST requires, so no run_on_main_thread wrapper
            // is needed here -- matches how queue_draw() is already called
            // bare elsewhere in this file.
            // items.id=646: no pane host is installed when CEF is unavailable.
            tauri::WindowEvent::Focused(true)
                if quietrabbit_lib::cloud_chat_gpu_pane::bootstrap::cef_available()
                    && !quietrabbit_lib::cloud_chat_gpu_pane::bootstrap::pane_host_skipped() =>
            {
                quietrabbit_lib::cloud_chat_gpu_pane::pane_host::dispatch(
                    quietrabbit_lib::cloud_chat_gpu_pane::pane_host::PaneCommand::ReassertOsFocus,
                );
            }
            _ => {}
        })
        // Command surface + generated TypeScript contract: see
        // quietrabbit_lib::ipc::specta_builder(). The authoritative command
        // list lives there, not here -- keeping it in one home means the
        // exported bindings and the live handler can never disagree.
        .invoke_handler(builder.invoke_handler())
        .build(tauri::generate_context!())
        .expect("error while building Quiet Rabbit");

    // CEF init moved here (items.id=202 piece 5, 2026-08-04) from before
    // tauri::Builder::default() -- root_cache_path (CEF's global
    // Settings.root_cache_path, see bootstrap.rs docs) needs
    // the data directory, which requires a built App/AppHandle and
    // does not exist before .build() returns. The prior placement's own
    // comment already claimed this ran "after Tauri's own window exists"
    // and noted "CEF itself does not need a Tauri window to exist first" --
    // this placement now actually matches that, rather than running before
    // tauri::Builder::default() was even constructed. PaneWindow itself no
    // longer needs this path (items.id=224 resolution, decisions.id=711 --
    // no more per-pane cache_path built under it), but CEF's global context
    // still does.
    #[cfg(target_os = "linux")]
    let app_data_dir = quietrabbit_lib::data_dir_mode::data_root_dir(&app).unwrap_or_else(|e| {
        log::warn!(
            "main: could not resolve app_data_dir for cloud_chat_gpu_pane root_cache_path: {e} \
             -- falling back to a temp dir (persistence across restarts will not work \
             correctly at this fallback location)"
        );
        std::env::temp_dir().join("quietrabbit")
    });
    // items.id=622: CEF's profile (cookies, localStorage, cache...) lives in a
    // directory of its own for this run on a tmpfs and is deleted at exit, so
    // nothing a provider stored outlives the run or reaches a real disk. With no
    // usable tmpfs there is no CEF: Cloud Chat is unavailable, not
    // disk-backed. The sweep of what the persistent profile left behind runs off
    // the startup path (it can be a gigabyte) and cannot touch the new directory.
    #[cfg(target_os = "linux")]
    let root_cache_path = match quietrabbit_lib::cloud_chat_gpu_pane::profile_dir::init_run_dir() {
        Ok(dir) => Some(dir),
        Err(e) => {
            log::error!("main: no CEF profile directory, Cloud Chat is unavailable this run: {e}");
            None
        }
    };
    #[cfg(target_os = "linux")]
    {
        let app_data_dir = app_data_dir.clone();
        let sweep = std::thread::Builder::new()
            .name("cef-profile-sweep".into())
            .spawn(move || {
                use quietrabbit_lib::cloud_chat_gpu_pane::profile_dir;
                profile_dir::sweep_legacy_profiles(&app_data_dir);
                profile_dir::sweep_stale_siblings();
                profile_dir::report_foreign_cef_dirs_from_env();
            });
        if let Err(e) = sweep {
            log::warn!("main: could not start the CEF profile sweep: {e}");
        }
    }
    // Uses multi_threaded_message_loop=true (see cloud_chat_gpu_pane::bootstrap docs
    // for the full root-cause history) -- CEF runs its own UI thread
    // separately from Tauri's GTK main thread, which is what avoids the
    // GTK/GLib main-loop busy-poll that a same-thread external-pump
    // approach hit.
    //
    // items.id=646: a failed init no longer aborts the app. Cloud Chat is then
    // unavailable for this run (the pane commands return a plain error) and
    // every other CEF touch point below is gated on cef_available().
    #[cfg(target_os = "linux")]
    let _cef_init = root_cache_path.and_then(|root_cache_path| {
        match quietrabbit_lib::cloud_chat_gpu_pane::bootstrap::initialize_cef(&root_cache_path) {
            Ok(init) => Some(init),
            Err(e) => {
                log::error!("main: CEF init failed, Cloud Chat is unavailable this run: {e}");
                quietrabbit_lib::cloud_chat_gpu_pane::profile_dir::remove_run_dir();
                None
            }
        }
    });

    // items.id=622: when an account's key leaves memory, close the Cloud Chat
    // panes and wipe CEF's jar and site data; keep the stored cookies fresh
    // meanwhile. Registered here, not in `setup()`, because it needs CEF up.
    if quietrabbit_lib::cloud_chat_gpu_pane::bootstrap::cef_available() {
        quietrabbit_lib::cloud_chat_gpu_pane::session_hygiene::install(
            app.handle(),
            &app.state::<quietrabbit_lib::auth::registry::KeyRegistry>(),
        );
    }

    // Single-window GTK/wgpu pane host (items.id=202 real positioning fix,
    // 2026-08-07 -- see cloud_chat_gpu_pane::pane_host's module docs for the full
    // architecture). Reparents Tauri's own webview widget into a
    // gtk::Overlay and adds the shared GLArea every open pane composites
    // into, on top of it, inside THIS window -- no separate OS window, no
    // separate winit event loop, and therefore none of the
    // window-position-query machinery that used to live in this file (the
    // deleted on_window_event Moved/Resized arm above, PhysicalRect,
    // sync_tx/sync_rx) or the freeze-bug heartbeat below it. Zero panes
    // exist yet -- installing the host creates nothing but the GLArea
    // widget itself; panes are created on demand via
    // pane_host::open in response to a real Cloud Chat
    // selection (commands::cloud_chat_pane).
    //
    // FOUND THE HARD WAY (2026-08-07, manual verification): installing
    // right here -- between `.build()` returning and `.run()` starting --
    // panics: `app.get_webview_window("main")` returns `None`, even though
    // tauri.conf.json declares exactly one window and no other code path
    // ever removes it. The window is not yet registered as retrievable at
    // this point in Tauri's own startup sequence; `RunEvent::Ready`
    // ("Application ready", fired once the event loop has actually
    // started) is the documented, correct point to depend on a window
    // existing. `.build()` returning is not the same milestone.
    app.run(move |app_handle, event| {
        if let tauri::RunEvent::Exit = event {
            // items.id=1020: first, the hard limit on everything below, then
            // the window goes, so the close is seen at once.
            #[cfg(target_os = "linux")]
            quietrabbit_lib::exit_deadline::arm();
            #[cfg(target_os = "linux")]
            take_main_window_off_screen(app_handle);
            // items.id=1020: a rig run can hang the cleanup here, on purpose.
            #[cfg(debug_assertions)]
            quietrabbit_lib::rig_hooks::hang_exit_if_asked();
            // items.id=586: the `CloseRequested` handler below spawns an
            // async `stop()` that races this very `RunEvent::Exit` ->
            // `_exit(0)` sequence (items.id=586's own source facts: that
            // race just hasn't been observed to lose on this dev machine).
            // This call is the hardening -- synchronous, so it has
            // definitely finished (sidecar and any runner it loaded killed,
            // pidfile removed) before `_exit(0)` below, regardless of how
            // `RunEvent::Exit` was reached (window close, or on Linux
            // SIGINT/SIGTERM/SIGHUP via the glib sources installed in the
            // `RunEvent::Ready` arm below, items.id=842; tao installs no
            // signal handling of its own, and before that item Chromium/CEF
            // swallowed all three). `block_in_place` +
            // `Handle::current().block_on()` is the same pattern this
            // file's own `setup()` already uses twice to call async code
            // synchronously from within this same nested
            // `Runtime::new().block_on(async_main())` call chain -- see
            // those call sites' comments for why a bare nested `block_on`
            // would panic here instead.
            // items.id=678: stop a model transfer in flight (its partial file
            // is kept and resumed at the next login).
            quietrabbit_lib::privacy_model::runtime::cancel();
            log::info!("main: RunEvent::Exit — stopping Ollama sidecar synchronously");
            tokio::task::block_in_place(|| {
                tokio::runtime::Handle::current().block_on(async {
                    let sidecar_state = app_handle.state::<Mutex<OllamaSidecar>>();
                    let mut sidecar = sidecar_state.lock().await;
                    sidecar.stop().await;
                });
            });

            // Efficiency review item 6: fold shared.db's WAL back and truncate
            // it, so rows deleted this session do not stay readable in
            // shared.db-wal. The _exit below closes no connection, so SQLite
            // would leave the WAL as it is. Best effort, and bounded so a busy
            // pool cannot hold the exit up; absent when startup stopped
            // before the pool was built.
            if let Some(pool) = app_handle.try_state::<sqlx::SqlitePool>() {
                let pool = pool.inner().clone();
                tokio::task::block_in_place(|| {
                    tokio::runtime::Handle::current().block_on(async {
                        let truncate =
                            quietrabbit_lib::providers::utils::truncate_shared_db_wal(&pool);
                        match tokio::time::timeout(std::time::Duration::from_secs(1), truncate)
                            .await
                        {
                            Ok(Ok(true)) => {
                                log::info!("main: RunEvent::Exit — shared.db WAL truncated")
                            }
                            Ok(Ok(false)) => {
                                log::warn!("main: shared.db WAL not truncated: database busy")
                            }
                            Ok(Err(e)) => log::warn!("main: shared.db WAL truncate failed: {e}"),
                            Err(_) => log::warn!("main: shared.db WAL truncate timed out"),
                        }
                    });
                });
            }

            // items.id=315: crash-on-quit segfault. tao's own event loop
            // calls std::process::exit() unconditionally right after this
            // closure returns from RunEvent::Exit (Rust destructors never
            // run under process::exit(), so a Drop impl could not fix this
            // even in principle -- it has to be an explicit call here).
            // Coredump analysis (two independent captures) showed a
            // SIGSEGV/SEGV_MAPERR inside libc's exit-handler dispatch, at an
            // address in the unmapped gap immediately next to where CEF's
            // accelerated_osr GPU/Vulkan libraries were mapped -- the
            // signature of an atexit-registered callback (most plausibly
            // registered by CEF's Vulkan/ANGLE stack) firing after its own
            // library was already unmapped, because CEF was never given the
            // chance to run its own graceful shutdown first. Closing every
            // open pane's browser before cef::shutdown() lets CEF release
            // its GPU resources in the order it expects, instead of having
            // them torn out from under it.
            // items.id=646: nothing to close or shut down when CEF never
            // initialised, and shutting down a CEF that failed to start is
            // not safe.
            if quietrabbit_lib::cloud_chat_gpu_pane::bootstrap::cef_available() {
                log::info!("main: RunEvent::Exit — closing panes and shutting down CEF");
                quietrabbit_lib::cloud_chat_gpu_pane::pane_host::close_all_panes();
                // items.id=992: the closes above are only asked for.
                wait_for_browsers_to_close();
                cef::shutdown();
            }
            // items.id=1012: WebKitGTK's helper processes are children of this
            // one and the `_exit` below does not wait for them. In a
            // FUSE-mounted AppImage the mount goes away with this process and
            // a helper that still runs dies with SIGBUS and leaves a core
            // dump. Ask them to stop (bounded wait, then SIGKILL) first.
            quietrabbit_lib::webkit_children::reap_before_exit();
            // items.id=622: the profile of this run goes with it.
            #[cfg(target_os = "linux")]
            quietrabbit_lib::cloud_chat_gpu_pane::profile_dir::remove_run_dir();
            // items.id=315 (3rd attempt): tao's own event loop calls
            // std::process::exit() unconditionally right after this closure
            // returns (tao-0.35.3 platform_impl/linux/event_loop.rs:998), and
            // every coredump on record segfaults inside libc's atexit
            // dispatch reached from that call -- in unmapped memory, but not
            // consistently near the same library across captures, which is
            // why "sequence CEF's shutdown correctly" (e4ebc79) didn't hold:
            // the fault isn't specific to CEF's handler, any atexit-
            // registered C handler in this process can hit it. _exit() skips
            // the whole atexit chain instead of the one handler we can see.
            // Confirmed via full-codebase audit that nothing here depends on
            // that chain running (no atexit/ctor/dtor registrations of our
            // own, the one production Drop impl lives in a OnceLock that's
            // never dropped anyway, no DB flush/close logic exists to skip,
            // key-zeroize-on-drop already doesn't run under tao's current
            // process::exit() either). Must be the last thing this handler
            // does, except the AppImage detach just below, which is the last
            // thing BEFORE it: nothing that could read the AppImage's files
            // may run after the detach.
            // items.id=1012 U3: the AppImage runtime's own unmount can lose a
            // race with systemd's stop of the service and leave a dead mount;
            // detach it here (lazy, bounded wait, only the mount this process
            // runs from) so the dead mount cannot happen.
            quietrabbit_lib::appimage_mount::detach_before_exit();
            unsafe {
                libc::_exit(0);
            }
        }
        if let tauri::RunEvent::Ready = event {
            #[cfg(target_os = "linux")]
            let main_window = app_handle
                .get_webview_window("main")
                .expect("quietrabbit: main window not found on RunEvent::Ready");
            // items.id=1076: wry's preedit setting hides composed text on X11.
            #[cfg(target_os = "linux")]
            quietrabbit_lib::webview_preedit::restore_on_x11(&main_window);
            // items.id=646: with CEF unavailable there is nothing to composite,
            // so the pane host (GLArea, wgpu) is skipped. items.id=1010: a
            // skipped host (None) gets no rig hooks either. The pane host
            // runs its own redraw timer while a pane is open (items.id=1093).
            #[cfg(target_os = "linux")]
            let open_pane_count =
                if quietrabbit_lib::cloud_chat_gpu_pane::bootstrap::cef_available() {
                    quietrabbit_lib::cloud_chat_gpu_pane::pane_host::install(
                        &main_window,
                        app_handle.clone(),
                    )
                } else {
                    None
                };
            // items.id=860: debug-only rig hooks (scratch runs); absent flags change
            // nothing. DEV-ONLY: compiled out of release builds (tests/rig_gate.rs).
            #[cfg(all(target_os = "linux", debug_assertions))]
            if let Some(open_pane_count) = open_pane_count {
                #[cfg(debug_assertions)]
                quietrabbit_lib::rig_hooks::spawn_from_process_args(app_handle, open_pane_count);
            }
            #[cfg(all(target_os = "linux", not(debug_assertions)))]
            let _ = open_pane_count;

            // items.id=842: SIGINT, SIGTERM and SIGHUP leave through the
            // same path a window close does (ExitRequested, RunEvent::Exit,
            // the synchronous sidecar stop above). Installed here, after
            // `initialize_cef` returned, because Chromium installs its own
            // sigaction for these signals during CEF init and the later
            // install wins. glib's unix signal source runs the closure on
            // the GTK main loop, never inside the raw signal handler, so
            // `exit` is safe to call from it.
            #[cfg(target_os = "linux")]
            install_exit_signal_handlers(app_handle.clone());
        }
    });
}

/// How long the exit waits for CEF's browsers to close (items.id=992).
const BROWSER_CLOSE_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

/// Waits for the browsers to close and logs the outcome, in numbers only.
fn wait_for_browsers_to_close() {
    let started = std::time::Instant::now();
    let left = quietrabbit_lib::cloud_chat_gpu_pane::pane_host::wait_for_browsers_closed(
        BROWSER_CLOSE_WAIT,
    );
    let ms = started.elapsed().as_millis();
    if left == 0 {
        log::info!("main: RunEvent::Exit — CEF browsers closed in {ms} ms");
    } else {
        log::warn!("main: RunEvent::Exit — {left} CEF browser(s) still open after {ms} ms");
    }
}

/// Signals that stop the app through the normal exit path (items.id=842).
#[cfg(target_os = "linux")]
const EXIT_SIGNALS: [i32; 3] = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP];

/// Set by the first exit signal; a later one (any of the three) finds it set
/// and returns without calling `exit` again while the stop is in progress.
#[cfg(target_os = "linux")]
static EXIT_SIGNALLED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Must run on the GTK main thread (glib panics otherwise); the `Ready`
/// arm of `app.run` does.
#[cfg(target_os = "linux")]
fn install_exit_signal_handlers(app_handle: tauri::AppHandle) {
    for signum in EXIT_SIGNALS {
        let app_handle = app_handle.clone();
        glib::source::unix_signal_add_local(signum, move || {
            if EXIT_SIGNALLED.swap(true, std::sync::atomic::Ordering::SeqCst) {
                log::info!("main: signal {signum} while already exiting, ignored");
            } else {
                log::info!("main: signal {signum} received, exiting through RunEvent::Exit");
                app_handle.exit(0);
            }
            glib::ControlFlow::Continue
        });
    }
}

#[cfg(test)]
mod tests {
    /// Audit M-9: umask 077 is set right after the two re-invocation
    /// dispatches, before the core limit, logging, CEF, the SQLCipher check
    /// and the runtime, so every file and child process QR creates inherits
    /// it; and the data root is made and repaired by
    /// data_dir_mode::prepare_data_root, not a bare create_dir_all. Textual,
    /// like the other checks of this file; tests/data_dir_umask.rs and the
    /// data_dir_mode tests check the behaviour.
    #[test]
    fn the_umask_is_set_early_and_the_data_root_is_made_private() {
        let source = include_str!("main.rs");
        let production = source
            .split("#[cfg(test)]\nmod tests")
            .next()
            .expect("split always yields a first part");
        let at = |needle: &str| {
            production
                .find(needle)
                .unwrap_or_else(|| panic!("main.rs no longer contains `{needle}`"))
        };

        let probe = at("sandbox::dispatch_probe_mode();");
        let umask = at("quietrabbit_lib::data_dir_mode::restrict_umask();");
        let core = at("core_limit::disable_core_dumps()");
        let cef = at("if quietrabbit_lib::cloud_chat_gpu_pane::dispatch_cef_subprocess() {");
        let check = at("sqlcipher_guard::ensure_sqlcipher() {");
        let runtime = at("tokio::runtime::Runtime::new()");
        assert!(probe < umask && umask < core && core < cef && cef < check && check < runtime);

        let prepare = at("quietrabbit_lib::data_dir_mode::prepare_data_root(&dir)");
        let set_root = at("quietrabbit_lib::providers::utils::set_data_root(dir);");
        assert!(prepare < set_root);
        assert!(
            !production.contains("std::fs::create_dir_all(&dir)"),
            "the data root must not be made with a bare create_dir_all"
        );
    }

    /// items.id=598: the sidecar task hands run_sidecar_with an on_up that
    /// spawns the installed-flag reconciliation, so it runs after every start
    /// and restart. Textual; ollama_sidecar's on_up test and
    /// local_model_reconcile's tests check the behaviour.
    #[test]
    fn every_sidecar_start_reconciles_the_installed_flags() {
        let source = include_str!("main.rs");
        let production = source
            .split("#[cfg(test)]\nmod tests")
            .next()
            .expect("split always yields a first part");
        let at = |needle: &str| {
            production
                .find(needle)
                .unwrap_or_else(|| panic!("main.rs no longer contains `{needle}`"))
        };
        let on_up = at("let on_up = move || {");
        let spawn = at("\"local_model_reconcile\",");
        let reconcile = at("local_model_reconcile::reconcile_with_sidecar(");
        let run = at("quietrabbit_lib::ollama_sidecar::run_sidecar_with(");
        let passed = at("&on_up,");
        assert!(on_up < spawn && spawn < reconcile && reconcile < run && run < passed);
        assert!(
            !production.contains("ollama_sidecar::run_sidecar(\n"),
            "the sidecar task must use run_sidecar_with"
        );
    }

    /// Efficiency review item 5: a lock, a logout or a change of account
    /// unloads the local models through a key-leave observer that hands the
    /// requests to a task. Textual; ollama_client's
    /// unload_loaded_models tests check what is sent.
    #[test]
    fn a_key_leaving_unloads_the_local_models() {
        let source = include_str!("main.rs");
        let production = source
            .split("#[cfg(test)]\nmod tests")
            .next()
            .expect("split always yields a first part");
        let hook = production
            .find(".on_key_leave(move |left| {\n                        let handle = unload_handle")
            .expect("main.rs no longer registers the unload observer");
        let rest = &production[hook..];
        let spawn = rest
            .find("tauri::async_runtime::spawn(async move {")
            .expect("the unload must run on a task");
        let unload = rest
            .find(".unload_when_key_left(")
            .expect("the observer no longer unloads the models");
        assert!(spawn < unload);
    }

    /// Efficiency review item 6: the exit handler truncates shared.db's WAL
    /// after the sidecar stop and before the _exit that closes nothing.
    /// Textual; providers::utils tests check what the truncate does.
    #[test]
    fn the_exit_handler_truncates_the_shared_db_wal_before_exiting() {
        let source = include_str!("main.rs");
        let production = source
            .split("#[cfg(test)]\nmod tests")
            .next()
            .expect("split always yields a first part");
        let at = |needle: &str| {
            production
                .find(needle)
                .unwrap_or_else(|| panic!("main.rs no longer contains `{needle}`"))
        };
        let stop = at("stopping Ollama sidecar synchronously");
        let truncate = at("providers::utils::truncate_shared_db_wal(&pool)");
        let exit = at("libc::_exit(0);");
        assert!(stop < truncate && truncate < exit);
    }

    /// items.id=1001: the SQLCipher check runs once the CEF helper processes
    /// have returned, and before the runtime, so before any database is
    /// opened; a failure exits nonzero with one line and no dialog. A textual
    /// check of this file: it catches a move or a removal, not behaviour.
    #[test]
    fn the_sqlcipher_check_precedes_the_runtime_and_every_database() {
        let source = include_str!("main.rs");
        let production = source
            .split("#[cfg(test)]\nmod tests")
            .next()
            .expect("split always yields a first part");
        let at = |needle: &str| {
            production
                .find(needle)
                .unwrap_or_else(|| panic!("main.rs no longer contains `{needle}`"))
        };

        let cef = at("if quietrabbit_lib::cloud_chat_gpu_pane::dispatch_cef_subprocess() {");
        let check = at("sqlcipher_guard::ensure_sqlcipher() {");
        let runtime = at("tokio::runtime::Runtime::new()");
        let first_database = at("quietrabbit_lib::persistence::migrations::migrate_shared_db(),");
        assert!(cef < check && check < runtime && runtime < first_database);
        assert!(
            !production[..check].contains("connect_with("),
            "nothing may open a database before the check"
        );
        let on_failure = &production[check..runtime];
        assert!(on_failure.contains("std::process::exit(1);"));
        assert_eq!(on_failure.matches("println!(").count(), 1, "one plain line");
        assert!(
            !on_failure.contains("dialog"),
            "no dialog (decisions.id=983)"
        );
    }

    /// items.id=1020: the time limit is armed and the window leaves the screen
    /// before the first cleanup step of the exit handler. A textual check of this file: it catches a
    /// move or a removal, not behaviour (scripts/rig/close-check.sh does).
    #[test]
    fn the_exit_handler_takes_the_window_off_screen_first() {
        let source = include_str!("main.rs");
        let production = source
            .split("#[cfg(test)]\nmod tests")
            .next()
            .expect("split always yields a first part");
        let at = |needle: &str| {
            production
                .find(needle)
                .unwrap_or_else(|| panic!("main.rs no longer contains `{needle}`"))
        };

        let handler = at("if let tauri::RunEvent::Exit = event {");
        let limit = at("quietrabbit_lib::exit_deadline::arm();");
        let off_screen = at("take_main_window_off_screen(app_handle);");
        let first_cleanup = at("quietrabbit_lib::privacy_model::runtime::cancel();");
        assert!(handler < limit && limit < off_screen && off_screen < first_cleanup);
        assert!(production.contains("display.flush();"));
    }

    /// items.id=992: the exit waits, between asking the panes to close and
    /// shutting CEF down. A textual check of this file.
    #[test]
    fn the_exit_handler_waits_for_browsers_before_cef_shutdown() {
        let source = include_str!("main.rs");
        let production = source
            .split("#[cfg(test)]\nmod tests")
            .next()
            .expect("split always yields a first part");
        let handler = production
            .split("if let tauri::RunEvent::Exit = event {")
            .nth(1)
            .expect("the exit handler");
        let at = |needle: &str| {
            handler
                .find(needle)
                .unwrap_or_else(|| panic!("main.rs no longer contains `{needle}`"))
        };
        let close = at("pane_host::close_all_panes();");
        let wait = at("wait_for_browsers_to_close();");
        let shutdown = at("cef::shutdown();");
        assert!(close < wait && wait < shutdown);
        assert!(production.contains("from_secs(2);"));
    }

    /// items.id=1080: the process start is recorded in main(), before Tauri
    /// exists and so before any command can write a run.
    #[test]
    fn the_process_start_is_recorded_before_the_app_is_built() {
        let main = include_str!("main.rs");
        let main = &main[..main.find("#[cfg(test)]").expect("test module")];
        let record = main
            .find("quietrabbit_lib::providers::utils::record_process_start();")
            .expect("main() must record the process start");
        let builder = main
            .find("tauri::Builder::default()")
            .expect("the Tauri builder");
        assert!(record < builder);
    }

    /// items.id=667: the single-instance plugin must be registered after both
    /// re-invocation dispatches (the document parse child and CEF's helper
    /// processes are this same binary and must never be mistaken for a second
    /// instance), first among the plugins, and release-only. A textual check
    /// of this file: it catches a reordering or a lost cfg gate, not behaviour.
    #[test]
    fn single_instance_plugin_is_registered_after_both_dispatches_release_only() {
        let source = include_str!("main.rs");
        let production = source
            .split("#[cfg(test)]\nmod tests")
            .next()
            .expect("split always yields a first part");
        let at = |needle: &str| {
            production
                .find(needle)
                .unwrap_or_else(|| panic!("main.rs no longer contains `{needle}`"))
        };

        let parse = at("quietrabbit_lib::doc_parse::dispatch_parse_mode();");
        let cef = at("if quietrabbit_lib::cloud_chat_gpu_pane::dispatch_cef_subprocess() {");
        let plugin = at("tauri_plugin_single_instance::init(");
        // The release-only gate must be attached to the statement that
        // registers the plugin: the nearest gate above it, with no statement
        // end in between (independent of how rustfmt wraps the line).
        let registration = production[..plugin]
            .rfind("#[cfg(not(debug_assertions))]")
            .expect("the single-instance registration must carry the release-only gate");
        let gated = &production[registration..plugin];
        assert!(
            gated.contains("let tauri_builder") && !gated.contains(';'),
            "the release-only gate must sit directly on the plugin registration"
        );

        assert!(
            parse < cef,
            "parse-child dispatch must precede CEF dispatch"
        );
        assert!(
            cef < registration,
            "CEF helper dispatch must precede the single-instance plugin"
        );
        assert!(
            registration < plugin,
            "the plugin call must sit inside the gated registration"
        );
        assert_eq!(
            production
                .matches("tauri_plugin_single_instance::init(")
                .count(),
            1,
            "the plugin must be registered exactly once"
        );
        assert_eq!(
            production[..registration].matches(".plugin(").count(),
            0,
            "no other plugin may be registered before the single-instance guard"
        );
        assert!(
            production.contains("#[cfg(not(debug_assertions))]\nfn raise_main_window("),
            "raise_main_window must carry the same release-only gate"
        );
    }
}
