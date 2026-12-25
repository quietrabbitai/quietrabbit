// src-tauri/src/chat_stream/mod.rs
//
// items.id=715 (decisions.id=874, 875, 883): the run-side handle for a
// streamed reply. Three things live here:
//   - `ChatStreamRegistry` / `ChatStream`: a CancellationToken per streaming
//     run, owner-checked, removed on EVERY ending (follows the model-install
//     pull registry, commands/model_install.rs);
//   - `ReplySink`: the `message-delta` push event;
//   - the event payload types.
//
// The seam: a run streams only when its owner sets `FocusRun.chat_stream`.
// Two owners do: send_api_chat_message (items.id=716, a hosted step) and
// send_message for a plain local chat reply (items.id=1080,
// `register_local_reply`). Which step the stream applies to follows from
// which of the two made it (executor::step_streams). A run without one is
// answered whole.
//
// EVENT CONTRACT (hand-declared on the front end like the other push events;
// not exported to bindings.ts):
//   "message-delta"  { focus_run_id, action_id, seq, event }
//     event = { type: "start" }                a local reply is being made
//           | { type: "delta", text }          display-only text
//           | { type: "end", outcome, personal_flagged, audit_unavailable }
//   "start" is sent for a local reply before its model call, so the screen
//   knows Stop applies; every "start" is followed by an "end". A retry can
//   only come before the first word, and its "start" clears the text.
//   The registry keeps the text so far, in memory, so a pane that opens part
//   way can ask for it (get_reply_stream). Events go to the main window only,
//   and to nothing while the account's key is gone.
//   `message-content-ready` REMAINS the completion signal: it fires after the
//   step, its gates, the output and the transcript backfill, and the
//   refetched message is the authoritative text. A delta is never saved,
//   never logged, and never retracted (decisions.id=883).

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use serde::Serialize;
use specta::Type;
use tokio_util::sync::CancellationToken;

use crate::providers::hosted_stream::{StreamEnd, StreamOutcome, StreamSink};

pub const MESSAGE_DELTA_EVENT: &str = "message-delta";

/// How many ended runs the registry remembers so that cancelling a run that
/// just finished is a no-op rather than an error.
const TOMBSTONES: usize = 64;

// ---------------------------------------------------------------------------
// Event payloads
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum StreamOutcomeWire {
    Complete,
    Failed,
    Cancelled,
}

impl std::fmt::Debug for StreamOutcomeWire {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Complete => "complete",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        })
    }
}

impl From<StreamOutcome> for StreamOutcomeWire {
    fn from(o: StreamOutcome) -> Self {
        match o {
            StreamOutcome::Complete => Self::Complete,
            StreamOutcome::Failed => Self::Failed,
            StreamOutcome::Cancelled => Self::Cancelled,
        }
    }
}

#[derive(Clone, Serialize, Type)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DeltaEvent {
    Start,
    Delta {
        text: String,
    },
    End {
        outcome: StreamOutcomeWire,
        personal_flagged: bool,
        audit_unavailable: bool,
    },
}

#[derive(Clone, Serialize, Type)]
pub struct MessageDeltaPayload {
    pub focus_run_id: String,
    pub action_id: String,
    pub seq: u32,
    pub event: DeltaEvent,
}

// The text is a model's reply: never printed (decisions.id=883).
impl std::fmt::Debug for MessageDeltaPayload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut d = f.debug_struct("MessageDeltaPayload");
        d.field("focus_run_id", &self.focus_run_id)
            .field("action_id", &self.action_id)
            .field("seq", &self.seq);
        match &self.event {
            DeltaEvent::Start => d.field("start", &true),
            DeltaEvent::Delta { text } => d.field("delta_len", &text.len()),
            DeltaEvent::End {
                outcome,
                personal_flagged,
                audit_unavailable,
            } => d
                .field("end", outcome)
                .field("personal_flagged", personal_flagged)
                .field("audit_unavailable", audit_unavailable),
        };
        d.finish()
    }
}

/// What a pane that opens part way through a reply is given: the words so
/// far, and the `seq` of the next delta it has not got.
#[derive(Clone, Serialize, Type)]
pub struct ReplyStreamSnapshot {
    pub text: String,
    pub next_seq: u32,
}

/// Where events go: the main window (main.rs). Unset in a headless process.
type Emitter = Box<dyn Fn(&MessageDeltaPayload) + Send + Sync>;

// ---------------------------------------------------------------------------
// Sink
// ---------------------------------------------------------------------------

/// Publishes the `message-delta` events of one step of one run.
pub struct ReplySink {
    stream: ChatStream,
    action_id: String,
}

impl ReplySink {
    pub fn new(stream: ChatStream, action_id: String) -> Self {
        Self { stream, action_id }
    }

    /// A local reply is about to be asked for.
    pub fn start(&self) {
        self.stream
            .publish(&self.action_id, None, DeltaEvent::Start);
    }
}

impl StreamSink for ReplySink {
    fn delta(&self, seq: u32, text: &str) {
        self.stream.publish(
            &self.action_id,
            Some(seq),
            DeltaEvent::Delta {
                text: text.to_owned(),
            },
        );
    }

    fn end(&self, end: &StreamEnd) {
        self.stream.publish(
            &self.action_id,
            None,
            DeltaEvent::End {
                outcome: end.outcome.into(),
                personal_flagged: end.personal_flagged,
                audit_unavailable: end.audit_unavailable,
            },
        );
    }
}

// ---------------------------------------------------------------------------
// Registry
// ---------------------------------------------------------------------------

struct Entry {
    user_id: String,
    generation: u64,
    token: CancellationToken,
    /// Some for a local chat reply: when the user's message arrived.
    sent_at: Option<Instant>,
    /// A step has published something: there is a reply to show.
    started: bool,
    /// The words published so far. Reply text: never printed.
    text: String,
    next_seq: u32,
    first_words_ms: Option<u64>,
}

#[derive(Default)]
struct Inner {
    live: HashMap<String, Entry>,
    /// (user_id, run_id) of recently ended streams, oldest first.
    ended: VecDeque<(String, String)>,
    next_generation: u64,
    /// Accounts whose key has left: nothing is sent to the window for them.
    muted: HashSet<String>,
}

/// Run id -> cancellation token for the streams in flight. Cloneable; managed
/// as Tauri state (main.rs).
#[derive(Clone, Default)]
pub struct ChatStreamRegistry {
    inner: Arc<Mutex<Inner>>,
    emitter: Arc<OnceLock<Emitter>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelError {
    /// No such stream for this user: unknown, or another user's. The two are
    /// deliberately indistinguishable.
    NotFound,
}

/// Held by the run for as long as it may stream. The registry entry goes away
/// when the last clone drops - on completion, cancellation, failure, or when
/// the task is dropped.
#[derive(Clone)]
pub struct ChatStream(Arc<StreamHandle>);

struct StreamHandle {
    token: CancellationToken,
    registry: ChatStreamRegistry,
    user_id: String,
    run_id: String,
    generation: u64,
    local_reply: bool,
}

impl ChatStream {
    pub fn token(&self) -> &CancellationToken {
        &self.0.token
    }

    /// Made by send_message for a local reply (items.id=1080), not by API Chat.
    pub fn is_local_reply(&self) -> bool {
        self.0.local_reply
    }

    /// From the user's message arriving to the first words leaving for the
    /// screen. None for a stream that has shown nothing, or is not a local
    /// reply.
    pub fn first_words_ms(&self) -> Option<u64> {
        let inner = self.0.registry.lock();
        inner.entry(&self.0).and_then(|e| e.first_words_ms)
    }

    /// Record the event, then send it. `seq` is a delta's own number.
    fn publish(&self, action_id: &str, seq: Option<u32>, event: DeltaEvent) {
        let registry = &self.0.registry;
        let (seq, muted) = {
            let mut inner = registry.lock();
            let muted = inner.muted.contains(&self.0.user_id);
            let Some(entry) = inner.entry_mut(&self.0) else {
                return;
            };
            match &event {
                DeltaEvent::Start => {
                    entry.started = true;
                    entry.text.clear();
                    entry.next_seq = 0;
                }
                DeltaEvent::Delta { text } => {
                    entry.started = true;
                    entry.text.push_str(text);
                    entry.next_seq = seq.unwrap_or(0).saturating_add(1);
                    if entry.first_words_ms.is_none() {
                        entry.first_words_ms =
                            entry.sent_at.map(|t| t.elapsed().as_millis() as u64);
                    }
                }
                DeltaEvent::End { .. } => {}
            }
            (seq.unwrap_or(entry.next_seq), muted)
        };
        if muted {
            return;
        }
        if let Some(emit) = registry.emitter.get() {
            emit(&MessageDeltaPayload {
                focus_run_id: self.0.run_id.clone(),
                action_id: action_id.to_owned(),
                seq,
                event,
            });
        }
    }
}

impl Inner {
    /// The entry this handle made, not a newer registration of the run id.
    fn entry(&self, handle: &StreamHandle) -> Option<&Entry> {
        self.live
            .get(&handle.run_id)
            .filter(|e| e.generation == handle.generation)
    }

    fn entry_mut(&mut self, handle: &StreamHandle) -> Option<&mut Entry> {
        self.live
            .get_mut(&handle.run_id)
            .filter(|e| e.generation == handle.generation)
    }
}

impl std::fmt::Debug for ChatStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChatStream")
            .field("run_id", &self.0.run_id)
            .field("cancelled", &self.0.token.is_cancelled())
            .finish()
    }
}

impl Drop for StreamHandle {
    fn drop(&mut self) {
        let mut inner = self.registry.lock();
        // Remove only our own entry: a newer registration of the same run id
        // must survive an older handle's drop.
        let ours = inner
            .live
            .get(&self.run_id)
            .is_some_and(|e| e.generation == self.generation);
        if ours {
            inner.live.remove(&self.run_id);
        }
        inner
            .ended
            .push_back((self.user_id.clone(), self.run_id.clone()));
        while inner.ended.len() > TOMBSTONES {
            inner.ended.pop_front();
        }
    }
}

impl ChatStreamRegistry {
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        // A poisoned lock still holds consistent data (every critical
        // section is a few map operations).
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Register a streaming run for `user_id` and return the handle the run
    /// carries.
    pub fn register(&self, user_id: &str, run_id: &str) -> ChatStream {
        self.register_with_token(user_id, run_id, CancellationToken::new(), None)
    }

    /// `register`, with the stream's token a CHILD of `parent`: tripping the
    /// parent (a run's writer-lease stop token, items.id=778) cancels the
    /// stream through the same path the Stop button uses.
    pub fn register_child_of(
        &self,
        user_id: &str,
        run_id: &str,
        parent: &CancellationToken,
    ) -> ChatStream {
        self.register_with_token(user_id, run_id, parent.child_token(), None)
    }

    /// The stream of a plain local chat reply (items.id=1080), under the
    /// reply lease's stop token. `sent_at` is when the user's message arrived.
    pub fn register_local_reply(
        &self,
        user_id: &str,
        run_id: &str,
        parent: &CancellationToken,
        sent_at: Instant,
    ) -> ChatStream {
        self.register_with_token(user_id, run_id, parent.child_token(), Some(sent_at))
    }

    /// Send events through `emit`. Set once, at app setup.
    pub fn set_emitter(&self, emit: impl Fn(&MessageDeltaPayload) + Send + Sync + 'static) {
        if self.emitter.set(Box::new(emit)).is_err() {
            log::warn!("chat_stream: the emitter was already set");
        }
    }

    /// The account's key has left: its replies go on and are saved as before,
    /// but no word of them is sent to the window until it is signed in again.
    pub fn mute_user(&self, user_id: &str) {
        self.lock().muted.insert(user_id.to_owned());
    }

    /// The words so far of `run_id`, for its owner, whose session the caller
    /// has checked. None for an unknown run, another user's, and one with no
    /// reply being made.
    pub fn snapshot(&self, user_id: &str, run_id: &str) -> Option<ReplyStreamSnapshot> {
        let mut inner = self.lock();
        inner.muted.remove(user_id);
        inner
            .live
            .get(run_id)
            .filter(|e| e.user_id == user_id && e.started)
            .map(|e| ReplyStreamSnapshot {
                text: e.text.clone(),
                next_seq: e.next_seq,
            })
    }

    fn register_with_token(
        &self,
        user_id: &str,
        run_id: &str,
        token: CancellationToken,
        sent_at: Option<Instant>,
    ) -> ChatStream {
        let mut inner = self.lock();
        // Only a signed-in command registers a stream.
        inner.muted.remove(user_id);
        inner.next_generation += 1;
        let generation = inner.next_generation;
        inner.live.insert(
            run_id.to_owned(),
            Entry {
                user_id: user_id.to_owned(),
                generation,
                token: token.clone(),
                sent_at,
                started: false,
                text: String::new(),
                next_seq: 0,
                first_words_ms: None,
            },
        );
        drop(inner);
        ChatStream(Arc::new(StreamHandle {
            token,
            registry: self.clone(),
            user_id: user_id.to_owned(),
            run_id: run_id.to_owned(),
            generation,
            local_reply: sent_at.is_some(),
        }))
    }

    /// Cancel `run_id` on behalf of `user_id`. Idempotent; a no-op for a
    /// stream that has just ended; an error for an unknown run and for
    /// another user's run (which trips nothing).
    pub fn cancel(&self, user_id: &str, run_id: &str) -> Result<(), CancelError> {
        let inner = self.lock();
        if let Some(entry) = inner.live.get(run_id) {
            if entry.user_id == user_id {
                entry.token.cancel();
                return Ok(());
            }
            return Err(CancelError::NotFound);
        }
        if inner.ended.iter().any(|(u, r)| u == user_id && r == run_id) {
            return Ok(());
        }
        Err(CancelError::NotFound)
    }

    /// Test and diagnostics: how many streams are registered.
    pub fn live_count(&self) -> usize {
        self.lock().live.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stream_registered_under_a_parent_is_cancelled_with_it() {
        // items.id=778: a run's writer-lease stop token cancels its stream the
        // way the Stop button does, and the Stop button leaves the parent alone.
        let reg = ChatStreamRegistry::default();
        let parent = CancellationToken::new();
        let stream = reg.register_child_of("u", "r1", &parent);
        assert!(!stream.token().is_cancelled());
        parent.cancel();
        assert!(stream.token().is_cancelled());

        let parent2 = CancellationToken::new();
        let stream2 = reg.register_child_of("u", "r2", &parent2);
        reg.cancel("u", "r2").unwrap();
        assert!(stream2.token().is_cancelled());
        assert!(!parent2.is_cancelled());
    }

    #[test]
    fn cancel_trips_the_owners_token_and_is_idempotent() {
        let reg = ChatStreamRegistry::default();
        let s = reg.register("u1", "run-1");
        assert!(!s.token().is_cancelled());
        assert_eq!(reg.cancel("u1", "run-1"), Ok(()));
        assert!(s.token().is_cancelled());
        assert_eq!(reg.cancel("u1", "run-1"), Ok(()));
    }

    #[test]
    fn another_users_run_is_an_error_and_trips_nothing() {
        let reg = ChatStreamRegistry::default();
        let s = reg.register("u1", "run-1");
        assert_eq!(reg.cancel("u2", "run-1"), Err(CancelError::NotFound));
        assert!(!s.token().is_cancelled());
        // Indistinguishable from an unknown run.
        assert_eq!(reg.cancel("u2", "nope"), Err(CancelError::NotFound));
        assert_eq!(reg.cancel("u1", "nope"), Err(CancelError::NotFound));
    }

    #[test]
    fn the_entry_is_removed_on_every_ending() {
        let reg = ChatStreamRegistry::default();
        // Completion: the run finishes and drops its handle.
        let s = reg.register("u1", "done");
        assert_eq!(reg.live_count(), 1);
        drop(s);
        assert_eq!(reg.live_count(), 0);
        // Cancellation then drop.
        let s = reg.register("u1", "cancelled");
        reg.cancel("u1", "cancelled").unwrap();
        drop(s);
        assert_eq!(reg.live_count(), 0);
        // A task that is dropped mid-flight (clones in a spawned task).
        let s = reg.register("u1", "aborted");
        let s2 = s.clone();
        let task = std::thread::spawn(move || {
            let _held = s2;
        });
        task.join().unwrap();
        assert_eq!(reg.live_count(), 1, "one clone is still held");
        drop(s);
        assert_eq!(reg.live_count(), 0);
    }

    #[test]
    fn cancel_after_the_stream_ended_is_a_no_op_for_its_owner_only() {
        let reg = ChatStreamRegistry::default();
        drop(reg.register("u1", "run-1"));
        assert_eq!(reg.cancel("u1", "run-1"), Ok(()));
        assert_eq!(reg.cancel("u2", "run-1"), Err(CancelError::NotFound));
    }

    #[test]
    fn tombstones_are_bounded() {
        let reg = ChatStreamRegistry::default();
        for i in 0..(TOMBSTONES + 10) {
            drop(reg.register("u1", &format!("run-{i}")));
        }
        assert_eq!(
            reg.cancel("u1", "run-0"),
            Err(CancelError::NotFound),
            "the oldest ended run has been forgotten"
        );
        assert_eq!(reg.cancel("u1", &format!("run-{}", TOMBSTONES + 9)), Ok(()));
        assert!(reg.lock().ended.len() <= TOMBSTONES);
    }

    #[test]
    fn an_older_handle_dropping_does_not_remove_a_newer_registration() {
        let reg = ChatStreamRegistry::default();
        let old = reg.register("u1", "run-1");
        let new = reg.register("u1", "run-1");
        drop(old);
        assert_eq!(reg.live_count(), 1);
        reg.cancel("u1", "run-1").unwrap();
        assert!(new.token().is_cancelled());
    }

    fn heard(reg: &ChatStreamRegistry) -> Arc<Mutex<Vec<serde_json::Value>>> {
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = events.clone();
        reg.set_emitter(move |p| sink.lock().unwrap().push(serde_json::to_value(p).unwrap()));
        events
    }

    fn a_local(reg: &ChatStreamRegistry, user: &str, run: &str) -> ChatStream {
        reg.register_local_reply(user, run, &CancellationToken::new(), Instant::now())
    }

    fn done(outcome: StreamOutcome) -> StreamEnd {
        StreamEnd {
            outcome,
            personal_flagged: false,
            audit_unavailable: false,
        }
    }

    #[test]
    fn a_snapshot_holds_the_words_so_far_for_the_owner_alone() {
        let reg = ChatStreamRegistry::default();
        let events = heard(&reg);
        let stream = a_local(&reg, "u1", "r1");
        assert!(reg.snapshot("u1", "r1").is_none(), "nothing started yet");
        let sink = ReplySink::new(stream.clone(), "s".to_owned());
        sink.start();
        assert_eq!(reg.snapshot("u1", "r1").unwrap().text, "");
        assert_eq!(stream.first_words_ms(), None);
        sink.delta(0, "Hel");
        sink.delta(1, "lo");
        let snap = reg.snapshot("u1", "r1").unwrap();
        assert_eq!((snap.text.as_str(), snap.next_seq), ("Hello", 2));
        assert!(stream.first_words_ms().is_some());
        assert!(reg.snapshot("u2", "r1").is_none());
        assert!(reg.snapshot("u1", "other").is_none());

        sink.end(&done(StreamOutcome::Complete));
        let kinds: Vec<(String, u64)> = events
            .lock()
            .unwrap()
            .iter()
            .map(|e| {
                (
                    e["event"]["type"].as_str().unwrap().to_owned(),
                    e["seq"].as_u64().unwrap(),
                )
            })
            .collect();
        let want = [("start", 0), ("delta", 0), ("delta", 1), ("end", 2)];
        assert_eq!(kinds, want.map(|(k, n)| (k.to_owned(), n)));
    }

    #[test]
    fn a_second_start_clears_the_words() {
        let reg = ChatStreamRegistry::default();
        let stream = a_local(&reg, "u1", "r1");
        let sink = ReplySink::new(stream, "s".to_owned());
        sink.start();
        sink.delta(0, "first");
        sink.start();
        let snap = reg.snapshot("u1", "r1").unwrap();
        assert_eq!((snap.text.as_str(), snap.next_seq), ("", 0));
    }

    #[test]
    fn nothing_is_sent_while_the_key_is_gone_and_the_words_are_kept() {
        let reg = ChatStreamRegistry::default();
        let events = heard(&reg);
        let sink = ReplySink::new(a_local(&reg, "u1", "r1"), "s".to_owned());
        let other = ReplySink::new(a_local(&reg, "u2", "r2"), "s".to_owned());
        sink.start();
        reg.mute_user("u1");
        sink.delta(0, "quiet");
        sink.end(&done(StreamOutcome::Complete));
        assert_eq!(events.lock().unwrap().len(), 1, "the start only");
        other.start();
        assert_eq!(events.lock().unwrap().len(), 2, "another account is heard");
        // Another account's question does not unmute, the owner's does.
        assert!(reg.snapshot("u2", "r1").is_none());
        sink.delta(1, " still");
        assert_eq!(events.lock().unwrap().len(), 2);
        assert_eq!(reg.snapshot("u1", "r1").unwrap().text, "quiet still");
        sink.delta(2, " here");
        assert_eq!(events.lock().unwrap().len(), 3);
    }

    #[test]
    fn the_words_are_gone_when_the_run_drops_its_handle() {
        let reg = ChatStreamRegistry::default();
        let events = heard(&reg);
        let stream = a_local(&reg, "u1", "r1");
        let sink = ReplySink::new(stream.clone(), "s".to_owned());
        sink.start();
        sink.delta(0, "words");
        drop(stream);
        assert_eq!(reg.live_count(), 1, "the sink still holds it");
        drop(sink);
        assert_eq!(reg.live_count(), 0);
        assert!(reg.snapshot("u1", "r1").is_none());
        assert_eq!(events.lock().unwrap().len(), 2);
    }

    /// The app sends reply words to the main window alone, and stops sending
    /// them when the account's key leaves.
    #[test]
    fn the_app_sends_reply_events_to_the_main_window_and_mutes_on_key_leave() {
        let main: String = include_str!("../main.rs").split_whitespace().collect();
        assert!(main.contains(
            "handle.emit_to(\"main\",quietrabbit_lib::chat_stream::MESSAGE_DELTA_EVENT,"
        ));
        assert!(main.contains("on_key_leave(move|left|streams.mute_user(&left.user_id))"));
        let here = include_str!("mod.rs")
            .split("#[cfg(test)]\nmod tests")
            .next()
            .unwrap();
        assert!(!here.contains(".emit("), "no broadcast of reply words");
    }

    #[test]
    fn payload_debug_never_prints_text() {
        let p = MessageDeltaPayload {
            focus_run_id: "r".to_owned(),
            action_id: "s".to_owned(),
            seq: 3,
            event: DeltaEvent::Delta {
                text: "secret reply".to_owned(),
            },
        };
        let shown = format!("{p:?}");
        assert!(!shown.contains("secret"), "{shown}");
        assert!(shown.contains("delta_len"));
    }

    #[test]
    fn payload_wire_shape() {
        let p = MessageDeltaPayload {
            focus_run_id: "r".to_owned(),
            action_id: "s".to_owned(),
            seq: 0,
            event: DeltaEvent::Delta {
                text: "hi".to_owned(),
            },
        };
        assert_eq!(
            serde_json::to_value(&p).unwrap(),
            serde_json::json!({"focus_run_id":"r","action_id":"s","seq":0,
                "event":{"type":"delta","text":"hi"}})
        );
        let e = MessageDeltaPayload {
            event: DeltaEvent::End {
                outcome: StreamOutcomeWire::Cancelled,
                personal_flagged: true,
                audit_unavailable: false,
            },
            ..p
        };
        assert_eq!(
            serde_json::to_value(&e).unwrap()["event"],
            serde_json::json!({"type":"end","outcome":"cancelled",
                "personal_flagged":true,"audit_unavailable":false})
        );
    }
}
