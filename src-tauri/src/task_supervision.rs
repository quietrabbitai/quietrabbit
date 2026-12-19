// src-tauri/src/task_supervision.rs
// Panic-safe supervision for long-running background tasks (items.id=476).
//
// tauri::async_runtime::spawn / tokio::spawn already isolate a panicking
// task from the rest of the runtime -- but every background task in this
// codebase was fire-and-forget: nobody ever awaited the returned
// JoinHandle, so a panic (e.g. inside the persona/group sync sweep or
// idle-timeout loop in main.rs) produced no log entry and no restart --
// the task just silently stopped existing. spawn_supervised nests the real
// work in its own inner tokio task and awaits *that* JoinHandle from an
// outer supervisor task, so a panic is always logged loudly via
// log::error!, and -- when `restart` is true -- the task is spawned again
// rather than left dead, after a wait that grows while it keeps panicking
// (PROC-8).

use std::future::Future;
use std::time::{Duration, Instant};

/// Runs `make_fut()` under a nested tokio task, logging loudly if it
/// panics. `name` identifies the task in the log line. If `restart` is
/// true, a panicked task is respawned by calling `make_fut()` again --
/// appropriate for the infinite-loop sweep tasks; one-shot background
/// tasks should pass `restart: false` since there is nothing meaningful to
/// restart into. A normal (non-panicking) return always stops the
/// supervisor.
pub fn spawn_supervised<F, Fut>(name: &'static str, restart: bool, make_fut: F)
where
    F: FnMut() -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    tauri::async_runtime::spawn(supervise(name, restart, make_fut));
}

/// items.id=651: how a supervised run task ended. Each arm is also what was
/// logged, so a test can check the logging without a log capture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RunEnd {
    /// The run returned Ok: nothing is logged.
    Finished,
    /// The run returned an error, logged at warn (it used to be discarded).
    Failed(String),
    /// The run panicked: logged at error, and `on_panic` ran.
    Panicked(String),
    /// The task was cancelled (the runtime shutting down): logged at error.
    Cancelled,
}

/// items.id=651: a detached Focus run or chat reply. `run` goes in its own
/// task, which this supervisor awaits: an error the run returns is logged,
/// and a panic is logged and then `on_panic` runs (in a task of its own, so
/// a panic there is logged too and stops nothing else). The run is never
/// restarted: a run that panicked is finished as failed by `on_panic`.
pub fn spawn_supervised_run<Fut, E, P, PFut>(name: &'static str, run: Fut, on_panic: P)
where
    Fut: Future<Output = Result<(), E>> + Send + 'static,
    E: std::fmt::Display + Send + 'static,
    P: FnOnce() -> PFut + Send + 'static,
    PFut: Future<Output = ()> + Send + 'static,
{
    tauri::async_runtime::spawn(supervise_run(name, run, on_panic));
}

/// The body of [`spawn_supervised_run`], separate so tests can await it.
pub(crate) async fn supervise_run<Fut, E, P, PFut>(
    name: &'static str,
    run: Fut,
    on_panic: P,
) -> RunEnd
where
    Fut: Future<Output = Result<(), E>> + Send + 'static,
    E: std::fmt::Display + Send + 'static,
    P: FnOnce() -> PFut + Send + 'static,
    PFut: Future<Output = ()> + Send + 'static,
{
    match tokio::spawn(run).await {
        Ok(Ok(())) => RunEnd::Finished,
        Ok(Err(e)) => {
            log::warn!("task_supervision: run task '{name}' ended with an error: {e}");
            RunEnd::Failed(e.to_string())
        }
        Err(join_err) if join_err.is_panic() => {
            let what = join_err.to_string();
            log::error!(
                "task_supervision: run task '{name}' panicked: {what}; finishing it as failed"
            );
            if let Err(cleanup_err) = tokio::spawn(on_panic()).await {
                log::error!(
                    "task_supervision: the panic cleanup of run task '{name}' did not finish: \
                     {cleanup_err}"
                );
            }
            RunEnd::Panicked(what)
        }
        Err(join_err) => {
            log::error!("task_supervision: run task '{name}' was cancelled: {join_err}");
            RunEnd::Cancelled
        }
    }
}

/// Wait before the first restart of a panicked task (PROC-8).
const FIRST_RESTART_WAIT: Duration = Duration::from_secs(1);
/// The wait doubles after each panic in a row, up to this.
const MAX_RESTART_WAIT: Duration = Duration::from_secs(60);
/// A task that ran at least this long before panicking counts as having been
/// healthy: its next restart waits only [`FIRST_RESTART_WAIT`] again.
const HEALTHY_RUN: Duration = Duration::from_secs(300);

/// The supervisor loop itself, separate so tests can run it. A panicked task
/// is restarted after a wait that doubles while it keeps panicking, so a task
/// that panics on every start (a missing managed state, say) does not spin
/// the CPU and flood the log (PROC-8).
pub(crate) async fn supervise<F, Fut>(name: &'static str, restart: bool, mut make_fut: F)
where
    F: FnMut() -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let mut wait = FIRST_RESTART_WAIT;
    loop {
        let started = Instant::now();
        match tokio::spawn(make_fut()).await {
            Ok(()) => break,
            Err(join_err) if join_err.is_panic() => {
                if !restart {
                    log::error!("task_supervision: background task '{name}' panicked: {join_err}");
                    break;
                }
                if started.elapsed() >= HEALTHY_RUN {
                    wait = FIRST_RESTART_WAIT;
                }
                log::error!(
                    "task_supervision: background task '{name}' panicked: {join_err}; \
                     restarting in {}s",
                    wait.as_secs()
                );
                tokio::time::sleep(wait).await;
                wait = (wait * 2).min(MAX_RESTART_WAIT);
            }
            Err(join_err) => {
                // Cancelled (e.g. runtime shutting down) -- nothing to
                // restart into.
                log::error!("task_supervision: background task '{name}' was cancelled: {join_err}");
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    /// PROC-8: a task that panics at once on every start (a missing managed
    /// state, for example) must not be restarted in a tight loop.
    #[tokio::test]
    async fn a_task_that_always_panics_is_restarted_with_backoff() {
        let runs = Arc::new(AtomicUsize::new(0));
        let counted = runs.clone();
        let sup = tokio::spawn(supervise("always_panics", true, move || {
            let counted = counted.clone();
            async move {
                counted.fetch_add(1, Ordering::SeqCst);
                panic!("test: always panics");
            }
        }));
        tokio::time::sleep(Duration::from_millis(500)).await;
        sup.abort();
        let n = runs.load(Ordering::SeqCst);
        // With a first wait of a second there is at most one restart in half
        // a second; the bound is loose so a slow machine cannot fail it.
        assert!(n <= 3, "restarted {n} times in half a second");
    }

    #[tokio::test]
    async fn a_task_that_returns_is_not_restarted() {
        let runs = Arc::new(AtomicUsize::new(0));
        let counted = runs.clone();
        supervise("returns", true, move || {
            let counted = counted.clone();
            async move {
                counted.fetch_add(1, Ordering::SeqCst);
            }
        })
        .await;
        assert_eq!(runs.load(Ordering::SeqCst), 1);
    }

    // -- items.id=651: supervise_run -------------------------------------------

    fn panicking_run() -> Result<(), String> {
        panic!("test: the run panicked")
    }

    #[tokio::test]
    async fn a_run_that_panics_is_logged_and_its_cleanup_runs_once() {
        let cleanups = Arc::new(AtomicUsize::new(0));
        let counted = cleanups.clone();
        let end = supervise_run("panics", async { panicking_run() }, move || async move {
            counted.fetch_add(1, Ordering::SeqCst);
        })
        .await;
        match end {
            RunEnd::Panicked(what) => assert!(what.contains("the run panicked"), "{what}"),
            other => panic!("expected Panicked, got {other:?}"),
        }
        assert_eq!(cleanups.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_run_that_returns_is_silent_and_runs_no_cleanup() {
        let cleanups = Arc::new(AtomicUsize::new(0));
        let counted = cleanups.clone();
        let end = supervise_run(
            "returns",
            async { Ok::<(), String>(()) },
            move || async move {
                counted.fetch_add(1, Ordering::SeqCst);
            },
        )
        .await;
        assert_eq!(end, RunEnd::Finished);
        assert_eq!(cleanups.load(Ordering::SeqCst), 0);
    }

    /// The error a run returns used to be discarded (`let _result = ...`).
    #[tokio::test]
    async fn a_run_error_is_logged_not_discarded_and_runs_no_cleanup() {
        let cleanups = Arc::new(AtomicUsize::new(0));
        let counted = cleanups.clone();
        let end = supervise_run(
            "errors",
            async { Err::<(), String>("the run's error".to_owned()) },
            move || async move {
                counted.fetch_add(1, Ordering::SeqCst);
            },
        )
        .await;
        assert_eq!(end, RunEnd::Failed("the run's error".to_owned()));
        assert_eq!(cleanups.load(Ordering::SeqCst), 0);
    }

    /// A cleanup that panics too is logged and does not take the supervisor
    /// down with it.
    #[tokio::test]
    async fn a_cleanup_that_panics_does_not_stop_the_supervisor() {
        let end = supervise_run("both_panic", async { panicking_run() }, || async {
            panic!("test: the cleanup panicked")
        })
        .await;
        assert!(matches!(end, RunEnd::Panicked(_)), "{end:?}");
    }

    /// PROC-8: when the shared.db pool cannot be created, startup stops
    /// visibly instead of leaving the sweeps to panic on the missing pool.
    #[test]
    fn a_shared_db_pool_failure_aborts_startup() {
        let main = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/main.rs"),
        )
        .unwrap();
        let at = main
            .find("match pool_result {")
            .expect("main.rs builds the shared.db pool");
        let rest = &main[at..];
        // The pool match's own Err arm: the first `Err(` at the indentation
        // of its `Ok(pool) =>` arm.
        let ok_at = rest.find("Ok(pool) =>").expect("the pool's Ok arm");
        let line_start = rest[..ok_at].rfind('\n').map_or(0, |i| i + 1);
        let indent = &rest[line_start..ok_at];
        let err_at = rest[ok_at..]
            .find(&format!("\n{indent}Err("))
            .map(|i| ok_at + i + 1)
            .expect("the pool's Err arm");
        let err_arm = &rest[err_at..];
        let end = err_arm[1..]
            .find(&format!("\n{indent}}}"))
            .map_or(err_arm.len(), |i| i + 1);
        let end = end.min(
            err_arm[1..]
                .find(&format!(
                    "\n{}}}",
                    &indent[..indent.len().saturating_sub(4)]
                ))
                .map_or(err_arm.len(), |i| i + 1),
        );
        let err_arm = &err_arm[..end];
        assert!(
            err_arm.contains("abort_startup("),
            "the shared.db pool Err arm must abort startup:\n{err_arm}"
        );
    }
}
