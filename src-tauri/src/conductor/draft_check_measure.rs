//! items.id=908: the measurement of the draft check on QR's own bundled Ollama,
//! through the app's own run: the shipped Writing Assistant, the chat's messages as
//! send_message saves and folds them, the launch answers of the chat, LOAD,
//! AUTHORIZE, execute, the saved output and the check message it leaves. It writes
//! one JSON line per draft; the drafts are labelled outside, against the request.
//! Ignored: it needs the staged sidecar (scripts/ollama/stage_ollama.py, then a
//! build) and llama3.1:8b under a scratch data root.
//!
//!   QR_DRAFTS_SCRATCH=<dir holding ollama_models/> QR_DRAFTS_REQUESTS=<file.json> \
//!   QR_DRAFTS_OUT=<file.jsonl> QR_DRAFTS_RUNS=3 \
//!     cargo test --lib draft_check_measure -- --ignored --nocapture
//!
//! QR_DRAFTS_FIRST_TURN=1 stops after the request, to see whether the opening step
//! asks a question (`brief_json` is what its model wrote).
//!
//! Synthetic requests only. It never reads a real data directory and never uses
//! the app's own ports.

// One test module, so the scans that read production code leave it out.
#[cfg(test)]
mod run {
    use std::collections::HashSet;
    use std::io::Write;
    use std::path::Path;
    use std::sync::Arc;

    use crate::commands::messages::{
        build_conversation_prompt, build_user_messages, build_user_turns_prompt,
    };
    use crate::conductor::concurrency::ConductorScheduler;
    use crate::conductor::fact_check_chat::record_of;
    use crate::conductor::launch_config::{read_validated, validate_submission};
    use crate::conductor::lifecycle::FocusRun;
    use crate::conductor::model_block::document_type::registry;
    use crate::persistence::message_store;

    const FOCUS: &str = "writing-assistant";

    #[derive(serde::Deserialize)]
    struct Request {
        id: String,
        #[serde(rename = "type")]
        document_type: String,
        mode: String,
        request: String,
    }

    #[tokio::test]
    #[ignore = "needs QR's bundled Ollama and a model under QR_DRAFTS_SCRATCH"]
    async fn draft_check_measure() {
        let var = |name: &str| std::env::var(name).unwrap_or_else(|_| panic!("{name}"));
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        std::env::set_var("QR_DATA_ROOT", var("QR_DRAFTS_SCRATCH"));

        let mut sidecar =
            crate::ollama_sidecar::OllamaSidecar::with_ports(vec![21470, 21471, 21472, 21473]);
        let resources = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/debug");
        sidecar.ensure_available(&resources).await;
        let port = crate::ollama_sidecar::trusted_port().expect("the bundled sidecar must start");
        assert!(
            (21470..=21473).contains(&port),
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
        // As after a pull: the two models the app's Writing Assistant steps run on.
        sqlx::query(
            "UPDATE providers SET installed = 1
         WHERE local_model_tag IN ('llama3.1:8b', 'llama3.2:3b')",
        )
        .execute(&pool)
        .await
        .expect("installed");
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

        let requests: Vec<Request> = serde_json::from_str(
            &std::fs::read_to_string(var("QR_DRAFTS_REQUESTS")).expect("requests"),
        )
        .expect("requests");
        let mut out = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(var("QR_DRAFTS_OUT"))
            .expect("QR_DRAFTS_OUT");
        let runs: u32 = var("QR_DRAFTS_RUNS").parse().expect("runs");
        let scheduler = Arc::new(ConductorScheduler::new());
        let reg = registry().expect("registry");
        let config = read_validated(&pool, FOCUS, reg)
            .await
            .expect("launch config")
            .expect("the Writing Assistant asks");

        for sample in 0..runs {
            for request in &requests {
                let chat = format!("chat-{}-{sample}-{}", request.id, uuid::Uuid::new_v4());
                let answers = validate_submission(
                    &config,
                    &[
                        ("mode", request.mode.as_str()),
                        ("kind", request.document_type.as_str()),
                    ],
                    None,
                    reg,
                )
                .expect("the launch answers");
                let mut conn =
                    crate::persistence::output_store::open_outputs_db(&user, &persona, &key)
                        .await
                        .expect("outputs.db");
                crate::persistence::launch_answer_store::put_answers(
                    &mut conn, &chat, FOCUS, &answers,
                )
                .await
                .expect("answers");
                drop(conn);
                // Quick drafts from the request; the other modes show notes first. A
                // user who is asked what the document is for says so and goes ahead,
                // which is the one follow-up, used only when no draft came.
                let purpose = format!(
                    "It is {}. Go ahead.",
                    match request.document_type.as_str() {
                        "rma_letter" => "a return letter",
                        "complaint_email" => "a complaint email",
                        "cover_letter" => "a cover letter",
                        _ => "a personal note",
                    }
                );
                let mut brief_json = None;
                let turns: Vec<&str> = if std::env::var("QR_DRAFTS_FIRST_TURN").is_ok() {
                    vec![&request.request]
                } else if request.mode == "quick" {
                    vec![&request.request, &purpose]
                } else {
                    vec![&request.request, "Go ahead", &purpose]
                };
                let started = std::time::Instant::now();
                let mut last = None;
                let mut failure = None;
                let mut used = 0;
                let mut drafted = false;
                for turn in turns {
                    if drafted {
                        break;
                    }
                    used += 1;
                    message_store::save_message(&user, &persona, &key, &chat, "user", turn, None)
                        .await
                        .expect("user turn");
                    let history = message_store::list_messages(&user, &persona, &key, &chat)
                        .await
                        .expect("history");
                    let mut run: FocusRun = FocusRun::new(
                        user.clone(),
                        persona.clone(),
                        FOCUS.to_owned(),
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
                    run.context_key = Some(chat.clone());
                    run.set_current_turn((*turn).to_owned());
                    run.set_user_messages(build_user_messages(&history));
                    run.load().await.expect("load");
                    run.authorize().await.expect("authorize");
                    let (result, cut) = run.test_execute_to_output().await.expect("execute");
                    let reply = result.output_content.clone().unwrap_or_default();
                    drafted = run
                        .task_track
                        .as_ref()
                        .and_then(|t| t.steps().last())
                        .is_some_and(|s| s.action_id.ends_with("_voice"));
                    if let Some(s) = run
                        .task_track
                        .iter()
                        .flat_map(|t| t.steps())
                        .find(|s| s.action_id == "brief")
                    {
                        brief_json = Some(format!("{:?}", s.content));
                    }
                    if std::env::var("QR_DRAFTS_TRACE").is_ok() {
                        for s in run.task_track.iter().flat_map(|t| t.steps()) {
                            println!("STEP {} {:?}", s.action_id, s.content);
                        }
                    }
                    message_store::save_message(
                        &user,
                        &persona,
                        &key,
                        &chat,
                        "assistant",
                        &reply,
                        None,
                    )
                    .await
                    .expect("reply");
                    last = Some((reply, result.status.clone(), cut));
                    failure = result
                        .failure
                        .map(|f| format!("{:?}: {}", f.failure_mode, f.plain_language));
                }
                let (draft, status, cut) = last.expect("a turn ran");
                let rows = message_store::list_messages(&user, &persona, &key, &chat)
                    .await
                    .expect("rows");
                let check = rows.iter().rev().find(|m| record_of(m).is_some());
                let notes = (request.mode != "quick").then(|| {
                    rows.iter()
                        .find(|m| m.sender == "assistant")
                        .map(|m| m.content.clone())
                });
                let line = serde_json::json!({
                    "id": request.id,
                    "sample": sample,
                    "type": request.document_type,
                    "mode": request.mode,
                    "request": request.request,
                    "notes": notes.flatten(),
                    "draft": draft,
                    "brief_json": brief_json,
                    "status": status,
                    "drafted": drafted,
                    "turns": used,
                    "failure": failure,
                    "cut": cut,
                    "check": check.map(|m| m.content.clone()),
                    "record": check.and_then(record_of),
                    "seconds": started.elapsed().as_secs(),
                });
                writeln!(out, "{line}").expect("write");
                println!("{sample} {} done", request.id);
            }
        }
        sidecar.stop().await;
    }

    /// Errors put into the measured drafts by a rule that does not use the detector:
    /// each number of the request found in a draft is raised by three, each of the
    /// request's capitalised words (not one that opens a sentence there) is swapped
    /// for another name, and five invented details are added one at a time. Prints
    /// what was caught and every miss.
    #[test]
    #[ignore = "reads QR_DRAFTS_OUT"]
    fn seeded_errors_in_the_measured_drafts() {
        use crate::conductor::fact_check::check;
        let path = std::env::var("QR_DRAFTS_OUT").expect("QR_DRAFTS_OUT");
        let number = regex::Regex::new(r"\d+").unwrap();
        let word = regex::Regex::new(r"\b[\p{Lu}][\p{Ll}]{2,}\b").unwrap();
        let invented = [
            "I paid £917.",
            "It was on 19 February.",
            "Please call 07700 900461.",
            "I spoke to Mrs Quennell about it.",
            "I live at 14 Alder Road.",
        ];
        let mut tally = std::collections::BTreeMap::<&str, (u32, u32)>::new();
        let mut misses = std::collections::BTreeSet::new();
        for line in std::fs::read_to_string(path).expect("drafts").lines() {
            let row: serde_json::Value = serde_json::from_str(line).unwrap();
            if row["drafted"] != true {
                continue;
            }
            let text = |k: &str| row[k].as_str().unwrap().to_owned();
            let (id, request, draft) = (text("id"), text("request"), text("draft"));
            let allowed = [request.as_str()];
            let unchanged = check(&draft, &allowed);
            for f in &unchanged {
                println!("BASE {id} {}: {}", row["sample"], f.said);
            }
            let base = unchanged.len();
            let mut seed = |class: &'static str, changed: String, what: String| {
                let caught = check(&changed, &allowed).len() > base;
                let t = tally.entry(class).or_default();
                t.1 += 1;
                if caught {
                    t.0 += 1;
                } else {
                    misses.insert(format!("{class} {id}: {what}"));
                }
            };
            let around = |at: usize| {
                draft[at..]
                    .chars()
                    .take(30)
                    .collect::<String>()
                    .replace('\n', " ")
            };
            for m in number.find_iter(&draft) {
                if !number.find_iter(&request).any(|r| r.as_str() == m.as_str()) {
                    continue;
                }
                let new = (m.as_str().parse::<u64>().unwrap() + 3).to_string();
                let changed = format!("{}{new}{}", &draft[..m.start()], &draft[m.end()..]);
                seed(
                    "number",
                    changed,
                    format!("{new} for {}", around(m.start())),
                );
            }
            for m in word.find_iter(&draft) {
                let inside = request.find(m.as_str()).is_some_and(|at| {
                    !request[..at].trim_end().ends_with(['.', '?', '!']) && at > 0
                });
                if !inside {
                    continue;
                }
                let changed = format!("{}Marwick{}", &draft[..m.start()], &draft[m.end()..]);
                seed("name", changed, around(m.start()));
            }
            for extra in invented {
                seed("invented", format!("{draft}\n{extra}"), extra.to_owned());
            }
        }
        println!("caught of seeded: {tally:?}");
        for miss in &misses {
            println!("MISS {miss}");
        }
    }

    /// What the loop guard says of the measured drafts.
    #[test]
    #[ignore = "reads QR_DRAFTS_OUT"]
    fn loops_in_the_measured_drafts() {
        let path = std::env::var("QR_DRAFTS_OUT").expect("QR_DRAFTS_OUT");
        let (mut read, mut flagged) = (0, 0);
        for (n, line) in std::fs::read_to_string(path)
            .expect("drafts")
            .lines()
            .enumerate()
        {
            let row: serde_json::Value = serde_json::from_str(line).unwrap();
            let Some(draft) = row["draft"].as_str().filter(|_| row["drafted"] == true) else {
                continue;
            };
            read += 1;
            if crate::conductor::loop_guard::first_repeat(draft).is_some() {
                flagged += 1;
                println!("LOOP line {} {}", n + 1, row["id"]);
            }
        }
        println!("loops: {flagged} of {read}");
    }
}
