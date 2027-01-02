// Tests of conductor::nightly_quality (items.id=593). The judge is a fake: no
// test needs a model.

use super::*;
use crate::persistence::output_store::{save_output_with_metadata, OutputCreationMetadata};
use crate::persistence::quality_score_store::{score_groups, UnjudgedOutput};

fn unjudged(id: &str, content: &str, model: &str, provider: Option<&str>) -> UnjudgedOutput {
    UnjudgedOutput {
        output_id: id.to_owned(),
        focus_run_id: "run-1".to_owned(),
        content: content.to_owned(),
        producing_model_id: model.to_owned(),
        producing_provider_id: provider.map(str::to_owned),
        producing_task_type: "generate".to_owned(),
        user_input: None,
    }
}

fn conditions() -> Conditions {
    let now = Utc::now();
    Conditions {
        due: true,
        key_resident: true,
        gate_open: true,
        visible_leases: 0,
        last_active_at: Some(now - chrono::Duration::minutes(10)),
        now,
        installed_judges: vec![primary_judge().to_owned()],
    }
}

// -- run conditions (D1, decisions.id=847) -----------------------------------

#[test]
fn every_run_condition_must_hold() {
    assert_eq!(may_run(&conditions()), Ok(()));
    type Change = fn(&mut Conditions);
    let cases: [(Change, Skip); 7] = [
        (|c| c.due = false, Skip::NotDue),
        (|c| c.key_resident = false, Skip::NoKey),
        (|c| c.gate_open = false, Skip::GateBusy),
        (|c| c.visible_leases = 1, Skip::GateBusy),
        (
            |c| c.last_active_at = Some(c.now - chrono::Duration::minutes(2)),
            Skip::UserActive,
        ),
        (|c| c.last_active_at = None, Skip::UserActive),
        (
            |c| c.installed_judges = vec!["llama3.2:3b".to_owned()],
            Skip::NoJudge,
        ),
    ];
    for (change, skip) in cases {
        let mut c = conditions();
        change(&mut c);
        assert_eq!(may_run(&c), Err(skip));
    }
    // Exactly the idle minutes is enough.
    let mut c = conditions();
    c.last_active_at = Some(c.now - chrono::Duration::minutes(IDLE_MINUTES));
    assert_eq!(may_run(&c), Ok(()));
}

// -- the judge ---------------------------------------------------------------

#[test]
fn the_judge_is_the_default_one_unless_it_judges_itself() {
    let both = [primary_judge().to_owned(), second_judge().to_owned()];
    let primary = [primary_judge().to_owned()];
    let second = [second_judge().to_owned()];
    assert_eq!(
        choose_judge("some-hosted-model", &both),
        Some((primary_judge().to_owned(), false))
    );
    assert_eq!(
        choose_judge(primary_judge(), &both),
        Some((second_judge().to_owned(), false))
    );
    assert_eq!(
        choose_judge(primary_judge(), &primary),
        Some((primary_judge().to_owned(), true))
    );
    assert_eq!(
        choose_judge(second_judge(), &second),
        Some((second_judge().to_owned(), true))
    );
    assert_eq!(
        choose_judge("llama3.2:3b", &second),
        Some((second_judge().to_owned(), false))
    );
    assert_eq!(
        choose_judge(primary_judge(), &["llama3.2:3b".to_owned()]),
        None
    );
}

#[test]
fn a_long_output_is_cut_to_its_head_and_tail_on_character_boundaries() {
    let short = "é".repeat(10);
    assert_eq!(head_and_tail(&short, 10), (short.clone(), false));
    let long = format!(
        "{}{}{}",
        "A".repeat(3000),
        "é".repeat(5000),
        "Z".repeat(3000)
    );
    let (cut, truncated) = head_and_tail(&long, INPUT_CHARS);
    assert!(truncated);
    assert!(cut.starts_with(&"A".repeat(3000)));
    assert!(cut.ends_with(&"Z".repeat(3000)));
    assert_eq!(
        cut.chars().count(),
        INPUT_CHARS + "\n[... cut ...]\n".chars().count()
    );
    // An odd limit still keeps limit characters.
    let (cut, _) = head_and_tail("abcdefghij", 5);
    assert_eq!(cut, "ab\n[... cut ...]\nhij");
}

#[test]
fn the_prompt_holds_the_rubric_the_task_and_the_output_and_names_no_model() {
    let mut o = unjudged(
        "o-1",
        "the draft text",
        "some-hosted-model",
        Some("provider-a"),
    );
    let (p, truncated) = prompt_for(&o);
    assert!(!truncated);
    assert!(p.starts_with(RUBRIC));
    assert!(p.contains("Task type: generate"));
    assert!(p.contains("<<<OUTPUT\nthe draft text\nOUTPUT>>>"));
    assert!(!p.contains("REQUEST"));
    assert!(!p.contains("some-hosted-model") && !p.contains("provider-a"));
    o.user_input = Some("write me a note".to_owned());
    assert!(prompt_for(&o)
        .0
        .contains("<<<REQUEST\nwrite me a note\nREQUEST>>>"));
    for name in ["llama", "qwen", "ollama", "claude", "gpt", "gemini"] {
        assert!(
            !RUBRIC.to_lowercase().contains(name),
            "the rubric names {name}"
        );
    }
}

/// The rubric is pinned: a change is reviewed and RUBRIC_VERSION moves with it.
#[test]
fn the_rubric_is_pinned() {
    use sha2::{Digest, Sha256};
    let digest = crate::auth::subkeys::encode_hex(&Sha256::digest(RUBRIC.as_bytes()));
    assert_eq!(
        (RUBRIC_VERSION, &digest[..16]),
        (1, RUBRIC_DIGEST_PREFIX),
        "RUBRIC changed: review it, bump RUBRIC_VERSION and update this test"
    );
}
const RUBRIC_DIGEST_PREFIX: &str = "daf8f833b682a847";

#[test]
fn a_verdict_parses_strictly_and_maps_one_to_zero_and_five_to_one() {
    let v = |s: &str| parse_verdict(s);
    assert_eq!(
        v(r#"{"score":1,"confidence":0.9}"#),
        Some(Verdict {
            quality: 0.0,
            confidence: 0.9
        })
    );
    assert_eq!(
        v(r#"Here: {"score":5,"confidence":1.0,"reasons":["clear"]} done"#),
        Some(Verdict {
            quality: 1.0,
            confidence: 1.0
        })
    );
    assert_eq!(v(r#"{"score":3,"confidence":0.7}"#).unwrap().quality, 0.5);
    for bad in [
        r#"{"score":0,"confidence":0.9}"#,
        r#"{"score":6,"confidence":0.9}"#,
        r#"{"score":4.5,"confidence":0.9}"#,
        r#"{"score":"4","confidence":0.9}"#,
        r#"{"score":4,"confidence":1.5}"#,
        r#"{"score":4}"#,
        "not json",
        "{broken",
    ] {
        assert_eq!(v(bad), None, "{bad}");
    }
}

#[test]
fn a_low_confidence_verdict_writes_nothing_and_a_middling_one_is_marked() {
    let o = unjudged("o-1", "text", "m", None);
    let row = |c: f64| {
        score_row(
            &o,
            &Verdict {
                quality: 0.5,
                confidence: c,
            },
            primary_judge(),
            false,
            true,
            "t",
        )
    };
    assert_eq!(row(0.59), None);
    let middling = row(0.6).unwrap();
    assert!(middling.low_confidence && middling.truncated);
    assert!(!row(0.8).unwrap().low_confidence);
    assert_eq!(row(0.9).unwrap().provider_id, None);
}

// -- the tick, with a fake judge -----------------------------------------------

struct FakeJudge {
    answer: String,
    asked: Mutex<Vec<(String, String)>>,
}

impl FakeJudge {
    fn answering(answer: &str) -> Self {
        Self {
            answer: answer.to_owned(),
            asked: Mutex::new(Vec::new()),
        }
    }
    fn calls(&self) -> Vec<(String, String)> {
        self.asked.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl Judge for FakeJudge {
    async fn judge(&self, model: &str, prompt: &str) -> Result<String, String> {
        self.asked
            .lock()
            .unwrap()
            .push((model.to_owned(), prompt.to_owned()));
        Ok(self.answer.clone())
    }
}

const KEY: &str = "0404040404040404040404040404040404040404040404040404040404040404";
const USER: &str = "nq-user";

struct Env {
    _lock: tokio::sync::MutexGuard<'static, ()>,
    saved: Option<String>,
    _dir: tempfile::TempDir,
    pool: sqlx::SqlitePool,
}

impl Drop for Env {
    fn drop(&mut self) {
        // A test that signed USER in leaves the resident slot as it found it
        // (the slot guard, ENV_MUTEX, is still held here).
        crate::auth::epoch_guard::clear_resident_for(USER);
        match &self.saved {
            Some(v) => std::env::set_var("QR_DATA_ROOT", v),
            None => std::env::remove_var("QR_DATA_ROOT"),
        }
    }
}

/// A migrated shared.db with the account, its Personas, an idle session, the
/// judge installed and the nightly hour at 0 (so the pass is owed all day).
async fn env(personas: &[&str]) -> Env {
    env_held(crate::test_support::ENV_MUTEX.lock().await, personas).await
}

/// env() for a test that took ENV_MUTEX itself, because it writes the
/// resident-epoch slot (writer_gate's slot-guard scan wants the guard bound in
/// the test that writes).
async fn env_held(lock: tokio::sync::MutexGuard<'static, ()>, personas: &[&str]) -> Env {
    let saved = std::env::var("QR_DATA_ROOT").ok();
    let dir = tempfile::tempdir().unwrap();
    std::env::set_var("QR_DATA_ROOT", dir.path());
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            sqlx::sqlite::SqliteConnectOptions::new()
                .filename(dir.path().join("shared-test.db"))
                .create_if_missing(true),
        )
        .await
        .unwrap();
    {
        let mut conn = pool.acquire().await.unwrap();
        crate::persistence::migrations::run_migrations(&mut conn, "shared", None)
            .await
            .unwrap();
    }
    for p in personas {
        crate::test_support::grant_persona(&pool, USER, p).await;
    }
    let ten_minutes_ago = (Utc::now() - chrono::Duration::minutes(10)).to_rfc3339();
    sqlx::query(
        "INSERT INTO auth_sessions (session_id, user_id, created_at, last_active_at, expires_at)
         VALUES ('s-1', ?, ?, ?, '2999-01-01T00:00:00Z')",
    )
    .bind(USER)
    .bind(&ten_minutes_ago)
    .bind(&ten_minutes_ago)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("UPDATE instance_config SET value = '0' WHERE key = 'nightly_batch_hour'")
        .execute(&pool)
        .await
        .unwrap();
    set_installed(&pool, primary_judge(), true).await;
    Env {
        _lock: lock,
        saved,
        _dir: dir,
        pool,
    }
}

async fn set_installed(pool: &sqlx::SqlitePool, tag: &str, installed: bool) {
    let n = sqlx::query(
        "UPDATE providers SET installed = ? WHERE provider_type = 'local_model' AND local_model_tag = ?",
    )
    .bind(i64::from(installed))
    .bind(tag)
    .execute(pool)
    .await
    .unwrap()
    .rows_affected();
    assert_eq!(n, 1, "the catalogue has a row for {tag}");
}

async fn seed(persona: &str, outputs: &[(&str, &str, Option<&str>)]) {
    crate::persistence::output_store::test_seed_focus_run(USER, persona, KEY, "run-1", "f")
        .await
        .unwrap();
    for (id, model, provider) in outputs {
        let meta = OutputCreationMetadata {
            timing: None,
            instruction_pieces: Vec::new(),
            producing_model_id: Some((*model).to_owned()),
            producing_provider_id: provider.map(str::to_owned),
            producing_task_type: Some("generate".to_owned()),
        };
        save_output_with_metadata(
            USER,
            persona,
            KEY,
            "run-1",
            "draft",
            "SECRET DRAFT TEXT",
            "general",
            Some(id),
            None,
            &meta,
        )
        .await
        .unwrap();
    }
}

fn account() -> Account {
    Account {
        user_id: USER.to_owned(),
        key_hex: zeroize::Zeroizing::new(KEY.to_owned()),
        key_epoch: crate::auth::data_key::INITIAL_KEY_EPOCH,
    }
}

/// The instance_config row shared_055.sql created. Nothing writes it since
/// items.id=1072 (D7: no stored marker), so it stays ''.
async fn done_at(pool: &sqlx::SqlitePool) -> String {
    sqlx::query_scalar("SELECT value FROM instance_config WHERE key = 'quality_pass_done_at'")
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Two per tick, then the rest, then the day is done for the account and later
/// ticks judge nothing more. Nothing is recorded (D7). A hosted producer is judged by the LOCAL judge (D4), the
/// judge sees the output and the rows do not, and the scores group by provider.
#[tokio::test]
async fn a_day_of_ticks_judges_every_output_once_then_stops() {
    let env = env(&["p-1"]).await;
    seed(
        "p-1",
        &[
            ("o-1", "llama3.2:3b", None),
            ("o-2", "shared-model", Some("provider-a")),
            ("o-3", "shared-model", Some("provider-b")),
        ],
    )
    .await;
    let scheduler = crate::conductor::concurrency::ConductorScheduler::new();
    let judge = FakeJudge::answering(r#"{"score":5,"confidence":0.9,"reasons":["fine"]}"#);
    let a = account();
    let now = Utc::now();

    let first = run_tick(&env.pool, Some(&a), &scheduler, &judge, now)
        .await
        .unwrap();
    assert_eq!(first.judged, PER_TICK);
    assert!(!first.finished);
    let second = run_tick(&env.pool, Some(&a), &scheduler, &judge, now)
        .await
        .unwrap();
    assert_eq!(second.judged, 1);
    let third = run_tick(&env.pool, Some(&a), &scheduler, &judge, now)
        .await
        .unwrap();
    assert!(third.finished && third.judged == 0);
    let later = run_tick(
        &env.pool,
        Some(&a),
        &scheduler,
        &judge,
        now + chrono::Duration::minutes(5),
    )
    .await
    .unwrap();
    assert!(later.finished && later.judged == 0, "{later:?}");
    assert_eq!(done_at(&env.pool).await, "", "nothing is stored (D7)");

    let calls = judge.calls();
    assert_eq!(calls.len(), 3);
    assert!(calls
        .iter()
        .all(|(m, p)| m == primary_judge() && p.contains("SECRET DRAFT TEXT")));
    let mut conn = quality_score_store::open(USER, "p-1", KEY).await.unwrap();
    let metas: Vec<String> = sqlx::query_scalar("SELECT extra_metadata FROM model_quality_scores")
        .fetch_all(&mut conn)
        .await
        .unwrap();
    assert_eq!(metas.len(), 3);
    assert!(metas
        .iter()
        .all(|m| !m.contains("SECRET") && !m.contains("fine")));
    let groups: Vec<(Option<String>, String)> = score_groups(&mut conn)
        .await
        .unwrap()
        .into_iter()
        .map(|g| (g.provider_id, g.model_id))
        .collect();
    assert_eq!(
        groups,
        [
            (None, "llama3.2:3b".to_owned()),
            (Some("provider-a".to_owned()), "shared-model".to_owned()),
            (Some("provider-b".to_owned()), "shared-model".to_owned()),
        ]
    );
}

/// The daily cap holds across ticks.
#[tokio::test]
async fn the_daily_cap_holds() {
    let env = env(&["p-1"]).await;
    let ids: Vec<String> = (0..DAILY_CAP + 3).map(|i| format!("o-{i:02}")).collect();
    let rows: Vec<(&str, &str, Option<&str>)> = ids
        .iter()
        .map(|i| (i.as_str(), "llama3.2:3b", None))
        .collect();
    seed("p-1", &rows).await;
    let scheduler = crate::conductor::concurrency::ConductorScheduler::new();
    let judge = FakeJudge::answering(r#"{"score":4,"confidence":0.95}"#);
    let a = account();
    let now = Utc::now();
    let mut judged = 0;
    let mut finished = false;
    for _ in 0..(DAILY_CAP / PER_TICK + 3) {
        let s = run_tick(&env.pool, Some(&a), &scheduler, &judge, now)
            .await
            .unwrap();
        judged += s.judged;
        finished = s.finished;
    }
    assert_eq!(judged, DAILY_CAP);
    assert!(finished, "the cap ends the account's day");
}

/// D2: an output older than LOOKBACK_DAYS is never judged.
#[tokio::test]
async fn an_output_older_than_the_lookback_is_not_judged() {
    let env = env(&["p-1"]).await;
    seed(
        "p-1",
        &[
            ("o-old", "llama3.2:3b", None),
            ("o-new", "llama3.2:3b", None),
        ],
    )
    .await;
    {
        let mut conn = quality_score_store::open(USER, "p-1", KEY).await.unwrap();
        let old = (Utc::now() - chrono::Duration::days(LOOKBACK_DAYS + 1)).to_rfc3339();
        sqlx::query("UPDATE outputs SET created_at = ? WHERE id = 'o-old'")
            .bind(&old)
            .execute(&mut conn)
            .await
            .unwrap();
    }
    let scheduler = crate::conductor::concurrency::ConductorScheduler::new();
    let judge = FakeJudge::answering(r#"{"score":4,"confidence":0.9}"#);
    let a = account();
    let now = Utc::now();
    assert_eq!(
        run_tick(&env.pool, Some(&a), &scheduler, &judge, now)
            .await
            .unwrap()
            .judged,
        1
    );
    assert!(
        run_tick(&env.pool, Some(&a), &scheduler, &judge, now)
            .await
            .unwrap()
            .finished
    );
    assert_eq!(judge.calls().len(), 1, "only the recent output was judged");
}

/// Each Persona's rows land in its own outputs.db (decisions.id=546).
#[tokio::test]
async fn each_personas_scores_stay_in_its_own_outputs_db() {
    let env = env(&["p-1", "p-2"]).await;
    seed("p-1", &[("o-a", "llama3.2:3b", None)]).await;
    seed("p-2", &[("o-b", "llama3.2:3b", None)]).await;
    let scheduler = crate::conductor::concurrency::ConductorScheduler::new();
    let judge = FakeJudge::answering(r#"{"score":2,"confidence":0.9}"#);
    run_tick(&env.pool, Some(&account()), &scheduler, &judge, Utc::now())
        .await
        .unwrap();
    for (persona, own) in [("p-1", "o-a"), ("p-2", "o-b")] {
        let mut conn = quality_score_store::open(USER, persona, KEY).await.unwrap();
        let ids: Vec<String> = sqlx::query_scalar(
            "SELECT json_extract(extra_metadata, '$.output_id') FROM model_quality_scores",
        )
        .fetch_all(&mut conn)
        .await
        .unwrap();
        assert_eq!(ids, [own]);
    }
}

/// Nothing is judged while the user is at work, while a reply runs, with no
/// key, or with no judge installed; and a bad answer writes nothing.
#[tokio::test]
async fn a_tick_does_nothing_unless_every_condition_holds() {
    let env = env(&["p-1"]).await;
    // Its own output id: the failure count is per app session (a static), so
    // an id another test uses would be passed over there.
    seed("p-1", &[("o-fails-twice", "llama3.2:3b", None)]).await;
    let scheduler = crate::conductor::concurrency::ConductorScheduler::new();
    let good = FakeJudge::answering(r#"{"score":3,"confidence":0.9}"#);
    let a = account();
    let now = Utc::now();

    assert_eq!(
        run_tick(&env.pool, None, &scheduler, &good, now).await,
        Err(Skip::NoKey)
    );
    let reply =
        crate::auth::writer_gate::acquire(USER, crate::auth::writer_gate::Kind::Reply).unwrap();
    assert_eq!(
        run_tick(&env.pool, Some(&a), &scheduler, &good, now).await,
        Err(Skip::GateBusy)
    );
    drop(reply);
    sqlx::query("UPDATE auth_sessions SET last_active_at = ?")
        .bind(Utc::now().to_rfc3339())
        .execute(&env.pool)
        .await
        .unwrap();
    assert_eq!(
        run_tick(&env.pool, Some(&a), &scheduler, &good, now).await,
        Err(Skip::UserActive)
    );
    sqlx::query("UPDATE auth_sessions SET last_active_at = ?")
        .bind((Utc::now() - chrono::Duration::minutes(10)).to_rfc3339())
        .execute(&env.pool)
        .await
        .unwrap();
    set_installed(&env.pool, primary_judge(), false).await;
    assert_eq!(
        run_tick(&env.pool, Some(&a), &scheduler, &good, now).await,
        Err(Skip::NoJudge)
    );
    set_installed(&env.pool, primary_judge(), true).await;
    // The slot taken by a user's call ends the tick before any judge call.
    let held = scheduler
        .inference_slot(
            "user-run",
            crate::conductor::concurrency::PathPriority::Interactive,
        )
        .await
        .unwrap();
    assert_eq!(
        run_tick(&env.pool, Some(&a), &scheduler, &good, now).await,
        Err(Skip::SlotBusy)
    );
    drop(held);
    assert!(
        good.calls().is_empty(),
        "no judge call while any condition failed"
    );

    // A bad answer writes nothing, twice, then the output is passed over.
    let bad = FakeJudge::answering("I think it is good");
    for _ in 0..2 {
        let s = run_tick(&env.pool, Some(&a), &scheduler, &bad, now)
            .await
            .unwrap();
        assert_eq!((s.judged, s.failed), (0, 1));
    }
    let after = run_tick(&env.pool, Some(&a), &scheduler, &bad, now)
        .await
        .unwrap();
    assert!(
        after.finished,
        "the output that failed twice is passed over: {after:?}"
    );
    let mut conn = quality_score_store::open(USER, "p-1", KEY).await.unwrap();
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM model_quality_scores")
        .fetch_one(&mut conn)
        .await
        .unwrap();
    assert_eq!(n, 0);
}

// -- dropped verdicts and passed-over outputs ----------------------------------

/// Unsure (below the floor) about any output whose text says UNSURE.
struct SplitJudge {
    asked: Mutex<u32>,
}

#[async_trait::async_trait]
impl Judge for SplitJudge {
    async fn judge(&self, _model: &str, prompt: &str) -> Result<String, String> {
        *self.asked.lock().unwrap() += 1;
        let confidence = if prompt.contains("UNSURE") { 0.5 } else { 0.9 };
        Ok(format!(r#"{{"score":3,"confidence":{confidence}}}"#))
    }
}

/// Two low-confidence outputs, older than a third: each is judged once, the
/// third is reached, the day is done, and a new app session the next day
/// still leaves the two alone.
#[tokio::test]
async fn a_dropped_verdict_is_persisted_and_never_retried() {
    let env = env(&["p-1"]).await;
    seed(
        "p-1",
        &[
            ("drop-1", "llama3.2:3b", None),
            ("drop-2", "llama3.2:3b", None),
            ("drop-3", "llama3.2:3b", None),
        ],
    )
    .await;
    {
        let mut conn = quality_score_store::open(USER, "p-1", KEY).await.unwrap();
        sqlx::query("UPDATE outputs SET content = 'UNSURE' WHERE id IN ('drop-1', 'drop-2')")
            .execute(&mut conn)
            .await
            .unwrap();
    }
    let scheduler = crate::conductor::concurrency::ConductorScheduler::new();
    let judge = SplitJudge {
        asked: Mutex::new(0),
    };
    let a = account();
    let now = Utc::now();
    let (mut judged, mut dropped) = (0, 0);
    for _ in 0..10 {
        if let Ok(s) = run_tick(&env.pool, Some(&a), &scheduler, &judge, now).await {
            judged += s.judged;
            dropped += s.dropped;
        }
    }
    assert_eq!((judged, dropped), (1, 2));
    assert_eq!(*judge.asked.lock().unwrap(), 3, "each output judged once");

    // A new app session: the in-memory tally is gone, the markers are not.
    failures().lock().unwrap().clear();
    let next_day = now + chrono::Duration::days(1);
    let s = run_tick(&env.pool, Some(&a), &scheduler, &judge, next_day)
        .await
        .unwrap();
    assert!(s.finished, "nothing is left to judge: {s:?}");
    assert_eq!(*judge.asked.lock().unwrap(), 3);
}

/// Ticks until the account's day is done: (scores written, verdicts dropped).
async fn run_the_day(env: &Env, judge: &dyn Judge, now: DateTime<Utc>) -> (u32, u32) {
    let scheduler = crate::conductor::concurrency::ConductorScheduler::new();
    let a = account();
    let (mut judged, mut dropped) = (0, 0);
    for _ in 0..(DAILY_CAP / PER_TICK + 5) {
        let s = run_tick(&env.pool, Some(&a), &scheduler, judge, now)
            .await
            .unwrap();
        judged += s.judged;
        dropped += s.dropped;
        if s.finished {
            break;
        }
    }
    (judged, dropped)
}

/// A dropped verdict uses one of the day's DAILY_CAP, so outputs that all drop
/// cannot take more judge calls than that. The next day takes only the rest.
#[tokio::test]
async fn dropped_verdicts_count_toward_the_daily_cap() {
    let env = env(&["p-1"]).await;
    let ids: Vec<String> = (0..DAILY_CAP + 3).map(|i| format!("cd-{i:02}")).collect();
    let rows: Vec<(&str, &str, Option<&str>)> = ids
        .iter()
        .map(|i| (i.as_str(), "llama3.2:3b", None))
        .collect();
    seed("p-1", &rows).await;
    let judge = FakeJudge::answering(r#"{"score":3,"confidence":0.5}"#);
    let now = Utc::now();

    assert_eq!(run_the_day(&env, &judge, now).await, (0, DAILY_CAP));
    assert_eq!(judge.calls().len(), DAILY_CAP as usize);

    let next_day = now + chrono::Duration::days(1);
    assert_eq!(run_the_day(&env, &judge, next_day).await, (0, 3));
    assert_eq!(judge.calls().len(), DAILY_CAP as usize + 3);
}

/// Scored and dropped verdicts together stop at DAILY_CAP.
#[tokio::test]
async fn scored_and_dropped_verdicts_together_stop_at_the_daily_cap() {
    let env = env(&["p-1"]).await;
    let ids: Vec<String> = (0..DAILY_CAP + 4).map(|i| format!("cm-{i:02}")).collect();
    let rows: Vec<(&str, &str, Option<&str>)> = ids
        .iter()
        .map(|i| (i.as_str(), "llama3.2:3b", None))
        .collect();
    seed("p-1", &rows).await;
    {
        let mut conn = quality_score_store::open(USER, "p-1", KEY).await.unwrap();
        sqlx::query("UPDATE outputs SET content = 'UNSURE' WHERE substr(id, -1) IN ('1', '3', '5', '7', '9')")
            .execute(&mut conn)
            .await
            .unwrap();
    }
    let judge = SplitJudge {
        asked: Mutex::new(0),
    };
    let (judged, dropped) = run_the_day(&env, &judge, Utc::now()).await;
    assert!(judged > 0 && dropped > 0, "a mix: {judged} {dropped}");
    assert_eq!(judged + dropped, DAILY_CAP);
    assert_eq!(*judge.asked.lock().unwrap(), DAILY_CAP);
}

/// DAILY_CAP outputs that failed twice do not fill the selection's limit: a
/// newer output is still judged and the day is not done over it.
#[tokio::test]
async fn outputs_that_failed_twice_do_not_hide_newer_ones() {
    let env = env(&["p-1"]).await;
    let mut ids: Vec<String> = (0..DAILY_CAP).map(|i| format!("hid-{i:02}")).collect();
    for id in &ids {
        record_failure(id);
        record_failure(id);
    }
    ids.push("hid-newer".to_owned());
    let rows: Vec<(&str, &str, Option<&str>)> = ids
        .iter()
        .map(|i| (i.as_str(), "llama3.2:3b", None))
        .collect();
    seed("p-1", &rows).await;
    let scheduler = crate::conductor::concurrency::ConductorScheduler::new();
    let judge = FakeJudge::answering(r#"{"score":4,"confidence":0.9}"#);
    let s = run_tick(&env.pool, Some(&account()), &scheduler, &judge, Utc::now())
        .await
        .unwrap();
    assert_eq!((s.judged, s.finished), (1, false), "{s:?}");
}

// -- one account's day never ends another's (items.id=1072) ---------------------

const USER_B: &str = "nq-user-b";

/// An idle session for `user` in shared.db, as env() makes for USER.
async fn idle_session(pool: &sqlx::SqlitePool, session_id: &str, user: &str) {
    let ten_minutes_ago = (Utc::now() - chrono::Duration::minutes(10)).to_rfc3339();
    sqlx::query(
        "INSERT INTO auth_sessions (session_id, user_id, created_at, last_active_at, expires_at)
         VALUES (?, ?, ?, ?, '2999-01-01T00:00:00Z')",
    )
    .bind(session_id)
    .bind(user)
    .bind(&ten_minutes_ago)
    .bind(&ten_minutes_ago)
    .execute(pool)
    .await
    .unwrap();
}

/// One output of `user`'s Persona, as seed() makes for USER.
async fn seed_one(user: &str, persona: &str, id: &str) {
    crate::persistence::output_store::test_seed_focus_run(user, persona, KEY, "run-1", "f")
        .await
        .unwrap();
    let meta = OutputCreationMetadata {
        timing: None,
        instruction_pieces: Vec::new(),
        producing_model_id: Some("llama3.2:3b".to_owned()),
        producing_provider_id: None,
        producing_task_type: Some("generate".to_owned()),
    };
    save_output_with_metadata(
        user,
        persona,
        KEY,
        "run-1",
        "draft",
        "TEXT",
        "general",
        Some(id),
        None,
        &meta,
    )
    .await
    .unwrap();
}

/// items.id=1072, the regression test (Duet handoff 19 task 145's t145_x1): the
/// done-today decision is per account. Account A finishes its day; account B
/// signs in on the same install the same day and its output is still judged.
/// Before the fix B's tick answered NotDue: one instance-wide key said done.
#[tokio::test]
async fn one_accounts_finished_day_does_not_stop_another_account() {
    let env = env(&["p-a"]).await;
    crate::test_support::grant_persona(&env.pool, USER_B, "p-b").await;
    idle_session(&env.pool, "s-b", USER_B).await;
    seed_one(USER, "p-a", "o-a").await;
    seed_one(USER_B, "p-b", "o-b").await;
    let scheduler = crate::conductor::concurrency::ConductorScheduler::new();
    let judge = FakeJudge::answering(r#"{"score":4,"confidence":0.9}"#);
    let now = Utc::now();
    let a = account();
    let b = Account {
        user_id: USER_B.to_owned(),
        key_hex: zeroize::Zeroizing::new(KEY.to_owned()),
        key_epoch: crate::auth::data_key::INITIAL_KEY_EPOCH,
    };

    let first = run_tick(&env.pool, Some(&a), &scheduler, &judge, now)
        .await
        .unwrap();
    assert_eq!(first.judged, 1);
    let done = run_tick(&env.pool, Some(&a), &scheduler, &judge, now)
        .await
        .unwrap();
    assert!(done.finished, "A's day is done: {done:?}");

    let b_tick = run_tick(&env.pool, Some(&b), &scheduler, &judge, now).await;
    assert_eq!(
        b_tick.map(|s| s.judged),
        Ok(1),
        "account B's output is judged although account A finished its day"
    );
    // And B finishing does not undo A's: A still judges nothing more today.
    let a_again = run_tick(&env.pool, Some(&a), &scheduler, &judge, now)
        .await
        .unwrap();
    assert!(a_again.finished && a_again.judged == 0, "{a_again:?}");
    assert_eq!(judge.calls().len(), 2, "one judge call per output");
    assert_eq!(done_at(&env.pool).await, "", "nothing is stored (D7)");
}

/// An account whose store gives nothing (here: no Persona at all) is done at
/// once, and that ends nobody else's day. Before the fix it marked the whole
/// install done (task 145 F1).
#[tokio::test]
async fn an_account_with_nothing_to_judge_does_not_end_another_accounts_day() {
    let env = env(&["p-a"]).await;
    sqlx::query(
        "INSERT INTO users (id, display_name, created_at) VALUES (?, 'b', '2026-01-01T00:00:00Z')",
    )
    .bind(USER_B)
    .execute(&env.pool)
    .await
    .unwrap();
    idle_session(&env.pool, "s-b", USER_B).await;
    seed_one(USER, "p-a", "o-a2").await;
    let scheduler = crate::conductor::concurrency::ConductorScheduler::new();
    let judge = FakeJudge::answering(r#"{"score":4,"confidence":0.9}"#);
    let now = Utc::now();
    let b = Account {
        user_id: USER_B.to_owned(),
        key_hex: zeroize::Zeroizing::new(KEY.to_owned()),
        key_epoch: crate::auth::data_key::INITIAL_KEY_EPOCH,
    };
    let b_tick = run_tick(&env.pool, Some(&b), &scheduler, &judge, now)
        .await
        .unwrap();
    assert!(b_tick.finished && b_tick.judged == 0, "{b_tick:?}");
    let a_tick = run_tick(&env.pool, Some(&account()), &scheduler, &judge, now).await;
    assert_eq!(a_tick.map(|s| s.judged), Ok(1));
}

// -- the account must still be resident at the write (items.id=1072) ------------

/// What a sign-in leaves behind for the store openers: the account's key epoch
/// in <root>/instance/shared.db, where epoch_guard::ensure_current reads it.
async fn record_key_epoch(user: &str, epoch: i64) {
    use sqlx::ConnectOptions;
    let path = crate::providers::utils::db_path_shared();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut conn = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(&path)
        .create_if_missing(true)
        .connect()
        .await
        .unwrap();
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS user_key_wrappers (user_id TEXT PRIMARY KEY, key_epoch INTEGER NOT NULL)",
    )
    .execute(&mut conn)
    .await
    .unwrap();
    sqlx::query("INSERT OR REPLACE INTO user_key_wrappers (user_id, key_epoch) VALUES (?, ?)")
        .bind(user)
        .bind(epoch)
        .execute(&mut conn)
        .await
        .unwrap();
}

/// A real KeyRegistry holding USER's key ([4; 32], KEY) at the initial epoch.
async fn registry_with_user() -> std::sync::Arc<crate::auth::registry::KeyRegistry> {
    let registry = std::sync::Arc::new(crate::auth::registry::KeyRegistry::default());
    registry
        .replace(crate::auth::registry::UnlockedKey {
            user_id: USER.to_owned(),
            data_key: [4; crate::auth::kdf::MASTER_KEY_LEN],
            key_epoch: crate::auth::data_key::INITIAL_KEY_EPOCH,
            sharing_private_key: [0; 32],
            unlocked_at: "2026-12-21T00:00:00Z".to_owned(),
        })
        .await;
    registry
}

async fn scores_in(persona: &str) -> i64 {
    let mut conn = quality_score_store::open(USER, persona, KEY).await.unwrap();
    sqlx::query_scalar("SELECT COUNT(*) FROM model_quality_scores")
        .fetch_one(&mut conn)
        .await
        .unwrap()
}

/// The control: signed in for real (the registry and the resident slot, as
/// finish_login leaves them), the tick judges and writes as before.
#[tokio::test]
async fn a_resident_account_is_judged_and_written() {
    let serial = crate::test_support::ENV_MUTEX.lock().await;
    let env = env_held(serial, &["p-1"]).await;
    record_key_epoch(USER, 1).await;
    crate::auth::epoch_guard::set_resident(USER, crate::auth::data_key::INITIAL_KEY_EPOCH);
    let registry = registry_with_user().await;
    seed("p-1", &[("res-1", "llama3.2:3b", None)]).await;
    let account = resident_account(&registry).await.unwrap();
    assert_eq!(account.key_hex.as_str(), KEY);
    let scheduler = crate::conductor::concurrency::ConductorScheduler::new();
    let judge = FakeJudge::answering(r#"{"score":4,"confidence":0.9}"#);
    let s = run_tick(&env.pool, Some(&account), &scheduler, &judge, Utc::now()).await;
    assert_eq!(s.map(|s| s.judged), Ok(1));
    assert_eq!(scores_in("p-1").await, 1);
}

/// Signs the account out during the judge call, the way a sign-out or an idle
/// lock does: KeyRegistry::clear(), which also empties the resident slot.
struct SignOutJudge {
    registry: std::sync::Arc<crate::auth::registry::KeyRegistry>,
    asked: Mutex<u32>,
}

#[async_trait::async_trait]
impl Judge for SignOutJudge {
    async fn judge(&self, _model: &str, _prompt: &str) -> Result<String, String> {
        *self.asked.lock().unwrap() += 1;
        self.registry.clear().await;
        Ok(r#"{"score":4,"confidence":0.9}"#.to_owned())
    }
}

/// task 145 F2 (t145_x3, which showed the write happening): a sign-out during
/// the judge call drops the verdict, writes nothing and ends the tick, so the
/// second output owed this tick gets no judge call.
#[tokio::test]
async fn a_sign_out_during_the_judge_call_writes_nothing() {
    let serial = crate::test_support::ENV_MUTEX.lock().await;
    let env = env_held(serial, &["p-1"]).await;
    record_key_epoch(USER, 1).await;
    crate::auth::epoch_guard::set_resident(USER, crate::auth::data_key::INITIAL_KEY_EPOCH);
    let registry = registry_with_user().await;
    seed(
        "p-1",
        &[("so-1", "llama3.2:3b", None), ("so-2", "llama3.2:3b", None)],
    )
    .await;
    let account = resident_account(&registry).await.unwrap();
    let scheduler = crate::conductor::concurrency::ConductorScheduler::new();
    let judge = SignOutJudge {
        registry: registry.clone(),
        asked: Mutex::new(0),
    };
    let s = run_tick(&env.pool, Some(&account), &scheduler, &judge, Utc::now()).await;
    assert_eq!(s.map(|s| (s.judged, s.dropped)), Ok((0, 0)));
    assert_eq!(
        *judge.asked.lock().unwrap(),
        1,
        "the tick ended at the sign-out"
    );
    assert_eq!(crate::auth::epoch_guard::resident_epoch(USER), None);
    assert_eq!(
        scores_in("p-1").await,
        0,
        "nothing was written after the sign-out"
    );
}

/// A copy of the key from another epoch than the one resident now (the
/// registry changed between reading the account and the tick) is not used.
#[tokio::test]
async fn a_key_from_another_epoch_than_the_resident_one_is_not_used() {
    let serial = crate::test_support::ENV_MUTEX.lock().await;
    let env = env_held(serial, &["p-1"]).await;
    seed("p-1", &[("ep-1", "llama3.2:3b", None)]).await;
    record_key_epoch(USER, 2).await;
    crate::auth::epoch_guard::set_resident(USER, 2);
    let scheduler = crate::conductor::concurrency::ConductorScheduler::new();
    let judge = FakeJudge::answering(r#"{"score":4,"confidence":0.9}"#);
    let s = run_tick(&env.pool, Some(&account()), &scheduler, &judge, Utc::now()).await;
    assert_eq!(s, Err(Skip::NoKey));
    assert!(judge.calls().is_empty());
}

// -- the leases, each held where it must be (items.id=1072, task 145 F4) --------

/// Starts a key change (a drain of the writer gate) during the judge call.
struct DrainingJudge {
    guard: Mutex<Option<crate::auth::writer_gate::DrainGuard>>,
}

#[async_trait::async_trait]
impl Judge for DrainingJudge {
    async fn judge(&self, _model: &str, _prompt: &str) -> Result<String, String> {
        *self.guard.lock().unwrap() = Some(crate::auth::writer_gate::begin_drain(USER).unwrap());
        Ok(r#"{"score":4,"confidence":0.9}"#.to_owned())
    }
}

/// The WRITE lease (task 145's t145_x2, mutation N01): a key change that
/// begins during the judge call refuses the write, and nothing is written.
#[tokio::test]
async fn a_key_change_that_starts_during_the_call_refuses_the_write() {
    let env = env(&["p-1"]).await;
    seed("p-1", &[("wl-1", "llama3.2:3b", None)]).await;
    let scheduler = crate::conductor::concurrency::ConductorScheduler::new();
    let judge = DrainingJudge {
        guard: Mutex::new(None),
    };
    let s = run_tick(&env.pool, Some(&account()), &scheduler, &judge, Utc::now()).await;
    drop(judge.guard.lock().unwrap().take());
    assert_eq!(s.map(|s| (s.judged, s.dropped)), Ok((0, 0)));
    assert_eq!(
        scores_in("p-1").await,
        0,
        "nothing written after the key change began"
    );
}

/// Starts a chat reply (a visible lease) during the judge call and keeps it.
struct ReplyStartsJudge {
    reply: Mutex<Option<crate::auth::writer_gate::WriterLease>>,
    asked: Mutex<u32>,
}

#[async_trait::async_trait]
impl Judge for ReplyStartsJudge {
    async fn judge(&self, _model: &str, _prompt: &str) -> Result<String, String> {
        *self.asked.lock().unwrap() += 1;
        let mut reply = self.reply.lock().unwrap();
        if reply.is_none() {
            *reply = Some(
                crate::auth::writer_gate::acquire(USER, crate::auth::writer_gate::Kind::Reply)
                    .unwrap(),
            );
        }
        Ok(r#"{"score":4,"confidence":0.9}"#.to_owned())
    }
}

/// The IN-LOOP gate check (mutation N02): the user's reply that starts during
/// the first judge call stops the tick before the second call. The first
/// verdict is still written: a reply lease does not refuse a Sweep lease.
#[tokio::test]
async fn a_reply_that_starts_during_the_call_stops_the_next_judge_call() {
    let env = env(&["p-1"]).await;
    seed(
        "p-1",
        &[("lg-1", "llama3.2:3b", None), ("lg-2", "llama3.2:3b", None)],
    )
    .await;
    let scheduler = crate::conductor::concurrency::ConductorScheduler::new();
    let judge = ReplyStartsJudge {
        reply: Mutex::new(None),
        asked: Mutex::new(0),
    };
    let s = run_tick(&env.pool, Some(&account()), &scheduler, &judge, Utc::now()).await;
    drop(judge.reply.lock().unwrap().take());
    assert_eq!(s.map(|s| s.judged), Ok(1));
    assert_eq!(*judge.asked.lock().unwrap(), 1, "no second judge call");
    assert_eq!(scores_in("p-1").await, 1);
}

/// The READ lease (mutation N14): while the tick reads the account's stores a
/// Sweep lease is live, so a key change cannot start under the reads. A task
/// beside the tick looks at the gate each time the tick waits on SQLite. With
/// nothing to judge, the read is the only lease the tick takes.
#[tokio::test]
async fn the_reads_run_under_a_sweep_lease() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let env = env(&["p-1", "p-2"]).await;
    let scheduler = crate::conductor::concurrency::ConductorScheduler::new();
    let judge = FakeJudge::answering(r#"{"score":4,"confidence":0.9}"#);
    let seen = std::sync::Arc::new(AtomicBool::new(false));
    let stop = std::sync::Arc::new(AtomicBool::new(false));
    let watcher = {
        let (seen, stop) = (seen.clone(), stop.clone());
        tokio::spawn(async move {
            while !stop.load(Ordering::SeqCst) {
                if crate::auth::writer_gate::counts(USER).sweeps > 0 {
                    seen.store(true, Ordering::SeqCst);
                }
                tokio::task::yield_now().await;
            }
        })
    };
    let s = run_tick(&env.pool, Some(&account()), &scheduler, &judge, Utc::now()).await;
    stop.store(true, Ordering::SeqCst);
    watcher.await.unwrap();
    assert!(s.is_ok_and(|s| s.finished));
    assert!(
        seen.load(Ordering::SeqCst),
        "no Sweep lease was live while the tick read the stores"
    );
    assert_eq!(
        crate::auth::writer_gate::counts(USER).sweeps,
        0,
        "and none after"
    );
}

// -- what the pass must never do (source scans) --------------------------------

fn production(src: &str) -> &str {
    src.split("#[cfg(test)]").next().unwrap()
}

/// The production code with its comments taken out, so a doc line that says
/// what the pass never does is not counted as doing it.
fn production_code(src: &str) -> String {
    production(src)
        .lines()
        .map(|l| l.split("//").next().unwrap_or(""))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Condition (c): nightly scores never reach model_capabilities, nothing in the
/// app reads model_quality_scores but the pass's own store, and the pass names
/// no hosted client.
#[test]
fn nightly_scores_feed_no_routing_and_never_leave_the_device() {
    let pass = production_code(include_str!("nightly_quality.rs"));
    let store = production_code(include_str!("../persistence/quality_score_store.rs"));
    for src in [&pass, &store] {
        for word in [
            "model_capabilities",
            "model_capability_store",
            "INSERT INTO model_capab",
        ] {
            assert!(!src.contains(word), "{word}");
        }
    }
    for word in [
        "hosted_api",
        "hosted_stream",
        "reqwest",
        "providers::hosted",
        "cloud_",
    ] {
        assert!(!pass.contains(word), "the pass names {word}");
    }
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut readers = Vec::new();
    let mut stack = vec![dir.clone()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(d).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                stack.push(p);
            } else if p.extension().is_some_and(|x| x == "rs")
                && !p.to_string_lossy().ends_with("_tests.rs")
            {
                let text = std::fs::read_to_string(&p).unwrap();
                if production(&text).contains("model_quality_scores") {
                    readers.push(crate::test_support::slashed(p.strip_prefix(&dir).unwrap()));
                }
            }
        }
    }
    readers.sort();
    assert_eq!(
        readers,
        [
            "conductor/nightly_quality.rs",
            "persistence/quality_score_store.rs"
        ],
        "a new reader of model_quality_scores needs a review: decisions.id=848, condition (c)"
    );
}
