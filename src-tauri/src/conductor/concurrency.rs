// src-tauri/src/conductor/concurrency.rs
// ConductorScheduler — resource arbitration for concurrent focus runs.
//
// Enforces two independent ceilings (Architecture Section 6.10):
//   MAX_CONCURRENT_INFERENCE=1  — only one Ollama call at a time (GPU serialization)
//   MAX_CONCURRENT_RUNS         — total simultaneous focus runs (default 3, env-tunable)
//
// Interactive focuses request cooperative yield from background focuses at step boundaries.
// Preemption is cooperative — background runs check should_yield() BEFORE acquiring
// the inference slot for their next step. Active inference calls cannot be interrupted.
// This is intentional Layer 3 architecture (Section 6.10), not a limitation — Layer 4
// is the planned home for a strict priority queue.
//
// Layer 3: scheduling infrastructure only. Lifecycle wires should_yield() checks
// at step boundaries in the same pass as executor wiring.
// Layer 4: replace raw semaphore priority logic with a proper priority queue.
//
// Port of conductor/concurrency.py — Python threading primitives replaced:
//   threading.Semaphore → tokio::sync::Semaphore (async acquire)
//   threading.Lock      → std::sync::Mutex        (synchronous lock)
//
// Mutex choice — std::sync::Mutex (not tokio::sync::Mutex):
//   The invariant that makes this correct: NO Mutex guard is ever held across
//   an .await point. All critical sections are CPU-local (map lookups, counter
//   increments) — no I/O, no blocking operations, no async work inside any lock.
//   std::sync::Mutex is the direct analogue of Python's threading.Lock() and is
//   correct for non-IO coordination metadata.
//   Intentionally non-scalable: bounded by design assumption of low contention
//   (MAX_CONCURRENT_RUNS ≤ ~3–8). Revisit if that ceiling grows significantly.
//
// Resource management (permit.forget + add_permits):
//   Preserved from Python oracle's explicit acquire/release method contract.
//   Python lifecycle calls semaphore.release() in finally blocks. Rust has no
//   finally: a step that panics or whose future is dropped between acquire and
//   release never reaches its release call, and the one inference permit was
//   forgotten, so every later step waited out its timeout ("busy") until the app
//   restarted. items.id=624: the inference slot is therefore taken through
//   inference_slot(), whose InferenceSlotGuard releases it on Drop (also while a
//   panic unwinds). acquire_inference_slot/release_inference_slot stay as the
//   guard's building blocks. items.id=651 (COND2-4, run-slot half): the run slot
//   is taken the same way, through run_slot(), whose RunSlotGuard releases it on
//   Drop, so no exit path, dropped future or panic can leak it. Nothing in the app
//   takes a run slot yet; a source test pins that no code outside this file calls
//   acquire_run_slot or release_run_slot, so the first caller takes the guard.
//
// interactive_wait_count:
//   Informational only (Layer 4 signal). Intentionally non-deterministic —
//   can drift under Tokio task cancellation, same as Python oracle.
//   Excluded from golden-vector parity validation. Not used for runtime decisions.
//
// preempt_requested_for:
//   Eventual-consistency coordination flag — intentionally allowed to be stale.
//   Cleared opportunistically on release, not transactionally. Designed behavior;
//   do not "fix" perceived race conditions here without Layer 4 redesign.
//
// Env config: all timeouts and capacity read once at new() — not reloadable
//   at runtime. Environment changes after startup are not observed.

use std::collections::HashMap;
use std::env;
use std::sync::Mutex;
use std::time::Duration;

use tokio::sync::Semaphore;
use tokio::time::timeout;

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

/// Hard limit — GPU cannot safely parallelize inference calls.
pub const MAX_CONCURRENT_INFERENCE: usize = 1;

fn read_max_concurrent_runs() -> usize {
    max_concurrent_runs_from(env::var("QR_MAX_CONCURRENT_PATHS").ok().as_deref())
}

fn read_run_slot_timeout() -> Duration {
    slot_timeout_from(env::var("QR_PATH_SLOT_TIMEOUT").ok().as_deref(), 30.0)
}

fn read_inference_slot_timeout() -> Duration {
    slot_timeout_from(env::var("QR_INFERENCE_SLOT_TIMEOUT").ok().as_deref(), 60.0)
}

/// QR_MAX_CONCURRENT_PATHS as set, else 3. Zero is not a setting: a scheduler
/// with no run slots would make every run wait out its timeout
/// (items.id=1030 COND2-5).
fn max_concurrent_runs_from(raw: Option<&str>) -> usize {
    raw.and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|n| *n > 0)
        .unwrap_or(3)
}

/// A slot timeout in seconds as set, else `default_secs`. A negative, infinite,
/// NaN or too-large value falls back to the default; Duration::from_secs_f64
/// panicked on each (items.id=1030 COND2-5).
fn slot_timeout_from(raw: Option<&str>, default_secs: f64) -> Duration {
    raw.and_then(|v| v.trim().parse::<f64>().ok())
        .and_then(|secs| Duration::try_from_secs_f64(secs).ok())
        .unwrap_or_else(|| Duration::from_secs_f64(default_secs))
}

// ---------------------------------------------------------------------------
// PathPriority
// ---------------------------------------------------------------------------

/// Priority of a focus run — controls cooperative yield behaviour.
/// Names kept identical to Python oracle: INTERACTIVE / BACKGROUND.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathPriority {
    /// User-initiated, foreground run.
    Interactive,
    /// Scheduled or deferred run.
    Background,
}

// ---------------------------------------------------------------------------
// SchedulerState
// ---------------------------------------------------------------------------

struct SchedulerState {
    active_runs: HashMap<String, PathPriority>,
    inference_holder: Option<String>,
    /// Eventual-consistency coordination flag. Intentionally allowed to be stale.
    /// Cleared opportunistically on release, not transactionally. Designed behavior.
    preempt_requested_for: Option<String>,
    /// Layer 4 priority queue signal — informational only. Non-deterministic under
    /// task cancellation (same as Python oracle). Excluded from parity validation.
    interactive_wait_count: u32,
}

// ---------------------------------------------------------------------------
// ConductorScheduler
// ---------------------------------------------------------------------------

/// Manages two resource ceilings:
///   - inference_slot: Semaphore(1) — serializes GPU calls
///   - run_slots: Semaphore(MAX_CONCURRENT_RUNS) — caps total active runs
///
/// Interactive runs request cooperative yield from background runs.
/// Preemption is cooperative — background runs check should_yield() at step
/// boundaries. This is intentional Layer 3 architecture; strict priority
/// enforcement is deferred to Layer 4.
///
/// False returns from acquire_*() indicate resource contention.
/// Callers are responsible for mapping false to plain-language recovery options
/// (e.g. "Quiet Rabbit is busy — your run will start shortly").
///
/// INVARIANT: release_*() must only be called after the matching acquire_*()
/// returned true. Callers that acquire conditionally must track success themselves.
/// Layer 4 should move to explicit ownership tokens to enforce this structurally.
///
/// interactive_wait_count: tracks queued interactive requests for future
/// priority-queue implementation (Layer 4). Currently informational only.
pub struct ConductorScheduler {
    inference_slot: Semaphore,
    run_slots: Semaphore,
    /// Cached at new() — env config is not reloadable at runtime.
    run_slot_timeout: Duration,
    /// Cached at new() — env config is not reloadable at runtime.
    inference_slot_timeout: Duration,
    /// Guards active_runs, inference_holder, preempt_requested_for,
    /// interactive_wait_count. std::sync::Mutex: no guard is ever held across
    /// an .await point — all critical sections are CPU-local.
    state: Mutex<SchedulerState>,
}

impl ConductorScheduler {
    pub fn new() -> Self {
        Self {
            inference_slot: Semaphore::new(MAX_CONCURRENT_INFERENCE),
            run_slots: Semaphore::new(read_max_concurrent_runs()),
            run_slot_timeout: read_run_slot_timeout(),
            inference_slot_timeout: read_inference_slot_timeout(),
            state: Mutex::new(SchedulerState {
                active_runs: HashMap::new(),
                inference_holder: None,
                preempt_requested_for: None,
                interactive_wait_count: 0,
            }),
        }
    }

    // -- Run slot management -------------------------------------------------

    /// Acquire a run execution slot before starting a focus run.
    /// Returns true on success, false on timeout (resource contention).
    /// Caller maps false to plain-language recovery message.
    pub async fn acquire_run_slot(&self, run_id: &str, priority: PathPriority) -> bool {
        match timeout(self.run_slot_timeout, self.run_slots.acquire()).await {
            Ok(Ok(permit)) => {
                permit.forget();
                self.state
                    .lock()
                    .unwrap()
                    .active_runs
                    .insert(run_id.to_string(), priority);
                true
            }
            _ => false,
        }
    }

    /// Take a run execution slot for `run_id`, released when the guard drops (also
    /// while a panic unwinds or when the future holding it is dropped). None on
    /// timeout (resource contention), as acquire_run_slot's false, and None at once
    /// when `run_id` already holds a slot: one run holds one slot (task 200 F4; a
    /// second guard for the same id would overwrite its entry, the first drop would
    /// free the only entry, and the second would free nothing, leaking a slot).
    pub async fn run_slot(&self, run_id: &str, priority: PathPriority) -> Option<RunSlotGuard<'_>> {
        if self.state.lock().unwrap().active_runs.contains_key(run_id) {
            log::warn!("conductor_scheduler: run_id={run_id} already holds a run slot");
            return None;
        }
        if self.acquire_run_slot(run_id, priority).await {
            Some(RunSlotGuard {
                scheduler: self,
                run_id: run_id.to_owned(),
            })
        } else {
            None
        }
    }

    /// Release a run execution slot at cleanup.
    /// Safe to call on unregistered run_id (logs a warning — debug observability
    /// only, not part of logical contract).
    /// Must only be called after acquire_run_slot() returned true.
    pub fn release_run_slot(&self, run_id: &str) {
        let removed = self
            .state
            .lock()
            .unwrap()
            .active_runs
            .remove(run_id)
            .is_some();
        if removed {
            self.run_slots.add_permits(1);
        } else {
            log::warn!(
                "conductor_scheduler: release_run_slot called for unregistered \
                 run_id={run_id} — possible double-release or missing acquire"
            );
        }
    }

    // -- Inference slot management -------------------------------------------

    /// Acquire the inference slot before calling Ollama.
    /// Interactive runs target the current background holder for cooperative yield.
    /// Returns true on success, false on timeout (resource contention).
    /// Caller maps false to plain-language recovery message.
    pub async fn acquire_inference_slot(&self, run_id: &str, priority: PathPriority) -> bool {
        // Arrival block. Lock dropped before .await — invariant preserved.
        {
            let mut state = self.state.lock().unwrap();
            if priority == PathPriority::Interactive {
                state.interactive_wait_count = state.interactive_wait_count.saturating_add(1);
                if let Some(holder) = state.inference_holder.clone() {
                    if state.active_runs.get(&holder) == Some(&PathPriority::Background) {
                        state.preempt_requested_for = Some(holder);
                    }
                }
            }
        }

        let acquired =
            match timeout(self.inference_slot_timeout, self.inference_slot.acquire()).await {
                Ok(Ok(permit)) => {
                    permit.forget();
                    true
                }
                _ => false,
            };

        // Post-acquire update. Lock dropped before returning — invariant preserved.
        {
            let mut state = self.state.lock().unwrap();
            if acquired {
                state.inference_holder = Some(run_id.to_string());
                // Only clear preemption signal when an interactive run acquires.
                // Background runs acquiring the slot leave the signal intact so
                // that a waiting interactive run can still trigger yield on the
                // next background reacquisition.
                if priority == PathPriority::Interactive {
                    state.preempt_requested_for = None;
                    state.interactive_wait_count = state.interactive_wait_count.saturating_sub(1);
                }
            } else {
                // Timeout — undo arrival-block increment to keep count accurate.
                if priority == PathPriority::Interactive {
                    state.interactive_wait_count = state.interactive_wait_count.saturating_sub(1);
                }
            }
        }

        acquired
    }

    /// items.id=624: take the inference slot as a guard that releases it when
    /// dropped. None on timeout (resource contention), as acquire_inference_slot
    /// returns false. The guard is the one way production code holds the slot:
    /// a panic, an early return or a dropped future gives it back.
    pub async fn inference_slot(
        &self,
        run_id: &str,
        priority: PathPriority,
    ) -> Option<InferenceSlotGuard<'_>> {
        if self.acquire_inference_slot(run_id, priority).await {
            Some(InferenceSlotGuard {
                scheduler: self,
                run_id: run_id.to_owned(),
            })
        } else {
            None
        }
    }

    /// Release the inference slot after an Ollama call completes.
    /// Production code does not call this directly: InferenceSlotGuard's Drop
    /// does (items.id=624).
    /// Non-holders are silently ignored — semaphore is not released.
    /// Clears stale preemption target if this holder was being targeted,
    /// preventing spurious yield signals on future background acquisitions.
    pub fn release_inference_slot(&self, run_id: &str) {
        let should_release = {
            // A guard may drop while a panic unwinds: never panic again on a
            // poisoned lock (no critical section here can poison it, but a
            // second panic during unwinding would abort the process).
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.inference_holder.as_deref() == Some(run_id) {
                state.inference_holder = None;
                if state.preempt_requested_for.as_deref() == Some(run_id) {
                    state.preempt_requested_for = None;
                }
                true
            } else {
                false
            }
        };
        if should_release {
            self.inference_slot.add_permits(1);
        }
    }

    // -- Cooperative yield check (called at step boundaries) -----------------

    /// Returns true if this background run should yield before reacquiring
    /// the inference slot for its next step.
    /// Called by background runs at each step boundary, BEFORE acquire_inference_slot().
    /// Interactive runs should never call this.
    ///
    /// Synchronous. std::sync::Mutex lock — no .await. Lock held only for
    /// two map lookups; released before returning.
    pub fn should_yield(&self, run_id: &str) -> bool {
        let state = self.state.lock().unwrap();
        if state.active_runs.get(run_id) != Some(&PathPriority::Background) {
            return false;
        }
        state.preempt_requested_for.as_deref() == Some(run_id)
    }

    // -- Diagnostics ---------------------------------------------------------

    /// Current number of active focus runs.
    ///
    /// Diagnostic only. Nothing in the real app registers a run here, so a key
    /// rotation does NOT use this count (it did until items.id=778 and so
    /// never saw a running reply); it drains `auth::writer_gate` instead.
    pub fn active_run_count(&self) -> usize {
        self.state.lock().unwrap().active_runs.len()
    }

    /// run_id currently holding the inference slot, or None.
    pub fn inference_slot_holder(&self) -> Option<String> {
        self.state.lock().unwrap().inference_holder.clone()
    }
}

/// items.id=624: the inference slot, held by one run. Dropping it releases the
/// slot (release_inference_slot), so a step that panics, returns early or whose
/// future is dropped while it holds the slot cannot keep the only permit.
#[must_use = "the inference slot is released as soon as this guard is dropped"]
pub struct InferenceSlotGuard<'a> {
    scheduler: &'a ConductorScheduler,
    run_id: String,
}

impl Drop for InferenceSlotGuard<'_> {
    fn drop(&mut self) {
        self.scheduler.release_inference_slot(&self.run_id);
    }
}

/// A held run slot (items.id=651). Releases it on Drop.
#[must_use = "dropping the guard releases the run slot at once"]
pub struct RunSlotGuard<'a> {
    scheduler: &'a ConductorScheduler,
    run_id: String,
}

impl Drop for RunSlotGuard<'_> {
    fn drop(&mut self) {
        self.scheduler.release_run_slot(&self.run_id);
    }
}

impl Default for ConductorScheduler {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod run_slot_guard_tests {
    use super::*;
    use std::sync::Arc;

    /// A scheduler with one run slot and a short wait, so a held slot shows.
    fn one_slot() -> ConductorScheduler {
        let mut s = ConductorScheduler::new();
        s.run_slots = tokio::sync::Semaphore::new(1);
        s.run_slot_timeout = Duration::from_millis(150);
        s
    }

    async fn run_slot_is_free(s: &ConductorScheduler) -> bool {
        match s.run_slot("probe", PathPriority::Interactive).await {
            Some(guard) => {
                drop(guard);
                true
            }
            None => false,
        }
    }

    #[tokio::test]
    async fn a_held_run_slot_blocks_and_dropping_the_guard_frees_it() {
        let s = one_slot();
        let guard = s
            .run_slot("r1", PathPriority::Background)
            .await
            .expect("free");
        assert!(!run_slot_is_free(&s).await, "the one slot is held");
        assert!(s.state.lock().unwrap().active_runs.contains_key("r1"));
        drop(guard);
        assert!(run_slot_is_free(&s).await);
        assert!(s.state.lock().unwrap().active_runs.is_empty());
    }

    #[tokio::test]
    async fn a_panic_while_holding_the_run_slot_frees_it() {
        let s = Arc::new(one_slot());
        let inner = Arc::clone(&s);
        let task = tokio::spawn(async move {
            let _guard = inner.run_slot("r-panics", PathPriority::Background).await;
            panic!("the run panicked while it held its slot");
        });
        assert!(task.await.unwrap_err().is_panic());
        assert!(
            run_slot_is_free(&s).await,
            "the unwinding guard released it"
        );
    }

    #[tokio::test]
    async fn a_dropped_future_frees_the_run_slot() {
        let s = Arc::new(one_slot());
        let inner = Arc::clone(&s);
        let task = tokio::spawn(async move {
            let _guard = inner.run_slot("r-aborted", PathPriority::Background).await;
            std::future::pending::<()>().await;
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!run_slot_is_free(&s).await);
        task.abort();
        let _ = task.await;
        assert!(
            run_slot_is_free(&s).await,
            "aborting the task dropped the guard"
        );
    }

    /// Task 200 F4: one run holds one slot. A second guard for the same run id is
    /// refused, so dropping both cannot leak a slot.
    #[tokio::test]
    async fn one_run_id_holds_one_run_slot() {
        let mut s = ConductorScheduler::new();
        s.run_slots = tokio::sync::Semaphore::new(2);
        s.run_slot_timeout = Duration::from_millis(150);
        let first = s
            .run_slot("same", PathPriority::Background)
            .await
            .expect("free");
        let second = s.run_slot("same", PathPriority::Background).await;
        assert!(
            second.is_none(),
            "a run id that holds a slot gets no second one"
        );
        drop(second);
        drop(first);
        // Both slots are free again.
        let a = s.run_slot("a", PathPriority::Background).await;
        let b = s.run_slot("b", PathPriority::Background).await;
        assert!(a.is_some() && b.is_some(), "no slot leaked");
    }

    /// Only the guard calls the bare pair, so the first caller in the app cannot
    /// forget the release.
    #[test]
    fn no_code_outside_this_file_takes_or_releases_a_run_slot_by_hand() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut stack = vec![root];
        let mut found = Vec::new();
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    stack.push(path);
                    continue;
                }
                if path.extension().is_none_or(|e| e != "rs")
                    || path.file_name().unwrap() == "concurrency.rs"
                {
                    continue;
                }
                let text = std::fs::read_to_string(&path).unwrap();
                for needle in ["acquire_run_slot(", "release_run_slot("] {
                    if text.contains(needle) {
                        found.push(format!("{}: {needle}", path.display()));
                    }
                }
            }
        }
        assert!(found.is_empty(), "{found:?}");
    }
}

#[cfg(test)]
mod slot_guard_tests {
    use super::*;
    use std::sync::Arc;

    /// Whether another run can take the slot within a short wait.
    async fn slot_is_free(s: &ConductorScheduler) -> bool {
        match tokio::time::timeout(
            Duration::from_millis(200),
            s.inference_slot("probe", PathPriority::Interactive),
        )
        .await
        {
            Ok(Some(guard)) => {
                drop(guard);
                true
            }
            _ => false,
        }
    }

    #[tokio::test]
    async fn dropping_the_guard_frees_the_slot() {
        let s = ConductorScheduler::new();
        let guard = s
            .inference_slot("run-1", PathPriority::Interactive)
            .await
            .expect("the slot is free");
        assert_eq!(s.inference_slot_holder().as_deref(), Some("run-1"));
        assert!(!slot_is_free(&s).await, "held while the guard lives");
        drop(guard);
        assert_eq!(s.inference_slot_holder(), None);
        assert!(slot_is_free(&s).await);
    }

    /// The plan's test: abort a task that holds the slot, then the slot is free.
    #[tokio::test]
    async fn aborting_a_task_that_holds_the_slot_frees_it() {
        let s = Arc::new(ConductorScheduler::new());
        let held = Arc::new(tokio::sync::Notify::new());
        let (task_s, task_held) = (s.clone(), held.clone());
        let task = tokio::spawn(async move {
            let _guard = task_s
                .inference_slot("run-1", PathPriority::Interactive)
                .await
                .expect("the slot is free");
            task_held.notify_one();
            std::future::pending::<()>().await;
        });
        held.notified().await;
        assert!(!slot_is_free(&s).await);
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert!(
            slot_is_free(&s).await,
            "an aborted holder gives the slot back"
        );
    }

    #[tokio::test]
    async fn a_task_that_panics_while_holding_the_slot_frees_it() {
        let s = Arc::new(ConductorScheduler::new());
        let task_s = s.clone();
        let joined = tokio::spawn(async move {
            let _guard = task_s
                .inference_slot("run-1", PathPriority::Interactive)
                .await
                .expect("the slot is free");
            panic!("test: the step panicked while holding the slot");
        })
        .await;
        assert!(joined.unwrap_err().is_panic());
        assert!(
            slot_is_free(&s).await,
            "a panicking holder gives the slot back"
        );
    }

    /// One guard releases once: the permit count never grows past one, so two
    /// runs can never hold the slot at the same time afterwards.
    #[tokio::test]
    async fn a_released_slot_has_exactly_one_permit() {
        let s = ConductorScheduler::new();
        for _ in 0..3 {
            let g = s.inference_slot("run-1", PathPriority::Interactive).await;
            drop(g);
        }
        assert_eq!(
            s.inference_slot.available_permits(),
            MAX_CONCURRENT_INFERENCE
        );
        let _first = s
            .inference_slot("run-1", PathPriority::Interactive)
            .await
            .unwrap();
        assert!(!slot_is_free(&s).await);
    }
}

#[cfg(test)]
mod env_tests {
    use super::*;

    // items.id=1030 COND2-5: a bad value in QR_PATH_SLOT_TIMEOUT,
    // QR_INFERENCE_SLOT_TIMEOUT or QR_MAX_CONCURRENT_PATHS falls back to the
    // default instead of panicking at startup or making a scheduler with no
    // run slots, where every run would wait out its timeout.
    #[test]
    fn a_bad_slot_timeout_falls_back_to_the_default() {
        for raw in ["-1", "inf", "-inf", "NaN", "1e300", "abc"] {
            let got = std::panic::catch_unwind(|| slot_timeout_from(Some(raw), 30.0));
            assert_eq!(got.ok(), Some(Duration::from_secs(30)), "{raw}");
        }
        assert_eq!(
            slot_timeout_from(Some("2.5"), 30.0),
            Duration::from_millis(2500)
        );
        assert_eq!(slot_timeout_from(None, 60.0), Duration::from_secs(60));
    }

    #[test]
    fn zero_run_slots_falls_back_to_the_default() {
        assert_eq!(max_concurrent_runs_from(Some("0")), 3);
        assert_eq!(max_concurrent_runs_from(Some("-2")), 3);
        assert_eq!(max_concurrent_runs_from(Some("5")), 5);
        assert_eq!(max_concurrent_runs_from(None), 3);
    }
}
