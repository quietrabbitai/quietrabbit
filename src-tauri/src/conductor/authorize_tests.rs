// src-tauri/src/conductor/authorize_tests.rs
//
// Handoff 5 task 27, item 670: tests of FocusRun::authorize(), the AUTHORIZE phase of a run
// start. Tests only: they pin what authorize() does today (the key check, the Persona
// membership check, the focus_settings row, the tier ceiling, and the focus_runs row it
// writes at 'initializing') and change no behaviour.
//
// What these tests cannot reach: submit_focus_run's "not logged in" answer and
// load_and_authorize_run's crisis and plain-chat passthrough take a
// tauri::AppHandle<Wry>, which no test can build (see NOTES.md for task 27).

use std::collections::HashSet;
use std::sync::Arc;

use crate::conductor::concurrency::ConductorScheduler;
use crate::conductor::lifecycle::{FocusRun, LifecycleError};
use crate::conductor::run_plan::tests::{
    def_of, fixture_key_hex, launch, step, with_temp_shared_db,
};
use crate::conductor::tokens::{ActionDefinition, ExternalAccess};

const USER: &str = "user-670";
const OTHER_USER: &str = "user-670-other";
const PERSONA: &str = "persona-670";
const FOCUS: &str = "fixture-focus";

async fn seed_user(pool: &sqlx::SqlitePool, id: &str, name: &str) {
    sqlx::query(
        "INSERT INTO users (id, display_name, role, is_primary, auth_enabled, created_at) \
         VALUES (?, ?, 'user', 0, 0, '2026-01-01T00:00:00Z')",
    )
    .bind(id)
    .bind(name)
    .execute(pool)
    .await
    .unwrap();
}

/// The Persona anchor and USER's membership; OTHER_USER exists but is not a member.
async fn seed_persona(pool: &sqlx::SqlitePool) {
    seed_user(pool, USER, "Fixture 670").await;
    seed_user(pool, OTHER_USER, "Fixture 670 other").await;
    sqlx::query("INSERT INTO personas (id, created_at) VALUES (?, '2026-01-01T00:00:00Z')")
        .bind(PERSONA)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO user_personas (user_id, persona_id, joined_at) \
         VALUES (?, ?, '2026-01-01T00:00:00Z')",
    )
    .bind(USER)
    .bind(PERSONA)
    .execute(pool)
    .await
    .unwrap();
}

async fn seed_settings(pool: &sqlx::SqlitePool, max_permitted: ExternalAccess) {
    sqlx::query(
        "INSERT INTO focus_settings
         (persona_id, focus_id, context_flow, library_visibility,
          privacy_tier, max_permitted_tier, focus_profile, voice_override,
          created_at, updated_at)
         VALUES (?, ?, 'bidirectional', 'shared', 2, ?, 'open', NULL,
                 '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
    )
    .bind(PERSONA)
    .bind(FOCUS)
    .bind(max_permitted.as_str())
    .execute(pool)
    .await
    .unwrap();
}

fn run_of(
    pool: sqlx::SqlitePool,
    user: &str,
    key_hex: Option<String>,
    steps: Vec<ActionDefinition>,
) -> FocusRun {
    let mut run: FocusRun = FocusRun::new(
        user.to_owned(),
        PERSONA.to_owned(),
        FOCUS.to_owned(),
        pool,
        Arc::new(ConductorScheduler::new()),
        String::new(),
        false,
        key_hex,
        None,
        HashSet::new(),
        None,
    );
    run.focus_def = Some(def_of(steps));
    run.launch = launch(None);
    run.context_key = None;
    run
}

fn wanting(access: ExternalAccess) -> ActionDefinition {
    let mut s = step("reach");
    s.external_access_override = Some(access);
    s
}

/// How many focus_runs rows the Persona's outputs.db holds (opening it creates it).
async fn run_rows(key_hex: &str) -> Vec<(String, String)> {
    let mut conn =
        crate::persistence::output_store::open_outputs_db_retrying(USER, PERSONA, key_hex)
            .await
            .expect("outputs.db opens under the test root");
    sqlx::query_as("SELECT id, status FROM focus_runs ORDER BY id")
        .fetch_all(&mut conn)
        .await
        .unwrap()
}

/// No key, or an empty one: NoKey, before any read, and no run id is minted.
#[tokio::test]
async fn item_670_a_run_with_no_key_is_refused_before_anything_is_read_or_written() {
    with_temp_shared_db(|pool| async move {
        // No Persona and no settings are seeded: NoKey must come first.
        for key in [None, Some(String::new())] {
            let mut run = run_of(pool.clone(), USER, key, vec![step("a")]);
            assert!(matches!(run.authorize().await, Err(LifecycleError::NoKey)));
            assert!(run.focus_run_id.is_none());
            assert!(run.failure_handler.is_none());
        }
        assert!(run_rows(&fixture_key_hex()).await.is_empty());
    })
    .await;
}

/// A user who is not a member of the Persona: PersonaNotFound, no row.
#[tokio::test]
async fn item_670_a_user_outside_the_persona_is_refused_and_no_run_row_is_written() {
    with_temp_shared_db(|pool| async move {
        seed_persona(&pool).await;
        seed_settings(&pool, ExternalAccess::AnonymousRequired).await;
        let key = fixture_key_hex();
        let mut run = run_of(pool.clone(), OTHER_USER, Some(key.clone()), vec![step("a")]);
        match run.authorize().await {
            Err(LifecycleError::PersonaNotFound(msg)) => {
                assert!(msg.contains(PERSONA) && msg.contains(OTHER_USER), "{msg}")
            }
            other => panic!("expected PersonaNotFound, got {other:?}"),
        }
        assert!(run.focus_run_id.is_none());
        // The member's outputs.db has no row either.
        assert!(run_rows(&key).await.is_empty());
    })
    .await;
}

/// A member with no focus_settings row for this Focus: FocusSettingsNotFound (D6-303:
/// a hard error, never a default ceiling), no row.
#[tokio::test]
async fn item_670_a_focus_with_no_settings_row_is_refused_and_no_run_row_is_written() {
    with_temp_shared_db(|pool| async move {
        seed_persona(&pool).await;
        let key = fixture_key_hex();
        let mut run = run_of(pool.clone(), USER, Some(key.clone()), vec![step("a")]);
        match run.authorize().await {
            Err(LifecycleError::FocusSettingsNotFound(msg)) => {
                assert!(msg.contains(PERSONA) && msg.contains(FOCUS), "{msg}");
                assert!(
                    msg.contains("Configure this Focus before running."),
                    "{msg}"
                );
            }
            other => panic!("expected FocusSettingsNotFound, got {other:?}"),
        }
        assert!(run.focus_run_id.is_none());
        assert!(run_rows(&key).await.is_empty());
    })
    .await;
}

/// A step whose override is above the user's ceiling: TierViolation naming the step, the
/// override and the ceiling; no row.
#[tokio::test]
async fn item_670_a_step_above_the_users_ceiling_is_a_tier_violation_and_no_run_row_is_written() {
    with_temp_shared_db(|pool| async move {
        seed_persona(&pool).await;
        seed_settings(&pool, ExternalAccess::AnonymousRequired).await;
        let key = fixture_key_hex();
        let mut run = run_of(
            pool.clone(),
            USER,
            Some(key.clone()),
            vec![step("a"), wanting(ExternalAccess::AnonymousPreferred)],
        );
        match run.authorize().await {
            Err(LifecycleError::TierViolation(msg)) => assert_eq!(
                msg,
                "Step 'reach' requires external access 'anonymous_preferred' but focus \
                 ceiling is 'anonymous_required'."
            ),
            other => panic!("expected TierViolation, got {other:?}"),
        }
        assert!(run.focus_run_id.is_none());
        assert!(run.failure_handler.is_none());
        assert!(run_rows(&key).await.is_empty());
    })
    .await;
}

/// The ceiling is the lower of the user's setting and the Focus author's max_routing_tier
/// (def_of uses AnonymousPreferred): a user who allows Unrestricted still cannot run a step
/// that asks for Unrestricted in that Focus.
#[tokio::test]
async fn item_670_the_focus_authors_ceiling_also_bounds_a_step_override() {
    with_temp_shared_db(|pool| async move {
        seed_persona(&pool).await;
        seed_settings(&pool, ExternalAccess::Unrestricted).await;
        let key = fixture_key_hex();
        let mut run = run_of(
            pool.clone(),
            USER,
            Some(key.clone()),
            vec![wanting(ExternalAccess::Unrestricted)],
        );
        match run.authorize().await {
            Err(LifecycleError::TierViolation(msg)) => {
                assert!(
                    msg.ends_with("focus ceiling is 'anonymous_preferred'."),
                    "{msg}"
                )
            }
            other => panic!("expected TierViolation, got {other:?}"),
        }
        assert!(run_rows(&key).await.is_empty());
    })
    .await;
}

/// The happy path: a step override equal to the ceiling is allowed, a run id is minted, a
/// failure handler is built, and exactly one focus_runs row is written at 'initializing'.
#[tokio::test]
async fn item_670_an_authorized_run_writes_one_row_at_initializing() {
    with_temp_shared_db(|pool| async move {
        seed_persona(&pool).await;
        seed_settings(&pool, ExternalAccess::AnonymousRequired).await;
        let key = fixture_key_hex();
        let mut run = run_of(
            pool.clone(),
            USER,
            Some(key.clone()),
            vec![step("a"), wanting(ExternalAccess::AnonymousRequired)],
        );
        run.authorize().await.expect("authorize succeeds");
        let id = run.focus_run_id.clone().expect("a run id is minted");
        assert!(run.failure_handler.is_some());
        assert_eq!(run_rows(&key).await, vec![(id, "initializing".to_owned())]);
    })
    .await;
}

/// authorize_checks() alone writes nothing even when every check passes: the record is
/// open_record()'s alone (items.id=901).
#[tokio::test]
async fn item_670_the_checks_alone_write_no_row() {
    with_temp_shared_db(|pool| async move {
        seed_persona(&pool).await;
        seed_settings(&pool, ExternalAccess::AnonymousRequired).await;
        let key = fixture_key_hex();
        let mut run = run_of(pool.clone(), USER, Some(key.clone()), vec![step("a")]);
        run.authorize_checks().await.expect("checks pass");
        assert!(run.focus_run_id.is_none());
        assert!(run_rows(&key).await.is_empty());
    })
    .await;
}

fn squash(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// submit_focus_run and load_and_authorize_run take a tauri::AppHandle<Wry>, which a test
/// cannot build, so their behaviour cannot be called here. This pins their source shape
/// instead (the same kind of check plan_gate_tests.rs uses): submit_focus_run answers
/// "not logged in" from the key registry before it takes the lease or calls
/// load_and_authorize_run (the crisis check runs before all of them); and
/// load_and_authorize_run hands the crisis flag and the plain-chat flag to the run unchanged.
#[test]
fn item_670_submit_focus_run_refuses_with_no_key_first_and_the_wrapper_passes_its_flags_through() {
    let src = squash(include_str!("../commands/execution.rs"));
    let submit = src
        .split("pub async fn submit_focus_run(")
        .nth(1)
        .expect("submit_focus_run exists");
    let at = |needle: &str| {
        submit
            .find(needle)
            .unwrap_or_else(|| panic!("submit_focus_run has `{needle}`"))
    };
    let refuse = at(".ok_or_else(|| \"not logged in\".to_owned())?;");
    assert!(refuse < at("lease_for_session("));
    // items.id=1105: the crisis check is first, so this refusal carries the block too.
    assert!(at("crisis::detect(") < refuse);
    assert!(refuse < at("load_and_authorize_run("));

    let wrapper = src
        .split("pub(crate) async fn load_and_authorize_run(")
        .nth(1)
        .expect("load_and_authorize_run exists");
    let wrapper = wrapper
        .split("pub async fn submit_focus_run(")
        .next()
        .unwrap();
    assert!(wrapper.contains("request.topic_id, confirmed_cross_persona_fact_ids,"));
    assert!(wrapper.contains("run.crisis_floor_triggered = crisis_detected;"));
}
