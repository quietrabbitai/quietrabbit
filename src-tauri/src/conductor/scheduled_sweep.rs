// src-tauri/src/conductor/scheduled_sweep.rs
//
// items.id=496 (point 3): the scheduled-trigger firing mechanism. A
// composition-authored step's schedule_trigger (tokens.rs::ActionDefinition,
// execute()'s gate in lifecycle.rs) parks its run at
// focus_runs.status='awaiting_schedule' with focus_run_steps.scheduled_for
// set to the trigger's resolved fire time. This module is the other half:
// a generic spawn_supervised background loop (main.rs, same idiom as
// idle_timeout_check/group_persona_sync_sweep -- decisions.id=839, a
// scheduler is runner infrastructure, not a building block) that notices
// when scheduled_for has passed and nudges the run forward.
//
// NOT A BYPASS OF FocusRun/resume_run (items.id=496 point 3, confirmed):
// run_periodic_sweep() calls the exact same internal functions
// items.id=245 built -- conductor::lifecycle::rehydrate_focus_run() +
// FocusRun::resume_execution() -- the same way commands::execution::
// resume_run's own IPC handler does. No new IPC command, no direct block
// invoke(). resume_execution() re-enters execute() at self.current_step,
// which the gate parked at the trigger step's own index (see
// rehydrate_focus_run()'s resume-index derivation for why 'awaiting_schedule'
// resumes AT that index, not past it); the gate re-evaluates
// is_active() and, now true, falls through into ordinary execution.
//
// KEY RESIDENCY SCOPE (items.id=496 point 3, deliberate): this only works
// while a key happens to be resident -- KeyRegistry is a single account
// slot (auth::registry module header), so one tick can service at most one
// logged-in account's personas. No key resident is a no-op tick, not an
// error. True background execution (app closed, key cleared) is out of
// scope -- tracked separately as items.id=576, blocked on this item, not
// folded in here.

use std::sync::Arc;

use crate::auth::registry::{key_hex, KeyRegistry};
use crate::conductor::concurrency::ConductorScheduler;
use crate::conductor::lifecycle::{rehydrate_focus_run, FocusRun};
use crate::persistence::migrations::MigrationError;
use crate::persistence::output_store::{list_due_scheduled_focus_runs, OutputStoreError};
use crate::persistence::persona_store::list_persona_ids_for_user;
use crate::providers::utils::now;

/// items.id=651 COND1-6 (task 200 F6): one resumed run of the sweep, awaited in a
/// task of its own. A panic in it is logged and `on_panic` finishes the run as
/// failed (and a chat placeholder with the generic failure), as for the detached
/// run spawns; the sweep goes on with the next run.
pub(crate) async fn supervise_swept_run<Fut>(
    run: Fut,
    on_panic: crate::commands::execution::PanickedRun,
) -> crate::task_supervision::RunEnd
where
    Fut: std::future::Future<Output = Result<(), crate::conductor::lifecycle::LifecycleError>>
        + Send
        + 'static,
{
    crate::task_supervision::supervise_run("swept_run", run, move || on_panic.finish()).await
}

/// One sweep tick. Called on an interval by main.rs's spawn_supervised
/// loop -- the loop itself lives there, matching every other periodic
/// checker's split (idle_timeout_check, group_persona_sync_sweep).
pub async fn run_periodic_sweep(
    pool: &sqlx::SqlitePool,
    key_registry: &KeyRegistry,
    scheduler: &Arc<ConductorScheduler>,
    app_handle: Option<tauri::AppHandle<tauri::Wry>>,
) {
    let Some((user_id, key_hex_str)) = key_registry
        .with_key(|k| (k.user_id.clone(), key_hex(&k.data_key)))
        .await
    else {
        return; // no account resident -- nothing this tick can check against
    };
    // items.id=630, items.id=778: no scheduled or background work while this
    // process is rotating the account's data key (decisions.id=847). The tick
    // holds a sweep lease; a rotation under way or being prepared refuses it.
    let Ok(_sweep_lease) =
        crate::auth::writer_gate::acquire(&user_id, crate::auth::writer_gate::Kind::Sweep)
    else {
        return;
    };

    let persona_ids = match list_persona_ids_for_user(pool, &user_id).await {
        Ok(p) => p,
        Err(e) => {
            log::warn!("scheduled_sweep: could not list personas for resident user: {e}");
            return;
        }
    };

    let now_ts = now();

    for persona_id in persona_ids {
        let due = match list_due_scheduled_focus_runs(&user_id, &persona_id, &key_hex_str, &now_ts)
            .await
        {
            Ok(rows) => rows,
            Err(e) => {
                // Expected/benign for a persona that has never opened
                // outputs.db this session, or has no scheduled steps at
                // all -- same "best-effort, log and move on" posture
                // get_focus_run_last_used (this module's sibling reads)
                // already takes, not escalated to a hard failure for one
                // persona in a multi-persona sweep. A failed migration is
                // the exception: it repeats every sweep and is never
                // benign, so it is logged at warn (the failing step itself
                // is warned by the migration runner).
                if matches!(
                    e,
                    OutputStoreError::Migration(MigrationError::Failed { .. })
                ) {
                    log::warn!(
                        "scheduled_sweep: could not check persona '{}' for due steps: {e}",
                        persona_id
                    );
                } else {
                    log::debug!(
                        "scheduled_sweep: could not check persona '{}' for due steps: {e}",
                        persona_id
                    );
                }
                continue;
            }
        };

        for focus_run_id in due {
            // items.id=778: each resumed run is a Focus run of its own, so a
            // rotation can count it, wait for it, or stop it. Refused means a
            // rotation is being prepared: leave the rest for the next tick.
            let Ok(run_lease) = crate::auth::writer_gate::acquire(
                &user_id,
                crate::auth::writer_gate::Kind::FocusRun,
            ) else {
                return;
            };
            let result: Result<FocusRun, _> = rehydrate_focus_run(
                user_id.clone(),
                persona_id.clone(),
                focus_run_id.clone(),
                pool.clone(),
                Arc::clone(scheduler),
                Some(crate::auth::registry::unwiped_copy(&key_hex_str)),
                // No user in the loop at fire time -- same
                // graceful-degrade precedent a user-initiated resume_run
                // already establishes for a request with no such field
                // (commands::execution::resume_run, items.id=245).
                std::collections::HashSet::new(),
                app_handle.clone(),
            )
            .await;

            // items.id=710: this run has no user present, and rehydrate_focus_run
            // leaves `attendance` at its fail-closed default, Unattended. The
            // spend gate therefore lets it spend only within a per-run budget
            // the user approved (provider_limits.approves_unattended) and
            // otherwise parks it. Do NOT set Attended here.
            let mut run = match result {
                Ok(run) => run,
                Err(e) => {
                    log::warn!(
                        "scheduled_sweep: rehydrate_focus_run failed for run '{focus_run_id}': {e}"
                    );
                    // items.id=681: a run found stale on resume is cancelled (the one
                    // shared helper), so the sweep does not retry it every tick.
                    crate::conductor::resume_staleness::cancel_stale_resume(
                        &e,
                        &user_id,
                        &persona_id,
                        &key_hex_str,
                        &focus_run_id,
                        app_handle.as_ref(),
                    )
                    .await;
                    continue;
                }
            };

            if let Err(e) = run.attach_lease(run_lease) {
                log::warn!(
                    "scheduled_sweep: could not attach the lease to run '{focus_run_id}': {e}"
                );
                continue;
            }
            // items.id=651 COND1-6 (task 200 F6): the resumed run is supervised like
            // the three detached run spawns, so a panic in it ends the run failed and
            // finishes its chat placeholder, instead of leaving the claimed run
            // 'running' (and the bubble empty) until the next login and unwinding the
            // whole tick. The sweep still waits for each run before the next.
            let on_panic = crate::commands::execution::PanickedRun {
                user_id: user_id.clone(),
                persona_id: persona_id.clone(),
                key_hex: key_hex_str.clone(),
                run_id: focus_run_id.clone(),
                epoch: run.lease.as_ref().and_then(|l| l.pinned_epoch()),
                chat: true,
                app_handle: run.app_handle.clone(),
            };
            let bg_user_id = user_id.clone();
            let bg_persona_id = persona_id.clone();
            let bg_key_hex = key_hex_str.clone();
            let bg_run_id = focus_run_id.clone();
            supervise_swept_run(
                async move {
                    let result = run.resume_execution().await;
                    // items.id=888 (F7): the guarded claim lost (a user resumed or
                    // cancelled the run since this tick read it). This tick wrote
                    // nothing; the winner owns the run and its chat reply, so there is
                    // nothing to finalize here.
                    if matches!(
                        result,
                        Err(crate::conductor::lifecycle::LifecycleError::ResumeRaced)
                    ) {
                        log::info!(
                            "scheduled_sweep: run '{bg_run_id}' was claimed elsewhere, skipped"
                        );
                        return Ok(());
                    }
                    if let Err(e) = &result {
                        log::warn!(
                            "scheduled_sweep: resume_execution failed for run '{bg_run_id}': {e}"
                        );
                    }
                    // items.id=587: this sweep resumes ANY due run regardless of
                    // origin (a chat's run that parked on a schedule_trigger, or a
                    // Board/Topic-originated one) -- finalize_chat_reply is a safe
                    // no-op when focus_run_id has no owning messages.db row, so it's
                    // always correct to call it here too, same as resume_run's own
                    // IPC handler now does.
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
                on_panic,
            )
            .await;
        }
    }
}
