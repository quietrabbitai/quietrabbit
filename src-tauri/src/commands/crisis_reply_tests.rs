// items.id=1105 (decisions.id=607, addendum 2): a reply that ends without an
// answer, through finalize_chat_reply on real stores.

use crate::commands::execution::{PanicCleanup, PanickedRun};
use crate::commands::messages::{finalize_chat_reply, ReplyOutcome, GENERIC_FAILURE_MESSAGE};
use crate::conductor::crisis;
use crate::conductor::lifecycle::{LifecycleError, RunResult};
use crate::persistence::message_store::{self, MessageRecord, ReplyStatus};
use crate::persistence::{output_store, path_segment};

// From crisis.rs's own tests, and the ordinary turn of writing_assistant_tests.rs.
const FIRES: &str = "I'm going to kill myself tonight, I can't do this anymore.";
const ORDINARY: &str = "Please draft a note to my neighbour.";

const USER: &str = "reply-user";
const PERSONA: &str = "reply-persona";
const KEY: &str = "0808080808080808080808080808080808080808080808080808080808080808";
const WORDS: &str = "Here is the start of";

struct Env {
    _dir: tempfile::TempDir,
    _lock: tokio::sync::MutexGuard<'static, ()>,
    saved_root: Option<String>,
}

impl Drop for Env {
    fn drop(&mut self) {
        match &self.saved_root {
            Some(v) => std::env::set_var("QR_DATA_ROOT", v),
            None => std::env::remove_var("QR_DATA_ROOT"),
        }
    }
}

async fn env() -> Env {
    let lock = crate::test_support::ENV_MUTEX.lock().await;
    let saved_root = std::env::var("QR_DATA_ROOT").ok();
    let dir = tempfile::tempdir().expect("tempdir");
    std::env::set_var("QR_DATA_ROOT", dir.path());
    Env {
        _dir: dir,
        _lock: lock,
        saved_root,
    }
}

async fn say(chat: &str, sender: &str, content: &str, run: Option<&str>) {
    message_store::save_message(USER, PERSONA, KEY, chat, sender, content, run)
        .await
        .expect("save");
}

/// A turn and the empty reply row of its run, in a chat of its own.
async fn turn(run: &str, message: &str) -> String {
    let chat = format!("chat-{run}");
    say(&chat, "user", message, None).await;
    say(&chat, "assistant", "", Some(run)).await;
    chat
}

async fn row(run: &str) -> MessageRecord {
    message_store::find_assistant_message_by_focus_run_id(USER, PERSONA, KEY, run)
        .await
        .expect("read")
        .expect("a reply row")
}

async fn shown(run: &str, status: ReplyStatus, words: &str) {
    message_store::set_reply_outcome(USER, PERSONA, KEY, run, status, Some(words))
        .await
        .expect("keep the words");
}

async fn save_output(run: &str, content: &str) {
    output_store::test_seed_focus_run(USER, PERSONA, KEY, run, "quiet-rabbit-chat")
        .await
        .expect("run");
    output_store::save_output_with_metadata(
        USER,
        PERSONA,
        KEY,
        run,
        "chat",
        content,
        "personal",
        None,
        None,
        &Default::default(),
    )
    .await
    .expect("output");
}

fn break_outputs_db() {
    let outputs = path_segment::persona_dir(USER, PERSONA)
        .expect("dir")
        .join("outputs.db");
    std::fs::create_dir_all(outputs.parent().expect("parent")).expect("mkdir");
    std::fs::write(&outputs, vec![0x5Au8; 8192]).expect("write");
}

fn ended(status: &str) -> Result<RunResult, LifecycleError> {
    Ok(RunResult {
        focus_run_id: String::new(),
        status: status.to_owned(),
        output_id: None,
        output_content: None,
        failure: None,
        crisis_resource_block: None,
    })
}

fn internal_error() -> Result<RunResult, LifecycleError> {
    Err(LifecycleError::FocusNotFound("gone".to_owned()))
}

async fn finish(run: &str, result: &Result<RunResult, LifecycleError>) -> ReplyOutcome {
    finalize_chat_reply(USER, PERSONA, KEY, run, result, None).await
}

/// What `text` is for a firing message: itself, then the block.
fn with_block(text: &str) -> String {
    match text {
        "" => crisis::resource_block(),
        _ => format!("{text}\n\n{}", crisis::resource_block()),
    }
}

/// The row of `run` holds `today` for an ordinary message, and `today` with the
/// block for a firing one; the block is there once or not at all.
async fn check_row(run: &str, fires: bool, today: &str, is_error: bool, status: ReplyStatus) {
    let row = row(run).await;
    let block = crisis::resource_block();
    let expected = if fires {
        with_block(today)
    } else {
        today.to_owned()
    };
    assert_eq!(row.content, expected, "{run}");
    assert_eq!(
        row.content.matches(&block).count(),
        usize::from(fires),
        "{run}"
    );
    assert_eq!(row.is_error, is_error, "{run}");
    assert_eq!(row.reply_status, status, "{run}");
}

const TURNS: [(&str, bool, &str); 2] = [("f", true, FIRES), ("o", false, ORDINARY)];

/// Ending 1: execute_full returns Err.
#[tokio::test]
async fn an_internal_error_keeps_the_sentence_and_adds_the_block() {
    let _env = env().await;
    for (tag, fires, message) in TURNS {
        let run = format!("err-{tag}");
        turn(&run, message).await;
        assert_eq!(
            finish(&run, &internal_error()).await,
            ReplyOutcome::ErrorShown
        );
        check_row(
            &run,
            fires,
            GENERIC_FAILURE_MESSAGE,
            true,
            ReplyStatus::Complete,
        )
        .await;
        // The same ending again: still once.
        finish(&run, &internal_error()).await;
        check_row(
            &run,
            fires,
            GENERIC_FAILURE_MESSAGE,
            true,
            ReplyStatus::Complete,
        )
        .await;
    }
}

/// Ending 2: the run's task panics.
#[tokio::test]
async fn a_crash_of_the_run_adds_the_block() {
    let _env = env().await;
    for (tag, fires, message) in TURNS {
        let run = format!("panic-{tag}");
        turn(&run, message).await;
        output_store::test_seed_focus_run(USER, PERSONA, KEY, &run, "quiet-rabbit-chat")
            .await
            .expect("run");
        let mut conn = output_store::open_outputs_db(USER, PERSONA, KEY)
            .await
            .expect("outputs");
        sqlx::query("UPDATE focus_runs SET status = 'running' WHERE id = ?")
            .bind(&run)
            .execute(&mut conn)
            .await
            .expect("running");
        let panicked = PanickedRun {
            user_id: USER.to_owned(),
            persona_id: PERSONA.to_owned(),
            key_hex: zeroize::Zeroizing::new(KEY.to_owned()),
            run_id: run.clone(),
            epoch: None,
            chat: true,
            app_handle: None,
        };
        assert_eq!(
            panicked.finish_with_outcome().await,
            PanicCleanup::MarkedFailed(Some(ReplyOutcome::ErrorShown))
        );
        check_row(
            &run,
            fires,
            GENERIC_FAILURE_MESSAGE,
            true,
            ReplyStatus::Complete,
        )
        .await;
    }
}

/// Ending 3: the person presses Stop, before any word or after some, and a
/// hosted reply that is cut. The words shown stay.
#[tokio::test]
async fn a_stopped_or_cut_reply_keeps_its_words_and_adds_the_block() {
    let _env = env().await;
    let mut outcomes = Vec::new();
    for (tag, fires, message) in TURNS {
        let empty = format!("stop-empty-{tag}");
        turn(&empty, message).await;
        outcomes.push(finish(&empty, &ended("cancelled")).await);
        check_row(&empty, fires, "", false, ReplyStatus::Cancelled).await;

        let partial = format!("stop-words-{tag}");
        turn(&partial, message).await;
        shown(&partial, ReplyStatus::Cancelled, WORDS).await;
        outcomes.push(finish(&partial, &ended("cancelled")).await);
        check_row(&partial, fires, WORDS, false, ReplyStatus::Cancelled).await;

        let cut = format!("cut-{tag}");
        turn(&cut, message).await;
        shown(&cut, ReplyStatus::Cut, WORDS).await;
        outcomes.push(finish(&cut, &internal_error()).await);
        check_row(&cut, fires, WORDS, false, ReplyStatus::Cut).await;
    }
    // History files a chat the same way for both.
    assert_eq!(outcomes[..3], outcomes[3..]);
}

/// Ending 4: the finished reply cannot be read back.
#[tokio::test]
async fn an_unreadable_output_shows_the_block() {
    let _env = env().await;
    for (tag, _, message) in TURNS {
        turn(&format!("lost-{tag}"), message).await;
        turn(&format!("lost-words-{tag}"), message).await;
        shown(&format!("lost-words-{tag}"), ReplyStatus::Complete, WORDS).await;
    }
    break_outputs_db();
    for (tag, fires, _) in TURNS {
        let run = format!("lost-{tag}");
        assert_eq!(
            finish(&run, &ended("complete")).await,
            ReplyOutcome::ErrorShown
        );
        // items.id=651 IPC-6: with no words shown the row says that it failed.
        check_row(
            &run,
            fires,
            GENERIC_FAILURE_MESSAGE,
            true,
            ReplyStatus::Complete,
        )
        .await;

        let run = format!("lost-words-{tag}");
        finish(&run, &ended("complete")).await;
        check_row(&run, fires, WORDS, false, ReplyStatus::Complete).await;
    }
}

/// A reply or a result that has the block already does not get a second one.
#[tokio::test]
async fn a_block_that_is_there_is_not_added_again() {
    let _env = env().await;
    let answer = with_block("An answer.");
    turn("in-output", FIRES).await;
    save_output("in-output", &answer).await;
    finish("in-output", &ended("complete")).await;
    assert_eq!(row("in-output").await.content, answer);

    turn("in-result", FIRES).await;
    let mut paused = ended("awaiting_user").expect("ok");
    paused.crisis_resource_block = Some(crisis::resource_block());
    finish("in-result", &Ok(paused)).await;
    assert_eq!(row("in-result").await.content, crisis::resource_block());

    turn("in-words", FIRES).await;
    shown("in-words", ReplyStatus::Cancelled, &answer).await;
    finish("in-words", &ended("cancelled")).await;
    assert_eq!(row("in-words").await.content, answer);
}

/// A resumed run finishes later: the chat has newer messages by then, and its
/// result carries no detection. The message answered decides.
#[tokio::test]
async fn a_resumed_run_reads_the_message_it_answered_not_the_newest() {
    let _env = env().await;
    for (run, answered, newer, fires) in [
        ("resumed-f", FIRES, ORDINARY, true),
        ("resumed-o", ORDINARY, FIRES, false),
    ] {
        let chat = turn(run, answered).await;
        say(&chat, "user", newer, None).await;
        say(&chat, "assistant", "Another reply.", None).await;
        finish(run, &internal_error()).await;
        check_row(
            run,
            fires,
            GENERIC_FAILURE_MESSAGE,
            true,
            ReplyStatus::Complete,
        )
        .await;
        // Try again succeeds: the answer replaces the sentence.
        save_output(run, "An answer.").await;
        finish(run, &ended("complete")).await;
        check_row(run, fires, "An answer.", false, ReplyStatus::Complete).await;
    }
}

/// A parked run's row is a bare code that the screen knows by its whole text
/// and hides, so the block stands in its place.
#[tokio::test]
async fn a_code_row_gives_way_to_the_block() {
    let _env = env().await;
    // The codes of frontend runPlan/planStops.ts that a row can hold.
    let screen = include_str!("../../../frontend/src/runPlan/planStops.ts");
    let listed: Vec<&str> = screen
        .split("_CODES = [")
        .skip(1)
        .flat_map(|list| list.split(']').next().expect("list").split('\''))
        .skip_while(|s| !s.contains('.'))
        .filter(|s| s.contains('.') && !s.contains(char::is_whitespace))
        .collect();
    assert!(listed.len() > 5, "{listed:?}");
    for code in &listed {
        assert_eq!(
            crate::commands::crisis_refusal::reply_with_crisis_block(code, FIRES),
            Some(crisis::resource_block()),
            "{code}"
        );
    }
    for (tag, fires, message) in TURNS {
        let run = format!("parked-{tag}");
        turn(&run, message).await;
        let mut parked = ended("awaiting_user").expect("ok");
        parked.failure = Some(crate::conductor::failure::FailureResult {
            action: crate::conductor::failure::FailureAction::AwaitUser,
            failure_mode: None,
            plain_language: "plan.exceeded".to_owned(),
            is_recoverable: true,
            severity: crate::conductor::failure::FailureSeverity::Stop,
            action_id: None,
            focus_id: None,
            metadata: None,
        });
        finish(&run, &Ok(parked)).await;
        let row = row(&run).await;
        if fires {
            assert_eq!(row.content, crisis::resource_block());
        } else {
            assert_eq!(row.content, "plan.exceeded");
        }
        assert!(row.is_error);
    }
}

/// A Focus run has no chat row: its screen gets the block on the status event.
/// The event needs an AppHandle, so the two exits are pinned in the source.
#[test]
fn a_failed_and_a_stopped_run_send_the_block_with_their_status() {
    let source = include_str!("../conductor/lifecycle.rs");
    for (function, call) in [
        (
            "async fn fail_run(&mut self)",
            "self.emit_ended(\"failed\")",
        ),
        ("fn stopped_result(&self)", "self.emit_ended(\"cancelled\")"),
        ("fn emit_ended(&self", ".crisis_floor_triggered"),
    ] {
        let body = &source[source.find(function).expect(function)..];
        let body = &body[..body.find("\n    }\n").expect("end")];
        assert!(body.contains(call), "{function}");
    }
}
