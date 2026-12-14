// src-tauri/src/conductor/scheduled_sweep_tests.rs
//
// Handoff 5 task 27, item 671: tests of conductor::scheduled_sweep::run_periodic_sweep.
// Tests only: they pin what one sweep tick does today and change no behaviour.
//
// How the tests see what the sweep did: a due run of a one-time (latched) chat fails
// rehydrate_focus_run with ResumeOneTimeChat, and the sweep then cancels it through
// resume_staleness::cancel_stale_resume. So a run that stays 'awaiting_schedule' was never
// reached, and a run that is 'cancelled' was reached, failed to rehydrate, and was skipped.
//
// Not tested here (see NOTES.md for task 27): a run that rehydrates and resumes. That needs a
// DB-composed Focus whose step is scheduled, and resuming it runs a model step; the
// resume_execution error log and the finalize_chat_reply call after it are therefore not
// reached. The warn-or-debug choice of the log line for a failed per-persona query is not
// asserted either (log output is not captured here).

use std::sync::Arc;

use chrono::{Duration, Utc};

use crate::auth::registry::{KeyRegistry, UnlockedKey};
use crate::conductor::concurrency::ConductorScheduler;
use crate::conductor::resume_staleness::ONE_TIME_CHAT_NOT_RESUMED;
use crate::conductor::run_plan::tests::{fixture_key_hex, with_temp_shared_db};
use crate::conductor::scheduled_sweep::run_periodic_sweep;
use crate::persistence::output_store::open_outputs_db_retrying;

const USER: &str = "user-671";
const P1: &str = "persona-671-a";
const P2: &str = "persona-671-b";
const CHAT: &str = "chat-671-one-time";

async fn resident(user: &str) -> KeyRegistry {
    let registry = KeyRegistry::default();
    registry
        .replace(UnlockedKey {
            user_id: user.to_owned(),
            data_key: [0x77; crate::auth::kdf::MASTER_KEY_LEN],
            key_epoch: 1,
            sharing_private_key: [0u8; 32],
            unlocked_at: crate::providers::utils::now(),
        })
        .await;
    registry
}

/// USER and their membership of each Persona, joined in the order given (the sweep lists
/// them ORDER BY joined_at).
async fn seed_member(pool: &sqlx::SqlitePool, personas: &[&str]) {
    sqlx::query(
        "INSERT INTO users (id, display_name, role, is_primary, auth_enabled, created_at) \
         VALUES (?, 'Fixture 671', 'user', 0, 0, '2026-01-01T00:00:00Z')",
    )
    .bind(USER)
    .execute(pool)
    .await
    .unwrap();
    for (i, p) in personas.iter().enumerate() {
        sqlx::query("INSERT INTO personas (id, created_at) VALUES (?, '2026-01-01T00:00:00Z')")
            .bind(p)
            .execute(pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO user_personas (user_id, persona_id, joined_at) VALUES (?, ?, ?)")
            .bind(USER)
            .bind(p)
            .bind(format!("2026-01-0{}T00:00:00Z", i + 1))
            .execute(pool)
            .await
            .unwrap();
    }
}

/// Latch CHAT as a one-time chat in the Persona's outputs.db.
async fn latch_chat(persona: &str) {
    let mut conn = open_outputs_db_retrying(USER, persona, &fixture_key_hex())
        .await
        .unwrap();
    crate::persistence::session_store::latch_write_suppressed(
        &mut conn,
        CHAT,
        "fixture-focus",
        "run-that-latched",
    )
    .await
    .unwrap();
}

/// A run parked at 'awaiting_schedule' whose step's fire time passed an hour ago.
async fn seed_due_run(persona: &str, run_id: &str, focus_id: &str, chat: Option<&str>) {
    let mut conn = open_outputs_db_retrying(USER, persona, &fixture_key_hex())
        .await
        .unwrap();
    let now = crate::providers::utils::now();
    sqlx::query(
        "INSERT INTO focus_runs
         (id, focus_id, status, is_fast_lane, is_quick_ask, user_input, started_at, context_key)
         VALUES (?, ?, 'awaiting_schedule', 0, 0, 'hello', ?, ?)",
    )
    .bind(run_id)
    .bind(focus_id)
    .bind(&now)
    .bind(chat)
    .execute(&mut conn)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO focus_run_steps
         (id, focus_run_id, action_id, sequence_index, status, scheduled_for, created_at,
          updated_at)
         VALUES (?, ?, 'step_a', 0, 'pending', ?, ?, ?)",
    )
    .bind(format!("{run_id}-step"))
    .bind(run_id)
    .bind((Utc::now() - Duration::hours(1)).to_rfc3339())
    .bind(&now)
    .bind(&now)
    .execute(&mut conn)
    .await
    .unwrap();
}

/// The run's status and its recorded cancel reason, if any.
async fn state_of(persona: &str, run_id: &str) -> (String, Option<String>) {
    let mut conn = open_outputs_db_retrying(USER, persona, &fixture_key_hex())
        .await
        .unwrap();
    sqlx::query_as(
        "SELECT status, json_extract(notes, '$.cancel_reason') FROM focus_runs WHERE id = ?",
    )
    .bind(run_id)
    .fetch_one(&mut conn)
    .await
    .unwrap()
}

fn untouched() -> (String, Option<String>) {
    ("awaiting_schedule".to_owned(), None)
}

fn cancelled_one_time() -> (String, Option<String>) {
    (
        "cancelled".to_owned(),
        Some(ONE_TIME_CHAT_NOT_RESUMED.to_owned()),
    )
}

fn dead_pool() -> sqlx::SqlitePool {
    sqlx::SqlitePool::connect_lazy("sqlite:///qr-671-no-such-dir/none.db").unwrap()
}

/// The control for the tests below: with a key resident, a due run of a one-time chat is
/// reached, fails to rehydrate, and is cancelled with the one-time-chat reason.
#[tokio::test]
async fn item_671_a_due_run_that_cannot_be_resumed_is_reached_and_cancelled() {
    with_temp_shared_db(|pool| async move {
        seed_member(&pool, &[P1]).await;
        latch_chat(P1).await;
        seed_due_run(P1, "run-1", "fixture-focus", Some(CHAT)).await;
        let registry = resident(USER).await;
        run_periodic_sweep(&pool, &registry, &Arc::new(ConductorScheduler::new()), None).await;
        assert_eq!(state_of(P1, "run-1").await, cancelled_one_time());
    })
    .await;
}

/// No account resident: the tick returns at once and touches nothing.
#[tokio::test]
async fn item_671_with_no_key_resident_the_tick_touches_nothing() {
    with_temp_shared_db(|pool| async move {
        seed_member(&pool, &[P1]).await;
        latch_chat(P1).await;
        seed_due_run(P1, "run-1", "fixture-focus", Some(CHAT)).await;
        let registry = KeyRegistry::default();
        run_periodic_sweep(&pool, &registry, &Arc::new(ConductorScheduler::new()), None).await;
        assert_eq!(state_of(P1, "run-1").await, untouched());
    })
    .await;
}

/// A rotation being prepared (the writer gate draining): the sweep lease is refused and the
/// tick returns, touching nothing.
#[tokio::test]
async fn item_671_while_a_rotation_drains_the_gate_the_tick_touches_nothing() {
    with_temp_shared_db(|pool| async move {
        seed_member(&pool, &[P1]).await;
        latch_chat(P1).await;
        seed_due_run(P1, "run-1", "fixture-focus", Some(CHAT)).await;
        let registry = resident(USER).await;
        let drain = crate::auth::writer_gate::begin_drain(USER).expect("no drain yet");
        run_periodic_sweep(&pool, &registry, &Arc::new(ConductorScheduler::new()), None).await;
        drop(drain);
        assert_eq!(state_of(P1, "run-1").await, untouched());
    })
    .await;
}

/// The Persona listing fails (shared.db cannot be reached): the tick returns, touches no
/// run, and leaves no sweep lease behind.
#[tokio::test]
async fn item_671_a_failed_persona_listing_ends_the_tick_and_touches_nothing() {
    with_temp_shared_db(|pool| async move {
        seed_member(&pool, &[P1]).await;
        latch_chat(P1).await;
        seed_due_run(P1, "run-1", "fixture-focus", Some(CHAT)).await;
        let registry = resident(USER).await;
        run_periodic_sweep(
            &dead_pool(),
            &registry,
            &Arc::new(ConductorScheduler::new()),
            None,
        )
        .await;
        assert_eq!(state_of(P1, "run-1").await, untouched());
        assert_eq!(crate::auth::writer_gate::live_leases(USER), 0);
    })
    .await;
}

/// One Persona's due-run query fails (its outputs.db is not a database) and the sweep goes on
/// to the next Persona. There, a run that fails to rehydrate for an ordinary reason (its
/// Focus does not exist) is skipped and left parked for a later tick, and each run of a
/// one-time chat is cancelled. Both one-time runs being cancelled shows that a failed
/// rehydrate skips only that run; the order of the due runs is SQLite's and is not relied on.
#[tokio::test]
async fn item_671_one_personas_failure_and_one_runs_failure_do_not_stop_the_tick() {
    with_temp_shared_db(|pool| async move {
        seed_member(&pool, &[P1, P2]).await;
        // P1 first (joined first): its outputs.db holds bytes that are no database.
        let p1_db =
            crate::providers::utils::db_path_outputs(USER, P1).expect("the test ids are safe");
        std::fs::create_dir_all(p1_db.parent().unwrap()).unwrap();
        std::fs::write(&p1_db, vec![0x5au8; 8192]).unwrap();

        latch_chat(P2).await;
        seed_due_run(P2, "run-no-focus", "no-such-focus-671", None).await;
        seed_due_run(P2, "run-one-time", "fixture-focus", Some(CHAT)).await;
        seed_due_run(P2, "run-one-time-2", "fixture-focus", Some(CHAT)).await;

        let registry = resident(USER).await;
        run_periodic_sweep(&pool, &registry, &Arc::new(ConductorScheduler::new()), None).await;

        // Both one-time runs are cancelled whatever order the query lists them in: a tick
        // that stopped at the first failed rehydrate would leave the second parked.
        assert_eq!(state_of(P2, "run-one-time").await, cancelled_one_time());
        assert_eq!(state_of(P2, "run-one-time-2").await, cancelled_one_time());
        assert_eq!(state_of(P2, "run-no-focus").await, untouched());
        // P1's file is still the bytes it was: the sweep wrote nothing there.
        assert_eq!(std::fs::read(&p1_db).unwrap(), vec![0x5au8; 8192]);
        assert_eq!(crate::auth::writer_gate::live_leases(USER), 0);
    })
    .await;
}
