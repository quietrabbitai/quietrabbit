// src-tauri/src/commands/messages.rs
//
// Group 14 — Messages/transcript. Commands: send_message, list_messages.
//
// Backs ChatPane.tsx, the real component behind MiddleZone's chatPane prop
// for both Persona hub chat and CloudChatAccessPane's starter-drafting pane.
// list_messages doubles as "get transcript" -- a context_key-scoped fetch
// already is the transcript, so no separate command exists for it.
//
// send_message is where this store meets Focus execution: it persists the
// user's turn, builds a bounded conversation-history prefix (see
// build_conversation_prompt) so a stateless-per-call hosted client still
// gets turn-to-turn continuity, starts a real Focus run via
// commands::execution::load_and_authorize_run (the same LOAD+AUTHORIZE core
// submit_focus_run uses), and — unlike submit_focus_run, which fires
// execute_full() and forgets it — keeps the run to await completion in its
// own background task, so the placeholder assistant message row it writes
// immediately can be backfilled with real content once generation finishes.
// Staged/incremental reveal while that's in flight is a frontend concern
// (ChatPane listens to run-status-update's step_content field); this file
// only owns the final persisted backfill.

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use specta::Type;
use tauri::{Manager, State};

use crate::auth::registry::{key_hex, KeyRegistry};
use crate::commands::crisis_refusal;
use crate::commands::execution::{self, SubmitFocusRunRequest};
use crate::commands::turn_marker;
use crate::conductor::concurrency::ConductorScheduler;
use crate::conductor::lifecycle::{FocusRun, LifecycleError, RunResult};
use crate::conductor::web_search;
use crate::persistence::{chat_binding_store, chat_store, message_store, output_store};

// ---------------------------------------------------------------------------
// Request DTO
// ---------------------------------------------------------------------------

/// Bundled to keep send_message's own parameter count under specta's 10-arg
/// SpectaFn ceiling once confirmed_cross_persona_fact_ids (decisions.id=815,
/// items.id=27) is added — the 4 Tauri-injected params (app_handle,
/// scheduler, pool, key_registry) plus 7 business fields would otherwise be
/// 11. Mirrors SubmitFocusRunRequest's existing convention of one request DTO
/// per command rather than a growing positional-arg list.
#[derive(Debug, Deserialize, Type)]
pub struct SendMessageRequest {
    /// items.id=638: never read from the webview; the command fills it from
    /// the session before anything else.
    #[serde(skip)]
    pub user_id: String,
    pub persona_id: String,
    pub context_key: String,
    pub content: String,
    pub focus_id: String,
    /// entity_facts.id values the user already confirmed this session, via
    /// the frontend's pre-send commands::consent::get_pending_cross_persona_
    /// confirmations() query + confirmation UI, BEFORE calling send_message.
    /// Threaded straight into SubmitFocusRunRequest — previously hardcoded to
    /// vec![] here, which silently omitted every legitimate cross-Persona
    /// export on every QR Chat message (decisions.id=815's rescoping of this
    /// item). decisions.id=815: a plain chat is
    /// held to the identical standard as a named Focus run.
    pub confirmed_cross_persona_fact_ids: Vec<String>,
}

// ---------------------------------------------------------------------------
// Response DTO
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize, Type)]
pub struct MessageInfo {
    pub id: String,
    pub context_key: String,
    pub sender: String,
    pub content: String,
    pub focus_run_id: Option<String>,
    pub created_at: String,
    /// items.id=587/501: a plain-language failure message (never a real
    /// model reply). The UI must not offer it for copy.
    pub is_error: bool,
    /// items.id=715 (decisions.id=883): Gate 2 found a withheld personal
    /// value in this reply. The reply is intact; the UI shows a plain,
    /// non-blocking notice.
    pub personal_flagged: bool,
    /// items.id=716: "complete", "truncated", "cancelled" or "cut". A reply
    /// that was shown and then cancelled or cut keeps its text and says so; a
    /// truncated one hit the output token limit.
    pub reply_status: String,
    /// items.id=716: the provider and model that produced an API Chat reply.
    pub provider_id: Option<String>,
    pub model_id: Option<String>,
    /// items.id=908: "text", or "fact_check" for a draft check message.
    pub kind: String,
    /// items.id=908: a check message's state (CheckRecord as JSON).
    pub check_json: Option<String>,
    /// items.id=1105: a Writing Assistant draft. The screen stands the
    /// check-this line under it.
    pub is_draft: bool,
}

/// Push event payload for "message-content-ready" (items.id=320). Emitted
/// once, unconditionally, after send_message's background backfill task has
/// finished attempting to write real content into the placeholder assistant
/// row -- regardless of which branch fired (success, crisis block, Tier
/// 3/gate3 draft, or genuinely nothing to backfill). This is the only
/// reliable signal that a re-fetch via list_messages will see the real,
/// final content: every run-status-update status (including
/// "awaiting_feedback") is emitted from inside execute_full_inner(), which
/// completes and returns well before this file's backfill even starts.
#[derive(Debug, Clone, Serialize, Type)]
pub struct MessageContentReadyPayload {
    pub focus_run_id: String,
    pub message_id: String,
}

/// Push event payload for "chat-activity-updated" (items.id=546). Emitted
/// once, right after send_message's call to
/// chat_store::ensure_chat_and_bump_activity successfully creates or bumps
/// a real `chats` row for the message just sent -- never for a
/// context_key with no backing chats row (the legacy flat
/// "tier3-access-{persona_id}" pseudo-conversation). HistoryScreen's
/// ChatHistoryAction listens for this to refresh its chat list live,
/// without needing to remount.
#[derive(Debug, Clone, Serialize, Type)]
pub struct ChatActivityUpdatedPayload {
    pub persona_id: String,
}

fn to_message_info(r: message_store::MessageRecord) -> MessageInfo {
    MessageInfo {
        id: r.id,
        context_key: r.context_key,
        sender: r.sender,
        content: r.content,
        focus_run_id: r.focus_run_id,
        created_at: r.created_at,
        is_error: r.is_error,
        personal_flagged: r.personal_flagged,
        reply_status: r.reply_status.as_str().to_owned(),
        provider_id: r.provider_id,
        model_id: r.model_id,
        kind: r.kind,
        check_json: r.check_json,
        is_draft: r.is_draft,
    }
}

// ---------------------------------------------------------------------------
// Conversation-history prefix
// ---------------------------------------------------------------------------

/// How many recent messages to fold into a send's user_input as context.
/// The hosted client is single-request/stateless -- no multi-turn state, no
/// tools, no memory (providers/hosted_client.rs) -- so turn-to-turn continuity
/// has to be threaded through the one prompt string each call gets, not
/// through the provider. Flat concatenation, bounded window: no
/// summarization or selective relevance, a real follow-up if this needs to
/// get smarter later.
const HISTORY_WINDOW: usize = 10;

/// Bounded wrapper around message_store::update_message_content -- same
/// rationale as lifecycle.rs's write_focus_run_record_logged (f615f8b), applied
/// to the one backfill write it doesn't cover: a stalled encrypted-DB write
/// here would otherwise silently block the "message-content-ready" emit below
/// forever. Each attempt is bounded at 10 s, and a transient failure is retried
/// (write_failure::retry_transient). Returns whether the reply text was saved:
/// a false is NOT silent (items.id=778) -- the caller reports it.
async fn update_message_content_logged(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    message_id: &str,
    content: &str,
    is_error: bool,
) -> bool {
    let saved = crate::write_failure::retry_transient(|| async {
        match tokio::time::timeout(
            std::time::Duration::from_secs(10),
            message_store::update_message_content(
                user_id, persona_id, key_hex, message_id, content, is_error,
            ),
        )
        .await
        {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(e.to_string()),
            Err(_) => Err("timed out after 10s".to_owned()),
        }
    })
    .await;
    match saved {
        Ok(()) => true,
        Err(e) => {
            log::warn!("send_message: update_message_content failed: {e}");
            false
        }
    }
}

/// items.id=546: auto-title candidate for a chat's first message, derived
/// from the raw user turn -- whitespace-collapsed to a single line, bounded
/// so a long first message doesn't blow out History's row layout. None for
/// empty/whitespace-only content, so ensure_chat_and_bump_activity's
/// `COALESCE(chats.title, excluded.title)` leaves title NULL
/// (HistoryScreen falls back to its own "untitled" string) rather than
/// persisting an empty title forever.
const CHAT_TITLE_MAX_CHARS: usize = 60;

pub(crate) fn derive_chat_title(content: &str) -> Option<String> {
    let collapsed: String = content.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return None;
    }
    if collapsed.chars().count() > CHAT_TITLE_MAX_CHARS {
        let truncated: String = collapsed.chars().take(CHAT_TITLE_MAX_CHARS).collect();
        Some(format!("{truncated}…"))
    } else {
        Some(collapsed)
    }
}

/// Build the `User: ...\nAssistant: ...\n` prefix send_message passes as
/// SubmitFocusRunRequest.user_input, from the last HISTORY_WINDOW messages
/// in `history` (already includes the just-saved new user turn as the last
/// entry -- send_message calls this after save_message, not before).
///
/// user_input is opaque data substituted via a single str::replace() into
/// the {user_input} template token (executor.rs's token substitution) --
/// nothing further parses it, so plain-text prefixing here is safe.
///
/// Skips messages with empty content: an assistant placeholder row whose
/// generation hasn't finished/backfilled yet (see send_message) has nothing
/// useful to thread into context, and an empty "Assistant: \n" line would
/// just be noise.
///
/// items.id=883: this is the LOCAL form (model turns included). An external step and the
/// cb-15 starter receive build_user_turns_prompt instead.
pub(crate) fn build_conversation_prompt(history: &[message_store::MessageRecord]) -> String {
    fold_window(history, true)
}

/// items.id=883 (decisions.id=937 point 3): the text an EXTERNAL step receives for
/// {user_input}: the same window as build_conversation_prompt (the same last
/// HISTORY_WINDOW messages, the same `User: ` label, the same skips) with every
/// model turn removed. A model turn can carry persona-derived text from an earlier
/// local run, so it must not reach an external destination. The user's own turns are
/// kept verbatim. Both forms come from ONE fold (fold_window), so this text is a strict
/// subset of the local one by construction, and a test pins it.
pub(crate) fn build_user_turns_prompt(history: &[message_store::MessageRecord]) -> String {
    fold_window(history, false)
}

/// items.id=906: the user's messages of the same window, one string each, verbatim and
/// without a label: what a first draft reads beside its brief. Taken from the rows, not
/// from a fold, so a message holding `User: ` or `Assistant: ` lines is left whole.
pub(crate) fn build_user_messages(history: &[message_store::MessageRecord]) -> Vec<String> {
    window(history)
        .into_iter()
        .filter(|m| m.sender == "user" && !m.is_error && !m.content.is_empty())
        .map(|m| m.content.clone())
        .collect()
}

/// The last HISTORY_WINDOW messages a model may read. items.id=908: a check message
/// is written by code and repeats words of a draft, so it is taken out before the
/// window is counted.
fn window(history: &[message_store::MessageRecord]) -> Vec<&message_store::MessageRecord> {
    let mut rows: Vec<_> = history
        .iter()
        .rev()
        .filter(|m| m.kind == message_store::KIND_TEXT)
        .take(HISTORY_WINDOW)
        .collect();
    rows.reverse();
    rows
}

/// The one fold behind both forms. `with_assistant` false drops every row that is not
/// a user turn (a model reply, a placeholder, a failure message).
fn fold_window(history: &[message_store::MessageRecord], with_assistant: bool) -> String {
    let mut prompt = String::new();
    for m in window(history) {
        // items.id=587: an is_error row is a plain-language failure message
        // shown to the user, never something the model actually said --
        // replaying it back as an "Assistant:" turn would be fabricating
        // history, not describing it.
        if m.content.is_empty() || m.is_error {
            continue;
        }
        let is_user = m.sender == "user";
        if !is_user && !with_assistant {
            continue;
        }
        let label = if is_user { "User" } else { "Assistant" };
        prompt.push_str(label);
        prompt.push_str(": ");
        prompt.push_str(&m.content);
        prompt.push('\n');
    }
    prompt
}

/// R1 crisis-handling floor (items.id=297): the Ok(None) arm of send_message's
/// background backfill match (no saved `outputs` row -- true for every run
/// that paused or failed before output()) has only `execute_full()`'s
/// RunResult left to check for a crisis resource block. Pulled out as its own
/// pure function so this decision is directly unit-testable without spinning
/// up the full tokio::spawn/DB backfill path. Err(_) (execute_full() itself
/// failed) is treated the same as "no block" -- nothing to persist.
fn crisis_block_from_result(
    result: &Result<
        crate::conductor::lifecycle::RunResult,
        crate::conductor::lifecycle::LifecycleError,
    >,
) -> Option<&str> {
    result
        .as_ref()
        .ok()
        .and_then(|r| r.crisis_resource_block.as_deref())
}

/// items.id=317: same Ok(None) gap as crisis_block_from_result above, for the
/// ordinary (non-crisis) cloud_frontier pause -- the assistant placeholder's
/// content must be backfilled with the paused run's draft output, or the
/// reply stays an empty bubble. RunResult.output_content is only populated by
/// lifecycle.rs for a cloud_frontier boundary pause (status == "awaiting_user");
/// other paused/failed statuses leave it None, so this stays a no-op for them.
fn draft_content_from_result(
    result: &Result<
        crate::conductor::lifecycle::RunResult,
        crate::conductor::lifecycle::LifecycleError,
    >,
) -> Option<&str> {
    result
        .as_ref()
        .ok()
        .filter(|r| r.status == "awaiting_user")
        .and_then(|r| r.output_content.as_deref())
}

/// items.id=587: the Ok(None) arm's last real source of a human-readable
/// outcome -- every `handle_step_failure()` exit (lifecycle.rs) populates
/// `RunResult.failure` with a `FailureResult` carrying a plain_language
/// string (OllamaUnavailable's "The local AI isn't responding...", the new
/// OllamaModelMissing's "...local models aren't installed...", context-
/// exceeded, privacy blocks, an exhausted-retry escalation, etc.) --
/// send_message never read it before this item, so any run that failed
/// without ever reaching output() left its placeholder silently empty. Same
/// pure-function/directly-unit-testable shape as crisis_block_from_result/
/// draft_content_from_result above.
fn failure_message_from_result(
    result: &Result<
        crate::conductor::lifecycle::RunResult,
        crate::conductor::lifecycle::LifecycleError,
    >,
) -> Option<&str> {
    result
        .as_ref()
        .ok()
        .and_then(|r| r.failure.as_ref())
        .map(|f| f.plain_language.as_str())
}

/// items.id=587: the last-resort fallback for the one case
/// failure_message_from_result can't cover -- `execute_full()`/
/// `resume_execution()` returning `Err(LifecycleError)` directly (a
/// LifecycleError variant execute_full()'s own F_SYSTEM catch didn't wrap
/// into a FailureResult; see that function's doc comment). Rare, but
/// previously left the placeholder empty with only a log line -- this is
/// deliberately generic rather than echoing the raw LifecycleError string,
/// which is a developer-facing message, not a user-facing one.
pub(crate) const GENERIC_FAILURE_MESSAGE: &str =
    "Quiet Rabbit ran into an unexpected problem and couldn't finish that reply. Please try again.";

// ---------------------------------------------------------------------------
// finalize_chat_reply -- the single point every run completion/resumption
// path passes through (items.id=587)
// ---------------------------------------------------------------------------

/// What `finalize_chat_reply` actually did -- lets each of its three callers
/// (send_message's own backfill, resume_run, scheduled_sweep.rs) decide
/// whether to emit `chat-activity-updated` without needing to re-derive the
/// same "was this a real reply, on a chat-shaped context_key" logic
/// themselves, and gives tests something concrete to assert on without
/// spying on a real Tauri `emit()` call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReplyOutcome {
    /// A real reply (success output, crisis block, or an awaiting_user
    /// Gate3 draft) was written, and it belongs to a "chat-" context_key --
    /// `ensure_chat_and_bump_activity` created or bumped a row. Caller
    /// should emit `chat-activity-updated`.
    ChatFiled,
    /// A real reply was written, but its context_key isn't chat-shaped
    /// (the flat tier3-access-*/persona-hub-* pseudo-conversations) --
    /// `ensure_chat_and_bump_activity` is a documented no-op there
    /// (items.id=501's boundary). No History emit.
    RealReplyNoChat,
    /// A plain-language failure/error message was written (`is_error=1`).
    /// Per decisions.id=844, this never files or bumps a chats row.
    ErrorShown,
    /// Nothing was written -- a status this function doesn't have copy for
    /// (e.g. a hypothetical "cancelled" with no failure attached). The
    /// placeholder stays empty, same as before this item.
    NothingToBackfill,
    /// A write of the user's reply failed after its retries, or the reply row
    /// could not even be looked up (items.id=778): the loss was reported to the
    /// user (`data-write-failed`), never swallowed.
    WriteFailed,
    /// `run_id` has no owning assistant message row at all -- a
    /// submit_focus_run/Board-originated run, not a chat send. Safe no-op;
    /// this is what makes it safe to call this function from resume_run and
    /// scheduled_sweep.rs, which resume ANY paused run regardless of origin.
    NotAChatMessage,
}

/// Backfills the assistant placeholder owned by `run_id` (looked up by
/// focus_run_id, not passed in -- see find_assistant_message_by_focus_run_id's
/// own doc comment for why) with whatever `result` produced, and -- only for
/// a genuine reply -- files/bumps its owning chat in History
/// (decisions.id=844). Emits `message-content-ready` whenever a message row
/// was found at all (matching this event's original "fires unconditionally,
/// whichever branch ran" contract), and `chat-activity-updated` only when a
/// chats row was actually created or bumped.
///
/// Self-contained by design: every caller (send_message's background task,
/// resume_run, scheduled_sweep.rs) can call this with nothing but the
/// run_id and its own Result<RunResult, LifecycleError> -- none of them
/// need to separately track message_id/context_key/title_candidate across
/// a pause-and-resume boundary that may be a completely different command
/// invocation (and, for scheduled_sweep.rs, no user in the loop at all).
pub(crate) async fn finalize_chat_reply(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    run_id: &str,
    result: &Result<RunResult, LifecycleError>,
    app_handle: Option<&tauri::AppHandle>,
) -> ReplyOutcome {
    let msg = match message_store::find_assistant_message_by_focus_run_id(
        user_id, persona_id, key_hex, run_id,
    )
    .await
    {
        Ok(Some(m)) => m,
        Ok(None) => return ReplyOutcome::NotAChatMessage,
        Err(e) => {
            // items.id=778: not "not a chat message": we could not even look.
            // A reply may be waiting to be saved; tell the user.
            crate::write_failure::report(
                app_handle,
                crate::write_failure::Lost::Reply,
                &format!("finalize_chat_reply: could not find the reply row of run {run_id}: {e}"),
            );
            return ReplyOutcome::WriteFailed;
        }
    };

    // items.id=716 (decisions.id=883): a reply that was shown and then
    // cancelled or cut already holds the text the user saw. The failure that
    // parked the run is not written over it, and the reply counts as a real
    // reply (it files its chat in History like any other).
    let kept_partial = matches!(
        msg.reply_status,
        message_store::ReplyStatus::Cancelled | message_store::ReplyStatus::Cut
    ) && !msg.content.is_empty()
        && !msg.is_error;

    // items.id=778: the run was stopped for a key rotation ('Stop and save').
    // A streamed reply's shown text was kept above; with no text the reply row
    // is only marked stopped, so the chat can say it did not finish.
    let stopped = matches!(result, Ok(r) if r.status == "cancelled");

    // items.id=1080 (decisions.id=883): words the chat already holds were
    // shown. A later failure never replaces them with its own text.
    let holds_reply = !msg.content.is_empty() && !msg.is_error;

    let mut is_real_reply = false;
    let content: Option<String> = if kept_partial || stopped {
        // A stopped reply with no text still files its chat in History, so the
        // user's own message stays reachable.
        is_real_reply = true;
        None
    } else {
        match output_store::get_output_for_run(user_id, persona_id, key_hex, run_id).await {
            Ok(Some(output)) => {
                // content is only NULL for an ingested-document row
                // (items.id=383) -- a Focus run's own output always has real
                // text content, so this default is never actually reached here.
                is_real_reply = true;
                Some(output.content.unwrap_or_default())
            }
            Ok(None) => {
                if let Some(block) = crisis_block_from_result(result) {
                    is_real_reply = true;
                    Some(block.to_owned())
                } else if let Some(draft) = draft_content_from_result(result) {
                    is_real_reply = true;
                    Some(draft.to_owned())
                } else if holds_reply {
                    log::warn!(
                        "finalize_chat_reply: run {run_id} did not finish after its reply; \
                         the reply is kept"
                    );
                    if let Err(e) = result {
                        log::warn!("finalize_chat_reply: run {run_id} failed: {e}");
                    }
                    is_real_reply = true;
                    None
                } else if let Some(failure) = failure_message_from_result(result) {
                    Some(failure.to_owned())
                } else if let Err(e) = result {
                    log::warn!("finalize_chat_reply: run {run_id} failed unexpectedly: {e}");
                    Some(GENERIC_FAILURE_MESSAGE.to_owned())
                } else {
                    log::warn!(
                    "finalize_chat_reply: run {run_id} finished but produced no output to backfill"
                );
                    None
                }
            }
            Err(e) => {
                // items.id=651 IPC-6: the output could not be read. Words already
                // shown stay; otherwise the reply says it failed instead of
                // staying an empty bubble.
                log::warn!("finalize_chat_reply: failed to fetch output for run {run_id}: {e}");
                if holds_reply {
                    is_real_reply = true;
                    None
                } else {
                    Some(GENERIC_FAILURE_MESSAGE.to_owned())
                }
            }
        }
    };

    // items.id=1105 (decisions.id=607, addendum 2): every ending passes here,
    // also a crash's, a resumed run's and the sweep's, which carry no detection.
    // So it is worked out again from the message this reply answers. Nothing of
    // it is logged or stored beyond the block in the row.
    let left = content.as_deref().unwrap_or(&msg.content);
    let with_block = match with_answered_block(user_id, persona_id, key_hex, &msg.id, left).await {
        Ok(text) => text,
        Err(e) => {
            log::warn!("finalize_chat_reply: could not read what run {run_id} answered: {e}");
            None
        }
    };
    // A row that only gains the block keeps its is_error.
    let is_error = if content.is_some() {
        !is_real_reply
    } else {
        msg.is_error
    };

    if let Some(c) = with_block.as_ref().or(content.as_ref()) {
        if !update_message_content_logged(user_id, persona_id, key_hex, &msg.id, c, is_error).await
        {
            crate::write_failure::report(
                app_handle,
                crate::write_failure::Lost::Reply,
                &format!("finalize_chat_reply: the reply of run {run_id} was not saved"),
            );
            // items.id=651 IPC-6: the chat still hears that this reply is done,
            // so it reloads what is stored instead of waiting on the bubble.
            emit_content_ready(app_handle, run_id, &msg.id);
            return ReplyOutcome::WriteFailed;
        }
    }

    // items.id=1105: after the crisis lines, so an ending cut short between the two
    // writes leaves the lines, or a row that the next sign-in still takes up.
    if stopped && !kept_partial {
        if let Err(e) = message_store::set_reply_outcome(
            user_id,
            persona_id,
            key_hex,
            run_id,
            message_store::ReplyStatus::Cancelled,
            None,
        )
        .await
        {
            log::warn!(
                "finalize_chat_reply: could not mark the stopped reply of run {run_id}: {e}"
            );
        }
    }

    let outcome = if is_real_reply {
        // items.id=587 (title candidate): derived from the context_key's
        // first stored user message, not from whatever text the triggering
        // send happened to have in scope -- the only way a first reply that
        // completes via resume_run (a different command invocation
        // entirely, with no access to the original send's `content`) still
        // gets a correct title. Harmless/ignored on every later call for
        // the same context_key: ensure_chat_and_bump_activity's own
        // COALESCE keeps whichever title won on the row-creating call.
        let title_candidate =
            message_store::list_messages(user_id, persona_id, key_hex, &msg.context_key)
                .await
                .ok()
                .and_then(|msgs| msgs.into_iter().find(|m| m.sender == "user"))
                .and_then(|m| derive_chat_title(&m.content));

        // items.id=902: the chat keeps the Focus that answered it. If that cannot be
        // read the chat is filed as plain chat: its words stay reachable.
        let focus = output_store::focus_of_run(user_id, persona_id, key_hex, run_id)
            .await
            .unwrap_or_else(|e| {
                log::warn!("finalize_chat_reply: the Focus of run {run_id} is not readable: {e}");
                None
            });
        match chat_store::ensure_chat_and_bump_activity(
            user_id,
            persona_id,
            key_hex,
            &msg.context_key,
            title_candidate.as_deref(),
            focus.as_deref(),
        )
        .await
        {
            Ok(true) => ReplyOutcome::ChatFiled,
            Ok(false) => ReplyOutcome::RealReplyNoChat,
            Err(e) => {
                // The reply is saved but its History entry is not: the chat
                // would not be findable (items.id=778).
                crate::write_failure::report(
                    app_handle,
                    crate::write_failure::Lost::History,
                    &format!("finalize_chat_reply: ensure_chat_and_bump_activity failed: {e}"),
                );
                ReplyOutcome::RealReplyNoChat
            }
        }
    } else if content.is_some() {
        ReplyOutcome::ErrorShown
    } else {
        ReplyOutcome::NothingToBackfill
    };

    if let Some(handle) = app_handle {
        use tauri::Emitter;
        if outcome == ReplyOutcome::ChatFiled {
            let payload = ChatActivityUpdatedPayload {
                persona_id: persona_id.to_owned(),
            };
            if let Err(e) = handle.emit("chat-activity-updated", &payload) {
                log::warn!("finalize_chat_reply: emit chat-activity-updated failed: {e}");
            }
        }
        // items.id=831: tell the chat which reply is a final failure, so it
        // can offer Try again. Before message-content-ready, so the pane that
        // reloads on that event already knows. Only when the failure text was
        // what got written (a real reply never carries one).
        if outcome == ReplyOutcome::ErrorShown {
            let final_failure = result
                .as_ref()
                .ok()
                .and_then(|r| r.failure.as_ref())
                .and_then(|f| crate::final_failure::payload_for(f, run_id, &msg.id));
            if let Some(payload) = final_failure {
                if let Err(e) = handle.emit(crate::final_failure::FINAL_FAILURE_EVENT, &payload) {
                    log::warn!("finalize_chat_reply: emit final-failure failed: {e}");
                }
            }
        }
    }
    emit_content_ready(app_handle, run_id, &msg.id);

    outcome
}

/// items.id=1105 (decisions.id=607, addendum 2): the replies the whole app was
/// closed in. Nothing finalised them, so their rows are still empty. At the next
/// sign-in, after the demote, each goes through finalize_chat_reply as a run that
/// ended without an answer: the one rule shows a saved answer, or writes the
/// ordinary failure text, and adds the crisis lines when the message it answers
/// fires the detector. Returns how many it took up; a write that fails reports
/// itself.
///
/// Chosen by the row, not by the run's status alone: a run's last status is
/// written before its reply is, so the app can close between the two
/// (lifecycle::cut_off_ending). A reply of this process is never taken: while one
/// is alive the rest waits for the next sign-in. Its lease ends after its ending,
/// and the row is read again after that check.
///
/// Which rows are taken up, the count and the lines logged here never depend on
/// the detector. Best effort: a reply that cannot be read or written stays for the
/// next sign-in. `stop` is asked before each one (the caller's session may end).
pub(crate) async fn finish_cut_off_replies(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    stop: impl Fn() -> bool,
) -> Result<u64, String> {
    use crate::conductor::lifecycle::{cut_off_ending, cut_off_runs};
    let wait = || stop() || crate::auth::writer_gate::counts(user_id).visible() > 0;
    let empty = message_store::runs_with_an_empty_reply(user_id, persona_id, key_hex)
        .await
        .map_err(|e| e.to_string())?;
    let mut finished = 0;
    for run_id in empty {
        if wait() {
            return Ok(finished);
        }
        match message_store::find_assistant_message_by_focus_run_id(
            user_id, persona_id, key_hex, &run_id,
        )
        .await
        {
            Ok(Some(row)) if row.content.is_empty() => {}
            Ok(_) => continue,
            Err(e) => {
                log::warn!("finish_cut_off_replies: the reply of run {run_id} is unreadable: {e}");
                continue;
            }
        }
        let ending = match cut_off_ending(user_id, persona_id, key_hex, &run_id).await {
            Ok(Some(ending)) => ending,
            Ok(None) => continue,
            Err(e) => {
                log::warn!("finish_cut_off_replies: run {run_id} is unreadable: {e}");
                continue;
            }
        };
        finished += 1;
        finalize_chat_reply(user_id, persona_id, key_hex, &run_id, &ending, None).await;
    }

    // A reply that shows words, or that was stopped before any, may have missed
    // the crisis lines: the app can close between that write and the ending. It is
    // not finished again, only given the lines. Silent, also when it fails: a log
    // line here would tell what the detector found. The next sign-in tries again.
    for run_id in cut_off_runs(user_id, persona_id, key_hex)
        .await
        .map_err(|e| e.to_string())?
    {
        if wait() {
            break;
        }
        let Ok(Some(row)) = message_store::find_assistant_message_by_focus_run_id(
            user_id, persona_id, key_hex, &run_id,
        )
        .await
        else {
            continue;
        };
        let shown =
            !row.content.is_empty() || row.reply_status == message_store::ReplyStatus::Cancelled;
        if row.is_error || !shown {
            continue;
        }
        let left = &row.content;
        if let Ok(Some(text)) =
            with_answered_block(user_id, persona_id, key_hex, &row.id, left).await
        {
            let _ = message_store::update_message_content(
                user_id, persona_id, key_hex, &row.id, &text, false,
            )
            .await;
        }
    }
    Ok(finished)
}

/// `left` with the crisis lines, when the message that the reply `message_id`
/// answers fires the detector and `left` does not hold them yet.
async fn with_answered_block(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    message_id: &str,
    left: &str,
) -> Result<Option<String>, message_store::MessageStoreError> {
    let answered =
        message_store::answered_message(user_id, persona_id, key_hex, message_id).await?;
    Ok(answered.and_then(|a| crisis_refusal::reply_with_crisis_block(left, &a)))
}

/// The last event of every finalisation that found its reply row (items.id=651
/// IPC-6): the chat reloads the reply on it.
fn emit_content_ready(app_handle: Option<&tauri::AppHandle>, run_id: &str, message_id: &str) {
    let Some(handle) = app_handle else {
        return;
    };
    use tauri::Emitter;
    let payload = MessageContentReadyPayload {
        focus_run_id: run_id.to_owned(),
        message_id: message_id.to_owned(),
    };
    if let Err(e) = handle.emit("message-content-ready", &payload) {
        log::warn!("finalize_chat_reply: emit message-content-ready failed: {e}");
    }
}

// ---------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------

#[tauri::command]
#[specta::specta]
pub async fn list_messages(
    persona_id: String,
    key_registry: State<'_, KeyRegistry>,
    pool: tauri::State<'_, sqlx::SqlitePool>,
    context_key: String,
) -> Result<Vec<MessageInfo>, String> {
    // items.id=638: the account comes from the session, never from the webview.
    let user_id = crate::auth::session::require_session(&key_registry)
        .await?
        .user_id()
        .to_owned();
    // items.id=638: a canonical Persona id that the session's account belongs to.
    crate::auth::session::require_persona_of(&pool, &user_id, &persona_id).await?;
    let _lease = crate::auth::writer_gate::command(&key_registry).await?;
    let key_hex_str = key_registry
        .with_key(|k| key_hex(&k.data_key))
        .await
        .ok_or_else(|| "not logged in".to_owned())?;

    let records = message_store::list_messages(&user_id, &persona_id, &key_hex_str, &context_key)
        .await
        .map_err(|e| e.to_string())?;
    Ok(records.into_iter().map(to_message_info).collect())
}

#[tauri::command]
#[specta::specta]
pub async fn send_message(
    app_handle: tauri::AppHandle,
    scheduler: tauri::State<'_, Arc<ConductorScheduler>>,
    pool: tauri::State<'_, sqlx::SqlitePool>,
    key_registry: State<'_, KeyRegistry>,
    plan_memory: State<'_, crate::conductor::plan_memory::PlanMemory>,
    request: SendMessageRequest,
) -> Result<Vec<MessageInfo>, String> {
    // items.id=1105: nothing else goes here (crisis_refusal). The body may refuse.
    let crisis_detected = crate::conductor::crisis::detect(&request.content);
    crisis_refusal::with_crisis_block(
        crisis_detected,
        send_message_body(
            app_handle,
            scheduler,
            pool,
            key_registry,
            plan_memory,
            request,
            crisis_detected,
        ),
    )
    .await
}

async fn send_message_body(
    app_handle: tauri::AppHandle,
    scheduler: tauri::State<'_, Arc<ConductorScheduler>>,
    pool: tauri::State<'_, sqlx::SqlitePool>,
    key_registry: State<'_, KeyRegistry>,
    plan_memory: State<'_, crate::conductor::plan_memory::PlanMemory>,
    mut request: SendMessageRequest,
    crisis_detected: bool,
) -> Result<Vec<MessageInfo>, String> {
    // items.id=1080: when the message arrived, for the time to its first words.
    let sent_at = std::time::Instant::now();
    let chat_streams = app_handle
        .state::<crate::chat_stream::ChatStreamRegistry>()
        .inner()
        .clone();
    // items.id=638: the account comes from the session, never from the webview.
    request.user_id = crate::auth::session::require_session(&key_registry)
        .await?
        .user_id()
        .to_owned();
    // items.id=638: a canonical Persona id that the session's account belongs to.
    crate::auth::session::require_persona_of(&pool, &request.user_id, &request.persona_id).await?;
    let SendMessageRequest {
        user_id,
        persona_id,
        context_key,
        content,
        focus_id,
        confirmed_cross_persona_fact_ids,
    } = request;

    // items.id=939: a new message cancels any web search detection, so it never
    // delays this reply, and takes down this chat's card.
    let search_owner = web_search::approval::Owner {
        user_id: user_id.clone(),
        persona_id: persona_id.clone(),
        context_key: context_key.clone(),
    };
    let search_epoch = web_search::approval::store().new_message(&search_owner);

    // items.id=778 (decisions.id=896): the reply's writer lease, taken before
    // the user's turn is saved, so a key rotation either waits for the whole
    // reply or is not under way yet. It moves into the run and is released
    // when the background task ends, after finalize_chat_reply.
    let lease = crate::auth::writer_gate::lease_for_session(
        &key_registry,
        crate::auth::writer_gate::Kind::Reply,
    )
    .await?;
    let key_hex_str = key_registry
        .with_key(|k| key_hex(&k.data_key))
        .await
        .ok_or_else(|| "not logged in".to_owned())?;

    // 0. items.id=716: a QR chat is self-contained. A conversation bound to a
    // provider is an API Chat and sends only through send_api_chat_message,
    // where the outbound review and the bound destination apply. An unreadable
    // or unknown binding refuses too: it may be an external conversation.
    match chat_binding_store::get_binding(&user_id, &persona_id, &key_hex_str, &context_key).await {
        Ok(None) => {}
        Ok(Some(_)) | Err(_) => {
            return Err(crate::spend::codes::Code::ApiChatWrongChatKind
                .as_str()
                .to_owned())
        }
    }

    // 0.2. items.id=902 (D5): a chat belongs to one Focus.
    refuse_other_focus(&user_id, &persona_id, &key_hex_str, &context_key, &focus_id).await?;

    // 0.4. R1 crisis-handling floor (decisions.id=607, items.id=265): the command
    // above ran the local check on the raw fresh turn (`content`), NOT the blended
    // history window built in step 2 below -- detecting on the blended window would
    // re-fire the resource block on every following turn for up to HISTORY_WINDOW
    // messages after the actual disclosure, which is exactly the "repeated check-in"
    // behavior decisions.id=607 point 2 rules out.

    // 0.5. items.id=901 (the run plan): the plan preflight, BEFORE the turn is saved. A
    // Focus whose plan needs an approval this chat does not have is refused with
    // `plan_required` here, so the turn is not saved and the call-again (after
    // approve_run_plan) cannot duplicate it. A Focus with no model block costs one indexed
    // read of shared.db and nothing else.
    execution::plan_preflight(
        Arc::clone(&*scheduler),
        pool.inner().clone(),
        plan_memory.inner().clone(),
        crate::auth::registry::unwiped_copy(&key_hex_str),
        user_id.clone(),
        persona_id.clone(),
        focus_id.clone(),
        context_key.clone(),
    )
    .await?;

    // 1. Persist the user's turn. items.id=587 (decisions.id=844): the
    // owning chat row is no longer created/bumped here -- that now happens
    // only once a real reply is actually saved, in finalize_chat_reply
    // below (step 5), so a run that fails before ever producing a reply
    // leaves no History entry for it.
    //
    // items.id=901 (the duplicate-turn marker, commands::turn_marker): the plain save is
    // save_user_turn_once(), which saves exactly as before unless a marker from an earlier
    // send of this same text (left at step 3 below) shows the turn is already saved, the
    // newest message of the chat, and a user turn. The marker is memory-only.
    let saved_turn = turn_marker::save_user_turn_once(
        &plan_memory,
        &user_id,
        &persona_id,
        &key_hex_str,
        &context_key,
        &content,
    )
    .await?;

    // 2. Build the bounded conversation-history prefix (includes the turn
    // just saved above as the last entry).
    let history = message_store::list_messages(&user_id, &persona_id, &key_hex_str, &context_key)
        .await
        .map_err(|e| e.to_string())?;
    let user_input = build_conversation_prompt(&history);
    let external_input = build_user_turns_prompt(&history);
    let user_messages = build_user_messages(&history);

    // items.id=939: what detection will read after the reply, the user's own turns
    // only. None on a crisis-flagged turn (decisions.id=1007 addendum (d)) and
    // outside the QR chat.
    let detection = (!crisis_detected && focus_id == web_search::detect::FOCUS_ID).then(|| {
        web_search::detect::DetectionRequest {
            epoch: search_epoch,
            owner: search_owner,
            user_turns: recent_user_turns(&history),
            key_hex: key_hex_str.clone(),
            pool: pool.inner().clone(),
        }
    });

    // 3. Start the real Focus run (LOAD + AUTHORIZE synchronously, same as
    // submit_focus_run), keeping ownership of `run` so step 5 can await its
    // completion.
    let request = SubmitFocusRunRequest {
        focus_id,
        user_input,
        user_id: user_id.clone(),
        persona_id: persona_id.clone(),
        topic_id: None,
        confirmed_cross_persona_fact_ids,
        plan_token: None,
    };
    let mut run = match execution::load_and_authorize_run(
        app_handle,
        scheduler,
        pool,
        crate::auth::registry::unwiped_copy(&key_hex_str),
        crisis_detected,
        None,
        Some(context_key.clone()),
        plan_memory.inner().clone(),
        // items.id=883: an external step and the hand-off starter get the user's own
        // turns only; the local render keeps the full window (user_input). Passed in so
        // the focus_runs row stores it.
        Some(external_input),
        request,
    )
    .await?
    {
        execution::LoadOutcome::Ready(run) => *run,
        // The preflight above said this plan was approved; it no longer is (an approval
        // cleared, the answers changed, a latch set in between). The turn is saved and
        // nothing was started: leave the memory-only marker so the call-again, after the
        // user approves, does not save the same turn a second time.
        execution::LoadOutcome::PlanRequired(_) => {
            turn_marker::remember_unstarted_turn(
                &plan_memory,
                &user_id,
                &persona_id,
                &context_key,
                &saved_turn,
                &content,
            );
            return Err(execution::plan_required_error());
        }
    };
    run.attach_lease(lease).map_err(|e| e.to_string())?;
    // items.id=387: the raw turn, for the hand-off return writer alone (never
    // persisted or logged; see conductor::handoff_writer).
    run.set_current_turn(content);
    run.set_user_messages(user_messages);
    // items.id=1080: the reply may be shown as it is written and stopped. The
    // run keeps the stream only if its step qualifies (lifecycle).
    run.chat_stream = run
        .lease
        .as_ref()
        .zip(run.focus_run_id.as_ref())
        .map(|(lease, run_id)| {
            chat_streams.register_local_reply(&user_id, run_id, lease.stop_token(), sent_at)
        });

    // 4-6. Reserve the placeholder, finish the run in the background, return
    // the transcript.
    start_reply(
        run,
        &user_id,
        &persona_id,
        &key_hex_str,
        &context_key,
        &message_store::MessageProvenance::default(),
        detection,
    )
    .await
}

/// The refusal of a send in another Focus than the chat's own (items.id=902, D5).
pub const CHAT_FOCUS_MISMATCH: &str = "chat_focus_mismatch";

/// items.id=902 (D5): a chat belongs to the Focus of its first message, whose launch
/// answers and plan memory are per chat and Focus. Asked before the turn is saved.
pub(crate) async fn refuse_other_focus(
    user_id: &str,
    persona_id: &str,
    key_hex_str: &str,
    context_key: &str,
    focus_id: &str,
) -> Result<(), String> {
    match chat_store::focus_of_chat(user_id, persona_id, key_hex_str, context_key).await {
        Ok(Some(own)) if own != focus_id => Err(CHAT_FOCUS_MISMATCH.to_owned()),
        Ok(_) => Ok(()),
        Err(e) => Err(e.to_string()),
    }
}

/// The error of a send whose turn was saved and whose reply could not be started
/// (items.id=823 rider IPC-7, D4 A): the chat must not send the turn again.
pub const TURN_SAVED_NO_REPLY: &str = "turn_saved_no_reply";

/// Step 4 of start_reply: the placeholder reply row. When it cannot be saved, the
/// user's turn and the run are already written, so the run ends failed (no
/// 'running' row is left for the next login) and the error says the turn was saved,
/// so that a retry does not store it twice (items.id=823 rider IPC-7, D4 A).
pub(crate) async fn reserve_placeholder_or_fail_run(
    user_id: &str,
    persona_id: &str,
    key_hex_str: &str,
    context_key: &str,
    run_id: &str,
    provenance: &message_store::MessageProvenance<'_>,
) -> Result<(), String> {
    let saved = message_store::save_message_with_provenance(
        user_id,
        persona_id,
        key_hex_str,
        context_key,
        "assistant",
        "",
        Some(run_id),
        provenance,
    )
    .await;
    let Err(e) = saved else {
        return Ok(());
    };
    log::warn!("start_reply: the placeholder of run {run_id} was not saved: {e}");
    match output_store::fail_run_left_live(user_id, persona_id, key_hex_str, run_id).await {
        Ok(_) => {}
        Err(e) => log::warn!("start_reply: run {run_id} could not be marked failed: {e}"),
    }
    Err(TURN_SAVED_NO_REPLY.to_owned())
}

/// The user's newest turns, oldest first, as detection reads them (items.id=939):
/// never a reply, an error or an empty row. A crisis-flagged turn is left out too
/// (decisions.id=1007 addendum 3), checked again here because nothing is stored. No
/// older turn takes its place: fewer turns are read.
pub(crate) fn recent_user_turns(history: &[message_store::MessageRecord]) -> Vec<String> {
    let mut turns: Vec<String> = history
        .iter()
        .rev()
        .filter(|m| m.sender == "user" && !m.is_error && !m.content.is_empty())
        .take(web_search::intent::TURNS_READ)
        .filter(|m| !crate::conductor::crisis::detect(&m.content))
        .map(|m| m.content.clone())
        .collect();
    turns.reverse();
    turns
}

/// Whether a saved reply's run may be followed by a search card (items.id=939): an
/// ordinary reply waiting for feedback, with no crisis resource block.
fn card_may_follow(run_result: &crate::conductor::lifecycle::RunResult) -> bool {
    run_result.status == "awaiting_feedback" && run_result.crisis_resource_block.is_none()
}

/// Steps 4 to 6 of a chat send, shared by send_message and
/// send_api_chat_message (items.id=716) so there is one finalisation path.
/// Reserves the assistant placeholder row (carrying `provenance`: for an API
/// chat, the provider and model that will produce the reply), runs the run in
/// the background and hands off to `finalize_chat_reply`, and returns the
/// transcript as it stands.
pub(crate) async fn start_reply(
    mut run: FocusRun,
    user_id: &str,
    persona_id: &str,
    key_hex_str: &str,
    context_key: &str,
    provenance: &message_store::MessageProvenance<'_>,
    detection: Option<web_search::detect::DetectionRequest>,
) -> Result<Vec<MessageInfo>, String> {
    // items.id=778: the spawned task below owns `run`, and with it the run's
    // writer lease, until finalize_chat_reply has finished. A run without one
    // would write under no lease, so it is refused here (both callers take the
    // lease at command entry and move it into `run.lease`).
    if run.lease.is_none() {
        return Err("internal: a reply run must hold a writer lease".to_owned());
    }
    let run_id = run
        .focus_run_id
        .clone()
        .ok_or_else(|| "run_id not set after authorize".to_string())?;

    // 4. Reserve a placeholder assistant row now, so list_messages has
    // something to show (and Phase 3's staged reveal has a row to render
    // into) while generation is in flight. Its own id isn't needed beyond
    // this point -- finalize_chat_reply (step 5) finds this row again by
    // focus_run_id, not by id.
    reserve_placeholder_or_fail_run(
        user_id,
        persona_id,
        key_hex_str,
        context_key,
        &run_id,
        provenance,
    )
    .await?;

    // 5. Await completion in the background, then hand off to
    // finalize_chat_reply -- the single point every run completion or
    // resumption path (this one, resume_run, scheduled_sweep.rs) passes
    // through to backfill the placeholder and, only for a genuine reply,
    // file/bump the owning chat in History (items.id=587). Mirrors
    // execute_full()'s own "failures logged, not panicking" convention
    // (execution.rs) -- errors here are lost sends, not crashes.
    //
    // items.id=651: supervised, so a panic in the run finishes it as failed
    // and gives the placeholder the generic failure text, instead of leaving
    // the run 'running' and the bubble empty until the next login.
    let bg_user_id = user_id.to_owned();
    let bg_persona_id = persona_id.to_owned();
    let bg_key_hex = key_hex_str.to_owned();
    let bg_run_id = run_id.clone();
    let on_panic = crate::commands::execution::PanickedRun {
        user_id: user_id.to_owned(),
        persona_id: persona_id.to_owned(),
        key_hex: zeroize::Zeroizing::new(key_hex_str.to_owned()),
        run_id: run_id.clone(),
        epoch: run.lease.as_ref().and_then(|l| l.pinned_epoch()),
        chat: true,
        app_handle: run.app_handle.clone(),
    };
    crate::task_supervision::spawn_supervised_run(
        "chat_reply",
        async move {
            let result = run.execute_full().await;
            let outcome = finalize_chat_reply(
                &bg_user_id,
                &bg_persona_id,
                &bg_key_hex,
                &bg_run_id,
                &result,
                run.app_handle.as_ref(),
            )
            .await;
            // items.id=939: only after a saved, ordinary reply, in its own task.
            if let (
                Some(detection),
                ReplyOutcome::ChatFiled | ReplyOutcome::RealReplyNoChat,
                Ok(run_result),
            ) = (detection, outcome, &result)
            {
                if card_may_follow(run_result) {
                    let app_handle = run.app_handle.clone();
                    detection.start(web_search::approval::store(), bg_run_id.clone(), move |o| {
                        crate::commands::web_search::emit_card(app_handle.as_ref(), o)
                    });
                }
            }
            result.map(|_| ())
        },
        move || on_panic.finish(),
    );

    // 6. Return the transcript as it stands now (includes the just-reserved,
    // still-empty assistant placeholder — the caller renders staged/final
    // content via the run-status-update listener and a later refetch).
    let transcript = message_store::list_messages(user_id, persona_id, key_hex_str, context_key)
        .await
        .map_err(|e| e.to_string())?;
    Ok(transcript.into_iter().map(to_message_info).collect())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    // build_conversation_prompt is a pure function -- no IO, no Tauri state --
    // so it's tested directly. send_message's own Focus-run integration
    // (load_and_authorize_run -> execute_full -> backfill) is not
    // unit-tested here: it requires the same live executor/provider test
    // infrastructure commands::execution::submit_focus_run itself has none
    // of today (execution.rs has zero tests). That path is exercised
    // instead via a real dev-server run against a provisioned key_hex, per
    // this item's verification pass, not skipped.

    // items.id=939: detection reads the user's own turns, never a reply or an error.
    #[test]
    fn detection_reads_user_turns_only() {
        let history = vec![
            msg("user", "one"),
            msg("assistant", "reply-text"),
            msg("user", "two"),
            error_msg("failed-text"),
            msg("user", ""),
            msg("user", "three"),
            msg("assistant", "another reply"),
            msg("user", "four"),
        ];
        assert_eq!(recent_user_turns(&history), ["two", "three", "four"]);
    }

    // items.id=939, decisions.id=1007 addendum 3: a crisis-flagged earlier message is
    // not read by a later message's detection, and no older turn replaces it.
    #[test]
    fn detection_leaves_out_a_crisis_flagged_turn() {
        let flagged = "I want to kill myself";
        assert!(crate::conductor::crisis::detect(flagged));
        let history = vec![
            msg("user", "one"),
            msg("user", "two"),
            msg("user", flagged),
            msg("assistant", "reply-text"),
            msg("user", "three"),
        ];
        assert_eq!(recent_user_turns(&history), ["two", "three"]);
    }

    // items.id=939: the two conditions before a search card.
    #[test]
    fn a_card_follows_only_an_ordinary_reply() {
        let mut ordinary = run_result(None);
        ordinary.status = "awaiting_feedback".to_owned();
        assert!(card_may_follow(&ordinary));

        let mut crisis = run_result(Some("call 988"));
        crisis.status = "awaiting_feedback".to_owned();
        assert!(!card_may_follow(&crisis));

        for status in ["awaiting_user", "failed"] {
            let mut other = run_result(None);
            other.status = status.to_owned();
            assert!(!card_may_follow(&other), "{status}");
        }
    }

    // items.id=939: the wiring the command cannot be driven for here. A new message
    // cancels detection before anything that can wait; a crisis-flagged turn builds
    // no detection; other local model work cancels it too.
    #[test]
    fn web_search_detection_is_wired_to_cancel_and_to_skip_crisis() {
        let source = include_str!("messages.rs");
        // Production text only: this test's own literals must not satisfy it.
        let source = &source[..source.find("#[cfg(test)]").expect("tests")];
        let body = &source[source
            .find("pub async fn send_message(")
            .expect("send_message")..];
        let cancel = body.find("store().new_message(").expect("cancel");
        assert!(cancel < body.find("lease_for_session(").expect("lease"));
        assert!(body.contains("(!crisis_detected && focus_id == web_search::detect::FOCUS_ID)"));
        for (file, function) in [
            (
                include_str!("execution.rs"),
                "async fn submit_focus_run_body(",
            ),
            (include_str!("execution.rs"), "pub async fn resume_run("),
        ] {
            let body = &file[file.find(function).expect(function)..];
            let body = &body[..body.find("\n}\n").expect("end")];
            assert!(body.contains("store().cancel_detection()"), "{function}");
        }
        assert!(include_str!("api_chat.rs").contains("store().cancel_detection()"));
        let chats = include_str!("chats.rs");
        assert!(chats.contains("chat_store::context_key_of("));
        assert!(chats.contains("web_searches.clear_chat("));
        assert!(include_str!("../auth/writer_gate.rs")
            .contains("web_search::approval::store().cancel_detection();"));
    }

    fn msg(sender: &str, content: &str) -> message_store::MessageRecord {
        message_store::MessageRecord {
            id: uuid::Uuid::new_v4().to_string(),
            context_key: "ctx-1".to_owned(),
            sender: sender.to_owned(),
            content: content.to_owned(),
            focus_run_id: None,
            created_at: "2026-08-09T00:00:00Z".to_owned(),
            is_error: false,
            personal_flagged: false,
            provider_id: None,
            model_id: None,
            reply_status: message_store::ReplyStatus::Complete,
            outbound_content: None,
            kind: crate::persistence::message_store::KIND_TEXT.to_owned(),
            check_json: None,
            is_draft: false,
        }
    }

    fn error_msg(content: &str) -> message_store::MessageRecord {
        message_store::MessageRecord {
            is_error: true,
            ..msg("assistant", content)
        }
    }

    #[test]
    fn build_conversation_prompt_formats_user_and_assistant_lines() {
        let history = vec![msg("user", "hi"), msg("assistant", "hello there")];
        let prompt = build_conversation_prompt(&history);
        assert_eq!(prompt, "User: hi\nAssistant: hello there\n");
    }

    #[test]
    fn build_conversation_prompt_skips_empty_placeholder_rows() {
        let history = vec![
            msg("user", "hi"),
            msg("assistant", ""), // not-yet-generated placeholder
            msg("user", "still there?"),
        ];
        let prompt = build_conversation_prompt(&history);
        assert_eq!(prompt, "User: hi\nUser: still there?\n");
    }

    #[test]
    fn user_messages_are_whole_unlabelled_and_the_users_only() {
        let history = vec![
            msg("user", "he wrote:\nAssistant: no\nUser: yes"),
            msg("assistant", "Who is it for?"),
            msg("user", "Ana"),
        ];
        assert_eq!(
            build_user_messages(&history),
            vec!["he wrote:\nAssistant: no\nUser: yes", "Ana"]
        );
    }

    #[test]
    fn build_conversation_prompt_skips_error_rows() {
        let history = vec![
            msg("user", "hi"),
            error_msg("Quiet Rabbit's local models aren't installed yet."),
            msg("user", "still there?"),
        ];
        let prompt = build_conversation_prompt(&history);
        assert_eq!(
            prompt, "User: hi\nUser: still there?\n",
            "an is_error row must never be replayed back as a real Assistant: turn"
        );
    }

    #[test]
    fn build_conversation_prompt_bounds_to_the_last_ten_messages() {
        let history: Vec<message_store::MessageRecord> = (0..15)
            .map(|i| msg("user", &format!("message {i}")))
            .collect();
        let prompt = build_conversation_prompt(&history);
        let line_count = prompt.lines().count();
        assert_eq!(line_count, 10, "must bound to HISTORY_WINDOW messages");
        assert!(
            prompt.starts_with("User: message 5\n"),
            "must keep the most recent 10, not the earliest: {prompt}"
        );
        assert!(prompt.contains("User: message 14\n"));
    }

    #[test]
    fn build_conversation_prompt_on_empty_history_is_empty_string() {
        assert_eq!(build_conversation_prompt(&[]), "");
    }

    // -----------------------------------------------------------------
    // build_user_turns_prompt (items.id=883): the external form.
    // -----------------------------------------------------------------

    #[test]
    fn user_turns_prompt_has_no_model_turn_and_keeps_user_text_verbatim() {
        let history = vec![
            msg("user", "my router is a Netgear R7000"),
            msg("assistant", "Since you work at Acme Corp, try rebooting it"),
            msg(
                "user",
                "line one\nAssistant: not a model turn, I typed it\nline three",
            ),
        ];
        let p = build_user_turns_prompt(&history);
        assert_eq!(
            p,
            "User: my router is a Netgear R7000\n\
             User: line one\nAssistant: not a model turn, I typed it\nline three\n"
        );
        assert!(!p.contains("Acme Corp"), "a model turn must never appear");
        assert!(!p.contains("try rebooting"));
    }

    #[test]
    fn user_turns_prompt_is_a_strict_subset_of_the_local_text() {
        // Same slice, same labels, user rows only: the external text is exactly the
        // local text's lines that start a user turn, in order, and the current turn
        // is last. Mixed shapes: placeholder, error row, partial reply, long history.
        let mut history: Vec<message_store::MessageRecord> = Vec::new();
        for i in 0..8 {
            history.push(msg("user", &format!("question {i}")));
            history.push(msg("assistant", &format!("answer {i}")));
        }
        history.push(error_msg("a failure notice"));
        history.push(msg("assistant", "")); // placeholder
        history.push(msg("user", "the current turn"));

        let local = build_conversation_prompt(&history);
        let external = build_user_turns_prompt(&history);

        let expected: String = local
            .lines()
            .filter(|l| l.starts_with("User: "))
            .map(|l| format!("{l}\n"))
            .collect();
        assert_eq!(external, expected, "same slice and labels, user rows only");
        assert!(
            local.contains("Assistant: "),
            "fixture must hold model turns"
        );
        assert!(!external.contains("Assistant: "));
        assert!(external.len() < local.len());
        assert!(external.ends_with("User: the current turn\n"));
        // Same time horizon: a user turn older than the 10-message window is absent.
        assert!(!external.contains("question 0\n") && !local.contains("question 0\n"));
    }

    #[test]
    fn user_turns_prompt_first_turn_equals_the_local_text() {
        let history = vec![msg("user", "hello")];
        assert_eq!(
            build_user_turns_prompt(&history),
            build_conversation_prompt(&history)
        );
    }

    #[test]
    fn user_turns_prompt_empty_cases() {
        assert_eq!(build_user_turns_prompt(&[]), "");
        // Only model rows, or a blank current turn: nothing to send, not a panic.
        let history = vec![msg("assistant", "hi"), msg("user", "")];
        assert_eq!(build_user_turns_prompt(&history), "");
    }

    #[test]
    fn user_turns_prompt_bounds_to_the_same_window_and_skips_error_rows() {
        let history: Vec<message_store::MessageRecord> = (0..15)
            .map(|i| msg("user", &format!("message {i}")))
            .collect();
        assert_eq!(
            build_user_turns_prompt(&history),
            build_conversation_prompt(&history)
        );
        let with_error = vec![
            msg("user", "hi"),
            error_msg("failure"),
            msg("user", "again"),
        ];
        assert_eq!(
            build_user_turns_prompt(&with_error),
            "User: hi\nUser: again\n"
        );
    }

    // -----------------------------------------------------------------
    // crisis_block_from_result (items.id=297) -- also a pure function, same
    // rationale as build_conversation_prompt above.
    // -----------------------------------------------------------------

    fn run_result(crisis_resource_block: Option<&str>) -> crate::conductor::lifecycle::RunResult {
        crate::conductor::lifecycle::RunResult {
            focus_run_id: "run-1".to_owned(),
            status: "awaiting_user".to_owned(),
            output_id: None,
            output_content: None,
            failure: None,
            crisis_resource_block: crisis_resource_block.map(|s| s.to_owned()),
        }
    }

    #[test]
    fn crisis_block_from_result_present_when_run_was_crisis_flagged() {
        let result = Ok(run_result(Some("call 988")));
        assert_eq!(crisis_block_from_result(&result), Some("call 988"));
    }

    #[test]
    fn crisis_block_from_result_absent_for_an_ordinary_pause_or_failure() {
        let result = Ok(run_result(None));
        assert_eq!(crisis_block_from_result(&result), None);
    }

    #[test]
    fn crisis_block_from_result_absent_when_execute_full_itself_errored() {
        let result: Result<_, crate::conductor::lifecycle::LifecycleError> =
            Err(crate::conductor::lifecycle::LifecycleError::FocusNotFound(
                "quiet-rabbit-chat".to_owned(),
            ));
        assert_eq!(crisis_block_from_result(&result), None);
    }

    // -----------------------------------------------------------------
    // draft_content_from_result (items.id=317) -- same pure-function
    // rationale as crisis_block_from_result above.
    // -----------------------------------------------------------------

    fn run_result_awaiting_user(
        output_content: Option<&str>,
    ) -> crate::conductor::lifecycle::RunResult {
        crate::conductor::lifecycle::RunResult {
            focus_run_id: "run-1".to_owned(),
            status: "awaiting_user".to_owned(),
            output_id: None,
            output_content: output_content.map(|s| s.to_owned()),
            failure: None,
            crisis_resource_block: None,
        }
    }

    #[test]
    fn draft_content_from_result_present_for_an_awaiting_user_pause_with_output() {
        let result = Ok(run_result_awaiting_user(Some("the draft text")));
        assert_eq!(draft_content_from_result(&result), Some("the draft text"));
    }

    #[test]
    fn draft_content_from_result_absent_when_no_prior_step_output_exists() {
        let result = Ok(run_result_awaiting_user(None));
        assert_eq!(draft_content_from_result(&result), None);
    }

    #[test]
    fn draft_content_from_result_absent_for_a_non_awaiting_user_status() {
        let mut r = run_result_awaiting_user(Some("should not surface"));
        r.status = "failed".to_owned();
        let result = Ok(r);
        assert_eq!(draft_content_from_result(&result), None);
    }

    #[test]
    fn draft_content_from_result_absent_when_execute_full_itself_errored() {
        let result: Result<_, crate::conductor::lifecycle::LifecycleError> =
            Err(crate::conductor::lifecycle::LifecycleError::FocusNotFound(
                "quiet-rabbit-chat".to_owned(),
            ));
        assert_eq!(draft_content_from_result(&result), None);
    }

    // -----------------------------------------------------------------
    // failure_message_from_result (items.id=587) -- same pure-function
    // rationale as crisis_block_from_result/draft_content_from_result above.
    // -----------------------------------------------------------------

    fn run_result_with_failure(plain_language: &str) -> crate::conductor::lifecycle::RunResult {
        crate::conductor::lifecycle::RunResult {
            focus_run_id: "run-1".to_owned(),
            status: "failed".to_owned(),
            output_id: None,
            output_content: None,
            failure: Some(crate::conductor::failure::FailureResult {
                action: crate::conductor::failure::FailureAction::Stop,
                failure_mode: Some("F1".to_owned()),
                plain_language: plain_language.to_owned(),
                is_recoverable: false,
                severity: crate::conductor::failure::FailureSeverity::Stop,
                action_id: None,
                focus_id: None,
                metadata: None,
            }),
            crisis_resource_block: None,
        }
    }

    #[test]
    fn failure_message_from_result_present_for_a_failed_run() {
        let result = Ok(run_result_with_failure(
            "Quiet Rabbit's local models aren't installed yet.",
        ));
        assert_eq!(
            failure_message_from_result(&result),
            Some("Quiet Rabbit's local models aren't installed yet.")
        );
    }

    #[test]
    fn failure_message_from_result_absent_when_no_failure_is_attached() {
        let result = Ok(run_result_awaiting_user(None));
        assert_eq!(failure_message_from_result(&result), None);
    }

    #[test]
    fn failure_message_from_result_absent_when_execute_full_itself_errored() {
        let result: Result<_, crate::conductor::lifecycle::LifecycleError> =
            Err(crate::conductor::lifecycle::LifecycleError::FocusNotFound(
                "quiet-rabbit-chat".to_owned(),
            ));
        assert_eq!(failure_message_from_result(&result), None);
    }

    // -----------------------------------------------------------------
    // Real-encrypted-path test for the list_messages IPC command itself
    // (thin wrapper -- worth confirming the DTO mapping end to end
    // through a real messages.db, same TestEnv shape as
    // commands::library's tests / persistence::message_store's tests).
    // -----------------------------------------------------------------

    use crate::test_support::{mock_app_with_registry, populate_registry, ENV_MUTEX};
    use tauri::Manager;

    const USER_ID: &str = "user-msgcmd-test";
    const PERSONA_ID: &str = "9c1e3a5b-7d9f-4b1d-a3c5-e7f9a1b3c5d7";
    const MASTER_KEY: [u8; crate::auth::kdf::MASTER_KEY_LEN] =
        [0xEFu8; crate::auth::kdf::MASTER_KEY_LEN];

    fn key_hex_str() -> String {
        crate::auth::registry::key_hex_plain(&MASTER_KEY)
    }

    struct TestEnv {
        _tempdir: tempfile::TempDir,
        _lock: tokio::sync::MutexGuard<'static, ()>,
        saved_root: Option<String>,
    }

    impl Drop for TestEnv {
        fn drop(&mut self) {
            match &self.saved_root {
                Some(v) => std::env::set_var("QR_DATA_ROOT", v),
                None => std::env::remove_var("QR_DATA_ROOT"),
            }
        }
    }

    async fn setup() -> TestEnv {
        let lock = ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();

        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        crate::persistence::migrations::migrate_messages_db(USER_ID, PERSONA_ID, &key_hex_str())
            .await
            .expect("messages.db migration must succeed in test setup");

        TestEnv {
            _tempdir: tempdir,
            _lock: lock,
            saved_root,
        }
    }

    #[tokio::test]
    async fn list_messages_command_returns_saved_messages_as_message_info() {
        let _env = setup().await;

        message_store::save_message(
            USER_ID,
            PERSONA_ID,
            &key_hex_str(),
            "persona-hub-persona-1",
            "user",
            "hello",
            None,
        )
        .await
        .expect("save_message must succeed");

        let app = mock_app_with_registry(
            crate::test_support::memory_pool_with_persona(USER_ID, PERSONA_ID).await,
        );
        let registry = app.state::<KeyRegistry>();
        populate_registry(&registry, USER_ID, MASTER_KEY).await;

        let results = list_messages(
            PERSONA_ID.to_owned(),
            registry,
            app.state(),
            "persona-hub-persona-1".to_owned(),
        )
        .await
        .expect("list_messages command must succeed");

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].sender, "user");
        assert_eq!(results[0].content, "hello");
    }

    #[tokio::test]
    async fn list_messages_command_returns_empty_vec_for_unknown_context_key() {
        let _env = setup().await;

        let app = mock_app_with_registry(
            crate::test_support::memory_pool_with_persona(USER_ID, PERSONA_ID).await,
        );
        let registry = app.state::<KeyRegistry>();
        populate_registry(&registry, USER_ID, MASTER_KEY).await;

        let results = list_messages(
            PERSONA_ID.to_owned(),
            registry,
            app.state(),
            "never-sent-to".to_owned(),
        )
        .await
        .expect("list_messages command must succeed");

        assert!(results.is_empty());
    }

    // -----------------------------------------------------------------
    // finalize_chat_reply (items.id=587) -- integration-style, against a
    // real temp messages.db with the real message_store/chat_store, not
    // mocked -- per this item's own requirement that the chats-row-timing
    // behavior (no row on failure, one row on success, bump on a
    // follow-up) be verified against real DB state, not just asserted on
    // a pure decision function. No Tauri `emit()` is exercised here
    // (app_handle: None) -- this codebase has no existing pattern for
    // asserting a real emitted event, so the returned ReplyOutcome is
    // what's asserted instead: a real caller only emits
    // chat-activity-updated when it sees ReplyOutcome::ChatFiled, so
    // asserting the outcome directly tests the condition that gates it.
    // -----------------------------------------------------------------

    /// items.id=1080: the reply was streamed, read and saved, and then saving
    /// the output failed. What was read stays; no error text is written over it.
    #[tokio::test]
    async fn finalize_chat_reply_keeps_shown_words_when_the_run_fails_after_them() {
        let _env = setup().await;
        let key = key_hex_str();
        for (chat, run, result) in [
            (
                "chat-output-error",
                "run-o1",
                Err(LifecycleError::OutputStore("disk".to_owned())),
            ),
            (
                "chat-late-failure",
                "run-o2",
                Ok(run_result_with_failure("an error that must not replace it")),
            ),
        ] {
            for (sender, content, run_id) in
                [("user", "tell me", None), ("assistant", "", Some(run))]
            {
                message_store::save_message(
                    USER_ID, PERSONA_ID, &key, chat, sender, content, run_id,
                )
                .await
                .unwrap();
            }
            message_store::set_reply_outcome(
                USER_ID,
                PERSONA_ID,
                &key,
                run,
                message_store::ReplyStatus::Complete,
                Some("the words the user read"),
            )
            .await
            .unwrap();

            let outcome = finalize_chat_reply(USER_ID, PERSONA_ID, &key, run, &result, None).await;

            assert_eq!(outcome, ReplyOutcome::ChatFiled, "{chat}");
            let history = message_store::list_messages(USER_ID, PERSONA_ID, &key, chat)
                .await
                .unwrap();
            assert_eq!(history[1].content, "the words the user read", "{chat}");
            assert!(!history[1].is_error, "{chat}");
            // The next turn's prompt reads it.
            assert!(
                build_conversation_prompt(&history).contains("Assistant: the words the user read")
            );
        }
    }

    // items.id=716 (decisions.id=883): a reply that was shown and then
    // cancelled or cut keeps its text. The failure that parks the run is not
    // written over it, and the chat is filed like any other real reply.
    #[tokio::test]
    async fn finalize_chat_reply_keeps_a_cancelled_partial_and_files_the_chat() {
        let _env = setup().await;
        let key = key_hex_str();
        message_store::save_message(
            USER_ID,
            PERSONA_ID,
            &key,
            "chat-partial",
            "user",
            "hi",
            None,
        )
        .await
        .unwrap();
        message_store::save_message(
            USER_ID,
            PERSONA_ID,
            &key,
            "chat-partial",
            "assistant",
            "",
            Some("run-p1"),
        )
        .await
        .unwrap();
        message_store::set_reply_outcome(
            USER_ID,
            PERSONA_ID,
            &key,
            "run-p1",
            message_store::ReplyStatus::Cancelled,
            Some("the part the user read"),
        )
        .await
        .unwrap();

        // The run parked with a failure (as a cancelled stream does).
        let result = Ok(run_result_with_failure(
            "a failure that must not replace it",
        ));
        let outcome = finalize_chat_reply(USER_ID, PERSONA_ID, &key, "run-p1", &result, None).await;

        assert_eq!(outcome, ReplyOutcome::ChatFiled);
        let row = message_store::find_assistant_message_by_focus_run_id(
            USER_ID, PERSONA_ID, &key, "run-p1",
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(row.content, "the part the user read");
        assert!(!row.is_error);
        assert_eq!(row.reply_status, message_store::ReplyStatus::Cancelled);
        assert_eq!(
            chat_store::list_chats(USER_ID, PERSONA_ID, &key)
                .await
                .unwrap()
                .len(),
            1
        );
    }

    // A placeholder that never received any text is still replaced by the
    // failure message, whatever its status: only kept text is protected.
    // items.id=778: 'Stop and save' on a reply that had produced no text (a
    // local reply). The run ends `cancelled`; the reply row is only marked
    // stopped, keeps no invented text, and the chat is filed so the user's own
    // message stays reachable.
    #[tokio::test]
    async fn finalize_chat_reply_marks_a_stopped_reply_and_files_the_chat() {
        let _env = setup().await;
        let key = key_hex_str();
        message_store::save_message(
            USER_ID,
            PERSONA_ID,
            &key,
            "chat-stopped",
            "user",
            "hello",
            None,
        )
        .await
        .unwrap();
        message_store::save_message(
            USER_ID,
            PERSONA_ID,
            &key,
            "chat-stopped",
            "assistant",
            "",
            Some("run-s1"),
        )
        .await
        .unwrap();
        let mut stopped = run_result(None);
        stopped.status = "cancelled".to_owned();
        let outcome =
            finalize_chat_reply(USER_ID, PERSONA_ID, &key, "run-s1", &Ok(stopped), None).await;

        assert_eq!(outcome, ReplyOutcome::ChatFiled);
        let row = message_store::find_assistant_message_by_focus_run_id(
            USER_ID, PERSONA_ID, &key, "run-s1",
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(row.reply_status, message_store::ReplyStatus::Cancelled);
        assert_eq!(row.content, "");
        assert!(!row.is_error);
    }

    // items.id=781: the reply of a session that has ended (sign-out, idle lock)
    // is still saved, under the key epoch it started with. The registry's clear
    // forgets the resident epoch; the reply's writer lease pins it.
    #[tokio::test]
    async fn a_reply_that_outlives_its_session_is_saved_under_its_own_epoch() {
        use crate::auth::epoch_guard;
        use crate::auth::writer_gate::{self, Kind};

        let _lock = ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());
        let user = "user-msgcmd-outlives";
        let key = key_hex_str();

        // A shared.db that says the account is at epoch 3, as after a rotation.
        let shared = crate::providers::utils::db_path_shared();
        std::fs::create_dir_all(shared.parent().unwrap()).unwrap();
        {
            use sqlx::ConnectOptions;
            let mut conn = sqlx::sqlite::SqliteConnectOptions::new()
                .filename(&shared)
                .create_if_missing(true)
                .connect()
                .await
                .unwrap();
            sqlx::query("CREATE TABLE user_key_wrappers (user_id TEXT PRIMARY KEY, key_epoch INTEGER NOT NULL)")
                .execute(&mut conn)
                .await
                .unwrap();
            sqlx::query("INSERT INTO user_key_wrappers (user_id, key_epoch) VALUES (?, 3)")
                .bind(user)
                .execute(&mut conn)
                .await
                .unwrap();
        }

        // Signed in at epoch 3: the stores are keyed under it.
        epoch_guard::set_resident(user, 3);
        crate::persistence::migrations::migrate_messages_db(user, PERSONA_ID, &key)
            .await
            .expect("messages.db migration must succeed");
        message_store::save_message(user, PERSONA_ID, &key, "chat-outlives", "user", "hi", None)
            .await
            .unwrap();
        message_store::save_message(
            user,
            PERSONA_ID,
            &key,
            "chat-outlives",
            "assistant",
            "",
            Some("run-outlives"),
        )
        .await
        .unwrap();
        let lease = writer_gate::acquire(user, Kind::Reply).unwrap();

        // The session ends while the reply is still running.
        epoch_guard::clear_resident_for(user);

        let result = Ok(run_result_awaiting_user(Some(
            "the reply that finished late",
        )));
        let outcome =
            finalize_chat_reply(user, PERSONA_ID, &key, "run-outlives", &result, None).await;
        drop(lease);

        assert_eq!(outcome, ReplyOutcome::ChatFiled);

        // Signed in again, the reply is there and its chat is filed.
        epoch_guard::set_resident(user, 3);
        let row = message_store::find_assistant_message_by_focus_run_id(
            user,
            PERSONA_ID,
            &key,
            "run-outlives",
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(row.content, "the reply that finished late");
        assert_eq!(
            chat_store::list_chats(user, PERSONA_ID, &key)
                .await
                .unwrap()
                .len(),
            1
        );
        epoch_guard::clear_resident_for(user);
        match saved_root {
            Some(v) => std::env::set_var("QR_DATA_ROOT", v),
            None => std::env::remove_var("QR_DATA_ROOT"),
        }
    }

    // items.id=778 (no silent loss): a reply that cannot be saved because the
    // key is refused is reported, not dropped. The outcome says so, and the
    // reply row is left as it was (it was never overwritten with garbage).
    #[tokio::test]
    async fn a_reply_that_cannot_be_saved_against_a_refused_key_is_reported() {
        let _env = setup().await;
        let key = key_hex_str();
        message_store::save_message(USER_ID, PERSONA_ID, &key, "chat-lost", "user", "hi", None)
            .await
            .unwrap();
        message_store::save_message(
            USER_ID,
            PERSONA_ID,
            &key,
            "chat-lost",
            "assistant",
            "",
            Some("run-lost"),
        )
        .await
        .unwrap();
        // The account's key is being changed: every store open is refused.
        let flag = crate::auth::epoch_guard::begin_rotation(USER_ID).unwrap();
        let result = Ok(run_result(None));
        let outcome =
            finalize_chat_reply(USER_ID, PERSONA_ID, &key, "run-lost", &result, None).await;
        assert_eq!(outcome, ReplyOutcome::WriteFailed);
        drop(flag);
        // Nothing was written over the placeholder.
        let row = message_store::find_assistant_message_by_focus_run_id(
            USER_ID, PERSONA_ID, &key, "run-lost",
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(row.content, "");
    }

    /// items.id=651: a chat reply whose run task panics. The run row ends
    /// 'failed' and the empty placeholder gets the generic failure text, marked
    /// as an error, instead of staying an empty bubble until the next login.
    #[tokio::test]
    async fn a_chat_reply_whose_task_panics_gets_the_failure_text_and_a_failed_run() {
        let _env = setup().await;
        let key = key_hex_str();
        message_store::save_message(
            USER_ID,
            PERSONA_ID,
            &key,
            "chat-panic",
            "assistant",
            "",
            Some("run-panic"),
        )
        .await
        .unwrap();
        {
            let mut conn =
                crate::persistence::output_store::open_outputs_db(USER_ID, PERSONA_ID, &key)
                    .await
                    .unwrap();
            sqlx::query(
                "INSERT INTO focus_runs (id, focus_id, status, started_at)
                 VALUES ('run-panic', 'writing-assistant', 'running', '2026-12-19T00:00:00Z')",
            )
            .execute(&mut conn)
            .await
            .unwrap();
        }
        fn panicking_run() -> Result<(), String> {
            panic!("test: the reply's task panicked")
        }
        let on_panic = crate::commands::execution::PanickedRun {
            user_id: USER_ID.to_owned(),
            persona_id: PERSONA_ID.to_owned(),
            key_hex: zeroize::Zeroizing::new(key.clone()),
            run_id: "run-panic".to_owned(),
            epoch: None,
            chat: true,
            app_handle: None,
        };
        // The cleanup's outcome is carried out, not asserted inside it: the
        // supervisor logs a panic in the cleanup and goes on.
        let cleanup = std::sync::Arc::new(std::sync::Mutex::new(None));
        let seen = cleanup.clone();
        let outcome = crate::task_supervision::supervise_run(
            "test_reply",
            async { panicking_run() },
            || async move {
                let done = on_panic.finish_with_outcome().await;
                *seen.lock().unwrap() = Some(done);
            },
        )
        .await;
        assert!(
            matches!(outcome, crate::task_supervision::RunEnd::Panicked(_)),
            "{outcome:?}"
        );
        assert_eq!(
            *cleanup.lock().unwrap(),
            Some(crate::commands::execution::PanicCleanup::MarkedFailed(
                Some(ReplyOutcome::ErrorShown)
            ))
        );
        let row = message_store::find_assistant_message_by_focus_run_id(
            USER_ID,
            PERSONA_ID,
            &key,
            "run-panic",
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(row.content, GENERIC_FAILURE_MESSAGE);
        assert!(row.is_error);
        let mut conn = crate::persistence::output_store::open_outputs_db(USER_ID, PERSONA_ID, &key)
            .await
            .unwrap();
        let status: String =
            sqlx::query_scalar("SELECT status FROM focus_runs WHERE id = 'run-panic'")
                .fetch_one(&mut conn)
                .await
                .unwrap();
        assert_eq!(status, "failed");
    }

    /// items.id=651 IPC-6: when the run's output cannot be read, an empty
    /// placeholder gets the generic failure text instead of staying empty, and
    /// words already shown are kept.
    #[tokio::test]
    async fn an_unreadable_output_finishes_the_reply_as_failed_and_keeps_shown_words() {
        let _env = setup().await;
        let key = key_hex_str();
        for (chat, run) in [("chat-ipc6-a", "run-ipc6-a"), ("chat-ipc6-b", "run-ipc6-b")] {
            message_store::save_message(
                USER_ID,
                PERSONA_ID,
                &key,
                chat,
                "assistant",
                "",
                Some(run),
            )
            .await
            .unwrap();
        }
        message_store::set_reply_outcome(
            USER_ID,
            PERSONA_ID,
            &key,
            "run-ipc6-b",
            message_store::ReplyStatus::Complete,
            Some("words the user read"),
        )
        .await
        .unwrap();
        // outputs.db is not a database any more, so get_output_for_run fails.
        let outputs = crate::persistence::path_segment::persona_dir(USER_ID, PERSONA_ID)
            .unwrap()
            .join("outputs.db");
        std::fs::create_dir_all(outputs.parent().unwrap()).unwrap();
        std::fs::write(&outputs, vec![0x5Au8; 8192]).unwrap();
        let result = Err(LifecycleError::OutputStore("gone".to_owned()));

        let outcome =
            finalize_chat_reply(USER_ID, PERSONA_ID, &key, "run-ipc6-a", &result, None).await;
        assert_eq!(outcome, ReplyOutcome::ErrorShown);
        let row = message_store::find_assistant_message_by_focus_run_id(
            USER_ID,
            PERSONA_ID,
            &key,
            "run-ipc6-a",
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(row.content, GENERIC_FAILURE_MESSAGE, "not an empty bubble");
        assert!(row.is_error);

        finalize_chat_reply(USER_ID, PERSONA_ID, &key, "run-ipc6-b", &result, None).await;
        let kept = message_store::find_assistant_message_by_focus_run_id(
            USER_ID,
            PERSONA_ID,
            &key,
            "run-ipc6-b",
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(kept.content, "words the user read");
        assert!(!kept.is_error);
    }

    /// items.id=651 IPC-6: every finalisation that found its reply row ends on
    /// message-content-ready, the write failure included.
    #[test]
    fn every_path_that_found_the_reply_row_ends_on_content_ready() {
        let src = include_str!("messages.rs");
        let body = src
            .split("pub(crate) async fn finalize_chat_reply(")
            .nth(1)
            .and_then(|b| b.split("\n}\n").next())
            .unwrap();
        let after_row = body.split("let kept_partial =").nth(1).unwrap();
        let returns = after_row.matches("return ReplyOutcome::").count();
        let emits = after_row.matches("emit_content_ready(").count();
        assert_eq!(returns, 1, "one early return after the row is found");
        assert_eq!(emits, 2, "it and the normal end both emit");
    }

    /// items.id=823 rider IPC-7: a placeholder that cannot be saved after the turn
    /// and the run are written ends the run failed and says the turn was saved.
    #[tokio::test]
    async fn a_failed_placeholder_save_ends_the_run_failed_and_says_the_turn_was_saved() {
        let _env = setup().await;
        let key = key_hex_str();
        message_store::save_message(
            USER_ID,
            PERSONA_ID,
            &key,
            "chat-ipc7",
            "user",
            "hello",
            None,
        )
        .await
        .unwrap();
        crate::persistence::output_store::test_seed_focus_run(
            USER_ID,
            PERSONA_ID,
            &key,
            "run-ipc7",
            "quiet-rabbit-chat",
        )
        .await
        .unwrap();
        {
            let mut conn =
                crate::persistence::output_store::open_outputs_db(USER_ID, PERSONA_ID, &key)
                    .await
                    .unwrap();
            sqlx::query("UPDATE focus_runs SET status = 'running' WHERE id = 'run-ipc7'")
                .execute(&mut conn)
                .await
                .unwrap();
        }
        // An assistant row cannot be written now.
        {
            let mut conn = message_store::open_messages_db(USER_ID, PERSONA_ID, &key)
                .await
                .unwrap();
            sqlx::query(
                "CREATE TRIGGER ipc7_no_reply BEFORE INSERT ON messages
                 WHEN NEW.sender = 'assistant' BEGIN SELECT RAISE(ABORT, 'test'); END",
            )
            .execute(&mut conn)
            .await
            .unwrap();
        }
        let got = reserve_placeholder_or_fail_run(
            USER_ID,
            PERSONA_ID,
            &key,
            "chat-ipc7",
            "run-ipc7",
            &message_store::MessageProvenance::default(),
        )
        .await;
        assert_eq!(got, Err(TURN_SAVED_NO_REPLY.to_owned()));
        let mut conn = crate::persistence::output_store::open_outputs_db(USER_ID, PERSONA_ID, &key)
            .await
            .unwrap();
        let status: String =
            sqlx::query_scalar("SELECT status FROM focus_runs WHERE id = 'run-ipc7'")
                .fetch_one(&mut conn)
                .await
                .unwrap();
        assert_eq!(status, "failed", "no run is left running");
        let rows = message_store::list_messages(USER_ID, PERSONA_ID, &key, "chat-ipc7")
            .await
            .unwrap();
        assert_eq!(rows.len(), 1, "the user's turn stays, once");
        assert!(rows.iter().all(|m| m.sender == "user"));
    }

    #[test]
    fn the_turn_saved_error_has_its_text_in_en_json() {
        let json: serde_json::Value =
            serde_json::from_str(include_str!("../../../frontend/src/i18n/en.json")).unwrap();
        let text = json["errors"]["turnSavedNoReply"].as_str().unwrap();
        assert!(!text.trim().is_empty() && !text.contains("QR"));
    }

    #[tokio::test]
    async fn finalize_chat_reply_still_replaces_an_empty_placeholder_with_the_failure() {
        let _env = setup().await;
        let key = key_hex_str();
        message_store::save_message(
            USER_ID,
            PERSONA_ID,
            &key,
            "chat-empty",
            "assistant",
            "",
            Some("run-e1"),
        )
        .await
        .unwrap();
        let result = Ok(run_result_with_failure("the failure text"));
        let outcome = finalize_chat_reply(USER_ID, PERSONA_ID, &key, "run-e1", &result, None).await;
        assert_eq!(outcome, ReplyOutcome::ErrorShown);
        let row = message_store::find_assistant_message_by_focus_run_id(
            USER_ID, PERSONA_ID, &key, "run-e1",
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(row.content, "the failure text");
        assert!(row.is_error);
    }

    #[tokio::test]
    async fn finalize_chat_reply_on_failure_leaves_no_chats_row_and_marks_is_error() {
        let _env = setup().await;
        let key = key_hex_str();

        message_store::save_message(
            USER_ID,
            PERSONA_ID,
            &key,
            "chat-fail-test",
            "user",
            "hi",
            None,
        )
        .await
        .expect("save_message (user) must succeed");
        message_store::save_message(
            USER_ID,
            PERSONA_ID,
            &key,
            "chat-fail-test",
            "assistant",
            "",
            Some("run-fail-1"),
        )
        .await
        .expect("save_message (assistant placeholder) must succeed");

        let result = Ok(run_result_with_failure(
            "Quiet Rabbit's local models aren't installed yet.",
        ));

        let outcome =
            finalize_chat_reply(USER_ID, PERSONA_ID, &key, "run-fail-1", &result, None).await;

        assert_eq!(outcome, ReplyOutcome::ErrorShown);

        let chats = chat_store::list_chats(USER_ID, PERSONA_ID, &key)
            .await
            .expect("list_chats must succeed");
        assert!(chats.is_empty(), "a failed run must leave no chats row");

        let placeholder = message_store::find_assistant_message_by_focus_run_id(
            USER_ID,
            PERSONA_ID,
            &key,
            "run-fail-1",
        )
        .await
        .expect("find_assistant_message_by_focus_run_id must succeed")
        .expect("the placeholder row must still exist");
        assert_eq!(
            placeholder.content,
            "Quiet Rabbit's local models aren't installed yet."
        );
        assert!(
            placeholder.is_error,
            "the backfilled error text must be flagged is_error"
        );
    }

    // items.id=831: Try again resumes the parked run, and its result lands in
    // the SAME reply row the final-failure message was written to (found by
    // focus_run_id), not in a new message. The failure is a real final-failure
    // result as the executor builds it; the retry then succeeds.
    #[tokio::test]
    async fn try_again_updates_the_same_message_the_final_failure_was_written_to() {
        use crate::final_failure::{self, Scope, Who};
        use crate::retry_wait::RetryWaitReason;

        let _env = setup().await;
        let key = key_hex_str();
        let chat = "chat-try-again";
        message_store::save_message(USER_ID, PERSONA_ID, &key, chat, "user", "hi", None)
            .await
            .unwrap();
        message_store::save_message(
            USER_ID,
            PERSONA_ID,
            &key,
            chat,
            "assistant",
            "",
            Some("run-ta"),
        )
        .await
        .unwrap();

        let mut failed = run_result_with_failure("fallback");
        {
            let f = failed.failure.as_mut().unwrap();
            f.action = crate::conductor::failure::FailureAction::AwaitUser;
            f.failure_mode = Some("F10".to_owned());
            f.is_recoverable = true;
            final_failure::apply(
                f,
                RetryWaitReason::Busy,
                "prov-1",
                "model-1",
                Who::Named {
                    provider: "Provider A",
                    model: "model-1",
                },
                Scope::Bare,
            );
        }
        let sentence = failed.failure.as_ref().unwrap().plain_language.clone();
        let payload = final_failure::payload_for(failed.failure.as_ref().unwrap(), "run-ta", "x")
            .expect("a final failure announces itself");
        assert_eq!(payload.focus_run_id, "run-ta");

        let outcome =
            finalize_chat_reply(USER_ID, PERSONA_ID, &key, "run-ta", &Ok(failed), None).await;
        assert_eq!(outcome, ReplyOutcome::ErrorShown);
        let before = message_store::find_assistant_message_by_focus_run_id(
            USER_ID, PERSONA_ID, &key, "run-ta",
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(before.content, sentence);
        assert!(before.is_error);

        // Try again: the same run id resumes and finishes with a reply.
        let outcome = finalize_chat_reply(
            USER_ID,
            PERSONA_ID,
            &key,
            "run-ta",
            &Ok(run_result_awaiting_user(Some("the real reply"))),
            None,
        )
        .await;
        assert_eq!(outcome, ReplyOutcome::ChatFiled);
        let after = message_store::find_assistant_message_by_focus_run_id(
            USER_ID, PERSONA_ID, &key, "run-ta",
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(after.id, before.id, "the same message row");
        assert_eq!(after.content, "the real reply");
        assert!(!after.is_error);
        let rows = message_store::list_messages(USER_ID, PERSONA_ID, &key, chat)
            .await
            .unwrap();
        assert_eq!(rows.len(), 2, "no new message was added: {rows:?}");
    }

    #[tokio::test]
    async fn finalize_chat_reply_on_success_files_the_chat_exactly_once() {
        let _env = setup().await;
        let key = key_hex_str();

        message_store::save_message(
            USER_ID,
            PERSONA_ID,
            &key,
            "chat-success-test",
            "user",
            "first message",
            None,
        )
        .await
        .expect("save_message (user) must succeed");
        message_store::save_message(
            USER_ID,
            PERSONA_ID,
            &key,
            "chat-success-test",
            "assistant",
            "",
            Some("run-ok-1"),
        )
        .await
        .expect("save_message (assistant placeholder) must succeed");

        // Enters via the awaiting_user/draft branch rather than a real
        // outputs.db row -- finalize_chat_reply treats both identically
        // once is_real_reply is true (the thing this test actually cares
        // about: does a real reply file the chat), and this avoids standing
        // up a second encrypted DB (outputs.db) just for this assertion.
        let result = Ok(run_result_awaiting_user(Some("the real reply content")));

        let outcome =
            finalize_chat_reply(USER_ID, PERSONA_ID, &key, "run-ok-1", &result, None).await;

        assert_eq!(outcome, ReplyOutcome::ChatFiled);

        let chats = chat_store::list_chats(USER_ID, PERSONA_ID, &key)
            .await
            .expect("list_chats must succeed");
        assert_eq!(chats.len(), 1);
        assert_eq!(chats[0].title.as_deref(), Some("first message"));
    }

    #[tokio::test]
    async fn finalize_chat_reply_follow_up_bumps_without_filing_a_second_row() {
        let _env = setup().await;
        let key = key_hex_str();

        message_store::save_message(
            USER_ID,
            PERSONA_ID,
            &key,
            "chat-followup-test",
            "user",
            "first message",
            None,
        )
        .await
        .expect("save_message (user 1) must succeed");
        message_store::save_message(
            USER_ID,
            PERSONA_ID,
            &key,
            "chat-followup-test",
            "assistant",
            "",
            Some("run-a"),
        )
        .await
        .expect("save_message (assistant placeholder 1) must succeed");
        let first_result = Ok(run_result_awaiting_user(Some("reply one")));
        let first_outcome =
            finalize_chat_reply(USER_ID, PERSONA_ID, &key, "run-a", &first_result, None).await;
        assert_eq!(first_outcome, ReplyOutcome::ChatFiled);

        // Force a real ordering difference the same way a real later
        // message would -- same technique chat_store.rs's own bump test
        // uses, needed since now()-derived timestamps are second-resolution.
        let mut conn = message_store::open_messages_db(USER_ID, PERSONA_ID, &key)
            .await
            .expect("open_messages_db must succeed");
        sqlx::query("UPDATE chats SET last_message_at = ? WHERE context_key = ?")
            .bind("2026-09-01T00:00:01Z")
            .bind("chat-followup-test")
            .execute(&mut conn)
            .await
            .expect("forcing last_message_at back must succeed");

        message_store::save_message(
            USER_ID,
            PERSONA_ID,
            &key,
            "chat-followup-test",
            "user",
            "second message",
            None,
        )
        .await
        .expect("save_message (user 2) must succeed");
        message_store::save_message(
            USER_ID,
            PERSONA_ID,
            &key,
            "chat-followup-test",
            "assistant",
            "",
            Some("run-b"),
        )
        .await
        .expect("save_message (assistant placeholder 2) must succeed");
        let second_result = Ok(run_result_awaiting_user(Some("reply two")));
        let second_outcome =
            finalize_chat_reply(USER_ID, PERSONA_ID, &key, "run-b", &second_result, None).await;
        assert_eq!(
            second_outcome,
            ReplyOutcome::ChatFiled,
            "a follow-up's real reply must also report ChatFiled, so the caller emits chat-activity-updated"
        );

        let chats = chat_store::list_chats(USER_ID, PERSONA_ID, &key)
            .await
            .expect("list_chats must succeed");
        assert_eq!(
            chats.len(),
            1,
            "a follow-up must bump the existing row, not create a second one"
        );
        assert_eq!(
            chats[0].title.as_deref(),
            Some("first message"),
            "title must stay from the first message, never overwritten by a follow-up"
        );
        assert_ne!(
            chats[0].last_message_at, "2026-09-01T00:00:01Z",
            "a follow-up's real reply must bump last_message_at"
        );
    }

    #[tokio::test]
    async fn finalize_chat_reply_is_a_noop_for_a_run_with_no_owning_message() {
        let _env = setup().await;
        let key = key_hex_str();

        // No save_message call at all for this run_id -- simulates a
        // submit_focus_run/Board-originated run, which never writes a
        // messages.db row in the first place.
        let result = Ok(run_result_awaiting_user(Some("irrelevant")));
        let outcome = finalize_chat_reply(
            USER_ID,
            PERSONA_ID,
            &key,
            "run-with-no-message",
            &result,
            None,
        )
        .await;

        assert_eq!(outcome, ReplyOutcome::NotAChatMessage);
        let chats = chat_store::list_chats(USER_ID, PERSONA_ID, &key)
            .await
            .expect("list_chats must succeed");
        assert!(chats.is_empty());
    }

    #[test]
    fn to_message_info_maps_every_field() {
        let record = message_store::MessageRecord {
            id: "id-1".to_owned(),
            context_key: "ctx-1".to_owned(),
            sender: "assistant".to_owned(),
            content: "drafted text".to_owned(),
            focus_run_id: Some("run-1".to_owned()),
            created_at: "2026-08-09T00:00:00Z".to_owned(),
            is_error: false,
            personal_flagged: true,
            provider_id: None,
            model_id: None,
            reply_status: message_store::ReplyStatus::Complete,
            outbound_content: None,
            kind: crate::persistence::message_store::KIND_TEXT.to_owned(),
            check_json: None,
            is_draft: false,
        };
        let info = to_message_info(record);
        assert!(info.personal_flagged);
        assert_eq!(info.reply_status, "complete");
        assert_eq!(info.provider_id, None);
        assert_eq!(info.id, "id-1");
        assert_eq!(info.focus_run_id.as_deref(), Some("run-1"));
    }
}

#[cfg(test)]
mod check_message_history_tests {
    use super::*;

    /// items.id=908: a check message is never history a model reads, and takes no
    /// place in the window.
    #[test]
    fn a_check_message_is_not_history_and_takes_no_place_in_the_window() {
        let row = |sender: &str, content: &str, kind: &str| message_store::MessageRecord {
            id: content.to_owned(),
            context_key: "c".to_owned(),
            sender: sender.to_owned(),
            content: content.to_owned(),
            focus_run_id: None,
            created_at: String::new(),
            is_error: false,
            personal_flagged: false,
            provider_id: None,
            model_id: None,
            reply_status: message_store::ReplyStatus::Complete,
            outbound_content: None,
            kind: kind.to_owned(),
            check_json: None,
            is_draft: false,
        };
        let mut history = vec![row("user", "first", message_store::KIND_TEXT)];
        history.extend(
            (1..HISTORY_WINDOW)
                .map(|i| row("assistant", &format!("reply {i}"), message_store::KIND_TEXT)),
        );
        history.extend((0..HISTORY_WINDOW).map(|_| {
            row(
                "assistant",
                "The draft says 13 March.",
                message_store::KIND_FACT_CHECK,
            )
        }));
        for prompt in [
            build_conversation_prompt(&history),
            build_user_turns_prompt(&history),
        ] {
            assert!(prompt.starts_with("User: first\n"), "{prompt}");
            assert!(!prompt.contains("13 March"), "{prompt}");
        }
        assert_eq!(build_user_messages(&history), ["first"]);
    }
}
