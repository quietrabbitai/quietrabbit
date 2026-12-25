//! Ollama sidecar lifecycle manager.
//!
//! # Dedicated-port trust boundary (decisions.id=840, decisions.id=863)
//! QR's bundled sidecar always runs on its own dedicated port, never on
//! 11434 and never shared with any user-installed Ollama. It prefers 21434
//! and falls back through 21435-21443 in order ([`PORT_CANDIDATES`]); the
//! fallback list is fixed and sits outside both Linux's ephemeral range and
//! Windows' dynamic range, and there is no manual port setting in R1.
//! `ensure_available()` unconditionally starts the sidecar; it no longer
//! branches on whether a system instance is detected. decisions.id=380's
//! original "detect-first, reuse if found" design is retired: items.id=436's
//! security review found QR must never load a model it did not itself pull
//! from its own curated list (Ollama has real, exploitable GGUF/Modelfile-
//! parsing vulnerabilities -- see decisions.id=840 for the CVE list), so
//! reusing a detected instance's models is no longer safe regardless of
//! convenience.
//!
//! `ensure_available()` still probes 127.0.0.1:11434 (decisions.id=380's
//! original detection mechanism, reused verbatim) -- but purely to warn
//! the user of possible GPU/RAM contention if their own Ollama is also
//! running, via `SidecarStartup::system_ollama_contention`. That probe
//! never gates whether the sidecar starts and never causes QR to read or
//! trust the detected instance's models.
//!
//! No caller outside this module ever invokes `tokio::process::Command`
//! directly -- all process management is encapsulated here.
//!
//! # Port fallback (items.id=668)
//! Each attempt spawns the sidecar with `OLLAMA_HOST=127.0.0.1:{port}` and
//! polls `/api/tags` on that same port only while its own child is alive. A
//! child that exits means that port is not ours (Ollama exits 1 with "bind:
//! address already in use"), so the next port is tried. A 2xx that arrives
//! after our child died came from whatever holds the port and is rejected.
//! The bind address, the readiness URL and the log lines all take the one
//! `port` argument, so they cannot disagree. If every port fails the sidecar
//! is `Unavailable`, the ports tried are logged, and **nothing is killed**:
//! QR never signals the holder of a port. The port that won lives in
//! [`port()`], which `OllamaClient` reads.
//!
//! # The bundled binary (items.id=984, decisions.id=977)
//! `scripts/ollama/stage_ollama.py` stages the pinned Ollama baseline into
//! `src-tauri/resources/ollama/`, which `tauri.conf.json` bundles as the
//! resource `ollama/`. The sidecar is `<resource_dir>/ollama/bin/qr-ollama` and
//! nothing else: no other location is searched, and no `ollama` from PATH is
//! ever launched. Ollama finds its libraries and its runner only relative to
//! its own executable (no environment override exists), here in
//! `<resource_dir>/ollama/lib/ollama`; it must not move to a `bin/` whose
//! `../lib/ollama` is `/usr/lib/ollama`, which a user's own package owns.
//! In a dev build the resource directory is the cargo output directory
//! (`target/debug`). The name `qr-ollama` is also how QR recognises its own
//! sidecar when it reclaims one (`ollama_ownership::member_is_provable`).
//!
//! `serve` answers `/api/tags` even with no libraries beside it, so readiness
//! alone would trust a sidecar that cannot load a model. `start_sidecar`
//! therefore requires `llama-server` to be present and executable before it
//! spawns anything.
//!
//! # Its own HOME (items.id=984)
//! `serve` writes under `HOME` (it creates `.ollama/id_ed25519` even with cloud
//! features off), so every launch points `HOME` at `<data root>/ollama_home`.
//! `HOME` and the `XDG_*_HOME` variables are not inherited.
//!
//! # Leak prevention and client trust (items.id=586, items.id=668)
//! `ensure_available()` reclaims any leftover sidecar group a dead QR
//! recorded (`ollama_ownership::reclaim_orphans`) before starting fresh --
//! never adopting a running process, and never signalling anything outside a
//! group QR itself recorded at spawn (see that module for the proof; a live
//! sibling QR instance's own sidecar is left alone, and there is no single-
//! instance guard on QR itself until items.id=667). The spawned child is
//! given its own process group (`ollama_spawn_thread::spawn_with_pdeathsig`,
//! which also arms Linux's `PR_SET_PDEATHSIG`) so `stop()` and the startup
//! reclaim path can both tear down a runner the `serve` process spawned, not
//! just `serve` itself -- confirmed empirically that a runner shares
//! `serve`'s process group rather than starting its own. On Windows a Job
//! Object takes the group's place and nothing is left to reclaim
//! (`ollama_job`).
//!
//! [`is_trusted`] is the single process-wide gate `OllamaClient` checks
//! before making any network call (see that module): fail-closed by
//! default, set true only once this module has itself verified the
//! sidecar came up, and set false again the moment the held child exits
//! (`liveness_tick`) -- never left stuck true against a port some
//! unidentified later process happens to be answering on. The tick can be
//! late by its poll interval, so the gate is not the only guard: each
//! connection a client opens is proven to end in the sidecar's process before
//! anything is written to it ([`conn_proof`], items.id=1075).

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
#[cfg(all(test, unix))]
use std::sync::atomic::AtomicBool;
#[cfg(test)]
use std::sync::atomic::AtomicU16;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

pub(crate) mod conn_proof;

use crate::ollama_log;
use crate::ollama_ownership;
use crate::ollama_spawn_thread::{self, SpawnedChild};

// ---------------------------------------------------------------------------
// Types
// ---------------------------------------------------------------------------

/// The ports QR's own sidecar may bind, in the order they are tried, via
/// `OLLAMA_HOST=127.0.0.1:{port}`. Never 11434 (decisions.id=840). The list
/// is fixed (decisions.id=863) and sits outside both Linux's default
/// ephemeral port range (32768-60999) and Windows' dynamic port range
/// (49152-65535) -- decisions.id=840's original pick, 35973, was inside the
/// Linux range and was moved for that reason; OS-assigned ports were
/// rejected.
pub const PORT_CANDIDATES: [u16; 10] = [
    21434, 21435, 21436, 21437, 21438, 21439, 21440, 21441, 21442, 21443,
];

/// The sidecar's port, pid and whether it is trusted, in ONE atomic so a
/// reader can never see trust from one moment and a port or a process from
/// another (NET-7, items.id=1075). Low 16 bits: the port the sidecar that came
/// up is bound to, 0 until one has. [`TRUSTED_BIT`]: QR's own sidecar is
/// confirmed running on that port. From [`PID_SHIFT`] up: its pid.
/// Written only by [`publish_ready`] and [`withdraw_trust`] (and the
/// test-only trust override).
static SIDECAR_STATE: AtomicU64 = AtomicU64::new(0);
const TRUSTED_BIT: u64 = 1 << 16;
const PORT_MASK: u64 = 0xFFFF;
const PID_SHIFT: u32 = 32;

/// The port `OllamaClient` must contact: the one QR's own sidecar is bound
/// to. The client takes its port from here and never names a literal.
/// Before a sidecar is up it reports the preferred port, which is harmless:
/// a caller that is about to contact it uses [`trusted_port`] instead, which
/// answers the trust question and the port question in one read.
pub fn port() -> u16 {
    port_from(SIDECAR_STATE.load(Ordering::Acquire))
}

fn port_from(state: u64) -> u16 {
    #[cfg(test)]
    {
        let forced = TEST_PORT_OVERRIDE.load(Ordering::Relaxed);
        if forced != 0 {
            return forced;
        }
    }
    match (state & PORT_MASK) as u16 {
        0 => PORT_CANDIDATES[0],
        active => active,
    }
}

/// The port to contact if, and only if, QR's own sidecar is trusted right
/// now, from a single read of the shared state (NET-7).
pub fn trusted_port() -> Option<u16> {
    trusted_target().map(|(port, _)| port)
}

/// [`trusted_port`] and the sidecar's pid, from the same single read: what a
/// new connection is checked against before it is written to (`conn_proof`).
fn trusted_target() -> Option<(u16, u32)> {
    let state = SIDECAR_STATE.load(Ordering::Acquire);
    (state & TRUSTED_BIT != 0).then(|| (port_from(state), (state >> PID_SHIFT) as u32))
}

/// 0 = no override. Test-only seam so a mock listener on an ephemeral port
/// can stand in for the sidecar now that `OllamaClient` no longer reads
/// `OLLAMA_HOST`/`OLLAMA_PORT` (items.id=616).
#[cfg(test)]
static TEST_PORT_OVERRIDE: AtomicU16 = AtomicU16::new(0);

/// Test-only. Callers must hold `test_support::ENV_MUTEX` for as long as the
/// override is set, and should reset it with [`ForcedPortGuard`] so an assert
/// failure cannot leak it into the next test.
#[cfg(test)]
pub fn force_port_for_test(port: Option<u16>) {
    TEST_PORT_OVERRIDE.store(port.unwrap_or(0), Ordering::Relaxed);
}

/// Sets the test port override and clears it on drop (including on panic).
#[cfg(test)]
pub struct ForcedPortGuard;

#[cfg(test)]
impl ForcedPortGuard {
    pub fn set(port: u16) -> Self {
        force_port_for_test(Some(port));
        Self
    }
}

#[cfg(test)]
impl Drop for ForcedPortGuard {
    fn drop(&mut self) {
        force_port_for_test(None);
    }
}

/// Whether QR's own sidecar started, or is unavailable.
///
/// Written once in `tauri::Builder::setup()`, read frequently by
/// `get_health()`. Serialized to IPC strings only in `HealthResponse`.
/// No `System` variant: per decisions.id=840, QR always starts its own
/// sidecar regardless of what's detected on 11434 — a detected system
/// Ollama is surfaced separately, as a contention warning, never as a
/// routing choice. See `SidecarStartup`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OllamaSource {
    /// QR's own sidecar, on one of its dedicated ports, started successfully.
    Sidecar,
    /// The sidecar failed to start or become ready.
    Unavailable,
    // TODO (post-Release 1): add Detecting variant to distinguish
    // "detection in progress" from "detection complete, nothing found".
    // Requires frontend handling of the transient state.
}

impl OllamaSource {
    /// IPC-safe string for `HealthResponse.ollama_source`.
    pub fn as_str(&self) -> &'static str {
        match self {
            OllamaSource::Sidecar => "sidecar",
            OllamaSource::Unavailable => "unavailable",
        }
    }
}

/// Result of `ensure_available()`: QR's own sidecar outcome, plus whether
/// a separate, untouched user Ollama was also seen on 11434.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SidecarStartup {
    pub source: OllamaSource,
    /// True iff 127.0.0.1:11434 answered during startup. A warning signal
    /// only (possible shared GPU/RAM contention from two Ollama processes)
    /// — never read or trusted for models, never affects `source`.
    pub system_ollama_contention: bool,
}

/// Internal result of the contention probe. Not exposed to callers.
enum DetectionResult {
    SystemOllama,
    NotFound,
}

/// Why `start_sidecar` found no sidecar to run.
#[derive(Debug, Clone, PartialEq, Eq)]
enum StartFailure {
    /// The bundled binary is not there or could not be spawned.
    NoBinary,
    /// The binary is there but its runner is not (or is not executable).
    /// Nothing was spawned.
    MissingRunner { runner: PathBuf },
    /// The sidecar's own HOME could not be created. Nothing was spawned.
    HomeUnavailable,
    /// The binary spawned but did not come up on any of these ports: each
    /// was busy (its child exited on the bind failure) or the binary exits
    /// at start. Nothing was signalled.
    PortsExhausted { tried: Vec<u16> },
    /// The binary spawned and stayed alive on `port` but never answered
    /// within the readiness window (a slow start, e.g. GPU discovery). It
    /// was released and no further port was tried.
    TimedOut { port: u16 },
}

/// How the wait for a freshly spawned sidecar ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReadyOutcome {
    Ready,
    /// The child exited within the window (its port was busy, or the binary
    /// failed). Also the outcome of a 2xx that arrived after the child died.
    Exited,
    /// A 2xx came from a listener that is not the child (PROC-6): the port is
    /// someone else's, so the next port is tried.
    Foreign,
    /// The child stayed alive the whole window without answering.
    TimedOut,
}

/// How long to wait for readiness: probes, 500 ms apart (5 s in production).
const READY_PROBES: u32 = 10;

/// Outcome of one spawn-and-wait on one port.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Attempt {
    Ready,
    /// Spawned and then exited: that port is not ours (a busy port makes
    /// Ollama exit 1 on the bind), so the next port is tried.
    Exited,
    /// Spawned, still alive, but never answered within the window. The port
    /// may well be ours; a slow start is not a reason to restart the binary
    /// on every other port, so the loop ends.
    TimedOut,
    /// The binary could not be spawned at all; no port will change that.
    SpawnFailed,
}

// ---------------------------------------------------------------------------
// Sidecar manager
// ---------------------------------------------------------------------------

/// Single process-wide gate `OllamaClient` checks before any network call
/// (items.id=586), held in [`SIDECAR_STATE`]'s [`TRUSTED_BIT`]. Fail-closed:
/// `false` until `ensure_available` itself confirms the sidecar it just
/// started is ready, and `false` again the moment `liveness_tick` observes
/// the held child has exited. Never set from anywhere that only *thinks* a
/// request to the sidecar port would succeed -- only from this module's own
/// confirmed process state. A caller about to contact the sidecar uses
/// [`trusted_port`], not this and [`port()`] separately.
pub fn is_trusted() -> bool {
    SIDECAR_STATE.load(Ordering::Acquire) & TRUSTED_BIT != 0
}

/// The port, the pid and the trust flag in one store.
fn publish_ready(port: u16, pid: u32) {
    let state = u64::from(pid) << PID_SHIFT | TRUSTED_BIT | u64::from(port);
    SIDECAR_STATE.store(state, Ordering::Release);
}

/// Trust, the port and the pid cleared in one store.
fn withdraw_trust() {
    SIDECAR_STATE.store(0, Ordering::Release);
}

/// Test-only escape hatch for `OllamaClient` tests that need to exercise
/// the gated-request path without a real sidecar having started (this
/// process never calls `ensure_available`, e.g. `ocr_eval.rs`'s standalone
/// `#[ignore]`d eval tests, or a mock-server test of `OllamaClient` itself).
/// Never callable from production code -- `cfg(test)` only. Callers must
/// serialize through `test_support::ENV_MUTEX` the same way other tests
/// that touch process-global state already do, since this flag is shared
/// by the whole test binary.
#[cfg(test)]
pub fn force_trust_for_test(value: bool) {
    if value {
        // The mock listeners these tests aim at are in this process.
        force_sidecar_pid_for_test(std::process::id());
    } else {
        SIDECAR_STATE.fetch_and(!TRUSTED_BIT, Ordering::AcqRel);
    }
}

/// Test-only: trusted, with `pid` as the sidecar's process. As
/// [`force_trust_for_test`].
#[cfg(test)]
pub(crate) fn force_sidecar_pid_for_test(pid: u32) {
    let port_only = SIDECAR_STATE.load(Ordering::Acquire) & PORT_MASK;
    let state = u64::from(pid) << PID_SHIFT | TRUSTED_BIT | port_only;
    SIDECAR_STATE.store(state, Ordering::Release);
}

/// Lifecycle manager for the bundled Ollama sidecar.
///
/// One instance lives in `AppState` for the duration of the process,
/// wrapped in `tokio::sync::Mutex` to sequence startup/shutdown/liveness-
/// check operations against each other. `SpawnedChild` itself is a plain
/// `pid`/`SidecarGroup` plus a `std::process::Child` handle -- see
/// `ollama_spawn_thread`'s own module doc comment for why that, and not
/// `tokio::process::Child`, is what this holds.
pub struct OllamaSidecar {
    child: Option<SpawnedChild>,
    /// The ports tried, in order. [`PORT_CANDIDATES`] in production; tests
    /// inject their own so none of them ever binds or names 21434-21443.
    ports: Vec<u16>,
    /// Readiness probes per attempt ([`READY_PROBES`] in production; tests
    /// shorten it so a never-answering stub does not make CI wait 5 s).
    ready_probes: u32,
    /// Set by [`OllamaSidecar::stop`]: nothing is started again after it.
    stopped: bool,
    /// The last start ended with a child that stayed alive and silent for
    /// the whole readiness window (a slow cold start).
    timed_out_last: bool,
    /// The HOME of the last start, where the sidecar's log is (`ollama_log`).
    home: Option<PathBuf>,
}

impl Default for OllamaSidecar {
    fn default() -> Self {
        Self::new()
    }
}

impl OllamaSidecar {
    pub fn new() -> Self {
        Self {
            child: None,
            ports: PORT_CANDIDATES.to_vec(),
            ready_probes: READY_PROBES,
            stopped: false,
            timed_out_last: false,
            home: None,
        }
    }

    /// Test-only: a manager that tries `ports` instead of [`PORT_CANDIDATES`].
    #[cfg(test)]
    pub(crate) fn with_ports(ports: Vec<u16>) -> Self {
        Self {
            child: None,
            ports,
            ready_probes: READY_PROBES,
            stopped: false,
            timed_out_last: false,
            home: None,
        }
    }

    /// Test-only: shorten the readiness window to `probes` x 500 ms.
    #[cfg(all(test, unix))]
    fn with_ready_probes(mut self, probes: u32) -> Self {
        self.ready_probes = probes;
        self
    }

    /// Reclaims any leftover recorded sidecar group first, then does the
    /// warn-only contention check, then unconditionally starts QR's own
    /// fresh sidecar on the first free port of its dedicated list.
    ///
    /// Single public entry point for startup.
    ///
    /// # Order of operations (decisions.id=840, decisions.id=863, items.id=586)
    /// 0. Reclaim: signal the provable members of any sidecar group a dead QR
    ///    recorded (`ollama_ownership::reclaim_orphans`). Never adopts a
    ///    survivor; always starts fresh afterward regardless of what reclaim
    ///    found.
    /// 1. Probe `http://127.0.0.1:11434/api/tags` with a 2 s timeout --
    ///    purely to set `system_ollama_contention`; never gates step 3.
    /// 2. If reclaim signalled anything, wait (bounded, ~3 s) for the first
    ///    port to actually be rebindable, so QR comes back on 21434 rather
    ///    than the next port -- confirmed empirically that the OS can take a
    ///    moment after a kill before the port is free again.
    /// 3. Start QR's own bundled sidecar from `resource_dir`, always, on the
    ///    first of [`PORT_CANDIDATES`] it can bind (`127.0.0.1:{port}`).
    /// 4. Poll that port every 500 ms for up to 5 s -> `OllamaSource::
    ///    Sidecar`, and publish the port and set [`is_trusted`] true.
    /// 5. If no port works -> `OllamaSource::Unavailable`, the ports tried
    ///    are logged, nothing is killed, and [`is_trusted`] stays false.
    ///
    /// Must be called from `tauri::Builder::setup()` so the result is
    /// written before any IPC handler can fire.
    pub async fn ensure_available(&mut self, resource_dir: &Path) -> SidecarStartup {
        let models_dir = crate::providers::utils::get_data_root().join("ollama_models");

        let qr_exe_path = std::env::current_exe();
        let reclaimed = match &qr_exe_path {
            Ok(qr_exe_path) => ollama_ownership::reclaim_orphans(&models_dir, qr_exe_path).await,
            Err(e) => {
                log::warn!(
                    "ollama_sidecar: could not resolve current_exe() -- skipping orphan \
                     reclaim this startup: {e}"
                );
                false
            }
        };

        let system_ollama_contention = match self.detect().await {
            DetectionResult::SystemOllama => {
                log::warn!(
                    "ollama_sidecar: a system Ollama is running at 127.0.0.1:11434 — QR \
                     starts its own sidecar on its own port ({} to {}) regardless \
                     (decisions.id=840); running both may contend for GPU/RAM",
                    PORT_CANDIDATES[0],
                    PORT_CANDIDATES[PORT_CANDIDATES.len() - 1]
                );
                true
            }
            DetectionResult::NotFound => false,
        };

        if reclaimed {
            if let Some(&first) = self.ports.first() {
                if !wait_for_port_free(first, Duration::from_secs(3)).await {
                    log::warn!(
                        "ollama_sidecar: {first} still not rebindable 3s after reclaiming an \
                         orphan -- trying to start anyway (the next port is used if it is \
                         still held)"
                    );
                }
            }
        }

        let started = self.start_sidecar(resource_dir, &models_dir).await;
        self.timed_out_last = matches!(started, Err(StartFailure::TimedOut { .. }));
        let source = match started {
            Ok(port) => {
                log::info!("ollama_sidecar: sidecar ready at 127.0.0.1:{port}");
                // A start that came up holds its child; 0 matches no process.
                publish_ready(port, self.child.as_ref().map_or(0, |child| child.pid));
                OllamaSource::Sidecar
            }
            Err(StartFailure::PortsExhausted { tried }) => {
                log::error!(
                    "ollama_sidecar: the sidecar did not come up on any of the ports tried \
                     {tried:?} (each busy, or the binary exits at start). The local tier is \
                     unavailable. Nothing was killed: QR never signals the holder of a port."
                );
                withdraw_trust();
                OllamaSource::Unavailable
            }
            Err(StartFailure::TimedOut { port }) => {
                log::error!(
                    "ollama_sidecar: the sidecar stayed alive on port {port} but never \
                     answered within the readiness window, and was stopped. No other port \
                     was tried for it (a slow start is not a busy port). The local tier is \
                     unavailable."
                );
                withdraw_trust();
                OllamaSource::Unavailable
            }
            Err(StartFailure::MissingRunner { runner }) => {
                log::error!(
                    "ollama_sidecar: the bundled runner is missing or not executable at {} -- \
                     not starting the sidecar, which would answer but could not load a model. \
                     The local tier is unavailable.",
                    runner.display()
                );
                withdraw_trust();
                OllamaSource::Unavailable
            }
            Err(StartFailure::HomeUnavailable) => {
                withdraw_trust();
                OllamaSource::Unavailable
            }
            Err(StartFailure::NoBinary) => {
                log::warn!("ollama_sidecar: the bundled binary did not start");
                withdraw_trust();
                OllamaSource::Unavailable
            }
        };

        SidecarStartup {
            source,
            system_ollama_contention,
        }
    }

    /// Stop the sidecar process if one was started by this manager, and
    /// anything in its process group (a runner it loaded) along with it --
    /// `kill_process_group` itself signals only members it can prove are
    /// QR's own (see its own doc comment). The record is dropped only when
    /// no provable member survived, so the next start can retry otherwise.
    ///
    /// No-op if the source was `Unavailable` (no child held), except that
    /// [`run_sidecar`] starts nothing again after it.
    /// Called on `CloseRequested` from the main window event handler, and
    /// synchronously from `RunEvent::Exit` in `main.rs` before `_exit(0)`.
    pub async fn stop(&mut self) {
        self.stopped = true;
        if let Some(child) = self.child.take() {
            log::info!(
                "ollama_sidecar: stopping bundled sidecar (pid {})",
                child.pid
            );
            withdraw_trust();
            let pid = child.pid;
            let outcome = ollama_ownership::kill_process_group(&child.group).await;
            let reaped = reap_bounded(child).await;
            if outcome.survivors == 0 && reaped {
                ollama_ownership::remove_record(pid);
            } else {
                log::warn!(
                    "ollama_sidecar: {} sidecar process(es) survived stop (leader reaped: \
                     {reaped}) -- keeping the record so the next start can look at it again",
                    outcome.survivors
                );
            }
            log::info!("ollama_sidecar: sidecar stopped");
        }
    }

    /// Non-blocking liveness check for the background watcher `main.rs`
    /// spawns right after a successful `ensure_available` (items.id=586,
    /// amendment 2 -- a directly-callable tick function rather than only a
    /// sleep-wrapped loop, so it's unit-testable). Returns `true` while the
    /// caller should keep polling; `false` once there is nothing left to
    /// watch (no child held, or the child has just been observed to exit --
    /// either way `is_trusted()` is left/set `false` before returning).
    ///
    /// When `serve` has exited on its own, a runner it loaded is still alive
    /// and holding memory, and with the broad sweep gone the record is the
    /// only way back to it (items.id=668). So the held child's group is
    /// killed (provable members only) before the record is dropped, and the
    /// record is kept if a provable member survives.
    pub async fn liveness_tick(&mut self) -> bool {
        let Some(child) = self.child.as_mut() else {
            withdraw_trust();
            return false;
        };
        if let Some(home) = self.home.as_deref() {
            ollama_log::cap(home, ollama_log::CAP_BYTES);
        }
        match child.try_wait() {
            Ok(None) => true,
            Ok(Some(status)) => {
                log::warn!(
                    "ollama_sidecar: sidecar exited unexpectedly ({status}) -- no longer \
                     trusted"
                );
                let gone = self.child.take();
                withdraw_trust();
                if let Some(gone) = gone {
                    let outcome = ollama_ownership::kill_process_group(&gone.group).await;
                    if outcome.survivors == 0 {
                        ollama_ownership::remove_record(gone.pid);
                    } else {
                        log::warn!(
                            "ollama_sidecar: {} runner process(es) of the exited sidecar \
                             survived -- keeping the record so the next start can look at it again",
                            outcome.survivors
                        );
                    }
                }
                false
            }
            Err(e) => {
                log::warn!("ollama_sidecar: try_wait failed during liveness check: {e}");
                true
            }
        }
    }

    // -----------------------------------------------------------------------
    // Private
    // -----------------------------------------------------------------------

    /// Probe 127.0.0.1:11434/api/tags with a 2 s timeout.
    ///
    /// A 2xx response means Ollama is running. Any error or timeout → `NotFound`.
    /// Intentionally separate from `OllamaClient::check_health()`:
    ///   - different timeout (2 s vs 5 s)
    ///   - binary question only (running or not)
    ///   - startup-only, not used for runtime monitoring
    async fn detect(&self) -> DetectionResult {
        let client = match crate::providers::ollama_client::loopback_client_builder()
            .timeout(Duration::from_secs(2))
            .build()
        {
            Ok(c) => c,
            Err(_) => return DetectionResult::NotFound,
        };

        match client.get("http://127.0.0.1:11434/api/tags").send().await {
            Ok(resp) if resp.status().is_success() => DetectionResult::SystemOllama,
            _ => DetectionResult::NotFound,
        }
    }

    /// Start QR's own bundled Ollama from `resource_dir`. Returns the port it
    /// is bound to. Checks the binary and its runner before spawning.
    ///
    /// `OLLAMA_MODELS` is set to a QR-owned directory
    /// (`<QR_DATA_ROOT>/ollama_models`), fully separate from any system
    /// Ollama's `~/.ollama/models` (decisions.id=840's implementation
    /// choice, made during items.id=436: QR never trusts/reads a BYO
    /// instance's models regardless of directory sharing, so the
    /// digest-dedup disk savings a shared directory would offer don't
    /// offset the risk of a user's independent `ollama rm` silently
    /// invalidating QR's own `providers.installed` bookkeeping).
    async fn start_sidecar(
        &mut self,
        resource_dir: &Path,
        models_dir: &Path,
    ) -> Result<u16, StartFailure> {
        let bundled = BundledOllama::under(resource_dir);
        if !bundled.binary.is_file() {
            log::warn!(
                "ollama_sidecar: no bundled binary at {} (in a source checkout, run \
                 python3 scripts/ollama/stage_ollama.py and rebuild)",
                bundled.binary.display()
            );
            return Err(StartFailure::NoBinary);
        }
        if !is_executable_file(&bundled.runner) {
            return Err(StartFailure::MissingRunner {
                runner: bundled.runner,
            });
        }
        self.start_binary(&bundled.binary, models_dir).await
    }

    /// The port loop for one binary. Separate from `start_sidecar` so a test
    /// can supply a stand-in binary.
    async fn start_binary(
        &mut self,
        binary: &Path,
        models_dir: &Path,
    ) -> Result<u16, StartFailure> {
        let home = sidecar_home(models_dir);
        if let Err(e) = prepare_home(&home) {
            log::error!(
                "ollama_sidecar: could not prepare the sidecar's HOME at {}: {e} -- not \
                 starting it. The local tier is unavailable.",
                home.display()
            );
            return Err(StartFailure::HomeUnavailable);
        }
        // Once per start: the attempts on further ports append to one file.
        ollama_log::rotate(&home);
        self.home = Some(home);

        let ports = self.ports.clone();
        for &port in &ports {
            match self.try_start(binary.as_os_str(), models_dir, port).await {
                Attempt::Ready => return Ok(port),
                Attempt::Exited => {}
                Attempt::TimedOut => {
                    // Alive but silent: trying the other ports would not help.
                    log::error!(
                        "ollama_sidecar: {} stayed alive on port {port} for the whole \
                         readiness window without answering -- stopped it; not trying the \
                         remaining ports",
                        binary.display()
                    );
                    return Err(StartFailure::TimedOut { port });
                }
                Attempt::SpawnFailed => return Err(StartFailure::NoBinary),
            }
        }

        if ports.is_empty() {
            return Err(StartFailure::NoBinary);
        }
        Err(StartFailure::PortsExhausted { tried: ports })
    }

    /// Spawn `program serve` on `port` and wait for readiness.
    ///
    /// The group is recorded the moment it is spawned, before readiness
    /// (`ollama_ownership::record_spawn`), so a `serve` that dies during the
    /// readiness window and leaves a runner behind is still reclaimable. On
    /// success the child is stored for `stop()`. On failure its group is
    /// killed (provable members only, in case it got far enough to load a
    /// runner before failing readiness) and the record dropped, so the next
    /// port can be tried.
    ///
    /// Spawned via `ollama_spawn_thread::spawn_with_pdeathsig` (items.id
    /// =586), not a bare `Command::spawn()` -- see that module's doc
    /// comment for the Linux parent-death-signal and process-group
    /// reasoning. There is no `kill_on_drop` safety net here the way the
    /// old implementation had: losing an unreaped `SpawnedChild` on a panic
    /// is now covered by the parent-death signal plus next-startup reclaim
    /// instead, which (unlike `kill_on_drop`) also covers `_exit()`/
    /// `SIGKILL` of this process itself, not just a normal Rust unwind.
    async fn try_start(&mut self, program: &OsStr, models_dir: &Path, port: u16) -> Attempt {
        let envs = sidecar_env(port, models_dir);
        let output = ollama_log::open(&sidecar_home(models_dir));
        let args = vec!["serve".into()];
        let mut child =
            match ollama_spawn_thread::spawn_with_pdeathsig(program, args, envs, output).await {
                Ok(c) => c,
                Err(e) => {
                    log::warn!(
                        "ollama_sidecar: failed to spawn {}: {e}",
                        program.to_string_lossy()
                    );
                    return Attempt::SpawnFailed;
                }
            };
        ollama_ownership::record_spawn(child.pid, &child.group);

        log::info!(
            "ollama_sidecar: {} spawned (pid {}) on port {port} — polling for ready",
            program.to_string_lossy(),
            child.pid
        );

        let outcome = Self::wait_for_ready(&mut child, port, self.ready_probes).await;
        if outcome == ReadyOutcome::Ready {
            self.child = Some(child);
            return Attempt::Ready;
        }

        // Exited early (a busy port), or alive but silent for the whole
        // window -- release it (provable members only) and drop its record.
        let pid = child.pid;
        let killed = ollama_ownership::kill_process_group(&child.group).await;
        let reaped = reap_bounded(child).await;
        if killed.survivors == 0 && reaped {
            ollama_ownership::remove_record(pid);
        }
        match outcome {
            ReadyOutcome::TimedOut => Attempt::TimedOut,
            _ => Attempt::Exited,
        }
    }

    /// Poll 127.0.0.1:{port}/api/tags every 500 ms for up to `probes` probes
    /// (5 s in production), checking that the child is still running every 100 ms in
    /// between. This is the sidecar's own readiness check — separate from
    /// `detect()`'s 11434 contention probe. Bails out immediately if the
    /// child has exited (a busy port, or a binary that fails) -- that is
    /// [`ReadyOutcome::Exited`], which moves on to the next port. A child
    /// still alive when the window ends is [`ReadyOutcome::TimedOut`], which
    /// does not: our rule is that a child that EXITS means the port is not
    /// ours.
    ///
    /// A 2xx only counts if the child is still running when it arrives
    /// (items.id=616): if our child lost the bind to something already on
    /// the port and exited, the answer came from that other process, and
    /// reporting ready would make `OllamaClient` trust it. It also counts only
    /// if the listening socket on the port is the child's own (PROC-6,
    /// [`listener_owner`]): a child still starting is alive while a foreign
    /// listener answers.
    async fn wait_for_ready(child: &mut SpawnedChild, port: u16, probes: u32) -> ReadyOutcome {
        const TICKS_PER_PROBE: u32 = 5;

        let client = match crate::providers::ollama_client::loopback_client_builder()
            .timeout(Duration::from_secs(2))
            .build()
        {
            Ok(c) => c,
            Err(_) => return ReadyOutcome::TimedOut,
        };
        let url = format!("http://127.0.0.1:{port}/api/tags");

        for attempt in 1..=probes {
            for _ in 0..TICKS_PER_PROBE {
                tokio::time::sleep(Duration::from_millis(100)).await;
                if let Ok(Some(status)) = child.try_wait() {
                    log::warn!(
                        "ollama_sidecar: process exited early ({status}) — port {port} is not \
                         ours or the binary failed; not ready"
                    );
                    return ReadyOutcome::Exited;
                }
            }
            match client.get(&url).send().await {
                Ok(resp) if resp.status().is_success() => {
                    if let Ok(Some(status)) = child.try_wait() {
                        log::warn!(
                            "ollama_sidecar: port {port} answered but the sidecar process had \
                             already exited ({status}) -- the answer came from another \
                             process, not ready"
                        );
                        return ReadyOutcome::Exited;
                    }
                    match listener_owner(port, child.pid) {
                        Listener::Child => {
                            log::info!("ollama_sidecar: ready after {} poll(s)", attempt);
                            return ReadyOutcome::Ready;
                        }
                        Listener::Foreign => {
                            log::warn!(
                                "ollama_sidecar: port {port} answered from a listener that is \
                                 not the sidecar process -- the port is someone else's, not \
                                 ready"
                            );
                            return ReadyOutcome::Foreign;
                        }
                        Listener::Unknown => log::debug!(
                            "ollama_sidecar: poll {attempt}/{probes} -- port {port} answered \
                             but its listener could not be matched to the sidecar yet"
                        ),
                    }
                }
                _ => log::debug!("ollama_sidecar: poll {attempt}/{probes} — not yet ready"),
            }
        }
        ReadyOutcome::TimedOut
    }
}

/// How many times [`run_sidecar`] starts a sidecar again after it died.
pub const MAX_RESTARTS: u32 = 3;

/// Timing of [`run_sidecar`]; shortened by tests.
#[derive(Debug, Clone, Copy)]
pub struct SupervisePolicy {
    /// How often the running sidecar's liveness is checked.
    pub poll_every: Duration,
    /// The wait before the first restart; doubled for each further one.
    pub first_restart_wait: Duration,
    /// The longest wait between restarts.
    pub max_restart_wait: Duration,
    /// The readiness window, in 500 ms probes, of the one extra try a slow
    /// cold start gets.
    pub slow_start_probes: u32,
    /// A sidecar that ran this long before dying gets the full count of
    /// restarts again: the deaths are not one burst.
    pub healthy_run: Duration,
}

impl Default for SupervisePolicy {
    fn default() -> Self {
        Self {
            poll_every: Duration::from_secs(2),
            first_restart_wait: Duration::from_secs(2),
            max_restart_wait: Duration::from_secs(30),
            slow_start_probes: 60,
            healthy_run: Duration::from_secs(600),
        }
    }
}

/// Starts the sidecar, watches it, and starts it again when it dies (PROC-7;
/// the `ollama_detection` task in `main.rs`). Writes `startup` after every
/// start and resets its source to `Unavailable` when the sidecar dies, so
/// `get_health` never reports a dead sidecar.
///
/// - A first start that stays alive but silent for the whole readiness window
///   (a slow cold start) is tried once more with a window of
///   `slow_start_probes`. Any other failed first start is final: a missing
///   binary or runner, or every port busy, does not change by waiting.
/// - A sidecar that dies is started again up to [`MAX_RESTARTS`] times, with
///   a wait that doubles from `first_restart_wait`. A failed restart counts
///   as one. Then the local tier is given up for this run.
/// - After [`OllamaSidecar::stop`] nothing is started again.
///
/// The manager's lock is held only for each start and each brief liveness
/// check, never across the waits.
pub async fn run_sidecar(
    sidecar: &tokio::sync::Mutex<OllamaSidecar>,
    startup: &tokio::sync::RwLock<SidecarStartup>,
    resource_dir: &Path,
    policy: SupervisePolicy,
) {
    run_sidecar_with(sidecar, startup, resource_dir, policy, &|| {}).await
}

/// [`run_sidecar`], calling `on_up` each time a start comes up: the first
/// start and every restart, after `startup` says `Sidecar` and the sidecar is
/// trusted, before the first liveness check. `on_up` must not wait (main.rs
/// spawns the installed-flag reconciliation of items.id=598 from it), because
/// the watch loop does not start until it returns.
pub async fn run_sidecar_with(
    sidecar: &tokio::sync::Mutex<OllamaSidecar>,
    startup: &tokio::sync::RwLock<SidecarStartup>,
    resource_dir: &Path,
    policy: SupervisePolicy,
    on_up: &(dyn Fn() + Send + Sync),
) {
    let mut restarts = 0u32;
    let mut wait = policy.first_restart_wait;
    let mut longer_window = false;
    let mut slow_retry_used = false;
    let mut ever_up = false;
    loop {
        let (result, timed_out) = {
            let mut s = sidecar.lock().await;
            if s.stopped {
                return;
            }
            let probes = s.ready_probes;
            if longer_window {
                s.ready_probes = probes.max(policy.slow_start_probes);
            }
            let result = s.ensure_available(resource_dir).await;
            s.ready_probes = probes;
            (result, s.timed_out_last)
        };
        longer_window = false;
        let up = result.source == OllamaSource::Sidecar;
        *startup.write().await = result;

        if up {
            ever_up = true;
            on_up();
            let since = tokio::time::Instant::now();
            loop {
                tokio::time::sleep(policy.poll_every).await;
                if !sidecar.lock().await.liveness_tick().await {
                    break;
                }
            }
            startup.write().await.source = OllamaSource::Unavailable;
            if since.elapsed() >= policy.healthy_run {
                restarts = 0;
                wait = policy.first_restart_wait;
            }
        } else if timed_out && !slow_retry_used {
            slow_retry_used = true;
            longer_window = true;
            log::warn!(
                "ollama_sidecar: the sidecar was slow to start -- trying once more with a \
                 {} s readiness window",
                u64::from(policy.slow_start_probes) / 2
            );
            continue;
        } else if !ever_up {
            return;
        }

        if sidecar.lock().await.stopped {
            return;
        }
        if restarts >= MAX_RESTARTS {
            log::error!(
                "ollama_sidecar: the sidecar stopped again after {MAX_RESTARTS} restarts -- \
                 not starting it again. The local tier is unavailable until QR restarts."
            );
            return;
        }
        restarts += 1;
        log::warn!(
            "ollama_sidecar: the sidecar is not running -- starting it again in {} ms \
             (restart {restarts} of {MAX_RESTARTS})",
            wait.as_millis()
        );
        tokio::time::sleep(wait).await;
        wait = (wait * 2).min(policy.max_restart_wait);
    }
}

/// Whose listening socket holds a port (PROC-6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Listener {
    /// Every listening socket on the port is the child's.
    Child,
    /// A listening socket on the port is not the child's.
    Foreign,
    /// No listening socket on the port was found, or the tables could not be
    /// read: not proven either way, so not ready yet.
    Unknown,
}

/// Matches the listening sockets on `port` (`/proc/net/tcp` and `tcp6`,
/// any address, since a wildcard listener also takes 127.0.0.1) against the
/// sockets open in `pid` (`/proc/<pid>/fd`).
#[cfg(target_os = "linux")]
fn listener_owner(port: u16, pid: u32) -> Listener {
    let mut listening = Vec::new();
    for table in ["/proc/net/tcp", "/proc/net/tcp6"] {
        if let Ok(text) = std::fs::read_to_string(table) {
            listening.extend(listening_inodes(&text, port));
        }
    }
    if listening.is_empty() {
        return Listener::Unknown;
    }
    let Ok(fds) = std::fs::read_dir(format!("/proc/{pid}/fd")) else {
        return Listener::Unknown;
    };
    let owned: Vec<u64> = fds
        .filter_map(|e| std::fs::read_link(e.ok()?.path()).ok())
        .filter_map(|target| socket_inode(&target.to_string_lossy()))
        .collect();
    if listening.iter().all(|inode| owned.contains(inode)) {
        Listener::Child
    } else {
        Listener::Foreign
    }
}

/// Windows: the owners of the listeners on `port`, from the system's TCP table
/// (`ollama_job::listening_pids`). `serve` itself binds the port, so every
/// owner must be the child. A table that cannot be read proves nothing.
#[cfg(windows)]
fn listener_owner(port: u16, pid: u32) -> Listener {
    match crate::ollama_ownership::listening_pids(port) {
        Some(owners) if !owners.is_empty() => {
            if owners.iter().all(|&owner| owner == pid) {
                Listener::Child
            } else {
                Listener::Foreign
            }
        }
        _ => Listener::Unknown,
    }
}

/// macOS: the listeners on `port` that can be seen, through libproc. The child
/// must hold `127.0.0.1:port` itself; see [`crate::ollama_mac_ports`].
#[cfg(target_os = "macos")]
fn listener_owner(port: u16, pid: u32) -> Listener {
    crate::ollama_mac_ports::listener_owner(port, pid)
}

/// No check on any other system, so nothing is proven there.
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn listener_owner(_port: u16, _pid: u32) -> Listener {
    Listener::Unknown
}

/// The inodes of the sockets in LISTEN state (`0A`) on `port`, from the text
/// of `/proc/net/tcp` or `/proc/net/tcp6`. Inode 0 (a socket being torn
/// down) is skipped.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn listening_inodes(table: &str, port: u16) -> Vec<u64> {
    table
        .lines()
        .skip(1)
        .filter_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            let local = fields.get(1)?;
            let local_port = u16::from_str_radix(local.rsplit(':').next()?, 16).ok()?;
            let inode: u64 = fields.get(9)?.parse().ok()?;
            (local_port == port && *fields.get(3)? == "0A" && inode != 0).then_some(inode)
        })
        .collect()
}

/// `socket:[12345]` -> 12345.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn socket_inode(link: &str) -> Option<u64> {
    link.strip_prefix("socket:[")?
        .strip_suffix(']')?
        .parse()
        .ok()
}

/// The explicit environment of every sidecar launch, applied on top of the
/// scrubbed inheritance in `ollama_spawn_thread` (explicit values win; neither
/// `OLLAMA_NO_CLOUD` nor `HOME` is on the inherited allowlist, so a user's own
/// value can neither reach nor override it).
///
/// `OLLAMA_NO_CLOUD=1` is Ollama's documented switch for its cloud features
/// (cloud models and web search; the log then says "Ollama cloud disabled:
/// true"). It is set so the sidecar makes no unrequested connection to
/// ollama.com (items.id=848, privacy floor member 2). The idle capture that
/// proves it was run on Ollama 0.40.13; items.id=985 repeats it on the
/// packaged bundle.
///
/// `HOME` is the sidecar's own directory (see [`sidecar_home`]). On Windows the
/// profile and temporary directories point into it too
/// ([`windows_home_env`]).
fn sidecar_env(port: u16, models_dir: &Path) -> Vec<(OsString, OsString)> {
    let home = sidecar_home(models_dir).into_os_string();
    let mut envs = vec![
        (
            OsString::from("OLLAMA_HOST"),
            OsString::from(format!("127.0.0.1:{port}")),
        ),
        (
            OsString::from("OLLAMA_MODELS"),
            models_dir.as_os_str().to_owned(),
        ),
        (OsString::from("OLLAMA_NO_CLOUD"), OsString::from("1")),
        // items.id=1035 (M-6): the origins allowed to call the sidecar from a
        // web page are QR's to set, never inherited. Ollama always adds its
        // built-in list (localhost, 127.0.0.1 and 0.0.0.0 on any port, and
        // app://, file://, tauri://, vscode-webview://, vscode-file://) and
        // this value can only add to it, so QR adds nothing beyond the
        // sidecar's own address.
        (
            OsString::from("OLLAMA_ORIGINS"),
            OsString::from(format!("http://127.0.0.1:{port}")),
        ),
    ];
    if cfg!(windows) {
        envs.extend(windows_home_env(Path::new(&home)));
    }
    envs.push((OsString::from("HOME"), home));
    envs
}

/// The sidecar's HOME: `ollama_home`, beside the models directory, so both sit
/// under QR's data root.
fn sidecar_home(models_dir: &Path) -> PathBuf {
    models_dir.with_file_name("ollama_home")
}

/// Where Windows programs look for a home and for temporary files, all under
/// the sidecar's HOME (items.id=1045). Ollama is a Go program and reads
/// `USERPROFILE` for its home directory.
fn windows_home_env(home: &Path) -> Vec<(OsString, OsString)> {
    let app_data = home.join("AppData");
    let temp = home.join("Temp");
    [
        ("USERPROFILE", home.to_path_buf()),
        ("APPDATA", app_data.join("Roaming")),
        ("LOCALAPPDATA", app_data.join("Local")),
        ("TEMP", temp.clone()),
        ("TMP", temp),
    ]
    .into_iter()
    .map(|(name, dir)| (OsString::from(name), dir.into_os_string()))
    .collect()
}

/// Creates the sidecar's HOME, readable by this user only on unix (it holds the
/// key pair Ollama generates). On Windows it also creates the directories of
/// [`windows_home_env`], which a program does not create for itself.
fn prepare_home(home: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(home)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(home, std::fs::Permissions::from_mode(0o700))?;
    }
    if cfg!(windows) {
        for (_, dir) in windows_home_env(home) {
            std::fs::create_dir_all(dir)?;
        }
    }
    Ok(())
}

/// Waits up to 2 s for a child to have exited, then reaps it. Returns whether
/// it did. Never blocks indefinitely: a child that `kill_process_group` did
/// not signal because it is not provably QR's own (an unreadable `exe()`, a
/// binary name outside the allowlist) is still running, and an unbounded
/// `wait()` on it would hang startup or shutdown. It is left alone and its
/// record is kept, so the next start can look at it again.
async fn reap_bounded(mut child: SpawnedChild) -> bool {
    for _ in 0..20 {
        if let Ok(Some(_)) = child.try_wait() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    log::warn!(
        "ollama_sidecar: pid {} is still running and was not signalled (not provably QR's \
         own) -- leaving it",
        child.pid
    );
    false
}

/// Polls, by actually attempting to bind `port` on `127.0.0.1` (and
/// immediately dropping the listener on success -- this only ever checks,
/// it never holds the port), until it's free or `timeout` elapses. Used
/// only right after a reclaim signalled something (items.id=586 fix-up):
/// confirmed empirically that the OS can take a moment after a process
/// dies before its listening port is actually rebindable. Returns `false`
/// (not an error) if `timeout` elapses with the port still held -- the
/// caller starts anyway and the port fallback absorbs a port that is still
/// busy.
async fn wait_for_port_free(port: u16, timeout: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if std::net::TcpListener::bind(("127.0.0.1", port)).is_ok() {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

// ---------------------------------------------------------------------------
// Platform helpers
// ---------------------------------------------------------------------------

/// The two files of the staged bundle the sidecar cannot run without.
#[derive(Debug, Clone, PartialEq, Eq)]
struct BundledOllama {
    binary: PathBuf,
    /// The llama.cpp server `serve` runs for every model it loads.
    runner: PathBuf,
}

impl BundledOllama {
    fn under(resource_dir: &Path) -> Self {
        let root = resource_dir.join("ollama");
        let exe = std::env::consts::EXE_SUFFIX;
        Self {
            binary: root.join("bin").join(format!("qr-ollama{exe}")),
            runner: root
                .join("lib")
                .join("ollama")
                .join(format!("llama-server{exe}")),
        }
    }
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.is_file() && meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        meta.is_file()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use crate::test_support::procs::{is_effectively_dead, named_sleeper, spawn_sleep_stub};
    use crate::test_support::DataRoot;
    #[cfg(unix)]
    use crate::test_support::KillGroupOnDrop;
    use std::net::TcpListener;

    #[test]
    fn the_sidecar_and_runner_sit_under_the_resource_ollama_directory() {
        let got = BundledOllama::under(Path::new("/app/res"));
        let exe = std::env::consts::EXE_SUFFIX;
        assert_eq!(
            got.binary,
            Path::new("/app/res/ollama/bin").join(format!("qr-ollama{exe}"))
        );
        assert_eq!(
            got.runner,
            Path::new("/app/res/ollama/lib/ollama").join(format!("llama-server{exe}"))
        );
    }

    #[test]
    fn port_candidates_are_the_ten_decided_ports() {
        assert_eq!(PORT_CANDIDATES.len(), 10);
        assert_eq!(PORT_CANDIDATES[0], 21434);
        assert_eq!(PORT_CANDIDATES[9], 21443);
        assert!(PORT_CANDIDATES.windows(2).all(|w| w[1] == w[0] + 1));
        assert!(!PORT_CANDIDATES.contains(&11434));
    }

    /// items.id=1045: Windows' home and temporary directories stay inside the
    /// sidecar's HOME.
    #[test]
    fn windows_home_env_stays_inside_the_sidecar_home() {
        let home = Path::new("/data/ollama_home");
        let got = windows_home_env(home);
        let names: Vec<&str> = got.iter().filter_map(|(k, _)| k.to_str()).collect();
        assert_eq!(
            names,
            ["USERPROFILE", "APPDATA", "LOCALAPPDATA", "TEMP", "TMP"]
        );
        assert!(got.iter().all(|(_, v)| Path::new(v).starts_with(home)));
    }

    /// items.id=848 and items.id=984: every launch gets exactly these
    /// variables (plus [`windows_home_env`] on Windows), with OLLAMA_HOST following the
    /// port being tried and HOME beside the models directory.
    #[test]
    fn sidecar_env_is_host_models_no_cloud_and_home_for_every_port() {
        let models = Path::new("/data/ollama_models");
        for port in PORT_CANDIDATES {
            let got: Vec<(String, String)> = sidecar_env(port, models)
                .into_iter()
                .map(|(k, v)| {
                    (
                        k.to_string_lossy().into_owned(),
                        v.to_string_lossy().into_owned(),
                    )
                })
                .filter(|(k, _)| {
                    !(cfg!(windows)
                        && windows_home_env(Path::new(""))
                            .iter()
                            .any(|(name, _)| name == k.as_str()))
                })
                .collect();
            assert_eq!(
                got,
                vec![
                    ("OLLAMA_HOST".to_owned(), format!("127.0.0.1:{port}")),
                    ("OLLAMA_MODELS".to_owned(), "/data/ollama_models".to_owned()),
                    ("OLLAMA_NO_CLOUD".to_owned(), "1".to_owned()),
                    (
                        "OLLAMA_ORIGINS".to_owned(),
                        format!("http://127.0.0.1:{port}")
                    ),
                    // Built with `join`, so the separator is the platform's:
                    // `/data\ollama_home` on Windows, `/data/ollama_home` elsewhere.
                    (
                        "HOME".to_owned(),
                        Path::new("/data")
                            .join("ollama_home")
                            .to_string_lossy()
                            .into_owned(),
                    ),
                ]
            );
        }
    }

    /// A free port from the OS's ephemeral range -- never one of
    /// [`PORT_CANDIDATES`], so no test ever binds or names 21434-21443.
    fn free_port() -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        assert!(!PORT_CANDIDATES.contains(&port));
        port
    }

    /// Holds a port by listening on it; the test's own listener.
    fn hold_port() -> (TcpListener, u16) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        assert!(!PORT_CANDIDATES.contains(&port));
        (listener, port)
    }

    /// Publishes a sidecar port for the test and withdraws it on drop, so a
    /// failed assertion cannot leave trust or a port behind.
    struct WithdrawOnDrop;

    impl Drop for WithdrawOnDrop {
        fn drop(&mut self) {
            withdraw_trust();
        }
    }

    // -- port() / publish_ready ------------------------------------------------

    #[tokio::test]
    async fn publish_ready_makes_port_and_trust_agree_and_withdraw_clears_both() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let _withdraw = WithdrawOnDrop;
        withdraw_trust();
        assert!(!is_trusted());
        assert_eq!(port(), PORT_CANDIDATES[0], "no sidecar yet: preferred port");

        publish_ready(PORT_CANDIDATES[3], std::process::id());
        assert!(is_trusted());
        assert_eq!(port(), PORT_CANDIDATES[3]);

        withdraw_trust();
        assert!(!is_trusted());
        assert_eq!(port(), PORT_CANDIDATES[0]);
    }

    /// NET-7: a call must never pass the trust check and then build its
    /// address from a different port (the preferred-port fallback after a
    /// withdraw, or a newer sidecar's port). Trust and port flip as fast as
    /// possible while another thread asks for the address.
    #[tokio::test]
    async fn trust_and_port_are_never_read_torn() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let _withdraw = WithdrawOnDrop;
        let target = PORT_CANDIDATES[5];
        let want = format!("http://127.0.0.1:{target}");
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flipper = {
            let stop = stop.clone();
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    publish_ready(target, std::process::id());
                    withdraw_trust();
                }
            })
        };
        let mut torn = 0u64;
        let mut trusted = 0u64;
        let started = std::time::Instant::now();
        while started.elapsed() < Duration::from_secs(2) {
            if let Some(url) = crate::providers::ollama_client::trusted_base_url() {
                trusted += 1;
                if url != want {
                    torn += 1;
                }
            }
        }
        stop.store(true, Ordering::Relaxed);
        flipper.join().unwrap();
        assert_eq!(
            torn, 0,
            "{torn} of {trusted} trusted reads named a port other than the trusted one"
        );
    }

    // -- try_start --------------------------------------------------------------

    /// A binary that exits immediately
    /// must fail fast, well inside the 5 s readiness window.
    #[cfg(unix)]
    #[tokio::test]
    async fn early_exiting_binary_fails_fast() {
        use std::os::unix::fs::PermissionsExt;
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let root = DataRoot::isolated();
        let dir = root.path();
        let script = dir.join("qr-ollama");
        std::fs::write(&script, "#!/bin/sh\nexit 1\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut sidecar = OllamaSidecar::with_ports(vec![free_port()]);
        let started = std::time::Instant::now();
        let attempt = sidecar
            .try_start(script.as_os_str(), dir, sidecar.ports[0])
            .await;
        let elapsed = started.elapsed();

        assert_eq!(attempt, Attempt::Exited);
        assert!(sidecar.child.is_none());
        assert!(
            crate::ollama_ownership::recorded_groups_for_test().is_empty(),
            "a failed attempt leaves no record"
        );
        assert!(elapsed < Duration::from_secs(3), "took {elapsed:?}");
    }

    #[tokio::test]
    async fn a_spawn_failure_stops_the_port_loop() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let root = DataRoot::isolated();
        let models = root.path().join("ollama_models");
        let mut sidecar = OllamaSidecar::with_ports(vec![free_port(), free_port()]);

        let got = sidecar
            .start_binary(&root.path().join("does-not-exist"), &models)
            .await;
        assert_eq!(got, Err(StartFailure::NoBinary));

        let not_executable = root.path().join("not-executable");
        std::fs::write(&not_executable, "plain text").unwrap();
        let got = sidecar.start_binary(&not_executable, &models).await;
        assert_eq!(got, Err(StartFailure::NoBinary), "spawn error, not a port");
    }

    /// items.id=668: the pidfile record exists while the sidecar is still
    /// starting, not only once it is ready.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_group_is_recorded_at_spawn_before_it_is_ready() {
        use std::os::unix::fs::PermissionsExt;
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let root = DataRoot::isolated();
        let dir = root.path();
        // Alive for a moment, never ready (no listener), then gone.
        let script = dir.join("qr-ollama");
        std::fs::write(&script, "#!/bin/sh\nsleep 1\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut sidecar = OllamaSidecar::with_ports(vec![free_port()]);
        let port = sidecar.ports[0];
        let (attempt, seen) =
            tokio::join!(sidecar.try_start(script.as_os_str(), dir, port), async {
                for _ in 0..40 {
                    let groups = crate::ollama_ownership::recorded_groups_for_test();
                    if !groups.is_empty() {
                        return groups;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                Vec::new()
            });

        assert_eq!(seen.len(), 1, "a record must exist while still starting");
        assert_eq!(seen[0].0 as libc::pid_t, seen[0].1, "pid == pgid");
        assert_eq!(attempt, Attempt::Exited);
        let _cleanup = KillGroupOnDrop(seen[0].1);
        assert!(crate::ollama_ownership::recorded_groups_for_test().is_empty());
    }

    // -- liveness_tick ----------------------------------------------------------

    /// items.id=586 plan amendment 2 (Jason): `liveness_tick` must flip
    /// `is_trusted()` false the moment the held child exits, not just once
    /// at startup. Deliberately does not go through `ensure_available`/
    /// `try_start` at all. `liveness_tick` itself doesn't care what the
    /// child is, so a plain `sleep` standing in for it exercises the same
    /// logic.
    #[cfg(unix)]
    #[tokio::test]
    async fn liveness_tick_flips_trust_false_when_child_exits() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        // items.id=663: a child that exited reaches the record cleanup,
        // whose get_data_root() no longer falls back to a relative path.
        let _root = DataRoot::isolated();
        let _withdraw = WithdrawOnDrop;
        let spawned = crate::ollama_spawn_thread::spawn_with_pdeathsig(
            "/bin/sh",
            vec!["-c".into(), "sleep 0.3".into()],
            vec![],
            None,
        )
        .await
        .expect("spawn should succeed");
        let _kill = KillGroupOnDrop(spawned.group);
        let mut sidecar = OllamaSidecar::with_ports(vec![]);
        sidecar.child = Some(spawned);
        publish_ready(free_port(), std::process::id());

        assert!(
            sidecar.liveness_tick().await,
            "child is still alive right after spawn"
        );
        assert!(is_trusted());

        tokio::time::sleep(Duration::from_millis(600)).await;
        assert!(
            !sidecar.liveness_tick().await,
            "child has exited by the time this tick runs"
        );
        assert!(sidecar.child.is_none());
        assert!(!is_trusted());
        assert_eq!(
            port(),
            PORT_CANDIDATES[0],
            "the active port is withdrawn too"
        );
    }

    #[tokio::test]
    async fn liveness_tick_false_immediately_with_no_child_held() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let _withdraw = WithdrawOnDrop;
        let mut sidecar = OllamaSidecar::new();
        publish_ready(free_port(), std::process::id());

        assert!(!sidecar.liveness_tick().await);
        assert!(!is_trusted());
    }

    /// items.id=668 (Jason's scope decision): `serve` crashes mid-session and
    /// leaves a runner behind. With the broad sweep gone the record is the
    /// only way back to that runner, so `liveness_tick` kills the held
    /// child's group (provable members) before it drops the record.
    #[cfg(unix)]
    #[tokio::test]
    async fn liveness_tick_kills_a_runner_left_behind_when_serve_dies() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let root = DataRoot::isolated();
        let _withdraw = WithdrawOnDrop;
        let runner_prog = named_sleeper(root.path(), "llama-server");

        // The `serve` stand-in: a group leader that exits on its own.
        let serve = crate::ollama_spawn_thread::spawn_with_pdeathsig(
            "/bin/sh",
            vec!["-c".into(), "sleep 1.5".into()],
            vec![],
            None,
        )
        .await
        .expect("spawn should succeed");
        let (pid, pgid) = (serve.pid, serve.group);
        let _kill = KillGroupOnDrop(pgid);
        crate::ollama_ownership::record_spawn(pid, &pgid);
        // Its runner: a provable member of the same group that outlives it.
        let runner = spawn_sleep_stub(&runner_prog, pgid, &[]);

        let mut sidecar = OllamaSidecar::with_ports(vec![]);
        sidecar.child = Some(serve);
        publish_ready(free_port(), std::process::id());
        assert!(sidecar.liveness_tick().await);
        assert!(!is_effectively_dead(runner.id()));

        tokio::time::sleep(Duration::from_millis(1900)).await;
        assert!(!sidecar.liveness_tick().await, "serve has exited");

        assert!(
            is_effectively_dead(runner.id()),
            "the runner of the exited serve must be killed"
        );
        assert!(!is_trusted());
        assert!(
            crate::ollama_ownership::recorded_groups_for_test().is_empty(),
            "nothing provable survived, so the record is dropped"
        );
    }

    // -- slow start: alive but silent (items.id=668) --------------------------

    /// A stand-in for a sidecar that is slow to start (ROCm discovery, say):
    /// it appends its pid to `launches` each time it is started, then stays
    /// alive without ever listening. Its pid is also its process group id.
    #[cfg(unix)]
    fn write_silent_stub(path: &Path, launches: &Path) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(
            path,
            format!("#!/bin/sh\necho $$ >> '{}'\nsleep 30\n", launches.display()),
        )
        .unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// Kill guards for every group the silent stub started (read back from
    /// its launch log), so a failed assertion cannot leave `sleep 30` behind.
    #[cfg(unix)]
    fn kill_launched(launches: &Path) -> (Vec<KillGroupOnDrop>, usize) {
        let pids: Vec<libc::pid_t> = std::fs::read_to_string(launches)
            .unwrap_or_default()
            .lines()
            .filter_map(|l| l.trim().parse().ok())
            .collect();
        let n = pids.len();
        (pids.into_iter().map(KillGroupOnDrop).collect(), n)
    }

    /// items.id=1091 (L-15): what the sidecar prints goes to its log file, not
    /// to QR's own stderr, and the next start moves that file aside.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_sidecar_output_goes_to_its_log_file() {
        use std::os::unix::fs::PermissionsExt;
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let root = DataRoot::isolated();
        let script = root.path().join("qr-ollama");
        std::fs::write(
            &script,
            "#!/bin/sh\necho to-stdout-$OLLAMA_HOST\necho to-stderr >&2\nexit 1\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let ports = vec![free_port(), free_port()];
        let mut sidecar = OllamaSidecar::with_ports(ports.clone());
        let models = root.path().join("ollama_models");
        let home = sidecar_home(&models);

        sidecar.start_binary(&script, &models).await.unwrap_err();
        let first = std::fs::read_to_string(ollama_log::path(&home)).unwrap();
        for port in &ports {
            assert!(
                first.contains(&format!("to-stdout-127.0.0.1:{port}")),
                "{first}"
            );
        }
        assert_eq!(first.matches("to-stderr").count(), 2, "{first}");

        sidecar.start_binary(&script, &models).await.unwrap_err();
        assert_eq!(
            std::fs::read_to_string(ollama_log::previous_path(&home)).unwrap(),
            first
        );
    }

    /// The liveness poll holds the log to its cap while the sidecar runs.
    #[cfg(unix)]
    #[tokio::test]
    async fn liveness_tick_caps_the_sidecar_log() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let root = DataRoot::isolated();
        let _withdraw = WithdrawOnDrop;
        let spawned = crate::ollama_spawn_thread::spawn_with_pdeathsig(
            "/bin/sh",
            vec!["-c".into(), "sleep 30".into()],
            vec![],
            None,
        )
        .await
        .expect("spawn should succeed");
        let _kill = KillGroupOnDrop(spawned.group);
        let mut sidecar = OllamaSidecar::with_ports(vec![]);
        sidecar.child = Some(spawned);
        sidecar.home = Some(root.path().to_path_buf());
        let log = ollama_log::path(root.path());
        std::fs::write(&log, vec![b'x'; ollama_log::CAP_BYTES as usize + 1]).unwrap();

        assert!(sidecar.liveness_tick().await);

        assert_eq!(std::fs::metadata(&log).unwrap().len(), 0);
    }

    /// A child that stays alive without answering for the whole window is
    /// stopped, and no further port is tried for that binary: only a child
    /// that EXITS means the port is not ours. Exactly one launch, the
    /// remaining ports untouched, and a bystander the test spawned (provable
    /// by name, its own group) is not signalled.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_live_but_silent_sidecar_is_stopped_and_no_other_port_is_tried() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let root = DataRoot::isolated();
        let launches = root.path().join("launches");
        let script = root.path().join("qr-ollama");
        write_silent_stub(&script, &launches);
        let bystander_prog = named_sleeper(root.path(), "llama-server");
        let bystander = spawn_sleep_stub(&bystander_prog, 0, &[]);
        let ports = vec![free_port(), free_port(), free_port()];
        let mut sidecar = OllamaSidecar::with_ports(ports.clone()).with_ready_probes(1);

        assert!(
            !is_effectively_dead(bystander.id()),
            "dead before the start"
        );
        let started = std::time::Instant::now();
        let got = sidecar
            .start_binary(&script, &root.path().join("ollama_models"))
            .await;
        let (_kill, launched) = kill_launched(&launches);

        assert_eq!(got, Err(StartFailure::TimedOut { port: ports[0] }));
        assert_eq!(launched, 1, "one attempt, the other ports are not tried");
        assert!(sidecar.child.is_none());
        // This stub is a shell script, so its exe is `sh`: not provable, never
        // signalled. It is therefore still running, and its record is kept
        // for the next start to look at (a provable child's is dropped; see
        // the failed-attempt tests above).
        assert_eq!(crate::ollama_ownership::recorded_groups_for_test().len(), 1);
        assert!(!is_effectively_dead(bystander.id()));
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the shortened window must keep this test fast: {:?}",
            started.elapsed()
        );
    }

    // -- the staged layout (items.id=984) --------------------------------------

    /// A resource directory laid out like the bundle, with `binary` copied in
    /// as the sidecar and, if `runner_mode` is given, a runner with that mode.
    #[cfg(unix)]
    fn staged_layout(resource_dir: &Path, binary: &Path, runner_mode: Option<u32>) {
        use std::os::unix::fs::PermissionsExt;
        let bundled = BundledOllama::under(resource_dir);
        std::fs::create_dir_all(bundled.binary.parent().unwrap()).unwrap();
        std::fs::create_dir_all(bundled.runner.parent().unwrap()).unwrap();
        std::fs::copy(binary, &bundled.binary).unwrap();
        if let Some(mode) = runner_mode {
            std::fs::write(&bundled.runner, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(&bundled.runner, std::fs::Permissions::from_mode(mode))
                .unwrap();
        }
    }

    /// `serve` answers its health check with no libraries beside it, so a
    /// bundle without a usable runner must never be spawned.
    #[cfg(unix)]
    #[tokio::test]
    async fn without_a_usable_runner_nothing_is_spawned() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let root = DataRoot::isolated();
        let working = write_stub_server(root.path());
        for (name, mode) in [("missing", None), ("not-executable", Some(0o644))] {
            let resources = root.path().join(name);
            staged_layout(&resources, &working, mode);
            let mut sidecar = OllamaSidecar::with_ports(vec![free_port()]);

            let got = sidecar
                .start_sidecar(&resources, &root.path().join("ollama_models"))
                .await;

            assert_eq!(
                got,
                Err(StartFailure::MissingRunner {
                    runner: BundledOllama::under(&resources).runner
                }),
                "{name}"
            );
            assert!(sidecar.child.is_none());
            assert!(crate::ollama_ownership::recorded_groups_for_test().is_empty());
        }
    }

    #[tokio::test]
    async fn without_a_bundled_binary_there_is_no_fallback() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let root = DataRoot::isolated();
        let mut sidecar = OllamaSidecar::with_ports(vec![free_port()]);

        let got = sidecar
            .start_sidecar(
                &root.path().join("no-resources"),
                &root.path().join("ollama_models"),
            )
            .await;

        assert_eq!(got, Err(StartFailure::NoBinary));
        assert!(crate::ollama_ownership::recorded_groups_for_test().is_empty());
    }

    /// A complete bundle comes up, with a private HOME beside the models.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_complete_bundle_starts_with_a_private_home() {
        use std::os::unix::fs::PermissionsExt;
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let root = DataRoot::isolated();
        let working = write_stub_server(root.path());
        let resources = root.path().join("resources");
        staged_layout(&resources, &working, Some(0o755));
        let port = free_port();
        let mut sidecar = OllamaSidecar::with_ports(vec![port]);

        let got = sidecar
            .start_sidecar(&resources, &root.path().join("ollama_models"))
            .await;
        let _kill = sidecar.child.as_ref().map(|c| KillGroupOnDrop(c.group));

        assert_eq!(got, Ok(port));
        let home = std::fs::metadata(root.path().join("ollama_home")).unwrap();
        assert!(home.is_dir());
        assert_eq!(home.permissions().mode() & 0o777, 0o700);
    }

    #[tokio::test]
    async fn an_unusable_home_stops_the_start() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let root = DataRoot::isolated();
        std::fs::write(root.path().join("ollama_home"), "a file, not a directory").unwrap();
        let mut sidecar = OllamaSidecar::with_ports(vec![free_port()]);

        let got = sidecar
            .start_binary(
                &root.path().join("never-spawned"),
                &root.path().join("ollama_models"),
            )
            .await;

        assert_eq!(got, Err(StartFailure::HomeUnavailable));
        assert!(crate::ollama_ownership::recorded_groups_for_test().is_empty());
    }

    // -- wait_for_ready re-check (items.id=616) ------------------------------

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    /// Serves exactly one HTTP request on a fresh loopback port: reads it,
    /// runs `before_reply`, then answers `200 {}`. Returns the port.
    fn one_shot_ok_server(before_reply: impl FnOnce() + Send + 'static) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            use std::io::{Read, Write};
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf);
                before_reply();
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                );
            }
        });
        port
    }

    /// PROC-6: something other than our child answers on the port while our
    /// child is still alive (still starting, not yet at its bind). The answer
    /// is not our sidecar's, so it must not make the port trusted.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn wait_for_ready_rejects_a_2xx_from_a_listener_that_is_not_the_child() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let mut child = crate::ollama_spawn_thread::spawn_with_pdeathsig(
            "/bin/sh",
            vec!["-c".into(), "sleep 30".into()],
            vec![],
            None,
        )
        .await
        .expect("spawn should succeed");
        let _kill = KillGroupOnDrop(child.group);
        let foreign = ForeignOkServer::start();
        let port = foreign.port;

        let ready = OllamaSidecar::wait_for_ready(&mut child, port, READY_PROBES).await;
        assert_ne!(
            ready,
            ReadyOutcome::Ready,
            "a foreign listener's 2xx was taken as our sidecar being ready"
        );
        assert_eq!(ready, ReadyOutcome::Foreign);
    }

    /// The child is alive at the first poll, then dies while the request is
    /// in flight, and only then does the (foreign) listener answer 200. No
    /// clock is involved: the server handler kills the child and blocks in
    /// `waitid(WNOWAIT)` until it has exited (leaving it for `try_wait` to
    /// reap), and only then replies, so the reply always arrives after the
    /// exit. `wait_for_ready` must say not ready.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn wait_for_ready_rejects_a_2xx_that_arrives_after_the_child_exited() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let mut child = crate::ollama_spawn_thread::spawn_with_pdeathsig(
            "/bin/sh",
            vec!["-c".into(), "sleep 30".into()],
            vec![],
            None,
        )
        .await
        .expect("spawn should succeed");
        let _kill = KillGroupOnDrop(child.group);
        let pid = child.pid;
        // The handler reports its kill/waitid results back here. A panic in
        // the handler thread drops the sender, so `recv` below errors and
        // the test fails instead of passing vacuously on the connection
        // that never got a reply.
        let (tx, rx) = std::sync::mpsc::channel::<(i32, i32)>();
        let port = one_shot_ok_server(move || unsafe {
            let kill_rc = libc::kill(pid as libc::pid_t, libc::SIGKILL);
            let mut info: libc::siginfo_t = std::mem::zeroed();
            let waitid_rc = libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOWAIT,
            );
            let _ = tx.send((kill_rc, waitid_rc));
        });

        let ready = OllamaSidecar::wait_for_ready(&mut child, port, READY_PROBES).await;
        let (kill_rc, waitid_rc) = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the server handler must have run to completion");
        assert_eq!(kill_rc, 0, "kill failed");
        assert_eq!(waitid_rc, 0, "waitid failed");
        assert_eq!(
            ready,
            ReadyOutcome::Exited,
            "a 2xx from the port must not count once our own child has exited"
        );
    }

    #[test]
    fn listening_inodes_reads_only_listeners_on_the_port() {
        let table = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 0100007F:2CB0 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 111 1 0 100 0 0 10 0
   1: 0100007F:2CB0 0100007F:9C40 01 00000000:00000000 00:00000000 00000000  1000        0 222 1 0 20 4 30 10 -1
   2: 00000000:2CB1 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 333 1 0 100 0 0 10 0
   3: 0100007F:2CB0 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 0 1 0 100 0 0 10 0
";
        assert_eq!(listening_inodes(table, 0x2CB0), vec![111]);
        assert_eq!(listening_inodes(table, 0x2CB1), vec![333]);
        assert!(listening_inodes(table, 1).is_empty());
        assert_eq!(socket_inode("socket:[111]"), Some(111));
        assert_eq!(socket_inode("pipe:[111]"), None);
    }

    /// PROC-6, the other side: our own stand-in `serve` binds the port and
    /// answers, and that is ready.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn wait_for_ready_accepts_the_child_s_own_listener() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let root = DataRoot::isolated();
        let stub = write_stub_server(root.path());
        let port = free_port();
        let mut child = crate::ollama_spawn_thread::spawn_with_pdeathsig(
            stub.as_os_str(),
            vec!["serve".into()],
            sidecar_env(port, &root.path().join("ollama_models")),
            None,
        )
        .await
        .expect("spawn should succeed");
        let _kill = KillGroupOnDrop(child.group);

        assert_eq!(
            OllamaSidecar::wait_for_ready(&mut child, port, READY_PROBES).await,
            ReadyOutcome::Ready
        );
    }

    // -- restart (PROC-7) -------------------------------------------------------

    /// A complete bundle around the python stand-in, a manager on two free
    /// ports, and fast timing.
    #[cfg(target_os = "linux")]
    fn supervised_fixture(
        root: &DataRoot,
    ) -> (PathBuf, tokio::sync::Mutex<OllamaSidecar>, SupervisePolicy) {
        let working = write_stub_server(root.path());
        let resources = root.path().join("resources");
        staged_layout(&resources, &working, Some(0o755));
        let sidecar = OllamaSidecar::with_ports(vec![free_port(), free_port()]);
        let policy = SupervisePolicy {
            poll_every: Duration::from_millis(50),
            first_restart_wait: Duration::from_millis(50),
            max_restart_wait: Duration::from_millis(200),
            ..SupervisePolicy::default()
        };
        (resources, tokio::sync::Mutex::new(sidecar), policy)
    }

    #[cfg(target_os = "linux")]
    /// Polls `check` every 50 ms until it is true or `limit` passes.
    async fn eventually(limit: Duration, mut check: impl AsyncFnMut() -> bool) -> bool {
        let deadline = tokio::time::Instant::now() + limit;
        while tokio::time::Instant::now() < deadline {
            if check().await {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        false
    }

    #[cfg(target_os = "linux")]
    async fn held_pid(sidecar: &tokio::sync::Mutex<OllamaSidecar>) -> Option<u32> {
        sidecar.lock().await.child.as_ref().map(|c| c.pid)
    }

    /// PROC-7: a sidecar that dies is started again, `get_health`'s source
    /// says so while it is down, and trust comes back with the new process.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_sidecar_that_dies_is_restarted() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let root = DataRoot::isolated();
        let (resources, sidecar, policy) = supervised_fixture(&root);
        let startup = tokio::sync::RwLock::new(SidecarStartup {
            source: OllamaSource::Unavailable,
            system_ollama_contention: false,
        });
        let sidecar = std::sync::Arc::new(sidecar);
        let startup = std::sync::Arc::new(startup);
        let task = {
            let (sidecar, startup) = (sidecar.clone(), startup.clone());
            tokio::spawn(async move { run_sidecar(&sidecar, &startup, &resources, policy).await })
        };
        let _abort = AbortOnDrop(task.abort_handle());

        let up = eventually(Duration::from_secs(30), async || {
            startup.read().await.source == OllamaSource::Sidecar
        })
        .await;
        assert!(up, "the first start never came up");
        let first = held_pid(&sidecar).await.expect("a child is held");
        let _kill_first = KillGroupOnDrop(first as libc::pid_t);
        unsafe { libc::kill(first as libc::pid_t, libc::SIGKILL) };

        let reported_down = eventually(Duration::from_secs(30), async || {
            startup.read().await.source == OllamaSource::Unavailable
        })
        .await;
        let restarted = eventually(Duration::from_secs(30), async || {
            matches!(held_pid(&sidecar).await, Some(pid) if pid != first) && is_trusted()
        })
        .await;
        if let Some(pid) = held_pid(&sidecar).await {
            let _kill_second = KillGroupOnDrop(pid as libc::pid_t);
            sidecar.lock().await.stop().await;
        }
        assert!(reported_down, "the source still said sidecar after it died");
        assert!(restarted, "the sidecar was not started again after it died");
    }

    /// items.id=598: `on_up` runs once when the sidecar first comes up and
    /// once more after it is restarted, each time with the sidecar trusted.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn on_up_runs_after_the_first_start_and_after_a_restart() {
        use std::sync::atomic::AtomicUsize;
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let root = DataRoot::isolated();
        let (resources, sidecar, policy) = supervised_fixture(&root);
        let startup = tokio::sync::RwLock::new(SidecarStartup {
            source: OllamaSource::Unavailable,
            system_ollama_contention: false,
        });
        let sidecar = std::sync::Arc::new(sidecar);
        let startup = std::sync::Arc::new(startup);
        let calls = std::sync::Arc::new(AtomicUsize::new(0));
        let trusted_at_call = std::sync::Arc::new(AtomicUsize::new(0));
        let task = {
            let (sidecar, startup) = (sidecar.clone(), startup.clone());
            let (calls, trusted_at_call) = (calls.clone(), trusted_at_call.clone());
            tokio::spawn(async move {
                let on_up = move || {
                    calls.fetch_add(1, Ordering::SeqCst);
                    if is_trusted() {
                        trusted_at_call.fetch_add(1, Ordering::SeqCst);
                    }
                };
                run_sidecar_with(&sidecar, &startup, &resources, policy, &on_up).await
            })
        };
        let _abort = AbortOnDrop(task.abort_handle());

        let first_up = eventually(Duration::from_secs(30), async || {
            calls.load(Ordering::SeqCst) == 1
        })
        .await;
        assert!(first_up, "on_up did not run after the first start");
        let first = held_pid(&sidecar).await.expect("a child is held");
        let _kill_first = KillGroupOnDrop(first as libc::pid_t);
        unsafe { libc::kill(first as libc::pid_t, libc::SIGKILL) };

        let again = eventually(Duration::from_secs(30), async || {
            calls.load(Ordering::SeqCst) == 2
        })
        .await;
        if let Some(pid) = held_pid(&sidecar).await {
            let _kill_second = KillGroupOnDrop(pid as libc::pid_t);
            sidecar.lock().await.stop().await;
        }
        assert!(again, "on_up did not run after the restart");
        assert_eq!(trusted_at_call.load(Ordering::SeqCst), 2);
    }

    /// Stacking guard (handoff 3, task 8): unloading the local models when
    /// the key leaves (efficiency review item 5) is not a crash to PROC-7's
    /// supervisor. The stand-in `serve` lists one loaded model and, on the
    /// `keep_alive: 0` request, stops its runner child the way Ollama stops
    /// `llama-server`. The same `serve` stays held, trusted and reported as
    /// the source, and nothing is restarted.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn unloading_the_models_is_not_a_crash_to_the_supervisor() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let root = DataRoot::isolated();
        let marker = root.path().join("unloaded");
        let working = write_stub_server(root.path());
        let script = std::fs::read_to_string(&working).unwrap();
        let script = script
            .replace(
                "import os, sys\n",
                "import os, sys, subprocess\nrunner = subprocess.Popen([\"sleep\", \"300\"])\n",
            )
            .replace(
                "body = b'{\"models\":[]}'",
                "body = b'{\"models\":[{\"name\":\"chat-model:8b\"}]}'",
            )
            .replace(
                "    def log_message(self, *args):\n",
                &format!(
                    "    def do_POST(self):\n\
                     \x20       length = int(self.headers.get(\"Content-Length\", \"0\"))\n\
                     \x20       request = self.rfile.read(length)\n\
                     \x20       if b'\"keep_alive\":0' in request.replace(b' ', b''):\n\
                     \x20           runner.kill()\n\
                     \x20           runner.wait()\n\
                     \x20           open({marker:?}, \"w\").write(\"unloaded\")\n\
                     \x20       body = b'{{\"done\":true}}'\n\
                     \x20       self.send_response(200)\n\
                     \x20       self.send_header(\"Content-Type\", \"application/json\")\n\
                     \x20       self.send_header(\"Content-Length\", str(len(body)))\n\
                     \x20       self.end_headers()\n\
                     \x20       self.wfile.write(body)\n\
                     \n\
                     \x20   def log_message(self, *args):\n",
                    marker = marker.display().to_string()
                ),
            );
        std::fs::write(&working, script).unwrap();
        let resources = root.path().join("resources");
        staged_layout(&resources, &working, Some(0o755));
        let sidecar = OllamaSidecar::with_ports(vec![free_port(), free_port()]);
        let policy = SupervisePolicy {
            poll_every: Duration::from_millis(50),
            first_restart_wait: Duration::from_millis(50),
            max_restart_wait: Duration::from_millis(200),
            ..SupervisePolicy::default()
        };
        let startup = std::sync::Arc::new(tokio::sync::RwLock::new(SidecarStartup {
            source: OllamaSource::Unavailable,
            system_ollama_contention: false,
        }));
        let sidecar = std::sync::Arc::new(tokio::sync::Mutex::new(sidecar));
        let task = {
            let (sidecar, startup) = (sidecar.clone(), startup.clone());
            tokio::spawn(async move { run_sidecar(&sidecar, &startup, &resources, policy).await })
        };
        let _abort = AbortOnDrop(task.abort_handle());
        let up = eventually(Duration::from_secs(30), async || {
            startup.read().await.source == OllamaSource::Sidecar
        })
        .await;
        assert!(up, "the first start never came up");
        let first = held_pid(&sidecar).await.expect("a child is held");
        let _kill_first = KillGroupOnDrop(first as libc::pid_t);

        let unloaded = crate::providers::ollama_client::OllamaClient::new()
            .unload_loaded_models()
            .await;
        // Twenty liveness polls.
        tokio::time::sleep(Duration::from_millis(1000)).await;
        let held = held_pid(&sidecar).await;
        let source_is_sidecar = startup.read().await.source == OllamaSource::Sidecar;
        let trusted = is_trusted();
        let finished = task.is_finished();
        sidecar.lock().await.stop().await;

        assert_eq!(
            held,
            Some(first),
            "the sidecar was replaced after an unload"
        );
        assert!(source_is_sidecar, "the source said down after an unload");
        assert!(trusted, "trust was withdrawn after an unload");
        assert!(!finished, "the supervisor stopped after an unload");
        assert_eq!(unloaded, 1, "the one loaded model was unloaded");
        assert!(marker.exists(), "the stand-in never saw keep_alive 0");
    }

    /// PROC-7: restarts are bounded. A sidecar that keeps dying is given up
    /// after the last restart, and stays down.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_sidecar_that_keeps_dying_is_given_up_after_the_last_restart() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let root = DataRoot::isolated();
        let (resources, sidecar, policy) = supervised_fixture(&root);
        let startup = tokio::sync::RwLock::new(SidecarStartup {
            source: OllamaSource::Unavailable,
            system_ollama_contention: false,
        });
        let sidecar = std::sync::Arc::new(sidecar);
        let task = {
            let sidecar = sidecar.clone();
            tokio::spawn(async move { run_sidecar(&sidecar, &startup, &resources, policy).await })
        };
        let _abort = AbortOnDrop(task.abort_handle());

        let mut killed = Vec::new();
        let gave_up = eventually(Duration::from_secs(90), async || {
            if let Some(pid) = held_pid(&sidecar).await {
                if !killed.contains(&pid) {
                    killed.push(pid);
                    unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
                }
            }
            task.is_finished()
        })
        .await;
        for &pid in &killed {
            drop(KillGroupOnDrop(pid as libc::pid_t));
        }
        assert!(
            gave_up,
            "the supervisor never gave up (started {} times)",
            killed.len()
        );
        assert_eq!(
            killed.len() as u32,
            1 + MAX_RESTARTS,
            "one start and MAX_RESTARTS restarts"
        );
        assert!(!is_trusted());
    }

    /// PROC-7: after `stop()` (the window closing) nothing is restarted.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_stopped_sidecar_is_not_restarted() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let root = DataRoot::isolated();
        let (resources, sidecar, policy) = supervised_fixture(&root);
        let startup = std::sync::Arc::new(tokio::sync::RwLock::new(SidecarStartup {
            source: OllamaSource::Unavailable,
            system_ollama_contention: false,
        }));
        let sidecar = std::sync::Arc::new(sidecar);
        let task = {
            let (sidecar, startup) = (sidecar.clone(), startup.clone());
            tokio::spawn(async move { run_sidecar(&sidecar, &startup, &resources, policy).await })
        };
        let _abort = AbortOnDrop(task.abort_handle());
        let up = eventually(Duration::from_secs(30), async || {
            startup.read().await.source == OllamaSource::Sidecar
        })
        .await;
        assert!(up, "the first start never came up");
        let first = held_pid(&sidecar).await.expect("a child is held");
        let _kill_first = KillGroupOnDrop(first as libc::pid_t);

        sidecar.lock().await.stop().await;

        let finished = eventually(Duration::from_secs(30), async || task.is_finished()).await;
        assert!(finished, "the supervisor kept running after stop()");
        assert!(
            held_pid(&sidecar).await.is_none(),
            "a new sidecar was started after stop()"
        );
    }

    /// PROC-7: a cold start slower than the readiness window gets one more
    /// try with a longer window.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_slow_first_start_is_tried_again_with_a_longer_window() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let root = DataRoot::isolated();
        // The stand-in waits 1.5 s before it binds; the normal window here
        // is one probe (0.5 s), the longer one the policy's default. Its
        // interpreter is a copy of python3 named `qr-ollama`, so the timed-out
        // first child is provably QR's own and is stopped like the real
        // binary would be, rather than binding the port later.
        let working = write_stub_server(root.path());
        let bin = root.path().join("interpreter");
        std::fs::create_dir_all(&bin).unwrap();
        let interpreter =
            crate::test_support::procs::named_copy(&bin, "/usr/bin/python3", "qr-ollama");
        let script = std::fs::read_to_string(&working).unwrap();
        std::fs::write(
            &working,
            script
                .replace(
                    "#!/usr/bin/env python3",
                    &format!("#!{}", interpreter.display()),
                )
                .replace("host, port =", "import time\ntime.sleep(1.5)\nhost, port ="),
        )
        .unwrap();
        let resources = root.path().join("resources");
        staged_layout(&resources, &working, Some(0o755));
        let sidecar = tokio::sync::Mutex::new(
            OllamaSidecar::with_ports(vec![free_port()]).with_ready_probes(1),
        );
        let startup = tokio::sync::RwLock::new(SidecarStartup {
            source: OllamaSource::Unavailable,
            system_ollama_contention: false,
        });
        let policy = SupervisePolicy {
            poll_every: Duration::from_millis(50),
            ..SupervisePolicy::default()
        };
        let sidecar = std::sync::Arc::new(sidecar);
        let startup = std::sync::Arc::new(startup);
        let task = {
            let (sidecar, startup) = (sidecar.clone(), startup.clone());
            tokio::spawn(async move { run_sidecar(&sidecar, &startup, &resources, policy).await })
        };
        let _abort = AbortOnDrop(task.abort_handle());

        let up = eventually(Duration::from_secs(30), async || {
            startup.read().await.source == OllamaSource::Sidecar
        })
        .await;
        if let Some(pid) = held_pid(&sidecar).await {
            let _kill = KillGroupOnDrop(pid as libc::pid_t);
            sidecar.lock().await.stop().await;
        }
        assert!(up, "a slow first start was not tried again");
    }

    #[cfg(target_os = "linux")]
    struct AbortOnDrop(tokio::task::AbortHandle);

    #[cfg(target_os = "linux")]
    impl Drop for AbortOnDrop {
        fn drop(&mut self) {
            self.0.abort();
        }
    }

    // -- port fallback (items.id=668) ------------------------------------------

    /// A stand-in for `qr-ollama serve`: binds `OLLAMA_HOST`, answers
    /// `/api/tags`, and exits 1 if it cannot bind -- like Ollama does.
    /// Needs `python3`; the test fails loudly if it is missing, never skips.
    #[cfg(unix)]
    fn write_stub_server(dir: &Path) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let probe = std::process::Command::new("python3")
            .arg("--version")
            .output();
        assert!(
            probe.is_ok_and(|o| o.status.success()),
            "python3 is required by the sidecar port-fallback tests (a stand-in for \
             `qr-ollama serve` that really binds OLLAMA_HOST); install python3"
        );
        let script = dir.join("qr-ollama");
        std::fs::write(
            &script,
            r#"#!/usr/bin/env python3
import os, sys
import socketserver
from http.server import BaseHTTPRequestHandler, HTTPServer

host, port = os.environ["OLLAMA_HOST"].rsplit(":", 1)

class Handler(BaseHTTPRequestHandler):
    def do_GET(self):
        body = b'{"models":[]}'
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *args):
        pass

class Server(HTTPServer):
    # HTTPServer.server_bind looks the address's name up (socket.getfqdn)
    # between bind and listen. On the macOS CI runner that outlasted the whole
    # readiness window, so the name is taken from the address instead.
    def server_bind(self):
        socketserver.TCPServer.server_bind(self)
        self.server_name, self.server_port = self.server_address[:2]

try:
    server = Server((host, int(port)), Handler)
except OSError as e:
    print("Error: listen tcp %s:%s: %s" % (host, port, e), file=sys.stderr)
    sys.exit(1)
server.serve_forever()
"#,
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        script
    }

    /// With a listener on the first port, the sidecar comes up on the next.
    #[cfg(unix)]
    #[tokio::test]
    async fn comes_up_on_the_next_port_when_the_first_is_busy() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let root = DataRoot::isolated();
        let stub = write_stub_server(root.path());
        let (_held, busy) = hold_port();
        let free = free_port();
        let mut sidecar = OllamaSidecar::with_ports(vec![busy, free]);

        let got = sidecar
            .start_binary(&stub, &root.path().join("ollama_models"))
            .await;
        let _kill = sidecar.child.as_ref().map(|c| KillGroupOnDrop(c.group));

        assert_eq!(got, Ok(free));
        assert!(sidecar.child.is_some());
    }

    /// Every port busy: an error naming the ports tried, no child held, no
    /// signal sent. A bystander the test itself spawned (provable by name,
    /// in a group of its own) stays alive.
    #[cfg(unix)]
    #[tokio::test]
    async fn all_ports_busy_is_an_error_and_nothing_is_signalled() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let root = DataRoot::isolated();
        let stub = write_stub_server(root.path());
        let bystander_prog = named_sleeper(root.path(), "llama-server");
        let bystander = spawn_sleep_stub(&bystander_prog, 0, &[]);
        let (_h1, p1) = hold_port();
        let (_h2, p2) = hold_port();
        let (_h3, p3) = hold_port();
        let mut sidecar = OllamaSidecar::with_ports(vec![p1, p2, p3]);
        assert!(
            !is_effectively_dead(bystander.id()),
            "dead before the start"
        );

        let got = sidecar
            .start_binary(&stub, &root.path().join("ollama_models"))
            .await;

        assert_eq!(
            got,
            Err(StartFailure::PortsExhausted {
                tried: vec![p1, p2, p3]
            })
        );
        assert!(sidecar.child.is_none());
        assert!(!is_effectively_dead(bystander.id()));
        assert!(crate::ollama_ownership::recorded_groups_for_test().is_empty());
    }

    #[cfg(unix)]
    /// Answers `200 {}` to every request on a fresh loopback port until the
    /// returned guard drops: a foreign process holding a candidate port.
    struct ForeignOkServer {
        port: u16,
        stop: std::sync::Arc<AtomicBool>,
    }

    #[cfg(unix)]
    impl ForeignOkServer {
        fn start() -> Self {
            use std::io::{Read, Write};
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let port = listener.local_addr().unwrap().port();
            let stop = std::sync::Arc::new(AtomicBool::new(false));
            let flag = stop.clone();
            std::thread::spawn(move || {
                while !flag.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let _ = stream.set_nonblocking(false);
                            let mut buf = [0u8; 1024];
                            let _ = stream.read(&mut buf);
                            let _ = stream.write_all(
                                b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                            );
                        }
                        Err(_) => std::thread::sleep(Duration::from_millis(10)),
                    }
                }
            });
            Self { port, stop }
        }
    }

    #[cfg(unix)]
    impl Drop for ForeignOkServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
        }
    }

    /// A foreign listener that answers `/api/tags` with 200 on a candidate
    /// port while our child died on the bind failure is not the sidecar: the
    /// port is rejected and the next one used.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_foreign_listener_answering_while_our_child_died_is_rejected() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let root = DataRoot::isolated();
        let stub = write_stub_server(root.path());
        let foreign = ForeignOkServer::start();
        let free = free_port();
        let mut sidecar = OllamaSidecar::with_ports(vec![foreign.port, free]);

        let got = sidecar
            .start_binary(&stub, &root.path().join("ollama_models"))
            .await;
        let _kill = sidecar.child.as_ref().map(|c| KillGroupOnDrop(c.group));

        assert_eq!(
            got,
            Ok(free),
            "the foreign answer on the first port is not ours"
        );
    }

    // -- wait_for_port_free (items.id=586 fix-up) ----------------------------

    #[tokio::test]
    async fn wait_for_port_free_returns_true_immediately_when_already_free() {
        // Port 0 asks the OS to assign an ephemeral port, bind it, then
        // immediately drop the listener -- the exact port number is then
        // free (vanishingly unlikely to be grabbed by anything else in
        // this test's own brief lifetime).
        let port = free_port();

        let started = std::time::Instant::now();
        assert!(wait_for_port_free(port, Duration::from_secs(3)).await);
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "should return almost immediately when the port is already free"
        );
    }

    #[tokio::test]
    async fn wait_for_port_free_detects_release_within_the_timeout() {
        let (listener, port) = hold_port();

        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            drop(listener);
        });

        let started = std::time::Instant::now();
        assert!(wait_for_port_free(port, Duration::from_secs(3)).await);
        assert!(
            started.elapsed() >= Duration::from_millis(300),
            "should not report free before the listener was actually dropped"
        );
    }

    #[tokio::test]
    async fn wait_for_port_free_times_out_when_held_throughout() {
        let (listener, port) = hold_port();

        let started = std::time::Instant::now();
        assert!(!wait_for_port_free(port, Duration::from_millis(500)).await);
        assert!(started.elapsed() >= Duration::from_millis(500));
        drop(listener);
    }
}
