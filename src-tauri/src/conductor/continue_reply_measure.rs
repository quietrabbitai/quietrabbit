//! items.id=1079: does "Continue" go on from the right place? Measured on QR's
//! own bundled Ollama through the app's own run, as instruction_pieces_measure
//! does it. For each request: a reply, then "Continue" as the next user turn
//! while the reply is cut at the length limit (up to ROUNDS); and a reply
//! stopped part way (a prefix of a full reply, as Stop keeps what was shown),
//! then "Continue". One JSON line per follow-up; the replies are read by eye.
//! Ignored: it needs the staged sidecar and both models under a scratch root.
//!
//!   QR_PIECES_SCRATCH=<dir holding ollama_models/> QR_PIECES_OUT=<file.jsonl> \
//!     cargo test --lib continue_reply_measure -- --ignored --nocapture
//!
//! Synthetic messages only. It never reads a real data directory and never uses
//! the app's own ports.

use std::collections::HashSet;
use std::io::Write;
use std::path::Path;
use std::sync::Arc;

use crate::commands::messages::{
    build_conversation_prompt, build_user_messages, build_user_turns_prompt,
};
use crate::conductor::concurrency::ConductorScheduler;
use crate::conductor::lifecycle::FocusRun;
use crate::persistence::message_store::{MessageRecord, ReplyStatus};

/// The word the button sends (frontend/src/chat/continueReply.ts).
const CONTINUE: &str = "Continue";
const ROUNDS: usize = 3;
/// How far through a full reply each request's Stop falls.
const STOPS: [f64; 5] = [0.2, 0.35, 0.5, 0.65, 0.8];

const MODELS: [(&str, Option<&str>); 2] = [
    ("llama3.1:8b", None),
    ("llama3.2:3b", Some("quick_response")),
];

const REQUESTS: [&str; 16] = [
    "Write a long story about a lighthouse keeper who finds a paper boat, with at least six scenes.",
    "Write a detailed speech of about 900 words for my parents' 40th wedding anniversary.",
    "Explain in detail how a sailing boat can move against the wind, step by step, with every part of the boat that matters.",
    "Give me a detailed two-week plan to learn the basics of chess, with what to do on each day.",
    "List 40 things to pack for a family camping trip and say in one sentence why each one matters.",
    "Write a full guide for new volunteers at our community garden: welcome, rules, tools, watering, compost, safety and contacts.",
    "Describe in detail how bread is made, from the grain to the loaf, and what can go wrong at each stage.",
    "Write a children's story in ten short chapters about a snail who wants to see the sea.",
    "Give me a detailed guide to repotting houseplants, with a section for each of eight common plants.",
    "Explain the water cycle, the carbon cycle and the nitrogen cycle in detail, one after another.",
    "Write a long formal letter to a landlord about damp, a broken boiler, a leaking roof and noisy drains.",
    "List 30 dinner ideas for a busy week, each with its ingredients and two lines on how to cook it.",
    "Write a detailed walking tour of an imaginary old town with twelve stops and a paragraph on each.",
    "Explain how to prepare for a job interview, from a week before to the day after, in full detail.",
    "Write a long dialogue between a beekeeper and a new neighbour who is worried about the bees.",
    "Give a detailed comparison of five ways to heat a small house, with costs, comfort and upkeep for each.",
];

fn record(sender: &str, content: &str, status: ReplyStatus) -> MessageRecord {
    MessageRecord {
        id: uuid::Uuid::new_v4().to_string(),
        context_key: "chat-measure".to_owned(),
        sender: sender.to_owned(),
        content: content.to_owned(),
        focus_run_id: None,
        created_at: "2026-12-24T00:00:00Z".to_owned(),
        is_error: false,
        personal_flagged: false,
        provider_id: None,
        model_id: None,
        reply_status: status,
        outbound_content: None,
        kind: crate::persistence::message_store::KIND_TEXT.to_owned(),
        check_json: None,
        is_draft: false,
    }
}

#[tokio::test]
#[ignore = "needs QR's bundled Ollama and two models under QR_PIECES_SCRATCH"]
async fn continue_reply_on_the_bundled_sidecar() {
    let scratch = std::env::var("QR_PIECES_SCRATCH").expect("QR_PIECES_SCRATCH");
    let out_path = std::env::var("QR_PIECES_OUT").expect("QR_PIECES_OUT");
    let _lock = crate::test_support::ENV_MUTEX.lock().await;
    std::env::set_var("QR_DATA_ROOT", &scratch);

    let mut sidecar =
        crate::ollama_sidecar::OllamaSidecar::with_ports(vec![21480, 21481, 21482, 21483]);
    let resources = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/debug");
    sidecar.ensure_available(&resources).await;
    let port = crate::ollama_sidecar::trusted_port().expect("the bundled sidecar must start");
    assert!(
        (21480..=21483).contains(&port),
        "not this test's port: {port}"
    );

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
        &format!("Scratch {user}"),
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

    let scheduler = Arc::new(ConductorScheduler::new());
    let mut out = std::fs::File::create(&out_path).expect("QR_PIECES_OUT");

    for (model, task_type) in MODELS {
        // One run of the app over `history`: the reply and whether it was cut.
        let reply = |history: Vec<MessageRecord>| {
            let (user, persona, pool) = (user.clone(), persona.clone(), pool.clone());
            let (scheduler, key) = (scheduler.clone(), key.clone());
            async move {
                let mut run: FocusRun = FocusRun::new(
                    user,
                    persona,
                    "quiet-rabbit-chat".to_owned(),
                    pool,
                    scheduler,
                    build_conversation_prompt(&history),
                    false,
                    Some(key),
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
                (result.output_content.expect("a reply"), cut)
            }
        };

        for (i, request) in REQUESTS.iter().enumerate() {
            let ask = record("user", request, ReplyStatus::Complete);
            let (first, mut cut) = reply(vec![ask.clone()]).await;

            // Cut at the limit: Continue, and again while the answer is cut.
            let mut history = vec![ask.clone()];
            let mut last = first.clone();
            for round in 1..=ROUNDS {
                if !cut {
                    break;
                }
                history.push(record("assistant", &last, ReplyStatus::Truncated));
                history.push(record("user", CONTINUE, ReplyStatus::Complete));
                let (next, next_cut) = reply(history.clone()).await;
                let line = serde_json::json!({
                    "model": model, "request": i, "mode": "cut", "round": round,
                    "before": last, "after": next, "after_cut": next_cut,
                });
                writeln!(out, "{line}").expect("write");
                last = next;
                cut = next_cut;
            }

            // Stopped part way: what Stop keeps is a prefix of the reply.
            let at = (first.chars().count() as f64 * STOPS[i % STOPS.len()]) as usize;
            let shown: String = first.chars().take(at).collect();
            let history = vec![
                ask,
                record("assistant", &shown, ReplyStatus::Cancelled),
                record("user", CONTINUE, ReplyStatus::Complete),
            ];
            let (next, next_cut) = reply(history).await;
            let line = serde_json::json!({
                "model": model, "request": i, "mode": "stopped", "round": 1,
                "before": shown, "after": next, "after_cut": next_cut,
            });
            writeln!(out, "{line}").expect("write");
            println!("{model} {i} done");
        }
    }
    sidecar.stop().await;
}
