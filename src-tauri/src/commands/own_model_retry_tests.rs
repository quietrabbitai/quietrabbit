// src-tauri/src/commands/own_model_retry_tests.rs
//
// items.id=902: Try again on a reply whose writing model could not start, and the
// rows that only ask the user something, which use that model too. The run
// is the shipped Writing Assistant on a computer that has the writing model; the
// model server is a canned one on the loopback. REAL: load, the executor and its
// retries, the park and its snapshot, rehydrate, the resume claim and
// finalize_chat_reply. NOT covered: a real model, and the press itself (the
// button and its one resume_run call are the chat pane's).
//
// Inside `mod tests`, because a scan in lifecycle.rs names every file whose code
// outside one resumes a run.

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::sync::Arc;

    use crate::commands::launch::{submit_launch_answers_for_session, LaunchAnswerInput};
    use crate::commands::messages::{finalize_chat_reply, ReplyOutcome};
    use crate::conductor::concurrency::ConductorScheduler;
    use crate::conductor::failure::MAX_RETRIES;
    use crate::conductor::lifecycle::{rehydrate_focus_run, FocusRun, LifecycleError, RunResult};
    use crate::conductor::writing_profile::COULD_NOT_START;
    use crate::final_failure::{payload_for, LOCAL_MODEL};
    use crate::persistence::message_store::{self, MessageRecord};
    use crate::providers::loopback_test_server::{Canned, LoopbackServer};

    const WA: &str = "writing-assistant";
    const CHAT: &str = "chat-own-model";
    const MODEL_ROW: &str = "ollama:gemma4:12b";
    /// The writing model's name, from its one place.
    fn model() -> &'static str {
        &crate::conductor::writing_profile::profiles()[0].model_tag
    }

    const TURN: &str = "Write a note to my neighbour Ana. Thank her for the cake.";

    struct Chat {
        pool: sqlx::SqlitePool,
        user: String,
        persona: String,
        key: String,
    }

    impl Chat {
        /// A chat on a computer with `vram` MB of graphics memory (8589 and more
        /// needs the writing model).
        async fn new(vram: u32) -> Self {
            crate::persistence::migrations::migrate_shared_db()
                .await
                .expect("shared.db");
            let pool = sqlx::SqlitePool::connect_with(
                crate::providers::utils::connect_options_unencrypted(
                    &crate::providers::utils::db_path_shared(),
                ),
            )
            .await
            .expect("pool");
            let key = crate::auth::registry::key_hex_plain(&[7u8; 32]);
            let (user, persona) = (
                uuid::Uuid::new_v4().to_string(),
                uuid::Uuid::new_v4().to_string(),
            );
            crate::auth::user_store::create_user(
                &pool,
                &user,
                "Retry User",
                "user",
                false,
                &[0u8; crate::auth::kdf::SALT_LEN],
                crate::auth::kdf::DEFAULT_ARGON2_MEMORY_KIB,
                crate::auth::kdf::DEFAULT_ARGON2_ITERATIONS,
                crate::auth::kdf::DEFAULT_ARGON2_PARALLELISM,
                &[0u8; 32],
            )
            .await
            .expect("create_user");
            crate::persistence::persona_store::create_persona(
                &pool, &persona, "P", "personal", &user, &key, None,
            )
            .await
            .expect("create_persona");
            let computer = serde_json::to_string(
                &crate::conductor::writing_profile::tests::computer(vram, 32000),
            )
            .unwrap();
            sqlx::query(
                "INSERT OR REPLACE INTO instance_config (key, value) \
                 VALUES ('hardware_profile_json', ?)",
            )
            .bind(computer)
            .execute(&pool)
            .await
            .unwrap();
            let chat = Self {
                pool,
                user,
                persona,
                key,
            };
            // Today's local models are there too: they must not be used.
            sqlx::query("UPDATE providers SET installed = 1 WHERE provider_type = 'local_model'")
                .execute(&chat.pool)
                .await
                .unwrap();
            let types = crate::conductor::model_block::document_type::registry().unwrap();
            let config = crate::conductor::launch_config::read_validated(&chat.pool, WA, types)
                .await
                .unwrap()
                .unwrap();
            let question = config.question_for_slot("document_type").unwrap();
            submit_launch_answers_for_session(
                &chat.pool,
                &chat.user,
                &chat.key,
                &chat.persona,
                CHAT,
                WA,
                &[LaunchAnswerInput {
                    question_id: question.id.clone(),
                    value: "personal_note".to_owned(),
                }],
                None,
            )
            .await
            .expect("the answer is stored");
            chat
        }

        /// The turn and its empty reply row as send_message saves them, and the run.
        async fn send(&self) -> (FocusRun, String) {
            let mut run: FocusRun = FocusRun::new(
                self.user.clone(),
                self.persona.clone(),
                WA.to_owned(),
                self.pool.clone(),
                Arc::new(ConductorScheduler::new()),
                format!("User: {TURN}"),
                false,
                Some(self.key.clone()),
                None,
                HashSet::new(),
                None,
            );
            run.context_key = Some(CHAT.to_owned());
            run.load().await.expect("load");
            run.authorize().await.expect("authorize");
            let run_id = run.focus_run_id.clone().unwrap();
            for (sender, text, of) in [
                ("user", TURN, None),
                ("assistant", "", Some(run_id.as_str())),
            ] {
                message_store::save_message(
                    &self.user,
                    &self.persona,
                    &self.key,
                    CHAT,
                    sender,
                    text,
                    of,
                )
                .await
                .unwrap();
            }
            (run, run_id)
        }

        /// What resume_run does once the session is checked.
        async fn rehydrate(&self, run_id: &str) -> Result<FocusRun, LifecycleError> {
            rehydrate_focus_run(
                self.user.clone(),
                self.persona.clone(),
                run_id.to_owned(),
                self.pool.clone(),
                Arc::new(ConductorScheduler::new()),
                Some(self.key.clone()),
                HashSet::new(),
                None,
            )
            .await
        }

        async fn try_again(&self, run_id: &str) -> Result<RunResult, LifecycleError> {
            let mut run = self.rehydrate(run_id).await.expect("the run resumes");
            run.claim_resume().await.expect("the claim");
            run.resume_claimed_run().await
        }

        async fn finalize(
            &self,
            run_id: &str,
            result: &Result<RunResult, LifecycleError>,
        ) -> ReplyOutcome {
            finalize_chat_reply(&self.user, &self.persona, &self.key, run_id, result, None).await
        }

        async fn rows(&self) -> Vec<MessageRecord> {
            message_store::list_messages(&self.user, &self.persona, &self.key, CHAT)
                .await
                .unwrap()
        }
    }

    fn could_not_load() -> Canned {
        Canned::json(
            500,
            "{\"error\":\"llama-server process has terminated: exit status 2\"}\n",
        )
    }

    /// The model cannot start, the reply offers Try again, the first press fails the
    /// same way and offers it again, the second writes the reply: into the same row,
    /// with the user's message there once and no call to any other model. A press when
    /// the model has been turned off since is refused, and the run stays to be tried.
    #[tokio::test]
    async fn try_again_runs_the_same_turn_on_the_writing_model() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let dir = tempfile::tempdir().expect("tempdir");
        std::env::set_var("QR_DATA_ROOT", dir.path());
        crate::ollama_sidecar::force_trust_for_test(true);

        let chat = Chat::new(8589).await;
        let attempts = 1 + MAX_RETRIES as usize;
        let mut answers: Vec<Canned> = (0..2 * attempts).map(|_| could_not_load()).collect();
        // The model reads the turn and hands back what the note must say.
        let read = serde_json::json!({
            "response": r#"{"task": "Thank Ana", "recipient": "Ana", "points": ["Thanks for the cake"]}"#,
            "done": true,
            "model": "stub",
        });
        answers.push(Canned::json(200, &format!("{read}\n")));
        let server = LoopbackServer::start(answers);
        let _port = crate::ollama_sidecar::ForcedPortGuard::set(server.port());

        let (mut run, run_id) = chat.send().await;
        let mut result = run.execute_full().await;
        for press in 0..2 {
            let failure = result.as_ref().unwrap().failure.as_ref().unwrap();
            assert_eq!(failure.plain_language, COULD_NOT_START);
            let button = payload_for(failure, &run_id, "m").expect("the reply offers Try again");
            assert_eq!(button.focus_run_id, run_id);
            assert_eq!(
                (button.provider_id.as_str(), button.model_id.as_str()),
                (LOCAL_MODEL, model())
            );
            assert_eq!(
                chat.finalize(&run_id, &result).await,
                ReplyOutcome::ErrorShown
            );
            let rows = chat.rows().await;
            assert_eq!(rows.len(), 2);
            assert!(rows[1].is_error && rows[1].content == COULD_NOT_START);
            assert_eq!(server.captured().len(), (press + 1) * attempts);

            if press == 0 {
                // Turned off meanwhile: refused, and still there to be tried.
                for (off, refused) in [(true, true), (false, false)] {
                    sqlx::query("UPDATE providers SET qr_disabled_by_user = ? WHERE id = ?")
                        .bind(off)
                        .bind(MODEL_ROW)
                        .execute(&chat.pool)
                        .await
                        .unwrap();
                    let got = chat.rehydrate(&run_id).await;
                    assert_eq!(
                        matches!(got, Err(LifecycleError::WritingModelNeeded)),
                        refused
                    );
                }
            }
            result = chat.try_again(&run_id).await;
        }

        let outcome = chat.finalize(&run_id, &result).await;
        let rows = chat.rows().await;
        assert_eq!(rows.len(), 2, "no second copy of the turn");
        assert_eq!(
            (rows[0].sender.as_str(), rows[0].content.as_str()),
            ("user", TURN)
        );
        assert_eq!(rows[1].focus_run_id.as_deref(), Some(run_id.as_str()));
        assert!(!rows[1].is_error, "{outcome:?}: {}", rows[1].content);
        assert!(
            rows[1].content.contains("Thanks for the cake"),
            "{}",
            rows[1].content
        );
        let sent = server.captured();
        assert_eq!(sent.len(), 2 * attempts + 1);
        for call in &sent {
            assert_eq!(call.json()["model"], model(), "no other model is called");
        }
        // The press runs the step that failed, on the same words.
        assert_eq!(sent[0].json()["prompt"], sent[attempts].json()["prompt"]);

        crate::ollama_sidecar::force_trust_for_test(false);
        match saved_root {
            Some(v) => std::env::set_var("QR_DATA_ROOT", v),
            None => std::env::remove_var("QR_DATA_ROOT"),
        }
    }

    /// A message the model cannot read makes the chat ask for the details. Where
    /// the writing model is required it asks, and when it cannot start the reply
    /// offers Try again, with no other model called. A smaller computer asks with
    /// the model of every short reply, as before.
    #[tokio::test]
    async fn the_question_rows_use_the_writing_model_where_it_is_required() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        crate::ollama_sidecar::force_trust_for_test(true);
        let said = |text: &str| {
            Canned::json(
                200,
                &format!(
                    "{}\n",
                    serde_json::json!({"response": text, "done": true, "model": "stub"})
                ),
            )
        };
        const ASKED: &str = "What is it for, and who is it to?";
        for (vram, asks_with) in [(8589, model()), (6000, "llama3.2:3b")] {
            let dir = tempfile::tempdir().expect("tempdir");
            std::env::set_var("QR_DATA_ROOT", dir.path());
            let chat = Chat::new(vram).await;
            let server = LoopbackServer::start(vec![said("no notes"), said(ASKED)]);
            let _port = crate::ollama_sidecar::ForcedPortGuard::set(server.port());
            let (mut run, run_id) = chat.send().await;
            let result = run.execute_full().await;
            assert_eq!(
                chat.finalize(&run_id, &result).await,
                ReplyOutcome::ChatFiled
            );
            assert_eq!(chat.rows().await[1].content, ASKED);
            let sent = server.captured();
            assert_eq!(sent.len(), 2);
            assert_eq!(sent[1].json()["model"], asks_with, "{vram}");
            assert_eq!(sent[0].json()["model"] == model(), vram == 8589);
        }

        let dir = tempfile::tempdir().expect("tempdir");
        std::env::set_var("QR_DATA_ROOT", dir.path());
        let chat = Chat::new(8589).await;
        let attempts = 1 + MAX_RETRIES as usize;
        let mut answers = vec![said("no notes")];
        answers.extend((0..attempts).map(|_| could_not_load()));
        answers.push(said(ASKED));
        let server = LoopbackServer::start(answers);
        let _port = crate::ollama_sidecar::ForcedPortGuard::set(server.port());
        let (mut run, run_id) = chat.send().await;
        let result = run.execute_full().await;
        let failure = result.as_ref().unwrap().failure.as_ref().unwrap();
        assert_eq!(failure.plain_language, COULD_NOT_START);
        assert!(payload_for(failure, &run_id, "m").is_some());
        chat.finalize(&run_id, &result).await;
        let result = chat.try_again(&run_id).await;
        chat.finalize(&run_id, &result).await;
        let rows = chat.rows().await;
        assert_eq!((rows.len(), rows[1].content.as_str()), (2, ASKED));
        let sent = server.captured();
        assert_eq!(sent.len(), 2 + attempts);
        assert!(sent.iter().all(|c| c.json()["model"] == model()));

        crate::ollama_sidecar::force_trust_for_test(false);
        match saved_root {
            Some(v) => std::env::set_var("QR_DATA_ROOT", v),
            None => std::env::remove_var("QR_DATA_ROOT"),
        }
    }
}
