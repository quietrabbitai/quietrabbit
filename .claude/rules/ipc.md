---
paths:
  - "src-tauri/src/commands/**"
  - "src-tauri/src/ipc.rs"
  - "frontend/src/bindings.ts"
---

## Rust/Tauri Architecture

### Tauri IPC command conventions
IPC surface defined in HANDOFF_IPC_SURFACE.md — read before building any IPC layer.
Command count grows regularly (20 groups as of 2026-08-29) -- do not rely on a
stated number here; count `commands::` entries in src-tauri/src/ipc.rs's
specta_builder() for the current live surface.
All command structs derive Serialize, Deserialize, specta::Type.
TypeScript types via tauri-specta (2.0.0-rc.25).
Run type export after any command struct change.
Raw PersonalTrack values never cross into IPC response layer.
Tauri event listeners must be explicitly detached on SPA view unmount.

### Session and Persona guard (items.id=638, decisions.id=855)
- WHO THE CALLER IS COMES FROM THE KEY REGISTRY. No command takes a user_id from the webview:
  no user_id argument, and a request struct's user_id is `#[serde(skip)]`, filled from
  `auth::session::require_session` before anything else.
- Every registered command calls require_session, or takes a writer lease and propagates its
  error with `?`, unless listed in SESSION_EXEMPT (commands/session_guard.rs). A new entry
  needs a reason and Chat-PM sign-off (`signed_off: false` until then; a test pins the list).
  A command that takes KeyRegistry only for the check also goes in COMMAND_EXEMPT in
  auth/writer_gate.rs.
- Every persona_id, argument or request field (an Option one when present), goes through
  `require_persona_of` / `check_persona`: a canonical UUID that the account is a member of.
  Malformed, missing and foreign all answer persona_not_found; a failed lookup answers
  persona_lookup_unavailable. Path builders keep their wider segment rule.
- Debug rig only: open_cloud_chat_panes, set_active_pane and set_pane_layout have
  `*_unguarded` bodies, because the rig drives panes logged out. After a sign-out or lock the
  webview's hide calls are refused; session_hygiene's on_key_leave hook closes every pane.
- Friction gate: update_focus_settings puts a nonce in FrictionGateDetail
  (commands/friction_nonce.rs: in memory, 10 minutes, newest only, bound to the account,
  Persona, Focus and the three gate fields). ANY submit_friction_gate_decision attempt uses
  it up, so the frontend closes the confirmation on a failed answer.
- Key material: key_hex, GroupKeyRegistry::key_hex_for, personal_key_hex and the session key
  are Zeroizing<String>; sharing_private_key is Zeroizing<[u8; 32]>. A registry closure never
  returns a raw key field, bare or in a tuple. Residual, pinned by a scan test:
  registry::unwiped_copy sites (run state, disclosure logger). Also not wiped: sqlx's PRAGMA
  text, IPC buffers, the mnemonic in the response, and by-value key parameters and locals
  (finish_login, install_session, accept_invitation).
- Error text: codes many commands can return get copy in frontend/src/i18n/sharedErrorText.ts,
  and every error render outside the sign-in screens passes through it (its test).

### Crisis lines on a refused send (items.id=1105, decisions.id=607 addendum of 2027-01-01)
- When the detector fires on the fresh message and the send is refused, or cannot start, for any
  reason, the person sees crisis::resource_block() with the refusal. send_message, submit_focus_run
  and send_api_chat_message are each ONLY `crisis::detect` followed by
  commands/crisis_refusal.rs with_crisis_block() around `<name>_body`. Put new work and new
  refusals in the body. A test there pins the three commands exactly and that a body has no other
  caller. A new command that takes a fresh message and starts a run or a reply is built the same way.
- The error string is `error`, then CRISIS_BLOCK_MARK, then the block. An Ok answer (API Chat's
  ReviewRequired too) is untouched. Nothing about a detection is logged, stored or evented.
- The screen calls heldSends.splitRefusal BEFORE it compares or shows an error from these commands.
  ChatPane shows the block as its own alert outside the scrolling transcript (the open plan chooser
  can shrink that to nothing), cleared as the next send starts. The collapsed strip does not show it.
  submit_focus_run and send_api_chat_message have no frontend caller yet: one must split too.
- answer_typed_draft_check (commands/draft_check.rs), which ChatPane calls before send_message
  while a draft check is open, runs the detector FIRST and answers Ok(None) when it fires: such a
  message is never a typed answer, and send_message gives it the handling above.

### Crisis lines on a reply that ends without an answer (decisions.id=607 addendum 2)
- ONE RULE, in finalize_chat_reply, just before the row is written (so every ending and every arm
  above it passes): if the text about to stand in the row lacks crisis::resource_block() and the
  message the reply ANSWERS fires the detector, the block is added, once
  (crisis_refusal::reply_with_crisis_block). The message is message_store::answered_message, the
  last user turn saved before the reply row, never the chat's newest: a crash, a resume and the
  sweep carry no detection of their own. is_error, reply_status and History are as for that ending.
- A row that is only a park or spend code gets the block IN ITS PLACE: the screen knows such a row
  by its whole text and hides it.
- The block in a non-error row is history like any reply text (build_conversation_prompt), as with
  the flagged replies saved before this. A failure sentence with the block is an error row and is not.
- A Focus run has no chat row: fail_run and stopped_result send the block on run-status-update
  (lifecycle emit_ended), only for a run started with the flag (not a resumed one).
- THE APP CLOSED DURING A REPLY: no finalize ran, the row is empty. The next sign-in runs it
  (commands::messages::finish_cut_off_replies, called by recover_interrupted_runs after the demote).
  The empty row picks it, then lifecycle::cut_off_ending says how the run ended: a run the person
  cancelled is marked stopped, a saved answer is shown, anything else that ended gets the failure
  text. A parked run (awaiting_user, awaiting_schedule) and a live one are left alone. A paused run's
  row with words, or stopped before any, only gains a missing block, without a log line. Which rows
  are taken up, the count and the step's own logs never depend on the detector.
- A stopped reply is marked `cancelled` AFTER its block is written, so an ending cut short leaves a
  row that is still taken up.
- NOT covered: a run with no reply row (a Focus run, or the app closed before the row was made); the
  app closing in the moment between a run parking at awaiting_user and its reply being written; words
  shown by a run whose last status was already written; and a parked run that was resumed and then
  cut off, whose row still holds the text it parked with.

