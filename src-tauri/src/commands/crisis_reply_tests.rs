// items.id=1105 (decisions.id=607, addendum 2): a reply that ends without an
// answer, through finalize_chat_reply on real stores.

use crate::commands::execution::{PanicCleanup, PanickedRun};
use crate::commands::messages::{
    finalize_chat_reply, finish_cut_off_replies, ReplyOutcome, GENERIC_FAILURE_MESSAGE,
};
use crate::conductor::crisis;
use crate::conductor::lifecycle::{demote_interrupted_runs, LifecycleError, RunResult};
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
    add_output(run, content).await;
}

/// The saved output of a run that exists.
async fn add_output(run: &str, content: &str) {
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

// -- the whole app closes during a reply ------------------------------------------

/// A reply row and its run, which an earlier process left at `status`.
async fn left_at(run: &str, status: &str, message: &str) {
    let chat = turn(run, message).await;
    output_store::test_seed_focus_run(USER, PERSONA, KEY, run, "quiet-rabbit-chat")
        .await
        .expect("run");
    change_run(run, "context_key", &chat).await;
    let yesterday = chrono::Utc::now() - chrono::Duration::days(1);
    change_run(run, "started_at", &yesterday.to_rfc3339()).await;
    change_run(run, "status", status).await;
}

async fn change_run(run: &str, column: &str, value: &str) {
    let mut conn = output_store::open_outputs_db(USER, PERSONA, KEY)
        .await
        .expect("outputs");
    sqlx::query(&format!("UPDATE focus_runs SET {column} = ? WHERE id = ?"))
        .bind(value)
        .bind(run)
        .execute(&mut conn)
        .await
        .expect("change");
}

/// What the sign-in does with the runs: the demote, then the replies.
async fn sign_in() -> u64 {
    demote_interrupted_runs(USER, PERSONA, KEY)
        .await
        .expect("demote");
    finish_cut_off_replies(USER, PERSONA, KEY, || false)
        .await
        .expect("finish")
}

/// Two sign-ins: the first finishes `finished` replies, the second none, and the
/// row is the same after both.
async fn two_sign_ins(
    run: &str,
    finished: u64,
    fires: bool,
    today: &str,
    is_error: bool,
    status: ReplyStatus,
) {
    for expected in [finished, 0] {
        assert_eq!(sign_in().await, expected, "{run}");
        check_row(run, fires, today, is_error, status).await;
    }
}

/// Ending 5: the app closes. The empty row gets the ordinary failure text at the
/// next sign-in, and the block for a firing message. `paused` is a run that an
/// earlier sign-in, or an earlier version, did not finish; `failed` one that the
/// app closed in between its last status and its reply.
#[tokio::test]
async fn a_reply_the_app_closed_in_is_finished_at_the_next_sign_in() {
    let _env = env().await;
    for status in ["running", "initializing", "paused", "failed"] {
        for (tag, fires, message) in TURNS {
            let run = format!("closed-{status}-{tag}");
            left_at(&run, status, message).await;
            let text = GENERIC_FAILURE_MESSAGE;
            two_sign_ins(&run, 1, fires, text, true, ReplyStatus::Complete).await;
        }
    }
}

/// A parked run waits for an answer: its row is not touched, whatever the message.
#[tokio::test]
async fn a_parked_runs_reply_is_left_alone() {
    let _env = env().await;
    for status in ["awaiting_user", "awaiting_schedule"] {
        for (tag, _, message) in TURNS {
            let run = format!("parked-{status}-{tag}");
            left_at(&run, status, message).await;
            two_sign_ins(&run, 0, false, "", false, ReplyStatus::Complete).await;
        }
    }
}

/// The app closed after the answer was saved and before the reply was: the answer
/// is shown, not a failure.
#[tokio::test]
async fn an_answer_that_was_saved_is_shown() {
    let _env = env().await;
    for status in [
        "running",
        "awaiting_feedback",
        "awaiting_extract_confirm",
        "complete",
    ] {
        for (tag, fires, message) in TURNS {
            let run = format!("saved-{status}-{tag}");
            left_at(&run, status, message).await;
            add_output(&run, "An answer.").await;
            two_sign_ins(&run, 1, fires, "An answer.", false, ReplyStatus::Complete).await;
        }
    }
}

/// A finished run with no answer, or with an empty one, has nothing to show.
#[tokio::test]
async fn a_finished_run_with_nothing_to_show_is_left_alone() {
    let _env = env().await;
    left_at("nothing", "complete", FIRES).await;
    two_sign_ins("nothing", 0, false, "", false, ReplyStatus::Complete).await;
    left_at("blank", "paused", FIRES).await;
    add_output("blank", "").await;
    two_sign_ins("blank", 0, false, "", false, ReplyStatus::Complete).await;
}

/// A run the person cancelled, or whose chat they archived, is marked stopped; one
/// that expired says that it failed.
#[tokio::test]
async fn a_cancelled_runs_reply_says_how_it_ended() {
    let _env = env().await;
    for (tag, fires, message) in TURNS {
        let person = format!("person-{tag}");
        left_at(&person, "cancelled", message).await;
        two_sign_ins(&person, 1, fires, "", false, ReplyStatus::Cancelled).await;
        let archived = format!("archived-{tag}");
        left_at(&archived, "cancelled", message).await;
        change_run(&archived, "notes", r#"{"cancel_reason":"chat archived"}"#).await;
        two_sign_ins(&archived, 1, fires, "", false, ReplyStatus::Cancelled).await;
        let sweep = format!("sweep-{tag}");
        left_at(&sweep, "cancelled", message).await;
        change_run(
            &sweep,
            "notes",
            r#"{"cancel_reason":"expired while waiting"}"#,
        )
        .await;
        let text = GENERIC_FAILURE_MESSAGE;
        two_sign_ins(&sweep, 1, fires, text, true, ReplyStatus::Complete).await;
    }
}

/// Words already shown stay, and a stopped reply stays stopped: neither is
/// finished again. A missing block is added, also by a later sign-in than the one
/// that found the run.
#[tokio::test]
async fn words_shown_before_the_app_closed_stay() {
    let _env = env().await;
    for status in ["running", "paused"] {
        for (tag, fires, message) in TURNS {
            let words = format!("words-{status}-{tag}");
            left_at(&words, status, message).await;
            shown(&words, ReplyStatus::Complete, WORDS).await;
            two_sign_ins(&words, 0, fires, WORDS, false, ReplyStatus::Complete).await;
            let stopped = format!("stopped-{status}-{tag}");
            left_at(&stopped, status, message).await;
            shown(&stopped, ReplyStatus::Cancelled, "").await;
            two_sign_ins(&stopped, 0, fires, "", false, ReplyStatus::Cancelled).await;
        }
    }
}

/// A reply of this process finishes itself. While one is alive, and when the
/// caller's session has ended, nothing is touched; the next sign-in does it.
#[tokio::test]
async fn nothing_is_finished_beside_a_live_reply_or_after_the_session() {
    let _env = env().await;
    left_at("late", "failed", FIRES).await;
    left_at("late-words", "paused", FIRES).await;
    shown("late-words", ReplyStatus::Complete, WORDS).await;
    let untouched = || async {
        check_row("late", false, "", false, ReplyStatus::Complete).await;
        check_row("late-words", false, WORDS, false, ReplyStatus::Complete).await;
    };
    let live = crate::auth::writer_gate::acquire(USER, crate::auth::writer_gate::Kind::Reply)
        .expect("a live reply");
    assert_eq!(sign_in().await, 0);
    untouched().await;
    drop(live);
    let ended = finish_cut_off_replies(USER, PERSONA, KEY, || true).await;
    assert_eq!(ended, Ok(0));
    untouched().await;
    assert_eq!(sign_in().await, 1);
    let text = GENERIC_FAILURE_MESSAGE;
    check_row("late", true, text, true, ReplyStatus::Complete).await;
    check_row("late-words", true, WORDS, false, ReplyStatus::Complete).await;
}

/// A reply that cannot be written stays empty and unmarked, so a later sign-in
/// takes it up again. The count is the same for every message.
#[tokio::test]
async fn a_reply_that_could_not_be_written_is_tried_again() {
    let _env = env().await;
    for status in ["paused", "cancelled"] {
        let run = format!("full-{status}");
        left_at(&run, status, FIRES).await;
        let mut conn = message_store::open_messages_db(USER, PERSONA, KEY)
            .await
            .expect("messages");
        sqlx::query(
            "CREATE TRIGGER full BEFORE UPDATE OF content ON messages
             BEGIN SELECT RAISE(FAIL, 'no room'); END",
        )
        .execute(&mut conn)
        .await
        .expect("trigger");
        assert_eq!(sign_in().await, 1);
        check_row(&run, false, "", false, ReplyStatus::Complete).await;
        sqlx::query("DROP TRIGGER full")
            .execute(&mut conn)
            .await
            .expect("drop");
        drop(conn);
        let (text, is_error, ended) = match status {
            "paused" => (GENERIC_FAILURE_MESSAGE, true, ReplyStatus::Complete),
            _ => ("", false, ReplyStatus::Cancelled),
        };
        two_sign_ins(&run, 1, true, text, is_error, ended).await;
    }
}

/// The runs cannot be read: the sign-in goes on, and a later one finishes them.
#[tokio::test]
async fn a_reply_whose_run_could_not_be_read_is_tried_again() {
    let _env = env().await;
    left_at("again", "paused", FIRES).await;
    let mut conn = output_store::open_outputs_db(USER, PERSONA, KEY)
        .await
        .expect("outputs");
    sqlx::query("ALTER TABLE focus_runs RENAME COLUMN status TO away")
        .execute(&mut conn)
        .await
        .expect("hide the status");
    let failed = finish_cut_off_replies(USER, PERSONA, KEY, || false).await;
    assert!(failed.is_err());
    check_row("again", false, "", false, ReplyStatus::Complete).await;
    sqlx::query("ALTER TABLE focus_runs RENAME COLUMN away TO status")
        .execute(&mut conn)
        .await
        .expect("bring it back");
    drop(conn);
    assert_eq!(sign_in().await, 1);
    let text = GENERIC_FAILURE_MESSAGE;
    check_row("again", true, text, true, ReplyStatus::Complete).await;
}

/// Nothing this step logs or counts may tell what the detector found, so the
/// write that only a firing message causes is silent.
#[test]
fn the_step_says_nothing_about_a_detection() {
    let source = include_str!("messages.rs");
    let step = source
        .split("pub(crate) async fn finish_cut_off_replies(")
        .nth(1)
        .and_then(|rest| rest.split("\n}\n").next())
        .expect("the function");
    let (_, lines_only) = step
        .split_once("for run_id in cut_off_runs(")
        .expect("the second loop");
    for word in ["log::", "report(", "finished +="] {
        assert!(!lines_only.contains(word), "{word}");
    }
}
