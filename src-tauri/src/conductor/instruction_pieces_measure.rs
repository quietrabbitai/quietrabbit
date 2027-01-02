//! items.id=1078: the measurement of the instruction pieces on QR's own bundled
//! Ollama, through the app's own run: the shipped plain-chat Focus, the chat's history
//! folded as send_message folds it, LOAD, AUTHORIZE, execute and the saved
//! output. It writes one JSON
//! line per reply, with the pieces read back from the saved output's record; the
//! replies are scored outside, against the pass marks of the item.
//! Ignored: it needs the staged sidecar (scripts/ollama/stage_ollama.py, then a
//! build) and llama3.1:8b and llama3.2:3b under a scratch data root.
//!
//!   QR_PIECES_SCRATCH=<dir holding ollama_models/> QR_PIECES_OUT=<file.jsonl> \
//!     cargo test --lib instruction_pieces_measure -- --ignored --nocapture
//!
//! Synthetic messages only (tests/fixtures/instruction_pieces_cases.json). It never
//! reads a real data directory and never uses the app's own ports.

use std::collections::HashSet;
use std::io::Write;
use std::path::Path;
use std::sync::Arc;

use sqlx::Row;

use crate::commands::messages::{
    build_conversation_prompt, build_user_messages, build_user_turns_prompt,
};
use crate::conductor::concurrency::ConductorScheduler;
use crate::conductor::lifecycle::FocusRun;
use crate::persistence::message_store::{MessageRecord, ReplyStatus};

const SAMPLES: u32 = 6;

/// (model, the task type that selects it; None leaves the Focus's own).
const MODELS: [(&str, Option<&str>); 2] = [
    ("llama3.1:8b", None),
    ("llama3.2:3b", Some("quick_response")),
];

#[derive(serde::Deserialize)]
struct Case {
    id: String,
    set: String,
    kind: String,
    turns: Vec<(String, String)>,
    keep: Vec<String>,
}

fn record(sender: &str, content: &str) -> MessageRecord {
    MessageRecord {
        id: uuid::Uuid::new_v4().to_string(),
        context_key: "chat-measure".to_owned(),
        sender: sender.to_owned(),
        content: content.to_owned(),
        focus_run_id: None,
        created_at: "2026-12-23T00:00:00Z".to_owned(),
        is_error: false,
        personal_flagged: false,
        provider_id: None,
        model_id: None,
        reply_status: ReplyStatus::Complete,
        outbound_content: None,
        kind: crate::persistence::message_store::KIND_TEXT.to_owned(),
        check_json: None,
        is_draft: false,
    }
}

#[tokio::test]
#[ignore = "needs QR's bundled Ollama and two models under QR_PIECES_SCRATCH"]
async fn instruction_pieces_on_the_bundled_sidecar() {
    let scratch = std::env::var("QR_PIECES_SCRATCH").expect("QR_PIECES_SCRATCH");
    let out_path = std::env::var("QR_PIECES_OUT").expect("QR_PIECES_OUT");
    let _lock = crate::test_support::ENV_MUTEX.lock().await;
    std::env::set_var("QR_DATA_ROOT", &scratch);

    let mut sidecar =
        crate::ollama_sidecar::OllamaSidecar::with_ports(vec![21460, 21461, 21462, 21463]);
    let resources = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/debug");
    sidecar.ensure_available(&resources).await;
    let port = crate::ollama_sidecar::trusted_port().expect("the bundled sidecar must start");
    assert!(
        (21460..=21463).contains(&port),
        "not this test's port: {port}"
    );
    println!("sidecar on port {port}");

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

    let cases: Vec<Case> = serde_json::from_str(include_str!(
        "../../tests/fixtures/instruction_pieces_cases.json"
    ))
    .expect("cases");
    let mut out = std::fs::File::create(&out_path).expect("QR_PIECES_OUT");
    let samples = std::env::var("QR_PIECES_SAMPLES")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(SAMPLES);
    let scheduler = Arc::new(ConductorScheduler::new());

    for (model, task_type) in MODELS {
        for case in &cases {
            let history: Vec<MessageRecord> = case
                .turns
                .iter()
                .map(|(sender, content)| record(sender, content))
                .collect();
            for sample in 0..samples {
                let mut run: FocusRun = FocusRun::new(
                    user.clone(),
                    persona.clone(),
                    "quiet-rabbit-chat".to_owned(),
                    pool.clone(),
                    scheduler.clone(),
                    build_conversation_prompt(&history),
                    false,
                    Some(key.clone()),
                    None,
                    HashSet::new(),
                    None,
                );
                run.external_input = build_user_turns_prompt(&history);
                run.set_user_messages(build_user_messages(&history));
                run.load().await.expect("load");
                if let Some(t) = task_type {
                    run.test_set_task_type(t);
                }
                run.authorize().await.expect("authorize");
                let (result, cut) = run.test_execute_to_output().await.expect("execute");
                let run_id = run.focus_run_id.clone().expect("a run id");
                let mut conn =
                    crate::persistence::output_store::open_outputs_db(&user, &persona, &key)
                        .await
                        .expect("outputs.db");
                let saved =
                    sqlx::query("SELECT extra_metadata FROM outputs WHERE focus_run_id = ?")
                        .bind(&run_id)
                        .fetch_one(&mut conn)
                        .await
                        .expect("every reply is saved");
                let meta: serde_json::Value =
                    serde_json::from_str(&saved.get::<String, _>("extra_metadata")).unwrap();
                assert_eq!(meta["producing_model_id"], model, "{}", case.id);
                let line = serde_json::json!({
                    "id": case.id,
                    "set": case.set,
                    "kind": case.kind,
                    "keep": case.keep,
                    "turns": case.turns,
                    "model": model,
                    "sample": sample,
                    "status": result.status,
                    "cut": cut,
                    "pieces": meta["instruction_pieces"],
                    "reply": result.output_content,
                });
                writeln!(out, "{line}").expect("write");
            }
            println!("{model} {} done", case.id);
        }
    }
    sidecar.stop().await;
}
