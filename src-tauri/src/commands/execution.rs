// src-tauri/src/commands/execution.rs
//
// Group 1 — Focus execution.
// Commands: submit_focus_run, get_run_output, cancel_run, resume_run.
//
// submit_focus_run: runs Phase 1 (LOAD) and Phase 2 (AUTHORIZE) synchronously
//   to obtain a valid run_id, then spawns execute_full() in a background task.
//   Progress arrives via run_status_update push events (fired from lifecycle.rs).
//   Failures inside execute_full() are logged and surfaced as push events there.
// get_run_output: polls output_store for a completed run's output.
//   Returns "not_found" if the run has not yet produced output.
// cancel_run: stops a run that is live in this process (trips its lease's
//   stop token, so it ends cancelled with no further model call, items.id=816),
//   then writes status='cancelled' to focus_runs and deletes the run's
//   snapshots via cancel_focus_run() (D6-352). The owner is the signed-in
//   session user, never the client-supplied user_id; a foreign and an unknown
//   run give the same RunNotFound error and stop nothing. No-op if already
//   terminal. A run not live here (parked awaiting_user) is only marked.
// resume_run: routes by focus_run status. For awaiting_extract_confirm:
//   crash-recovery replay, then re-emit if pending > 0, or not_implemented
//   if pending == 0 (output() is owned by submit_extract_confirm, not here).
//   complete/cancelled/failed: distinct "run_already_finished" error (terminal,
//   nothing to resume). awaiting_feedback: distinct "no_resume_needed" error
//   (output already saved, Phase 6 feedback out of scope). awaiting_user/
//   paused/running/initializing (items.id=245): rehydrate_focus_run() rebuilds
//   a live FocusRun from focus_runs.user_input + the latest focus_run_snapshots
//   row + a fresh PersonalTrack fetch, then resume_execution() promotes it to
//   'running' and continues execute() from current_step -- spawned in the
//   background, same fire-and-forget shape as submit_focus_run (see resume_run()'s
//   own doc comment).
//
// Lifecycle ownership for awaiting_extract_confirm (item 20):
//   resume_run() = crash recovery + UI rehydration only.
//   The transition awaiting_extract_confirm -> output() -> complete is owned
//   by submit_extract_confirm (commands/consent.rs) while the original FocusRun
//   actor is still resident. resume_run() never calls output().
//   Full snapshot replay for resume_run() is deferred post-Release-1.
//
// is_fast_lane: always false at IPC boundary (Phase 2 "Promote to Focus"
//   pre-population per CLAUDE.md). Oracle default: False.
//
// State injection:
//   app_handle: tauri::AppHandle — auto-injected by Tauri.
//   scheduler: tauri::State<Arc<ConductorScheduler>> — registered at startup.

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use specta::Type;
use tauri::State;

use crate::auth::registry::{key_hex, KeyRegistry};
use crate::conductor::concurrency::ConductorScheduler;
use crate::conductor::lifecycle::{rehydrate_focus_run, FocusRun, LifecycleError, PlanGate};
use crate::conductor::plan_memory::PlanMemory;
use crate::conductor::reentry::ReentryError;
use crate::conductor::run_plan::RunPlan;
use crate::persistence::output_store;

// ---------------------------------------------------------------------------
// Request / response structs
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize, Type)]
pub struct SubmitFocusRunRequest {
    pub focus_id: String,
    pub user_input: String,
    /// items.id=638: never read from the webview; the command fills it from
    /// the session before anything else.
    #[serde(skip)]
    pub user_id: String,
    pub persona_id: String,
    pub topic_id: Option<String>,
    /// entity_facts.id values the user approved via the pre-Focus-start
    /// cross-Persona confirmation flow (decisions.id=546, decisions.id=639,
    /// items.id=27) -- obtained by calling
    /// commands::consent::get_pending_cross_persona_confirmations() before
    /// this command. Any cross_persona_export=true fact whose id is absent
    /// here is omitted from context, not blocked (declined-or-unasked case).
    /// Empty vec is valid -- most runs have no pending cross-Persona facts.
    pub confirmed_cross_persona_fact_ids: Vec<String>,
    /// items.id=901 (the run plan): the opaque token get_run_plan returned for THIS run's
    /// offer, when the user has approved it (approve_run_plan). A run with no chat has no
    /// chat to hang an approval on, so the approval is named by this token, taken and
    /// consumed by the run that presents it. It names an approval the user made in this
    /// session; it grants nothing by itself (the run still recomputes the plan and verifies
    /// the approval against it). None for a Focus with no model block and for a first call.
    pub plan_token: Option<String>,
}

/// items.id=901: the stable error string of a run start that needs a plan approval it
/// does not have (approve-then-call-again, the shape of API Chat's ReviewRequired). The
/// frontend reads the offer with get_run_plan, approves with approve_run_plan and calls
/// again. Pinned by a test like API Chat's stop codes.
pub const PLAN_REQUIRED_CODE: &str = "plan_required";

pub(crate) fn plan_required_error() -> String {
    PLAN_REQUIRED_CODE.to_owned()
}

/// What starting a run produced (items.id=901): the authorized run, or the plan it needs
/// approved first. In the second case NOTHING was written (no focus_runs row), so there is
/// nothing to clean up and no run is parked for the plan.
pub(crate) enum LoadOutcome {
    Ready(Box<FocusRun>),
    /// The plan the run needs approved. The commands answer `plan_required` and do not
    /// read it: the screen reads the same offer with get_run_plan (a later stage), which
    /// recomputes it, so a stale copy is never shown.
    #[allow(dead_code)]
    PlanRequired(Box<RunPlan>),
}

#[derive(Debug, Serialize, Type)]
pub struct SubmitFocusRunResponse {
    pub run_id: String,
}

#[derive(Debug, Serialize, Type)]
pub struct GetRunOutputResponse {
    pub content: String,
    pub output_type: String,
    pub sensitivity: String,
}

#[derive(Debug, Deserialize, Type)]
pub struct ResumeRunRequest {
    pub run_id: String,
    /// items.id=638: never read from the webview; the command fills it from
    /// the session before anything else.
    #[serde(skip)]
    pub user_id: String,
    pub persona_id: String,
}

#[derive(Debug, Deserialize, Type)]
pub struct ReenterStepRequest {
    pub run_id: String,
    pub target_action_id: String,
    /// items.id=638: never read from the webview; the command fills it from
    /// the session before anything else.
    #[serde(skip)]
    pub user_id: String,
    pub persona_id: String,
}

#[derive(Debug, Serialize, Type)]
pub struct ReenterStepResponse {
    pub run_id: String,
    // u32, not usize: specta-typescript forbids exporting BigInt-style
    // types (usize/isize/i64/u64/i128/u128) across the IPC boundary to
    // avoid TS precision loss. A step index safely fits u32.
    pub resume_from_index: u32,
    pub discarded_action_ids: Vec<String>,
    pub stale_output_vars: Vec<String>,
}

// ---------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------

/// Shared LOAD+AUTHORIZE core of submit_focus_run, factored out so callers
/// besides the plain submit_focus_run IPC command (namely
/// commands::messages::send_message, items.id=245-ish) can retain ownership
/// of the constructed, authorized `FocusRun` across the execute_full() await
/// instead of only getting back a bare run_id -- e.g. to write the run's
/// eventual output into a different store once generation completes.
/// submit_focus_run itself doesn't need this: it fires execute_full() and
/// forgets it, relying entirely on push events for progress.
///
/// key_hex is a separate parameter, not a SubmitFocusRunRequest field
/// (items.id=268): this fn isn't a #[tauri::command] itself, so it can't
/// take State<KeyRegistry> directly -- each of its two command-layer callers
/// (submit_focus_run, commands::messages::send_message) derives key_hex from
/// KeyRegistry and passes the owned String in here.
///
/// crisis_detected follows the same pattern for the same reason
/// (decisions.id=607, items.id=265): each caller runs
/// conductor::crisis::detect() on the actual fresh user turn it has on hand
/// (request.user_input here; commands::messages::send_message uses its raw
/// `content` param, not the blended history window it builds from it) and
/// passes the result in. It is deliberately NOT a SubmitFocusRunRequest
/// field -- that DTO is deserialized directly from the frontend, and this
/// safety floor must always be server-computed from the real text, never
/// trusted from the client.
///
/// `bound` (items.id=716) is the provider and model an API Chat run is bound
/// to. It is set before AUTHORIZE because authorize builds the failure handler
/// from provider resolution. Every other caller passes None.
///
/// `context_key` (items.id=886, decisions.id=939 section 2) is the chat the run
/// belongs to: the key of its session variables and one-time write latch. It is
/// a parameter here, passed by each server-side caller from the chat it has
/// already resolved, and deliberately NOT a SubmitFocusRunRequest field: that
/// DTO is deserialized from the frontend, and a client must never choose which
/// chat's session state a run reads. None for a run with no chat.
///
/// `external_input` (items.id=883, decisions.id=937 point 3) is the user-turns-only text an
/// external step receives for {user_input}. Server-side only, like `bound`, and a parameter
/// (not a DTO field) because the focus_runs row is written inside this call and must store
/// it. send_message passes build_user_turns_prompt, API Chat its same-producer history, and
/// every caller with no history passes None (it then equals `user_input`).
///
/// items.id=778: the caller holds the run's writer lease (taken before anything
/// was written) across this call and moves it into `run.lease` afterwards, so
/// the run keeps it until it is dropped. If LOAD or AUTHORIZE fails the lease
/// is dropped with the error.
///
/// items.id=901 (the run plan): between the authorization checks and the write of the
/// focus_runs row the PLAN GATE runs (FocusRun::plan_gate). A Focus with a model block that
/// may go hosted and has no verified approval returns LoadOutcome::PlanRequired and writes
/// nothing. `plan_memory` is the memory-only home the gate reads an approval from; the
/// request's `plan_token` names the approval of a run with no chat.
// 8 arguments: the Tauri-injected state, the caller's key, crisis flag, API Chat
// binding and chat key, and the request. Bundling them would hide which are
// server-side (never the DTO), which is the point of the signature.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn load_and_authorize_run(
    app_handle: tauri::AppHandle,
    scheduler: tauri::State<'_, Arc<ConductorScheduler>>,
    pool: tauri::State<'_, sqlx::SqlitePool>,
    key_hex: String,
    crisis_detected: bool,
    bound: Option<crate::api_chat::BoundDestination>,
    context_key: Option<String>,
    plan_memory: PlanMemory,
    external_input: Option<String>,
    request: SubmitFocusRunRequest,
) -> Result<LoadOutcome, String> {
    let plan_token = request.plan_token.clone();
    let scheduler = Arc::clone(&*scheduler);
    let confirmed_cross_persona_fact_ids: std::collections::HashSet<String> = request
        .confirmed_cross_persona_fact_ids
        .into_iter()
        .collect();

    // Default type param (FocusRun<L = SqliteDisclosureLogger>) does not
    // resolve through full inference at a plain `let` binding -- explicit
    // annotation needed here (items.id=173). Production always wants the
    // concrete, disclosure_log-table-backed logger, so this IS the default;
    // the annotation exists to satisfy the type checker, not to make a
    // different choice than what the default already expresses.
    let mut run: FocusRun = FocusRun::new(
        request.user_id,
        request.persona_id,
        request.focus_id,
        pool.inner().clone(),
        scheduler,
        request.user_input,
        false, // is_fast_lane: always false at IPC boundary
        Some(key_hex),
        request.topic_id,
        confirmed_cross_persona_fact_ids,
        Some(app_handle),
    );
    // items.id=883: the text an external render inserts for {user_input}, set BEFORE
    // the focus_runs row is written so the stored copy is this one and never the full
    // window. None = a run with no history (the default, its own typed text).
    if let Some(external) = external_input {
        run.external_input = external;
    }
    run.crisis_floor_triggered = crisis_detected;
    run.chat_binding = bound;
    run.context_key = context_key;
    run.plan_memory = Some(plan_memory);
    run.plan_token = plan_token;
    // A user started this run from the app (items.id=710): attended.
    run.attendance = crate::spend::gate::RunAttendance::Attended;

    // Phase 1 LOAD and Phase 2 AUTHORIZE run synchronously before returning,
    // guaranteeing a valid run_id is available to the caller. AUTHORIZE is its two halves
    // (authorize() is exactly these two calls in this order), with the plan gate between
    // them: the focus_runs row is written only for a run that may start.
    run.load().await.map_err(|e| e.to_string())?;
    run.authorize_checks().await.map_err(|e| e.to_string())?;
    match run.plan_gate().await.map_err(|e| e.to_string())? {
        PlanGate::Required(plan) => return Ok(LoadOutcome::PlanRequired(plan)),
        PlanGate::Proceed => {}
    }
    run.open_record().await.map_err(|e| e.to_string())?;

    Ok(LoadOutcome::Ready(Box::new(run)))
}

/// The plan preflight of a chat send (items.id=901): run BEFORE the user's turn is saved,
/// so a plan that needs approval is refused without a turn that the call-again would then
/// duplicate. It is the same plan gate, over a throwaway run built from the same inputs, and
/// it writes nothing and consumes nothing (a chat reads its approval, it never takes a token).
///
/// A Focus with no model block costs ONE indexed read of shared.db (focus_has_model_block)
/// and nothing else: no Focus is loaded, no database of the persona is opened, no plan is
/// built. Any error other than PlanRequired is left for the real start to report as it
/// always has, so this adds no new failure to a send.
// 8 arguments, as load_and_authorize_run: the server-side state and the caller's ids, none
// of them the request DTO.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn plan_preflight(
    scheduler: Arc<ConductorScheduler>,
    pool: sqlx::SqlitePool,
    plan_memory: PlanMemory,
    key_hex: String,
    user_id: String,
    persona_id: String,
    focus_id: String,
    context_key: String,
) -> Result<(), String> {
    // A read that fails is answered by running the full preflight.
    if let Ok(false) = crate::conductor::lifecycle::focus_has_model_block(&pool, &focus_id).await {
        return Ok(());
    }
    let mut run = plan_probe_run(
        scheduler,
        pool,
        plan_memory,
        key_hex,
        user_id,
        persona_id,
        focus_id,
        Some(context_key),
    );
    match run.load().await {
        Ok(()) => {}
        // items.id=1105: refused here, before the turn is saved.
        Err(e @ LifecycleError::WritingModelNeeded) => return Err(e.to_string()),
        Err(_) => return Ok(()),
    }
    if run.authorize_checks().await.is_err() {
        return Ok(());
    }
    match run.plan_gate().await {
        Ok(PlanGate::Required(_)) => Err(plan_required_error()),
        // Proceed, or an error the real start will report itself.
        _ => Ok(()),
    }
}

/// A throwaway FocusRun built exactly as the plan preflight and get_run_plan need it
/// (items.id=901): the same inputs as the real start, no user input, no topic, no binding,
/// no plan token. ONE constructor, so the plan a screen is shown and the plan the run
/// recomputes come from the same inputs and so have the same digest. `context_key` is the
/// chat's (its launch answers are read), or None for a run with no chat. The caller runs
/// load() and authorize_checks(); nothing is written by building it.
// 8 arguments, as plan_preflight: the server-side state and the caller's ids.
#[allow(clippy::too_many_arguments)]
pub(crate) fn plan_probe_run(
    scheduler: Arc<ConductorScheduler>,
    pool: sqlx::SqlitePool,
    plan_memory: PlanMemory,
    key_hex: String,
    user_id: String,
    persona_id: String,
    focus_id: String,
    context_key: Option<String>,
) -> FocusRun {
    let mut run: FocusRun = FocusRun::new(
        user_id,
        persona_id,
        focus_id,
        pool,
        scheduler,
        String::new(),
        false,
        Some(key_hex),
        None,
        std::collections::HashSet::new(),
        None,
    );
    run.context_key = context_key;
    run.plan_memory = Some(plan_memory);
    run
}

#[tauri::command]
#[specta::specta]
pub async fn submit_focus_run(
    app_handle: tauri::AppHandle,
    scheduler: tauri::State<'_, Arc<ConductorScheduler>>,
    pool: tauri::State<'_, sqlx::SqlitePool>,
    key_registry: State<'_, KeyRegistry>,
    plan_memory: State<'_, PlanMemory>,
    request: SubmitFocusRunRequest,
) -> Result<SubmitFocusRunResponse, String> {
    // items.id=1105: nothing else goes here (crisis_refusal). The body may refuse.
    // R1 crisis-handling floor (decisions.id=607, items.id=265): local,
    // deterministic check on the actual fresh input for this run -- not
    // blended with any history here, so this is already the "fresh turn".
    let crisis_detected = crate::conductor::crisis::detect(&request.user_input);
    crate::commands::crisis_refusal::with_crisis_block(
        crisis_detected,
        submit_focus_run_body(
            app_handle,
            scheduler,
            pool,
            key_registry,
            plan_memory,
            request,
            crisis_detected,
        ),
    )
    .await
}

async fn submit_focus_run_body(
    app_handle: tauri::AppHandle,
    scheduler: tauri::State<'_, Arc<ConductorScheduler>>,
    pool: tauri::State<'_, sqlx::SqlitePool>,
    key_registry: State<'_, KeyRegistry>,
    plan_memory: State<'_, PlanMemory>,
    mut request: SubmitFocusRunRequest,
    crisis_detected: bool,
) -> Result<SubmitFocusRunResponse, String> {
    // items.id=939: other local model work cancels a web search detection, so
    // that detection never delays it.
    crate::conductor::web_search::approval::store().cancel_detection();
    // items.id=638: the account comes from the session, never from the webview.
    request.user_id = crate::auth::session::require_session(&key_registry)
        .await?
        .user_id()
        .to_owned();
    // items.id=638: a canonical Persona id that the session's account belongs to.
    crate::auth::session::require_persona_of(&pool, &request.user_id, &request.persona_id).await?;
    let key_hex_str = key_registry
        .with_key(|k| key_hex(&k.data_key))
        .await
        .ok_or_else(|| "not logged in".to_owned())?;
    // items.id=778: the run's lease, held by the run until it ends.
    let lease = crate::auth::writer_gate::lease_for_session(
        &key_registry,
        crate::auth::writer_gate::Kind::FocusRun,
    )
    .await?;

    let mut run = match load_and_authorize_run(
        app_handle,
        scheduler,
        pool,
        crate::auth::registry::unwiped_copy(&key_hex_str),
        crisis_detected,
        None,
        None, // submit_focus_run belongs to no chat
        plan_memory.inner().clone(),
        None, // items.id=883: no history, so external_input defaults to the typed text
        request,
    )
    .await?
    {
        LoadOutcome::Ready(run) => *run,
        // items.id=901: nothing was written and no run was parked.
        LoadOutcome::PlanRequired(_) => return Err(plan_required_error()),
    };
    run.attach_lease(lease).map_err(|e| e.to_string())?;

    let run_id = run
        .focus_run_id
        .clone()
        .ok_or_else(|| "run_id not set after authorize".to_string())?;

    // Spawn execute_full() in the background. Failures are logged and surfaced
    // as push events inside execute_full(); an error it returns is logged by the
    // supervisor (it used to be discarded), and a panic finishes the run as
    // failed instead of leaving it 'running' (items.id=651).
    let on_panic = PanickedRun {
        user_id: run.user_id.clone(),
        persona_id: run.persona_id.clone(),
        key_hex: key_hex_str.clone(),
        run_id: run_id.clone(),
        epoch: run.lease.as_ref().and_then(|l| l.pinned_epoch()),
        chat: false,
        app_handle: run.app_handle.clone(),
    };
    crate::task_supervision::spawn_supervised_run(
        "focus_run",
        async move { run.execute_full().await.map(|_| ()) },
        move || on_panic.finish(),
    );

    Ok(SubmitFocusRunResponse { run_id })
}

/// items.id=651: what a detached run's supervisor needs to finish the run when
/// its task panics. The task owned the FocusRun (and its writer lease, released
/// as the panic unwound), so these are copied out before the spawn.
pub(crate) struct PanickedRun {
    pub(crate) user_id: String,
    pub(crate) persona_id: String,
    pub(crate) key_hex: zeroize::Zeroizing<String>,
    pub(crate) run_id: String,
    /// The key epoch the run's own writer lease pinned (items.id=651, F1). The
    /// lease goes with the task when it panics, and the account may have locked
    /// or signed out by then, so the cleanup lease pins this when no epoch is
    /// resident and the cleanup saves under the key the run started with.
    pub(crate) epoch: Option<u64>,
    /// A chat reply: its placeholder is finalized with the generic failure.
    pub(crate) chat: bool,
    pub(crate) app_handle: Option<tauri::AppHandle>,
}

/// What [`PanickedRun::finish`] did, for tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PanicCleanup {
    /// The row was live and is now 'failed'; for a chat reply, what
    /// finalize_chat_reply did with its placeholder.
    MarkedFailed(Option<crate::commands::messages::ReplyOutcome>),
    /// The row was no longer live (the run had ended, parked or been
    /// cancelled before the panic): nothing was changed.
    NotLive,
    /// No writer lease (a key rotation is under way or the account is
    /// signing out): nothing was written; the next login demotes the run.
    NoLease,
    /// The status write failed (reported as a lost run status).
    WriteFailed,
}

impl PanickedRun {
    pub(crate) async fn finish(self) {
        let outcome = self.finish_with_outcome().await;
        log::info!(
            "execution: run {} finished after its task panicked: {outcome:?}",
            self.run_id
        );
    }

    /// The panic cleanup: under a Sweep lease of its own (the run's lease went
    /// with the task), the row goes from live to 'failed' (a cancel or an end is
    /// never overwritten), the usual run-status-update says 'failed', and a chat
    /// reply's placeholder gets the generic failure text through
    /// finalize_chat_reply. A placeholder is finalized only when the row was
    /// live, so a panic inside finalize_chat_reply itself does not run it again.
    pub(crate) async fn finish_with_outcome(&self) -> PanicCleanup {
        let _lease = match crate::auth::writer_gate::acquire_with_epoch(
            &self.user_id,
            crate::auth::writer_gate::Kind::Sweep,
            self.epoch,
        ) {
            Ok(lease) => lease,
            Err(e) => {
                log::warn!(
                    "execution: run {} panicked and could not be finished now ({e:?}); \
                     the next login demotes it",
                    self.run_id
                );
                return PanicCleanup::NoLease;
            }
        };
        match output_store::fail_run_left_live(
            &self.user_id,
            &self.persona_id,
            &self.key_hex,
            &self.run_id,
        )
        .await
        {
            Ok(true) => {}
            Ok(false) => return PanicCleanup::NotLive,
            Err(e) => {
                crate::write_failure::report(
                    self.app_handle.as_ref(),
                    crate::write_failure::Lost::Run,
                    &format!(
                        "execution: the failed status of panicked run {} was not saved: {e}",
                        self.run_id
                    ),
                );
                return PanicCleanup::WriteFailed;
            }
        }
        if let Some(handle) = &self.app_handle {
            use tauri::Emitter;
            if let Err(e) = handle.emit("run-status-update", &panicked_run_status(&self.run_id)) {
                log::warn!("execution: emit run-status-update failed: {e}");
            }
        }
        let reply = if self.chat {
            let result: Result<crate::conductor::lifecycle::RunResult, LifecycleError> = Err(
                LifecycleError::Io(std::io::Error::other("the run's task panicked")),
            );
            Some(
                crate::commands::messages::finalize_chat_reply(
                    &self.user_id,
                    &self.persona_id,
                    &self.key_hex,
                    &self.run_id,
                    &result,
                    self.app_handle.as_ref(),
                )
                .await,
            )
        } else {
            None
        };
        PanicCleanup::MarkedFailed(reply)
    }
}

/// The run-status-update a panicked run ends with: 'failed', and nothing else
/// (the FocusRun that would fill the step fields went with the task).
fn panicked_run_status(run_id: &str) -> crate::conductor::lifecycle::RunStatusPayload {
    crate::conductor::lifecycle::RunStatusPayload {
        focus_run_id: run_id.to_owned(),
        status: "failed".to_owned(),
        current_step: 0,
        total_steps: 0,
        step_display_name: None,
        step_content: None,
        crisis_resource_block: None,
        provenance_omissions: Vec::new(),
        personal_flagged: None,
        audit_unavailable: None,
        park_code: None,
        skipped_steps: 0,
    }
}

#[tauri::command]
#[specta::specta]
pub async fn get_run_output(
    run_id: String,
    persona_id: String,
    key_registry: State<'_, KeyRegistry>,
    pool: tauri::State<'_, sqlx::SqlitePool>,
) -> Result<GetRunOutputResponse, String> {
    // items.id=638: the account comes from the session, never from the webview.
    let user_id = crate::auth::session::require_session(&key_registry)
        .await?
        .user_id()
        .to_owned();
    // items.id=638: a canonical Persona id that the session's account belongs to.
    crate::auth::session::require_persona_of(&pool, &user_id, &persona_id).await?;
    let _lease = crate::auth::writer_gate::command(&key_registry).await?;
    let key_hex_str = key_registry
        .with_key(|k| key_hex(&k.data_key))
        .await
        .ok_or_else(|| "not logged in".to_owned())?;

    let record = output_store::get_output_for_run(&user_id, &persona_id, &key_hex_str, &run_id)
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "not_found".to_string())?;

    Ok(GetRunOutputResponse {
        // content is only NULL for an ingested-document row with an opaque
        // binary upload (items.id=383) -- a Focus run's own output always
        // has real text content set by save_output, so this is never
        // actually reached for a normal run. unwrap_or_default() rather
        // than an error, matching this endpoint's existing "return what we
        // have" posture.
        content: record.content.unwrap_or_default(),
        output_type: record.output_type,
        sensitivity: record.sensitivity,
    })
}

/// items.id=587 (late-reply recovery): the frontend's only other read,
/// get_run_output above, answers "does real output exist yet" -- it has no
/// way to tell a run that's still genuinely being worked on apart from one
/// that's paused, cancelled, or crashed. ChatPane needs exactly that
/// distinction when it resumes tracking an empty assistant placeholder
/// after a remount (e.g. reopening a chat from History while its reply is
/// still generating): resume polling only for a run that is actually
/// active, and stop/show a plain "didn't finish" for one that's dead,
/// without resuming for one that's merely paused at a consent/Gate3 step
/// (that has its own UI elsewhere -- this must not interfere with it).
///
/// Thin wrapper -- output_store::get_focus_run_status already exists and is
/// already used for exactly this read by resume_run and
/// submit_extract_confirm above; this just exposes it to the frontend.
/// Returns Ok(None) if run_id doesn't exist in focus_runs at all (never an
/// error -- "unknown" is a normal, expected answer here, not a failure).
#[tauri::command]
#[specta::specta]
pub async fn get_run_status(
    run_id: String,
    persona_id: String,
    key_registry: State<'_, KeyRegistry>,
    pool: tauri::State<'_, sqlx::SqlitePool>,
) -> Result<Option<String>, String> {
    // items.id=638: the account comes from the session, never from the webview.
    let user_id = crate::auth::session::require_session(&key_registry)
        .await?
        .user_id()
        .to_owned();
    // items.id=638: a canonical Persona id that the session's account belongs to.
    crate::auth::session::require_persona_of(&pool, &user_id, &persona_id).await?;
    let _lease = crate::auth::writer_gate::command(&key_registry).await?;
    let key_hex_str = key_registry
        .with_key(|k| key_hex(&k.data_key))
        .await
        .ok_or_else(|| "not logged in".to_owned())?;

    output_store::get_focus_run_status(&user_id, &persona_id, &key_hex_str, &run_id)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
#[specta::specta]
pub async fn cancel_run(
    run_id: String,
    persona_id: String,
    key_registry: State<'_, KeyRegistry>,
    pool: tauri::State<'_, sqlx::SqlitePool>,
) -> Result<(), String> {
    // items.id=638: the account comes from the session, never from the webview.
    let user_id = crate::auth::session::require_session(&key_registry)
        .await?
        .user_id()
        .to_owned();
    // items.id=638: a canonical Persona id that the session's account belongs to.
    crate::auth::session::require_persona_of(&pool, &user_id, &persona_id).await?;
    let lease = crate::auth::writer_gate::command(&key_registry).await?;
    let key_hex_str = key_registry
        .with_key(|k| key_hex(&k.data_key))
        .await
        .ok_or_else(|| "not logged in".to_owned())?;

    // The lease was taken for the signed-in session, so its user is the
    // session's (items.id=816).
    cancel_run_for_session(
        lease.user_id(),
        &user_id,
        &persona_id,
        &key_hex_str,
        &run_id,
    )
    .await
}

/// The body of `cancel_run` (items.id=816), apart from the Tauri state so it can
/// be tested. `session_user` is the signed-in user; `user_id` is what the client
/// sent and must match it.
///
/// 1. A client `user_id` that is not the session's gets the same error as an
///    unknown run, before anything is touched: no existence leak, and no open
///    of another account's database.
/// 2. A run live in this process is stopped FIRST by tripping its lease's stop
///    token, so it takes no further step or model call while the row is written
///    (it ends `cancelled` through the same path as a rotation's 'Stop and
///    save'). Only the session user's own runs can match.
/// 3. The row is marked cancelled and its snapshots deleted. A run not live
///    here (parked awaiting_user) gets just this; a finished or already
///    cancelled run is a no-op; an unknown run is RunNotFound.
pub(crate) async fn cancel_run_for_session(
    session_user: &str,
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    run_id: &str,
) -> Result<(), String> {
    if user_id != session_user {
        return Err(output_store::OutputStoreError::RunNotFound(run_id.to_owned()).to_string());
    }
    crate::auth::writer_gate::request_stop_for_run(session_user, run_id);
    // items.id=884: a review the run was parked on is superseded (and the text of
    // its flagged spans dropped from memory) before the run is marked cancelled.
    // cancel_focus_run supersedes at the store level too, so a failure here costs
    // only the cache.
    if let Ok(mut conn) = output_store::open_outputs_db(session_user, persona_id, key_hex).await {
        if let Err(e) = crate::conductor::step_review::supersede_for_cancel(&mut conn, run_id).await
        {
            log::warn!("cancel_run: step review supersede failed: {e}");
        }
    }
    output_store::cancel_focus_run(session_user, persona_id, key_hex, run_id)
        .await
        .map_err(|e| e.to_string())
}

/// items.id=888 (F7): the error a resume or a re-entry gets when the guarded claim
/// did not change the run (someone else resumed or re-entered it first, it re-parked
/// with a new checkpoint, or it finished). Nothing was written for this call.
pub(crate) const RUN_NOT_RESUMABLE: &str = "run_not_resumable";

/// items.id=888 (F7): the error for a resume or re-entry of a run whose status says it
/// is live (`running` or `initializing`).
fn live_run_refusal(status: &str) -> String {
    format!("run_live:{status}")
}

/// Resume a paused focus run.
///
/// Routes by focus_runs.status (schema/outputs_001.sql CHECK, extended by
/// outputs_011.sql — the full set is 'initializing','running','paused',
/// 'awaiting_user','awaiting_feedback','awaiting_extract_confirm',
/// 'awaiting_schedule','complete','cancelled','failed').
///
/// awaiting_extract_confirm routing:
///   1. Crash-recovery replay: rows with status='confirmed' AND persisted_at IS NULL
///      -> replay persist_confirmed_field() + set_persisted_at() using persisted
///      sensitivity (never recomputed -- see load_unrecovered_rows() doc).
///   2. If pending > 0: re-emit extract_confirm_request push event and return.
///   3. If pending == 0: all candidates decided. output() is called by
///      submit_extract_confirm once the user submits decisions -- not from here.
///      Full snapshot replay for this path is deferred post-Release-1.
///
/// complete/cancelled/failed: terminal -- there is nothing to resume, so this
/// returns a distinct "already finished" error rather than not_implemented,
/// which would incorrectly imply resume itself is the missing piece.
///
/// awaiting_feedback: Phase 5 OUTPUT already ran and saved content (see
/// lifecycle.rs output()) -- Phase 6 FEEDBACK is explicitly out of scope of
/// the FocusRun module (lifecycle.rs module header, "out of scope for this
/// module (async paste-back)"). Nothing is pending execution; the caller
/// should fetch the already-produced output via get_run_output instead.
///
/// awaiting_user, awaiting_schedule, paused, running, initializing (items.id=245, items.id=496): the
/// structural gap the previous revision of this doc comment described here
/// -- FocusRun::new() requires `user_input`, but user_input was never
/// persisted anywhere, so a live FocusRun could not be reconstructed to
/// re-enter execute() -- is closed: focus_runs.user_input (outputs_010.sql)
/// plus lifecycle::rehydrate_focus_run() (items.id=574 Part 1) now do
/// exactly that reconstruction, from the focus_runs row + the latest
/// focus_run_snapshots row + a fresh PersonalTrack fetch. All four statuses
/// collapse to identical handling here: rehydrate_focus_run() itself derives
/// the correct resume index from the row's own persisted status (AT the
/// checkpointed step for awaiting_user's consent-gate/handoff pause, AFTER
/// it for paused/running/initializing's periodic-or-crash checkpoint -- see
/// that function's own doc comment), so there is no per-status branching
/// left for this command layer to do. Execution resumes via
/// FocusRun::resume_execution(), spawned in the background exactly like
/// submit_focus_run's execute_full() -- progress arrives via the same
/// run_status_update push events, not this command's return value.
#[tauri::command]
#[specta::specta]
pub async fn resume_run(
    app_handle: tauri::AppHandle,
    scheduler: tauri::State<'_, Arc<ConductorScheduler>>,
    pool: tauri::State<'_, sqlx::SqlitePool>,
    key_registry: State<'_, KeyRegistry>,
    mut request: ResumeRunRequest,
) -> Result<String, String> {
    // items.id=939: other local model work cancels a web search detection, so
    // that detection never delays it.
    crate::conductor::web_search::approval::store().cancel_detection();
    // items.id=638: the account comes from the session, never from the webview.
    request.user_id = crate::auth::session::require_session(&key_registry)
        .await?
        .user_id()
        .to_owned();
    // items.id=638: a canonical Persona id that the session's account belongs to.
    crate::auth::session::require_persona_of(&pool, &request.user_id, &request.persona_id).await?;
    use crate::conductor::extract;
    use crate::conductor::privacy::types::ExtractedCandidate as IpcCandidate;
    use crate::persistence::output_store::get_focus_run_status;
    use tauri::Emitter;

    // items.id=778: this command's own lease; the resumed run takes its own
    // below, which outlives the command (it moves into the spawned task).
    let _lease = crate::auth::writer_gate::command(&key_registry).await?;
    let key_hex_str = key_registry
        .with_key(|k| key_hex(&k.data_key))
        .await
        .ok_or_else(|| "not logged in".to_owned())?;

    let status = get_focus_run_status(
        &request.user_id,
        &request.persona_id,
        &key_hex_str,
        &request.run_id,
    )
    .await
    .map_err(|e| e.to_string())?
    .ok_or_else(|| "not_found".to_string())?;

    match status.as_str() {
        "awaiting_extract_confirm" => {}

        // Terminal -- resuming a finished run is meaningless. Distinct from
        // not_implemented: nothing needs building here, the run is just done.
        "complete" | "cancelled" | "failed" => {
            return Err(format!("run_already_finished:{status}"));
        }

        // Phase 5 OUTPUT already completed and saved content; Phase 6
        // FEEDBACK (the only thing this status is waiting on) is out of
        // scope of this module. Nothing to resume -- direct the caller to
        // the output that already exists instead of claiming this is unbuilt.
        "awaiting_feedback" => {
            return Err("no_resume_needed:awaiting_feedback -- output already \
                         produced, call get_run_output"
                .to_string());
        }

        // cloud_frontier boundary (lifecycle.rs execute(), routing_tier == 3), a
        // consent-gate pause (handle_step_failure()'s AwaitUser/HoldForGate/
        // OfferTier2/OfferCompact/AwaitFloorConsent/AwaitConsent actions -- each
        // now checkpointed at the pausing step, items.id=245), a crash-demoted
        // run (demote_interrupted_runs() sweeps stale 'running'/'initializing'
        // to 'paused'), or a very recent crash not yet swept: all four collapse
        // to the same handling. rehydrate_focus_run() rebuilds a live FocusRun
        // from the focus_runs row (focus_id/user_input/topic_id)
        // plus the latest focus_run_snapshots row plus a fresh PersonalTrack
        // fetch, deriving the correct resume index from the row's own
        // persisted status itself -- see that function's doc comment for why
        // no per-status branching is needed here. confirmed_cross_persona_fact_ids
        // is empty here (ResumeRunRequest carries no such field, unlike
        // SubmitFocusRunRequest): any cross-Persona fact the original run had
        // confirmed is re-omitted on resume, same "declined-or-unasked" fallback
        // build_personal_track()'s provenance check already applies -- it does
        // not hard-block, so the resumed run still completes on its other,
        // permitted facts.
        // items.id=496: awaiting_schedule joins this same collapsed
        // handling -- rehydrate_focus_run()'s resume-index derivation
        // already treats it like awaiting_user (both checkpoint the step
        // BEFORE it runs), so no new branch is needed here either.
        // items.id=888 (F7): a run that is `running` or `initializing` is live (or was
        // left by a crash and becomes `paused` at the next login), so it is never
        // resumed: a second copy would run every remaining step twice.
        "running" | "initializing" => return Err(live_run_refusal(&status)),

        "awaiting_user" | "awaiting_schedule" | "paused" => {
            let run_lease = crate::auth::writer_gate::lease_for_session(
                &key_registry,
                crate::auth::writer_gate::Kind::FocusRun,
            )
            .await?;
            let scheduler = Arc::clone(&*scheduler);
            // items.id=681: a stale resume cancels the run (the one shared helper).
            let rehydrated: Result<FocusRun, LifecycleError> = rehydrate_focus_run(
                request.user_id.clone(),
                request.persona_id.clone(),
                request.run_id.clone(),
                pool.inner().clone(),
                scheduler,
                Some(crate::auth::registry::unwiped_copy(&key_hex_str)),
                std::collections::HashSet::new(),
                Some(app_handle.clone()),
            )
            .await;
            let mut run = match rehydrated {
                Ok(run) => run,
                Err(e) => {
                    crate::conductor::resume_staleness::cancel_stale_resume(
                        &e,
                        &request.user_id,
                        &request.persona_id,
                        &key_hex_str,
                        &request.run_id,
                        Some(&app_handle),
                    )
                    .await;
                    return Err(e.to_string());
                }
            };
            // A user pressed resume (items.id=710): attended.
            run.attendance = crate::spend::gate::RunAttendance::Attended;
            run.attach_lease(run_lease).map_err(|e| e.to_string())?;
            // items.id=888 (F7): the guarded claim, BEFORE the spawn, so a second
            // resume of the same run (a double click, the step review and Try again
            // together) gets its refusal here and has written nothing.
            run.claim_resume().await.map_err(|e| match e {
                LifecycleError::ResumeRaced => RUN_NOT_RESUMABLE.to_owned(),
                other => other.to_string(),
            })?;

            // Spawn resume_execution() in the background, matching
            // submit_focus_run's fire-and-forget shape -- progress arrives via
            // run_status_update push events, not this command's return value.
            // items.id=587: unlike submit_focus_run's own discard, a resumed
            // run may be a chat's run that paused mid-reply -- finalize_chat_reply
            // is a safe no-op for any run_id with no owning messages.db row
            // (e.g. a Board-originated resume), so it's always correct to
            // call it here too.
            // items.id=651: supervised, so a panic finishes the run as failed and
            // finalizes a chat placeholder instead of leaving both waiting.
            let bg_user_id = request.user_id.clone();
            let bg_persona_id = request.persona_id.clone();
            let bg_key_hex = key_hex_str.clone();
            let bg_run_id = request.run_id.clone();
            let on_panic = PanickedRun {
                user_id: request.user_id.clone(),
                persona_id: request.persona_id.clone(),
                key_hex: key_hex_str.clone(),
                run_id: request.run_id.clone(),
                epoch: run.lease.as_ref().and_then(|l| l.pinned_epoch()),
                chat: true,
                app_handle: Some(app_handle.clone()),
            };
            crate::task_supervision::spawn_supervised_run(
                "resumed_run",
                async move {
                    let result = run.resume_claimed_run().await;
                    crate::commands::messages::finalize_chat_reply(
                        &bg_user_id,
                        &bg_persona_id,
                        &bg_key_hex,
                        &bg_run_id,
                        &result,
                        run.app_handle.as_ref(),
                    )
                    .await;
                    result.map(|_| ())
                },
                move || on_panic.finish(),
            );

            return Ok(request.run_id);
        }

        other => return Err(format!("not_implemented:unrecognized_status:{other}")),
    }

    // Step 1: crash-recovery replay.
    // Sensitivity read from persisted state -- never recomputed.
    let unrecovered = extract::load_unrecovered_rows(
        &request.user_id,
        &request.persona_id,
        &key_hex_str,
        &request.run_id,
    )
    .await
    .map_err(|e| e.to_string())?;

    for (candidate_id, field_name, confirmed_value, sensitivity) in unrecovered {
        extract::persist_confirmed_field(
            &request.user_id,
            &request.persona_id,
            &key_hex_str,
            &field_name,
            &confirmed_value,
            &sensitivity,
        )
        .await
        .map_err(|e| e.to_string())?;

        extract::set_persisted_at(
            &request.user_id,
            &request.persona_id,
            &key_hex_str,
            candidate_id,
        )
        .await
        .map_err(|e| e.to_string())?;
    }

    // Step 2: check pending count.
    let pending = extract::count_pending(
        &request.user_id,
        &request.persona_id,
        &key_hex_str,
        &request.run_id,
    )
    .await
    .map_err(|e| e.to_string())?;

    if pending > 0 {
        // Re-emit extract_confirm_request with current pending candidates.
        let candidates = extract::load_pending_candidates(
            &request.user_id,
            &request.persona_id,
            &key_hex_str,
            &request.run_id,
        )
        .await
        .map_err(|e| e.to_string())?;

        let ipc_candidates: Vec<IpcCandidate> = candidates
            .into_iter()
            .map(|c| IpcCandidate {
                candidate_id: c.id,
                field_name: c.field_name,
                extracted_value: c.extracted_value,
                sensitivity: c.sensitivity,
                reason: c.reason,
                confidence: c.confidence,
                warn_flag: c.warn_flag,
                source: c.source,
            })
            .collect();

        let payload = serde_json::json!({
            "run_id": request.run_id,
            "candidates": serde_json::to_value(&ipc_candidates)
                .unwrap_or(serde_json::json!([])),
        });
        if let Err(e) = app_handle.emit("extract_confirm_request", &payload) {
            log::warn!("resume_run: emit extract_confirm_request failed: {e}");
        }
        return Ok(request.run_id);
    }

    // Step 3: pending == 0. All candidates decided.
    // output() transition is owned by submit_extract_confirm while the original
    // FocusRun actor is still resident. Snapshot replay for resume_run() on this
    // path is deferred post-Release-1.
    Err("not_implemented".to_string())
}

/// Jump back to an earlier step in an already-executed run with new
/// information, discarding the now-stale downstream steps (items.id=574
/// follow-up, cb-07). Rewinds and checkpoints only -- it does NOT resume
/// execution itself; call resume_run() afterward to actually continue
/// forward, exactly like a crash-recovered run would.
///
/// Status gating mirrors resume_run()'s own terminal check plus one more
/// carve-out: 'complete'/'cancelled'/'failed' are rejected because
/// cleanup() purges focus_run_snapshots for exactly those three statuses
/// (lifecycle.rs cleanup()) -- there is no snapshot left to rehydrate from.
/// 'awaiting_extract_confirm' is also rejected: ownership of finishing that
/// run has already passed to submit_extract_confirm (commands/consent.rs),
/// and mutating task_track/current_step concurrently with that in-flight
/// handoff is a real race with no reentry use case that needs it -- the
/// user can confirm/cancel the extraction first and reenter from the
/// settled status that follows. Every other status (awaiting_user,
/// awaiting_schedule, awaiting_feedback, paused, running, initializing)
/// keeps its snapshot on disk and is accepted, including awaiting_feedback
/// so a user can revise an earlier step after seeing the final output
/// (items.id=574's own job-hunting motivating example). awaiting_schedule
/// (items.id=496) is not purged by cleanup() either, same as the others --
/// jumping back to an earlier step while a later one waits on its own
/// schedule_trigger is ordinary reentry, no special-case needed.
#[tauri::command]
#[specta::specta]
pub async fn reenter_step(
    app_handle: tauri::AppHandle,
    scheduler: tauri::State<'_, Arc<ConductorScheduler>>,
    pool: tauri::State<'_, sqlx::SqlitePool>,
    key_registry: State<'_, KeyRegistry>,
    mut request: ReenterStepRequest,
) -> Result<ReenterStepResponse, String> {
    // items.id=638: the account comes from the session, never from the webview.
    request.user_id = crate::auth::session::require_session(&key_registry)
        .await?
        .user_id()
        .to_owned();
    // items.id=638: a canonical Persona id that the session's account belongs to.
    crate::auth::session::require_persona_of(&pool, &request.user_id, &request.persona_id).await?;
    let _lease = crate::auth::writer_gate::command(&key_registry).await?;
    use crate::persistence::output_store::get_focus_run_status;

    let key_hex_str = key_registry
        .with_key(|k| key_hex(&k.data_key))
        .await
        .ok_or_else(|| "not logged in".to_owned())?;

    let status = get_focus_run_status(
        &request.user_id,
        &request.persona_id,
        &key_hex_str,
        &request.run_id,
    )
    .await
    .map_err(|e| e.to_string())?
    .ok_or_else(|| "not_found".to_string())?;

    match status.as_str() {
        "complete" | "cancelled" | "failed" => {
            return Err(format!("run_already_finished:{status}"));
        }
        "awaiting_extract_confirm" => {
            return Err("not_resumable:awaiting_extract_confirm".to_string());
        }
        // items.id=888 (F7): never rewind a live run under its actor.
        "running" | "initializing" => return Err(live_run_refusal(&status)),
        "awaiting_user" | "awaiting_schedule" | "awaiting_feedback" | "paused" => {}
        other => return Err(format!("not_implemented:unrecognized_status:{other}")),
    }

    let scheduler = Arc::clone(&*scheduler);
    // items.id=681: a stale resume cancels the run (the one shared helper).
    let rehydrated: Result<FocusRun, LifecycleError> = rehydrate_focus_run(
        request.user_id.clone(),
        request.persona_id.clone(),
        request.run_id.clone(),
        pool.inner().clone(),
        scheduler,
        Some(crate::auth::registry::unwiped_copy(&key_hex_str)),
        std::collections::HashSet::new(),
        Some(app_handle.clone()),
    )
    .await;
    let mut run = match rehydrated {
        Ok(run) => run,
        Err(e) => {
            crate::conductor::resume_staleness::cancel_stale_resume(
                &e,
                &request.user_id,
                &request.persona_id,
                &key_hex_str,
                &request.run_id,
                Some(&app_handle),
            )
            .await;
            return Err(e.to_string());
        }
    };
    // A user asked to revisit a step (items.id=710): attended.
    run.attendance = crate::spend::gate::RunAttendance::Attended;

    // This run's resolved step list -- already customization-applied at
    // LOAD time (focus_def.steps), not the Focus type's raw catalog.
    let focus_step_order: Vec<String> = run
        .focus_def
        .as_ref()
        .map(|fd| fd.steps.iter().map(|s| s.action_id.clone()).collect())
        .unwrap_or_default();

    let target_step = run
        .focus_def
        .as_ref()
        .and_then(|fd| {
            fd.steps
                .iter()
                .find(|s| s.action_id == request.target_action_id)
        })
        .ok_or_else(|| format!("step_not_found:{}", request.target_action_id))?;

    if !target_step.revisitable {
        return Err(format!("step_not_revisitable:{}", request.target_action_id));
    }

    let plan = run
        .reenter_step(&focus_step_order, &request.target_action_id)
        .await
        .map_err(|e| match e {
            LifecycleError::Reentry(ReentryError::StepNotFound(id)) => {
                format!("step_not_found:{id}")
            }
            LifecycleError::Reentry(ReentryError::NothingToDiscard(id)) => {
                format!("nothing_to_discard:{id}")
            }
            LifecycleError::ResumeRaced => RUN_NOT_RESUMABLE.to_owned(),
            other => other.to_string(),
        })?;

    Ok(ReenterStepResponse {
        run_id: request.run_id,
        resume_from_index: plan.resume_from_index as u32,
        discarded_action_ids: plan.discarded_action_ids,
        stale_output_vars: plan.stale_output_vars,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // -- items.id=816: cancel_run ----------------------------------------------
    //
    // `cancel_run` itself takes Tauri State, which has no construction path in a
    // plain #[tokio::test] (see commands/api_chat.rs); everything it decides is
    // in `cancel_run_for_session`, tested here against a real SQLCipher
    // outputs.db. Not tested: the command wrapper (the Command lease and the
    // session lookup) and a real in-flight model call being dropped.

    use crate::auth::writer_gate::{self, Kind};
    use crate::persistence::output_store::open_outputs_db;
    use sqlx::Row;

    const KEY: &str = "0606060606060606060606060606060606060606060606060606060606060606";
    const PERSONA: &str = "cancel-persona";

    /// Points QR_DATA_ROOT at a fresh directory for one test and restores it.
    struct DataRoot {
        _lock: Option<tokio::sync::MutexGuard<'static, ()>>,
        saved: Option<String>,
        _dir: tempfile::TempDir,
    }

    impl DataRoot {
        async fn new() -> Self {
            let lock = crate::test_support::ENV_MUTEX.lock().await;
            let saved = std::env::var("QR_DATA_ROOT").ok();
            let dir = tempfile::tempdir().unwrap();
            std::env::set_var("QR_DATA_ROOT", dir.path());
            Self {
                _lock: Some(lock),
                saved,
                _dir: dir,
            }
        }

        /// For a test that takes `ENV_MUTEX` itself first (it writes the
        /// resident-epoch slot, which the slot scan requires a guard for).
        fn unlocked() -> Self {
            let saved = std::env::var("QR_DATA_ROOT").ok();
            let dir = tempfile::tempdir().unwrap();
            std::env::set_var("QR_DATA_ROOT", dir.path());
            Self {
                _lock: None,
                saved,
                _dir: dir,
            }
        }
    }

    impl Drop for DataRoot {
        fn drop(&mut self) {
            match &self.saved {
                Some(v) => std::env::set_var("QR_DATA_ROOT", v),
                None => std::env::remove_var("QR_DATA_ROOT"),
            }
        }
    }

    async fn seed_run(user: &str, run_id: &str, status: &str, snapshots: usize) {
        let mut conn = open_outputs_db(user, PERSONA, KEY).await.unwrap();
        sqlx::query(
            "INSERT INTO focus_runs (id, focus_id, status, started_at)
             VALUES (?, 'writing-assistant', ?, '2026-10-26T00:00:00Z')",
        )
        .bind(run_id)
        .bind(status)
        .execute(&mut conn)
        .await
        .unwrap();
        for i in 0..snapshots {
            sqlx::query(
                "INSERT INTO focus_run_snapshots
                 (id, focus_run_id, action_id, phase, checkpoint_hash, created_at)
                 VALUES (?, ?, 's1', 4, 'h', '2026-10-26T00:00:00Z')",
            )
            .bind(format!("{run_id}-snap-{i}"))
            .bind(run_id)
            .execute(&mut conn)
            .await
            .unwrap();
        }
    }

    async fn status_of(user: &str, run_id: &str) -> String {
        let mut conn = open_outputs_db(user, PERSONA, KEY).await.unwrap();
        sqlx::query("SELECT status FROM focus_runs WHERE id = ?")
            .bind(run_id)
            .fetch_one(&mut conn)
            .await
            .unwrap()
            .get("status")
    }

    async fn snapshots_of(user: &str, run_id: &str) -> i64 {
        let mut conn = open_outputs_db(user, PERSONA, KEY).await.unwrap();
        sqlx::query("SELECT COUNT(*) AS n FROM focus_run_snapshots WHERE focus_run_id = ?")
            .bind(run_id)
            .fetch_one(&mut conn)
            .await
            .unwrap()
            .get("n")
    }

    // -- items.id=651: a run whose task panics ---------------------------------

    fn panicked(user: &str, run_id: &str, chat: bool) -> PanickedRun {
        PanickedRun {
            user_id: user.to_owned(),
            persona_id: PERSONA.to_owned(),
            key_hex: zeroize::Zeroizing::new(KEY.to_owned()),
            run_id: run_id.to_owned(),
            epoch: None,
            chat,
            app_handle: None,
        }
    }

    fn panicking_run() -> Result<(), String> {
        panic!("test: the run's task panicked")
    }

    /// The panic happens in a real supervised task and the cleanup it runs is
    /// the production one: the row ends 'failed' (not 'running'), its
    /// snapshots and input are gone, as for a run that fails normally.
    #[tokio::test]
    async fn a_run_whose_task_panics_ends_failed_not_running() {
        let _root = DataRoot::new().await;
        let user = "panic-running";
        seed_run(user, "run-1", "running", 2).await;
        {
            let mut conn = open_outputs_db(user, PERSONA, KEY).await.unwrap();
            sqlx::query("UPDATE focus_runs SET user_input = 'typed text' WHERE id = 'run-1'")
                .execute(&mut conn)
                .await
                .unwrap();
        }
        let on_panic = panicked(user, "run-1", false);
        let end = crate::task_supervision::supervise_run(
            "test_run",
            async { panicking_run() },
            move || on_panic.finish(),
        )
        .await;
        assert!(
            matches!(end, crate::task_supervision::RunEnd::Panicked(_)),
            "{end:?}"
        );
        assert_eq!(status_of(user, "run-1").await, "failed");
        assert_eq!(snapshots_of(user, "run-1").await, 0);
        let mut conn = open_outputs_db(user, PERSONA, KEY).await.unwrap();
        let input: Option<String> =
            sqlx::query_scalar("SELECT user_input FROM focus_runs WHERE id = 'run-1'")
                .fetch_one(&mut conn)
                .await
                .unwrap();
        assert_eq!(input, None, "a failed run keeps no copy of its input");
    }

    /// An initializing run is live too.
    #[tokio::test]
    async fn an_initializing_run_whose_task_panics_ends_failed() {
        let _root = DataRoot::new().await;
        let user = "panic-initializing";
        seed_run(user, "run-1", "initializing", 0).await;
        assert_eq!(
            panicked(user, "run-1", false).finish_with_outcome().await,
            PanicCleanup::MarkedFailed(None)
        );
        assert_eq!(status_of(user, "run-1").await, "failed");
    }

    /// A run that had already ended, parked or been cancelled when the panic
    /// came keeps its status: the cleanup never overwrites a cancel.
    #[tokio::test]
    async fn a_panic_after_the_run_left_running_changes_nothing() {
        let _root = DataRoot::new().await;
        let user = "panic-not-live";
        for status in ["cancelled", "complete", "failed", "awaiting_user", "paused"] {
            seed_run(user, status, status, 1).await;
            assert_eq!(
                panicked(user, status, false).finish_with_outcome().await,
                PanicCleanup::NotLive,
                "{status}"
            );
            assert_eq!(status_of(user, status).await, status);
            assert_eq!(snapshots_of(user, status).await, 1, "{status}");
        }
    }

    /// During a key rotation no lease is given: nothing is written, and the
    /// row stays for the next login's demotion.
    #[tokio::test]
    async fn a_panic_during_a_key_rotation_writes_nothing() {
        let _root = DataRoot::new().await;
        let user = "panic-rotating";
        seed_run(user, "run-1", "running", 1).await;
        let flag = crate::auth::epoch_guard::begin_rotation(user).unwrap();
        assert_eq!(
            panicked(user, "run-1", false).finish_with_outcome().await,
            PanicCleanup::NoLease
        );
        drop(flag);
        assert_eq!(status_of(user, "run-1").await, "running");
    }

    // -- items.id=651 F1: the cleanup after the session ended --------------------
    //
    // These run with the cfg(test) fallback to the initial epoch OFF for their
    // user (subkeys::no_initial_epoch_fallback), so a store open with no
    // resident and no pinned epoch fails as it does in a release build.

    /// Registers a shared.db pool that says `epoch` is `user`'s key epoch, for
    /// the data root the test set.
    async fn shared_says(user: &str, epoch: i64) {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(":memory:"))
            .await
            .unwrap();
        sqlx::query(
            "CREATE TABLE user_key_wrappers (user_id TEXT PRIMARY KEY, key_epoch INTEGER NOT NULL)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO user_key_wrappers (user_id, key_epoch) VALUES (?, ?)")
            .bind(user)
            .bind(epoch)
            .execute(&pool)
            .await
            .unwrap();
        crate::auth::epoch_guard::register_shared_pool(&pool);
        // A returned connection reaches the pool through a spawned task, and the
        // guard only uses an idle one.
        while pool.num_idle() == 0 {
            tokio::task::yield_now().await;
        }
    }

    /// Clears the resident slot for a user when the test ends, pass or fail.
    struct ClearResident(&'static str);
    impl Drop for ClearResident {
        fn drop(&mut self) {
            crate::auth::epoch_guard::clear_resident_for(self.0);
        }
    }

    /// The run's epoch in these tests (not the initial one, so a wrong epoch
    /// cannot pass by luck).
    const RUN_EPOCH: u64 = 5;

    /// F1: the account locked while the run was going, then its task panicked.
    /// The run's lease went with the task, and the cleanup runs with no
    /// resident epoch. It must still save the failed status under the epoch
    /// the run started with.
    #[tokio::test]
    async fn a_run_that_panics_after_the_session_ended_still_ends_failed() {
        use crate::auth::epoch_guard::{clear_resident_for, set_resident};
        let _slot = crate::test_support::ENV_MUTEX.lock().await;
        let _root = DataRoot::unlocked();
        let user = "panic-signed-out";
        let _clear = ClearResident(user);
        let _no_fallback = crate::auth::subkeys::no_initial_epoch_fallback(user);
        shared_says(user, RUN_EPOCH as i64).await;
        set_resident(user, RUN_EPOCH);
        seed_run(user, "run-1", "running", 1).await;
        let lease = writer_gate::acquire(user, Kind::FocusRun).unwrap();

        // What the spawn site records from the run's own lease.
        let mut on_panic = panicked(user, "run-1", false);
        on_panic.epoch = lease.pinned_epoch();
        assert_eq!(on_panic.epoch, Some(RUN_EPOCH));
        let end = crate::task_supervision::supervise_run(
            "test_run",
            async move {
                // The session ends mid-run; then the task dies and drops its lease.
                clear_resident_for(user);
                let _lease = lease;
                panicking_run()
            },
            move || on_panic.finish(),
        )
        .await;
        assert!(
            matches!(end, crate::task_supervision::RunEnd::Panicked(_)),
            "{end:?}"
        );
        set_resident(user, RUN_EPOCH);
        assert_eq!(status_of(user, "run-1").await, "failed");
        assert_eq!(snapshots_of(user, "run-1").await, 0);
    }

    /// F1, the safety side: the run's epoch is no longer the account's (another
    /// session rotated the key while this one was signed out). The pin is still
    /// compared with shared.db, so the cleanup is refused, nothing is written,
    /// the row stays for the next login's demotion, and the loss is reported
    /// (write_failure::report logs it at error).
    #[tokio::test]
    async fn the_cleanup_of_a_stale_pin_is_refused_and_writes_nothing() {
        use crate::auth::epoch_guard::{clear_resident_for, set_resident};
        let _slot = crate::test_support::ENV_MUTEX.lock().await;
        let _root = DataRoot::unlocked();
        let user = "panic-stale-pin";
        let _clear = ClearResident(user);
        let _no_fallback = crate::auth::subkeys::no_initial_epoch_fallback(user);
        shared_says(user, RUN_EPOCH as i64).await;
        set_resident(user, RUN_EPOCH);
        seed_run(user, "run-1", "running", 1).await;
        let lease = writer_gate::acquire(user, Kind::FocusRun).unwrap();
        let mut run = panicked(user, "run-1", false);
        run.epoch = lease.pinned_epoch();
        clear_resident_for(user);
        drop(lease);

        // Another session rotated: shared.db now says a newer epoch.
        shared_says(user, RUN_EPOCH as i64 + 1).await;
        assert_eq!(run.finish_with_outcome().await, PanicCleanup::WriteFailed);

        shared_says(user, RUN_EPOCH as i64).await;
        set_resident(user, RUN_EPOCH);
        assert_eq!(status_of(user, "run-1").await, "running");
        assert_eq!(snapshots_of(user, "run-1").await, 1);
    }

    /// F1: a resident epoch wins over the recorded one, as for any lease, so a
    /// cleanup in a live session is unchanged.
    #[tokio::test]
    async fn a_resident_epoch_wins_over_the_recorded_one_in_the_cleanup() {
        use crate::auth::epoch_guard::set_resident;
        let _slot = crate::test_support::ENV_MUTEX.lock().await;
        let _root = DataRoot::unlocked();
        let user = "panic-resident-wins";
        let _clear = ClearResident(user);
        let _no_fallback = crate::auth::subkeys::no_initial_epoch_fallback(user);
        shared_says(user, RUN_EPOCH as i64).await;
        set_resident(user, RUN_EPOCH);
        seed_run(user, "run-1", "running", 0).await;
        // A recorded epoch that is wrong must not be used while one is resident.
        let mut run = panicked(user, "run-1", false);
        run.epoch = Some(RUN_EPOCH + 40);
        assert_eq!(
            run.finish_with_outcome().await,
            PanicCleanup::MarkedFailed(None)
        );
        assert_eq!(status_of(user, "run-1").await, "failed");
    }

    /// F1: the epoch is read from the run's OWN lease at every spawn site (not
    /// writer_gate::pinned_epoch, which answers for any live lease of the user).
    /// The spawn sites cannot be run here (they need Tauri State), so this
    /// reads the source.
    #[test]
    fn every_spawn_site_records_the_runs_own_lease_epoch() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut sites = 0;
        for file in [
            "commands/execution.rs",
            "commands/messages.rs",
            "conductor/scheduled_sweep.rs",
        ] {
            let text = std::fs::read_to_string(root.join(file)).unwrap();
            let prod = text.split("#[cfg(test)]\nmod tests {").next().unwrap();
            let mut at = 0;
            while let Some(i) = prod[at..].find("PanickedRun {") {
                let start = at + i;
                at = start + 1;
                // A construction, not `struct PanickedRun {` or `impl PanickedRun {`.
                let before = prod[..start].trim_end();
                if before.ends_with("struct") || before.ends_with("impl") {
                    continue;
                }
                let site = &prod[start..];
                let body = &site[..site.find("}").unwrap()];
                assert!(
                    body.contains("epoch: run.lease.as_ref().and_then(|l| l.pinned_epoch())"),
                    "{file}: a PanickedRun without the run's own lease epoch: {body}"
                );
                sites += 1;
            }
            assert!(
                !prod.contains("writer_gate::pinned_epoch("),
                "{file} reads the user-wide pin"
            );
        }
        assert_eq!(
            sites, 4,
            "the three detached spawn sites and the sweep's resume (task 200 F6)"
        );
    }

    /// items.id=651 COND1-6 (task 200 F6): a run the scheduled sweep resumes is
    /// supervised too. A panic in it ends the run failed (it was left 'running'
    /// until the next login, and the panic unwound the whole sweep tick).
    #[tokio::test]
    async fn a_swept_run_that_panics_ends_failed() {
        let _root = DataRoot::new().await;
        let user = "panic-swept";
        seed_run(user, "run-1", "running", 0).await;
        let end = crate::conductor::scheduled_sweep::supervise_swept_run(
            async {
                panicking_run().map_err(crate::conductor::lifecycle::LifecycleError::LaunchAnswers)
            },
            panicked(user, "run-1", false),
        )
        .await;
        assert!(matches!(end, crate::task_supervision::RunEnd::Panicked(_)));
        assert_eq!(status_of(user, "run-1").await, "failed");
    }

    /// Task 200 F6: the sweep resumes every run through supervise_swept_run, never
    /// bare.
    #[test]
    fn the_sweep_resumes_its_runs_supervised() {
        let src = include_str!("../conductor/scheduled_sweep.rs");
        let prod = src.split("#[cfg(test)]").next().unwrap();
        let tick = prod
            .split("pub async fn run_periodic_sweep(")
            .nth(1)
            .expect("the tick");
        let supervised = tick.find("supervise_swept_run(").expect("supervised");
        let resume = tick.find(".resume_execution()").expect("the resume");
        assert!(
            supervised < resume,
            "the resume is inside the supervised future"
        );
        assert_eq!(tick.matches(".resume_execution()").count(), 1);
    }

    /// A lost run id is not an error: nothing to finish.
    #[tokio::test]
    async fn a_panic_for_an_unknown_run_is_not_live() {
        let _root = DataRoot::new().await;
        let user = "panic-unknown";
        seed_run(user, "other", "running", 0).await;
        assert_eq!(
            panicked(user, "missing", false).finish_with_outcome().await,
            PanicCleanup::NotLive
        );
        assert_eq!(status_of(user, "other").await, "running");
    }

    #[tokio::test]
    async fn a_parked_run_that_is_not_live_is_marked_cancelled_and_loses_its_snapshots() {
        let _root = DataRoot::new().await;
        let user = "cancel-parked";
        seed_run(user, "run-1", "awaiting_user", 2).await;
        assert_eq!(snapshots_of(user, "run-1").await, 2);

        cancel_run_for_session(user, user, PERSONA, KEY, "run-1")
            .await
            .unwrap();
        assert_eq!(status_of(user, "run-1").await, "cancelled");
        assert_eq!(snapshots_of(user, "run-1").await, 0);

        // Idempotent: a second cancel is Ok and changes nothing.
        cancel_run_for_session(user, user, PERSONA, KEY, "run-1")
            .await
            .unwrap();
        assert_eq!(status_of(user, "run-1").await, "cancelled");
    }

    #[tokio::test]
    async fn a_finished_run_is_a_no_op_and_keeps_its_status() {
        let _root = DataRoot::new().await;
        let user = "cancel-finished";
        for (id, status) in [("c", "complete"), ("f", "failed")] {
            seed_run(user, id, status, 1).await;
            cancel_run_for_session(user, user, PERSONA, KEY, id)
                .await
                .unwrap();
            assert_eq!(status_of(user, id).await, status);
            // Nothing was changed, so nothing was purged.
            assert_eq!(snapshots_of(user, id).await, 1);
        }
    }

    #[tokio::test]
    async fn a_live_run_is_stopped_and_its_row_reads_cancelled() {
        let _root = DataRoot::new().await;
        let user = "cancel-live";
        seed_run(user, "run-1", "running", 1).await;
        let lease = writer_gate::acquire(user, Kind::FocusRun).unwrap();
        lease.bind_run("run-1");
        let other = writer_gate::acquire(user, Kind::FocusRun).unwrap();
        other.bind_run("run-2");

        cancel_run_for_session(user, user, PERSONA, KEY, "run-1")
            .await
            .unwrap();
        assert!(lease.stop_token().is_cancelled(), "the run is told to stop");
        assert!(!other.stop_token().is_cancelled(), "another run is not");
        assert_eq!(status_of(user, "run-1").await, "cancelled");
        assert_eq!(snapshots_of(user, "run-1").await, 0);
    }

    #[tokio::test]
    async fn an_unknown_run_and_a_foreign_user_get_the_same_error_and_stop_nothing() {
        let _root = DataRoot::new().await;
        let owner = "cancel-owner";
        seed_run(owner, "run-1", "running", 0).await;
        let lease = writer_gate::acquire(owner, Kind::FocusRun).unwrap();
        lease.bind_run("run-1");

        let unknown = cancel_run_for_session(owner, owner, PERSONA, KEY, "no-such-run")
            .await
            .unwrap_err();
        assert_eq!(unknown, "Run not found: no-such-run");

        // Another account's session, naming the owner's run: it opens its own
        // (empty) database, finds no such run, and the owner's lease is not tripped.
        let foreign =
            cancel_run_for_session("cancel-intruder", "cancel-intruder", PERSONA, KEY, "run-1")
                .await
                .unwrap_err();
        assert_eq!(foreign, "Run not found: run-1");
        assert!(!lease.stop_token().is_cancelled());

        // A client that names the owner while signed in as someone else: the
        // same error, before any database is opened, and nothing is stopped.
        let spoofed = cancel_run_for_session("cancel-intruder", owner, PERSONA, KEY, "run-1")
            .await
            .unwrap_err();
        assert_eq!(spoofed, "Run not found: run-1");
        assert!(!lease.stop_token().is_cancelled());
        assert_eq!(status_of(owner, "run-1").await, "running");
    }
}
