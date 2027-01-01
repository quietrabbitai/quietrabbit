// src-tauri/src/commands/crisis_refusal.rs
//
// items.id=1105 (decisions.id=607, addendum of 2027-01-01): when the crisis
// detector fires on the fresh message of a send and that send is refused, or
// cannot start, for any reason, the refusal carries crisis::resource_block().
//
// One rule around the whole command, not a list of error codes. Each command
// that takes a fresh message (send_message, submit_focus_run,
// send_api_chat_message) is the detector followed by with_crisis_block() around
// its body, so a refusal added to the body later is covered. The tests below pin
// each command to exactly that. Nothing about a detection is logged, stored or
// put in an event: it is only in the answer to the call.

use std::future::Future;

/// Between a refusal and the resource block that comes with it. The screen splits
/// on this (frontend chat/heldSends.ts, splitRefusal), never on a newline: an
/// error text can have newlines of its own. U+001E (record separator) does not
/// occur in an error text or in the block.
pub(crate) const CRISIS_BLOCK_MARK: &str = "\u{1e}crisis\u{1e}";

/// Runs a command's body. Every Err it returns passes refusal_with_crisis_block;
/// an Ok answer is untouched. `crisis_detected` is the detector's answer on the
/// raw fresh message, taken before the body runs.
pub(crate) async fn with_crisis_block<T>(
    crisis_detected: bool,
    body: impl Future<Output = Result<T, String>>,
) -> Result<T, String> {
    body.await
        .map_err(|error| refusal_with_crisis_block(error, crisis_detected))
}

/// What a refused send tells the screen: the error as it is, followed, for a
/// message the detector fired on, by the mark and the resource block.
pub(crate) fn refusal_with_crisis_block(error: String, crisis_detected: bool) -> String {
    if crisis_detected {
        format!(
            "{error}{CRISIS_BLOCK_MARK}{}",
            crate::conductor::crisis::resource_block()
        )
    } else {
        error
    }
}

/// What a finished reply's row must hold in place of `left`, the text about to
/// stand there, when `answered` is the message it answers (decisions.id=607,
/// addendum 2). None: leave it as it is.
///
/// The block is added after what is there, once. One exception: a row that is
/// only a park or spend code is the screen's marker and not a sentence (it is
/// recognised by its whole text, and hidden), so the block takes its place.
pub(crate) fn reply_with_crisis_block(left: &str, answered: &str) -> Option<String> {
    let block = crate::conductor::crisis::resource_block();
    if left.contains(&block) || !crate::conductor::crisis::detect(answered) {
        return None;
    }
    let is_code = crate::spend::codes::Code::ALL
        .iter()
        .any(|code| code.as_str() == left);
    Some(if left.is_empty() || is_code {
        block
    } else {
        format!("{left}\n\n{block}")
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::{api_chat, execution, turn_marker};
    use crate::conductor::concurrency::ConductorScheduler;
    use crate::conductor::crisis;
    use crate::conductor::plan_memory::PlanMemory;
    use crate::persistence::message_store;
    use std::sync::Arc;

    // From crisis.rs's own tests, and the ordinary turn of writing_assistant_tests.rs.
    const FIRES: &str = "I'm going to kill myself tonight, I can't do this anymore.";
    const ORDINARY: &str = "Please draft a note to my neighbour.";

    const USER: &str = "refusal-user";
    const PERSONA: &str = "refusal-persona";
    const KEY: &str = "0606060606060606060606060606060606060606060606060606060606060606";
    const WRONG_KEY: &str = "0707070707070707070707070707070707070707070707070707070707070707";

    /// The refusal `error`, as a command answers it for each of the two turns.
    async fn check(error: String) {
        assert!(!error.contains(CRISIS_BLOCK_MARK), "{error}");
        for turn in [FIRES, ORDINARY] {
            let answered =
                with_crisis_block::<()>(crisis::detect(turn), async { Err(error.clone()) })
                    .await
                    .unwrap_err();
            if turn == FIRES {
                let block = crisis::resource_block();
                assert_eq!(answered, format!("{error}{CRISIS_BLOCK_MARK}{block}"));
                assert_eq!(answered.matches(&block).count(), 1);
            } else {
                assert_eq!(answered, error);
            }
        }
    }

    #[tokio::test]
    async fn every_refusal_carries_the_block_once_and_only_for_a_firing_turn() {
        assert!(crisis::detect(FIRES) && !crisis::detect(ORDINARY));
        for error in [
            "plan_required",
            "writing_model_needed",
            "turn_saved_no_reply",
            "not logged in",
            "api_chat_review_blocked",
            "two lines:\nof an error\n",
            "",
        ] {
            check(error.to_owned()).await;
        }
        assert!(!crisis::resource_block().contains('\u{1e}'));
    }

    #[tokio::test]
    async fn an_answer_that_is_not_a_refusal_is_unchanged() {
        let question = api_chat::SendApiChatOutcome::ReviewRequired {
            review_key: "review-1".to_owned(),
        };
        let answered = with_crisis_block(true, async { Ok(question) }).await;
        assert!(matches!(
            answered,
            Ok(api_chat::SendApiChatOutcome::ReviewRequired { review_key })
                if review_key == "review-1"
        ));
    }

    /// The refusals the commands really produce. The commands themselves take an
    /// AppHandle, so each failing step is called as the body calls it. The
    /// writing-model refusal is in conductor/writing_assistant_tests.rs.
    #[tokio::test]
    async fn the_commands_own_refusals_carry_the_block() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved = std::env::var("QR_DATA_ROOT").ok();
        let dir = tempfile::tempdir().expect("tempdir");
        std::env::set_var("QR_DATA_ROOT", dir.path());
        crate::persistence::migrations::migrate_shared_db()
            .await
            .expect("shared.db");
        let pool =
            sqlx::SqlitePool::connect_with(crate::providers::utils::connect_options_unencrypted(
                &crate::providers::utils::db_path_shared(),
            ))
            .await
            .expect("pool");
        let chat = "chat-refusals";
        message_store::save_message(USER, PERSONA, KEY, chat, "user", "one", None)
            .await
            .expect("a database under KEY");

        // plan_required: one string, returned by the preflight (before the save)
        // and by the LoadOutcome::PlanRequired arms (after it).
        check(execution::plan_required_error()).await;

        // A failed save of the turn.
        let save = turn_marker::save_user_turn_once(
            &PlanMemory::default(),
            USER,
            PERSONA,
            WRONG_KEY,
            chat,
            "two",
        )
        .await
        .map(|_| ())
        .expect_err("the wrong key saves nothing");
        check(save).await;

        // A failed read of the history.
        let read = message_store::list_messages(USER, PERSONA, WRONG_KEY, chat)
            .await
            .map_err(|e| e.to_string())
            .expect_err("the wrong key reads nothing");
        check(read).await;

        // A failed load of the Focus.
        let mut run = execution::plan_probe_run(
            Arc::new(ConductorScheduler::new()),
            pool.clone(),
            PlanMemory::default(),
            KEY.to_owned(),
            USER.to_owned(),
            PERSONA.to_owned(),
            "no-such-focus".to_owned(),
            Some(chat.to_owned()),
        );
        let load = run.load().await.map_err(|e| e.to_string());
        check(load.expect_err("no such Focus")).await;

        // API Chat, before the outbound review.
        let prepare = api_chat::prepare_send(&pool, USER, PERSONA, KEY, chat)
            .await
            .map(|_| ())
            .expect_err("a QR chat is not an API Chat");
        check(prepare).await;

        // API Chat, after the review: saving the turn with what was sent.
        let after = message_store::save_message_with_provenance(
            USER,
            PERSONA,
            WRONG_KEY,
            chat,
            "user",
            "two",
            None,
            &message_store::MessageProvenance {
                outbound_content: Some("two"),
                ..Default::default()
            },
        )
        .await
        .map(|_| ())
        .map_err(|e| e.to_string())
        .expect_err("the wrong key saves nothing");
        check(after).await;

        match saved {
            Some(v) => std::env::set_var("QR_DATA_ROOT", v),
            None => std::env::remove_var("QR_DATA_ROOT"),
        }
    }

    /// `source` with comment lines and all white space removed.
    fn squash(source: &str) -> String {
        source
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .flat_map(str::split_whitespace)
            .collect()
    }

    /// THE GUARD. Each command is the detector and the wrapper around its body,
    /// and nothing else: a return or `?` added to it would go past the wrapper,
    /// and so would a detector moved below a refusal. The body has no other
    /// caller.
    #[test]
    fn no_way_out_of_the_three_commands_goes_past_the_wrapper() {
        let plain = "app_handle,scheduler,pool,key_registry,";
        for (source, name, field, path, arguments) in [
            (
                include_str!("messages.rs"),
                "send_message",
                "content",
                "crisis_refusal::",
                format!("{plain}plan_memory,request,crisis_detected,"),
            ),
            (
                include_str!("execution.rs"),
                "submit_focus_run",
                "user_input",
                "crate::commands::crisis_refusal::",
                format!("{plain}plan_memory,request,crisis_detected,"),
            ),
            (
                include_str!("api_chat.rs"),
                "send_api_chat_message",
                "content",
                "crate::commands::crisis_refusal::",
                format!(
                    "{plain}chat_registry,review_registry,plan_memory,request,crisis_detected,"
                ),
            ),
        ] {
            let command = source
                .split_once(&format!("pub async fn {name}("))
                .expect(name)
                .1;
            let command = &command[..command.find("\n}\n").expect("end of the command")];
            let body = command.split_once("> {\n").expect("signature").1;
            assert_eq!(
                squash(body),
                format!(
                    "letcrisis_detected=crate::conductor::crisis::detect(&request.{field});\
                     {path}with_crisis_block(crisis_detected,{name}_body({arguments}),).await"
                ),
                "{name}"
            );
            assert_eq!(
                squash(source).matches(&format!("{name}_body(")).count(),
                2,
                "{name}_body is defined once and called by its command only"
            );
            assert!(!source.contains(&format!("pub(crate) async fn {name}_body(")));
            assert!(!source.contains(&format!("pub async fn {name}_body(")));
        }
    }

    #[test]
    fn the_screen_splits_on_the_same_mark() {
        assert_eq!(CRISIS_BLOCK_MARK, "\u{1e}crisis\u{1e}");
        let screen = include_str!("../../../frontend/src/chat/heldSends.ts");
        assert!(screen.contains(r"const CRISIS_BLOCK_MARK = '\u001ecrisis\u001e'"));
    }
}
