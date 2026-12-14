// src-tauri/src/exit_deadline.rs
//
// items.id=1020: a hard time limit on the exit cleanup. The window is off the
// screen when the cleanup starts, so a cleanup that hangs would leave a process
// nobody can see or close. A thread armed at the start of the exit handler
// waits EXIT_LIMIT; a clean exit ends the process long before that.
//
// When the limit passes, the forced path does the four cleanup steps that
// matter after the process is gone, then `_exit(1)` (not the std exit: its
// atexit chain segfaults once CEF is initialised, items.id=315):
//   1. stop the Ollama sidecar's process group, runner included (PROC-4).
//      The parent-death signal reaches `serve` only; a runner it does not
//      stop would hold the model in memory until the next start, which may
//      never come. The next start's reclaim stays as the backstop;
//   2. stop WebKit's helpers (items.id=1012; before the detach);
//   3. remove this run's CEF profile;
//   4. detach the AppImage mount. Nothing that reads its files runs after it.
//
// None of the four needs the main thread (they read /proc, signal, delete
// files and start fusermount; RUN_DIR is a OnceLock, the sidecar group an
// atomic). One thing could still block them: a main thread stuck while
// holding the stderr lock, at the first log line. So they run on a thread of
// their own, and the process exits after FORCED_CLEANUP_WAIT whether or not
// they returned.
//
// Not covered: abort_startup's dialog (no exit handler runs), and a hang that
// stops every thread of the process.

use std::io;
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

/// How long the exit cleanup gets before the forced path starts.
pub const EXIT_LIMIT: Duration = Duration::from_secs(15);

/// How long the forced path's cleanup gets. Above its own bounded waits: the
/// sidecar group (1.5 s and 0.3 s), the WebKit helpers (3 s and 1 s) and the
/// AppImage detach (1 s).
pub const FORCED_CLEANUP_WAIT: Duration = Duration::from_secs(8);

/// Starts the limit. Called once, at the start of the exit handler.
pub fn arm() {
    let armed = spawn_deadline(EXIT_LIMIT, FORCED_CLEANUP_WAIT, forced_cleanup, || {
        // SAFETY: _exit only terminates the process; nothing here depends on
        // destructors or atexit handlers running.
        unsafe { libc::_exit(1) }
    });
    if let Err(e) = armed {
        log::error!("exit_deadline: could not start the exit time limit: {e}");
    }
}

fn forced_cleanup() {
    log::error!(
        "exit_deadline: the exit cleanup did not finish within {} s, forcing the exit",
        EXIT_LIMIT.as_secs()
    );
    crate::ollama_ownership::stop_live_group_before_exit();
    crate::webkit_children::reap_before_exit();
    #[cfg(target_os = "linux")]
    crate::cloud_chat_gpu_pane::profile_dir::remove_run_dir();
    crate::appimage_mount::detach_before_exit();
}

/// Waits `limit`, runs `cleanup` for at most `cleanup_wait`, then `exit`.
fn spawn_deadline(
    limit: Duration,
    cleanup_wait: Duration,
    cleanup: impl FnOnce() + Send + 'static,
    exit: impl FnOnce() + Send + 'static,
) -> io::Result<JoinHandle<()>> {
    thread::Builder::new()
        .name("exit-deadline".into())
        .spawn(move || {
            thread::sleep(limit);
            let (done, finished) = mpsc::channel();
            let started = thread::Builder::new()
                .name("exit-forced-cleanup".into())
                .spawn(move || {
                    cleanup();
                    let _ = done.send(());
                });
            if started.is_ok() {
                // A panic in the cleanup drops the sender: no wait then.
                let _ = finished.recv_timeout(cleanup_wait);
            }
            exit();
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::{channel, RecvTimeoutError};
    use std::time::Instant;

    const WAIT: Duration = Duration::from_secs(20);

    #[test]
    fn nothing_happens_before_the_limit_then_cleanup_then_exit() {
        let (tx, rx) = channel();
        let exit_tx = tx.clone();
        let started = Instant::now();
        spawn_deadline(
            Duration::from_millis(200),
            WAIT,
            move || tx.send("cleanup").unwrap(),
            move || exit_tx.send("exit").unwrap(),
        )
        .unwrap();
        assert_eq!(rx.recv_timeout(WAIT), Ok("cleanup"));
        assert!(started.elapsed() >= Duration::from_millis(200));
        assert_eq!(rx.recv_timeout(WAIT), Ok("exit"));
    }

    #[test]
    fn a_hung_cleanup_does_not_stop_the_exit() {
        let (hold, held) = channel::<()>();
        let (tx, rx) = channel();
        spawn_deadline(
            Duration::ZERO,
            Duration::from_millis(200),
            move || {
                let _ = held.recv();
            },
            move || tx.send(()).unwrap(),
        )
        .unwrap();
        assert_eq!(rx.recv_timeout(WAIT), Ok(()));
        drop(hold);
    }

    #[test]
    fn a_panicking_cleanup_exits_without_waiting() {
        let (tx, rx) = channel();
        spawn_deadline(
            Duration::ZERO,
            Duration::from_secs(3600),
            || panic!("expected by this test"),
            move || tx.send(()).unwrap(),
        )
        .unwrap();
        assert_ne!(rx.recv_timeout(WAIT), Err(RecvTimeoutError::Timeout));
    }

    /// The forced path's order, and that it ends in `_exit(1)`. A textual check
    /// of this file; scripts/rig/close-check.sh --hang checks the behaviour.
    #[test]
    fn the_forced_path_stops_sidecar_then_helpers_then_profile_then_detach_then_underscore_exit() {
        let source = include_str!("exit_deadline.rs");
        let production = source
            .split("#[cfg(test)]\nmod tests")
            .next()
            .expect("split always yields a first part");
        let body = &production[production.find("fn forced_cleanup() {").unwrap()..];
        let body = &body[..body.find("\n}\n").unwrap()];
        let at = |needle: &str| {
            body.find(needle)
                .unwrap_or_else(|| panic!("forced_cleanup lost `{needle}`"))
        };
        let sidecar = at("ollama_ownership::stop_live_group_before_exit();");
        let reap = at("webkit_children::reap_before_exit();");
        let profile = at("profile_dir::remove_run_dir();");
        let detach = at("appimage_mount::detach_before_exit();");
        assert!(sidecar < reap && reap < profile && profile < detach);
        assert!(production.contains("unsafe { libc::_exit(1) }"));
        assert!(!production.contains("process::exit("));
        assert_eq!(EXIT_LIMIT, Duration::from_secs(15));
    }

    /// PROC-4: when the exit cleanup hangs, the forced path also stops the
    /// sidecar's process group, the runner included, rather than leaving a
    /// loaded model behind until the next start. The group is published the
    /// way `try_start` publishes it, through `record_spawn`.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn the_forced_path_stops_the_sidecar_group_and_its_runner() {
        use crate::test_support::procs::{is_effectively_dead, named_copy, spawn_sleep_stub};
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let _root = crate::test_support::DataRoot::isolated();
        let dir = tempfile::tempdir().unwrap();
        let serve = named_copy(dir.path(), "/bin/sleep", "qr-ollama");
        let runner = named_copy(dir.path(), "/bin/sleep", "llama-server");
        let leader = crate::ollama_spawn_thread::spawn_with_pdeathsig(
            serve.as_os_str(),
            vec!["30".into()],
            vec![],
        )
        .await
        .expect("spawn should succeed");
        let _kill = crate::test_support::KillGroupOnDrop(leader.group);
        let runner = spawn_sleep_stub(&runner, leader.group, &[]);
        crate::ollama_ownership::record_spawn(leader.pid, &leader.group);

        tokio::task::spawn_blocking(forced_cleanup).await.unwrap();

        assert!(
            is_effectively_dead(leader.pid),
            "the sidecar outlived the forced exit"
        );
        assert!(
            is_effectively_dead(runner.id()),
            "the runner, holding the model, outlived the forced exit"
        );
    }

    /// Handoff 5 task 22, R28-2 (PASSES while the flaw exists): the forced exit
    /// path never truncates shared.db's WAL, so a slow exit leaves rows deleted
    /// this session readable in shared.db-wal.
    #[test]
    fn review_r28_2_the_forced_path_does_not_truncate_the_shared_db_wal() {
        let source = include_str!("exit_deadline.rs");
        let production = source
            .split("#[cfg(test)]\nmod tests")
            .next()
            .expect("split always yields a first part");
        let body = &production[production.find("fn forced_cleanup() {").unwrap()..];
        let body = &body[..body.find("\n}\n").unwrap()];
        assert!(!body.contains("truncate_shared_db_wal"));
        assert!(!body.contains("wal_checkpoint"));
    }
}
