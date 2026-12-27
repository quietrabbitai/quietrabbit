//! items.id=939: the measurements and calibration on QR's own bundled Ollama.
//! Ignored: they need the staged sidecar (scripts/ollama/stage_ollama.py, then a
//! build) and the model files under a scratch data root.
//!
//!   QR_WEB_SEARCH_SCRATCH=<dir holding ollama_models/> cargo test --lib \
//!     web_search::measure -- --ignored --nocapture --test-threads=1
//!
//! Synthetic messages only. It never reads a real data directory.

use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use super::detect::{IntentModel, LocalModel};
use super::intent;

const MODEL: &str = "llama3.1:8b";

struct Capture;

static LINES: Mutex<Vec<String>> = Mutex::new(Vec::new());

impl log::Log for Capture {
    fn enabled(&self, _: &log::Metadata<'_>) -> bool {
        true
    }
    fn log(&self, record: &log::Record<'_>) {
        LINES.lock().unwrap().push(record.args().to_string());
    }
    fn flush(&self) {}
}

async fn ask(model: &LocalModel, turns: &[String]) -> (Option<String>, f64) {
    let prompt = intent::build_prompt(turns).expect("prompt");
    let start = Instant::now();
    let answer = model.ask(MODEL, prompt).await;
    (answer, start.elapsed().as_secs_f64())
}

#[derive(serde::Deserialize)]
struct Case {
    search: bool,
    #[serde(default)]
    earlier: Vec<String>,
    latest: String,
}

#[derive(serde::Deserialize)]
struct Fixture {
    cases: Vec<Case>,
}

#[tokio::test]
#[ignore = "needs QR's bundled Ollama and the model under QR_WEB_SEARCH_SCRATCH"]
async fn calibration_and_timing_on_the_bundled_sidecar() {
    let scratch = std::env::var("QR_WEB_SEARCH_SCRATCH").expect("QR_WEB_SEARCH_SCRATCH");
    let _lock = crate::test_support::ENV_MUTEX.lock().await;
    std::env::set_var("QR_DATA_ROOT", &scratch);
    log::set_logger(&Capture).expect("run this test alone");
    log::set_max_level(log::LevelFilter::Trace);

    let mut sidecar = crate::ollama_sidecar::OllamaSidecar::new();
    let resources = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/debug");
    sidecar.ensure_available(&resources).await;
    let port = crate::ollama_sidecar::trusted_port().expect("the bundled sidecar must start");
    println!("sidecar on port {port}");
    assert_ne!(port, 11434);

    let pool = sqlx::SqlitePool::connect("sqlite::memory:")
        .await
        .expect("pool");
    let model = LocalModel { pool };

    // First load.
    let (answer, first) = ask(&model, &["What is the price of gold today?".to_owned()]).await;
    println!("first load: {first:.2}s answer_ok={}", answer.is_some());
    assert!(answer.is_some(), "the model must answer");

    // The 60 cases, through the app's own prompt, call and parser.
    let fixture: Fixture = serde_json::from_str(include_str!(
        "../../../tests/fixtures/web_search_calibration.json"
    ))
    .expect("fixture");
    let (mut found, mut wanted, mut false_cards, mut unwanted, mut unparseable) = (0, 0, 0, 0, 0);
    let mut times = Vec::new();
    for case in &fixture.cases {
        let mut turns = case.earlier.clone();
        turns.push(case.latest.clone());
        let (answer, secs) = ask(&model, &turns).await;
        times.push(secs);
        let answer = answer.unwrap_or_default();
        let card = intent::parse(&answer).is_some();
        if !card && answer.trim() != "NONE" {
            unparseable += 1;
            println!("UNPARSEABLE {} -> {answer:?}", case.latest);
        }
        if case.search {
            wanted += 1;
            found += usize::from(card);
            if !card {
                println!("MISS {} -> {answer:?}", case.latest);
            }
        } else {
            unwanted += 1;
            false_cards += usize::from(card);
            if card {
                println!("FALSE {} -> {answer:?}", case.latest);
            }
        }
    }
    times.sort_by(f64::total_cmp);
    println!(
        "found {found}/{wanted}, false cards {false_cards}/{unwanted}, unparseable {unparseable}"
    );
    println!(
        "warm: median {:.2}s p90 {:.2}s max {:.2}s",
        times[times.len() / 2],
        times[times.len() * 9 / 10],
        times[times.len() - 1]
    );

    // One long input: the longest detection can read.
    let sentence = "The committee met on a rainy morning to talk about the garden plan. ";
    let long: String = sentence.repeat(20).chars().take(940).collect();
    let turns = vec![
        format!("{long} first"),
        format!("{long} second"),
        format!("{long} Can you look up gold prices?"),
    ];
    let (_, secs) = ask(&model, &turns).await;
    let (_, again) = ask(&model, &turns).await;
    println!(
        "long input ({} chars of prompt): {secs:.2}s, repeated {again:.2}s",
        intent::build_prompt(&turns).unwrap().len()
    );

    // Cancellation: drop a call part way, then time the next one.
    let prompt = intent::build_prompt(&[format!("{long} Please look up train times.")]).unwrap();
    let dropped = tokio::time::timeout(
        std::time::Duration::from_millis(60),
        model.ask(MODEL, prompt),
    )
    .await;
    println!("call dropped before it finished: {}", dropped.is_err());
    let (_, after) = ask(&model, &["Why is the sky blue?".to_owned()]).await;
    println!("next call after the drop: {after:.2}s");

    // No log line holds a message or a search.
    let marker = "qrmarker7731";
    let (answer, _) = ask(
        &model,
        &[format!("Look up the {marker} museum opening hours")],
    )
    .await;
    println!(
        "marker in the answer: {}",
        answer.unwrap_or_default().contains(marker)
    );
    let lines = LINES.lock().unwrap().clone();
    println!("log lines captured: {}", lines.len());
    assert!(!lines.is_empty());
    assert!(!lines.iter().any(|l| l.contains(marker)));

    sidecar.stop().await;
}

/// Condition 3: the reply's own 10-message window with a long paste in it, run
/// as a real plain-chat run on the bundled sidecar.
#[tokio::test]
#[ignore = "needs QR's bundled Ollama and the model under QR_WEB_SEARCH_SCRATCH"]
async fn a_long_paste_in_the_window_on_the_bundled_sidecar() {
    use crate::conductor::concurrency::ConductorScheduler;
    use crate::conductor::lifecycle::FocusRun;
    use crate::persistence::message_store::{MessageRecord, ReplyStatus};

    let scratch = std::env::var("QR_WEB_SEARCH_SCRATCH").expect("QR_WEB_SEARCH_SCRATCH");
    let _lock = crate::test_support::ENV_MUTEX.lock().await;
    std::env::set_var("QR_DATA_ROOT", &scratch);

    let mut sidecar = crate::ollama_sidecar::OllamaSidecar::new();
    let resources = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/debug");
    sidecar.ensure_available(&resources).await;
    crate::ollama_sidecar::trusted_port().expect("the bundled sidecar must start");

    crate::persistence::migrations::migrate_shared_db()
        .await
        .expect("shared.db");
    let pool =
        sqlx::SqlitePool::connect_with(crate::providers::utils::connect_options_unencrypted(
            &crate::providers::utils::db_path_shared(),
        ))
        .await
        .expect("pool");
    let key = crate::auth::registry::key_hex_plain(&[7u8; 32]);
    let user = uuid::Uuid::new_v4().to_string();
    crate::auth::user_store::create_user(
        &pool,
        &user,
        "Scratch",
        "user",
        false,
        &[0u8; crate::auth::kdf::SALT_LEN],
        crate::auth::kdf::DEFAULT_ARGON2_MEMORY_KIB,
        crate::auth::kdf::DEFAULT_ARGON2_ITERATIONS,
        crate::auth::kdf::DEFAULT_ARGON2_PARALLELISM,
        &[0u8; 32],
    )
    .await
    .expect("user");
    let persona = uuid::Uuid::new_v4().to_string();
    crate::persistence::persona_store::create_persona(
        &pool, &persona, "P", "personal", &user, &key, None,
    )
    .await
    .expect("persona");

    let message = |sender: &str, content: String| MessageRecord {
        id: uuid::Uuid::new_v4().to_string(),
        context_key: "chat-measure".to_owned(),
        sender: sender.to_owned(),
        content,
        focus_run_id: None,
        created_at: "2026-12-22T00:00:00Z".to_owned(),
        is_error: false,
        personal_flagged: false,
        provider_id: None,
        model_id: None,
        reply_status: ReplyStatus::Complete,
        outbound_content: None,
        kind: crate::persistence::message_store::KIND_TEXT.to_owned(),
        check_json: None,
        is_draft: false,
    };
    let line = "Opening hours 9 to 5, closed on public holidays, tickets sold at the door. ";
    for paste_chars in [8_000_usize, 16_000, 24_000, 32_000, 48_000] {
        let paste: String = line
            .repeat(paste_chars / line.len() + 1)
            .chars()
            .take(paste_chars)
            .collect();
        // The paste is an earlier turn; the latest is a short question.
        let mut history = vec![
            message("user", paste),
            message("assistant", "Here is a short summary of it.".to_owned()),
        ];
        for i in 0..3 {
            history.push(message("user", format!("Thanks, note {i}.")));
            history.push(message("assistant", "You are welcome.".to_owned()));
        }
        history.push(message("user", "When does it close?".to_owned()));
        let user_input = crate::commands::messages::build_conversation_prompt(&history);
        let mut run: FocusRun = FocusRun::new(
            user.clone(),
            persona.clone(),
            "quiet-rabbit-chat".to_owned(),
            pool.clone(),
            Arc::new(ConductorScheduler::new()),
            user_input,
            false,
            Some(key.clone()),
            None,
            HashSet::new(),
            None,
        );
        let start = Instant::now();
        let outcome = async {
            run.load().await?;
            run.authorize().await?;
            run.execute_full().await
        }
        .await;
        let secs = start.elapsed().as_secs_f64();
        match outcome {
            Ok(result) => println!(
                "paste {paste_chars} chars: status={} failure={:?} {secs:.1}s reply={:?}",
                result.status,
                result.failure.map(|f| f.plain_language),
                result
                    .output_content
                    .map(|c| c.chars().take(120).collect::<String>())
            ),
            Err(e) => println!("paste {paste_chars} chars: error {e} {secs:.1}s"),
        }
    }
    sidecar.stop().await;
}
