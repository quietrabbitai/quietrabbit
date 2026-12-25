---
paths:
  - "src-tauri/focus_specs/writing-assistant.json"
  - "src-tauri/schema/shared_048.sql"
  - "src-tauri/schema/outputs_020.sql"
  - "src-tauri/schema/shared_056.sql"
  - "src-tauri/src/conductor/seeding.rs"
  - "src-tauri/src/conductor/go_ahead.rs"
  - "src-tauri/src/conductor/store_writer.rs"
  - "app/core_artifacts/focuses/writing-assistant.focus"
  - "src-tauri/src/conductor/sections.rs"
  - "src-tauri/src/conductor/check_block.rs"
  - "src-tauri/src/conductor/document_raise.rs"
  - "src-tauri/src/conductor/writing_assistant_tests.rs"
  - "src-tauri/src/conductor/model_block/elicit.rs"
  - "src-tauri/src/persistence/document_session_store.rs"
  - "src-tauri/src/commands/document_session.rs"
  - "src-tauri/src/commands/document_raise.rs"
  - "src-tauri/src/conductor/library_sources.rs"
---

## Writing Assistant (items.id=903, decisions.id=941 point 1, 942, 944, 947, 963)
An end-stage Focus made only of blocks and configuration. Every step is LOCAL in this item:
EXTERNAL_MODEL_BLOCKS_ALLOWED is false (items.id=913), so the document privacy flag and the
one-document raise are built, audited and read, but can send nothing out until 913.
- SOURCE OF TRUTH: src-tauri/focus_specs/writing-assistant.json, validated through the real
  loader and emitted by focus_dev as schema/shared_056.sql (data only, DELETE then INSERT, with hand-appended capability cells at its
  end). The earlier shared_048.sql removed
  the shared_038 rows, the external draft_writing step that named {user_input} among them). Edit the
  spec and emit again; the drift test checks the header hash. The .focus file is display metadata
  plus ONE local step (the fallback, and the stricter-tier cross-check keeps its max_routing_tier 2).
- PASSES (each user message is one pass; 39 rows, 216 guard paths pinned, cap 256):
  new document (content_brief absent, not quick, chat not one-time): pc-03 brief, brief_put, a reply
  guarded on the published word (see THE OPENING STEP); one-time chat, not quick (write_mode
  suppressed): cb-12 from the request and cb-13 apply, nothing stored, no brief shown; quick (launch_mode quick, no draft yet): cb-12 from the request,
  the plain advisory cb-06, cb-13 apply, artifact_put working_draft; draft (brief present, no draft,
  not quick or high): cb-12 from content_brief, cb-06 verdict, a second cb-12 and a second check
  (attempt 1) only on `regenerate` and only in medium, the content-free report (artifact_put
  validation_report), cb-13 apply, artifact_put working_draft; revise (a draft exists, not high):
  cb-14 on working_draft with the request, report, apply, store; high: one section per pass
  (cb-12 from next_section, a section report, apply, artifact_append) and, once sections_state is
  done, the revise rows again. A stored value is seen by the NEXT pass only. A new document needs a
  new chat (once working_draft exists every turn revises it).
- LAUNCH: launch_mode (quick, low, medium default, high; high narrows the quality floor to standard)
  is the only guarded launch slot (constraint 5); document_type (six shipped types, personal_note
  default) changes the expansion, never a guard. The rows name essay_section (no sender or context
  fields) and the run's type replaces it, so sender details and writer background are not supplied
  in R1 (B7a).
- CONSTRAINTS PINNED (writing_assistant_tests.rs, lifecycle tests): every step local; {user_input}
  is read only by brief, quick_draft, revise and high_revise (the window byte cap stays deferred);
  no step names {persona_context} or a launch name; no row is guarded on model text; every model
  step resolves on the shipped capability cells in every mode and type, the voice steps park TooWeak
  without their quick_response cells and the brief step without llama3.1:8b. The pass harness runs the real composition,
  seeding, guards, cb-06 and store writers over an encrypted outputs.db with SCRIPTED model outputs:
  no prompt, gate, resolver or provider runs there.
- DOCUMENT LIMIT (ruling 6): working_draft is a pass artifact, capped at 16384 bytes (schema CHECK,
  ARTIFACT_MAX_BYTES). The pass context agrees: the largest curated local window is 8192 tokens and a
  revise pass carries the draft in and out, about 15.6 KB at an ESTIMATED 4 bytes per token.
  artifact_append past the cap publishes too_long and a reply says so; an artifact_put over it fails
  the pass closed.
- OUTPUT ROOM AND CUT REPLIES (G1-2): a model row that rewrites a document names it in its
  requirement (ModelRequirement.rewrites: cb-14 its draft_var, cb-13 apply its input_var). The
  executor grows that row's num_predict to the document's estimated tokens plus the row's own budget,
  capped by what the window has left after the prompt, never below the row's budget
  (executor::output_budget). A reply the provider stopped at the limit is Truncated (NET-9) and its
  TaskStep is marked truncated (kept through checkpoints). While any reply in the pass is marked, an
  artifact_put to working_draft or an artifact_append writes nothing (lifecycle::
  cut_reply_keeps_the_draft): the last whole draft stays. The rule is pass-wide.
- DOCUMENT SESSIONS (outputs_020.sql, document_session_store.rs): one row per chat and Focus:
  document_type, document_privacy_flag (general, personal, medical, financial, legal; a closed enum,
  no CHECK), raised_ceiling and consent_audit_id; no content column. set_privacy_flag is latch-gated
  and CAS; a changed document type voids a raise; the flag is stamped on the saved output
  (outputs.document_privacy_flag). The archive hook and the 30-day store sweep remove rows.
  Command: set_document_privacy_flag (a one-time chat is refused; Chat-PM's rider on items.id=913).
  The user may loosen the flag (it is their label); a flag change never lifts the run above the
  user's or the Focus's ceiling (pinned).
- RUN CEILING: resolve_tier_config takes effective_ceiling(session, run type, focus_settings tier):
  the flag makes it local_only, a one-document raise of THIS type lifts it to the raised tier
  (overriding the flag for this document), then the Focus ceiling clamps. focus_settings is never
  edited. A read failure ends the run start.
- ONE-DOCUMENT RAISE (Path B of decisions.id=942 Q14; conductor/document_raise.rs,
  commands/document_raise.rs): request_document_ceiling_raise checks, on fresh reads and in order,
  protected_persona (persona_type OR focus_profile protected), one_time_chat, no_document,
  above_focus_ceiling, not_a_raise, then returns a challenge: a single-use 128-bit token in memory
  only (RaiseChallenges, cleared at logout or lock), the fixed disclosure fields, a 5 s minimum wait,
  10 min expiry and an earlier raise's time. confirm_document_ceiling_raise refuses an invalid, used,
  foreign or expired token, too_early (the token stays valid) and not_acknowledged, re-checks the
  rules, appends the consent audit row FIRST (personal.db, document_ceiling_raised, document type,
  fixed summary, consent_reference_id = the earlier raise, text version) and writes the raise
  SECOND (set_raise, its only caller). A fault after the audit leaves the ceiling unraised. A raise
  approves no hosted or metered step: the run plan, spend gate, resolver and outbound review do not
  name it (scan). Wording (document.raise_error.*) is placeholder for Chat-BRAND; no screen
  (items.id=912).
- VOICE BY DOCUMENT TYPE (items.id=1059, personal_016.sql): voice_profiles.document_type, NULL = every
  type. types::resolve_voice_rows is the one ordering rule: precedence first, and at one precedence a
  typed row beats an untyped one. The run's type is the `document_type` seed (executor
  run_document_type), never the cb-13 spec's fixed type. The PII scan runs on the chosen values.
  get_voice_profile and any run with no type read untyped rows only. Typed rows are in no persona share,
  view or sync, and sync neither claims nor retires them (the wire struct has no type: sending one needs
  that first). Nothing in the app writes a voice row yet (items.id=909).
- USUAL MODE AND STRATEGY (same item): document_type_preferences in personal.db, keyed by (focus_id,
  document_type), persistence/document_type_preference_store.rs. NO PRODUCTION READER (a scan pins it).
  A remembered strategy may preselect a chooser and never approves a hosted or paid step
  (decisions.id=942 Q3; a plan gate test). Not pf_standing_preferences (the Privacy Filter's).
- LIBRARY SOURCES (items.id=906, conductor/library_sources.rs): set_document_sources and
  get_document_sources store up to five output ids per chat plus the highest sensitivity of any
  source ever chosen there; no text. A source is an undeleted output of this Persona, not a
  protected Focus's, with outputs.content (the encrypted blob is never read). Refused once the chat
  has a brief or a draft, or is one-time. The record is a pass_artifact_store::RecordKind, not an
  ArtifactKind (no bound name, no Focus row writes it). It outlives the 30-day sweep and chat
  archive (archive drops the ids, the level stays).
- SOURCES IN A PASS: seed_pass re-reads each chosen document (deleted or protected: left out and said
  so) and seeds the derived name library_sources_text (at most 6000 bytes, split evenly), read by the
  brief and quick_draft rows. RAW_SOURCE_NAMES_NEVER_EXTERNAL refuses it, and anything derived from
  it, in an external step or a hand-off starter. SIZE: the executor cuts the block so that prompt
  bytes plus num_predict plus 128 fit the chosen model's window (one byte counted as one token, since
  bytes/4 undercounts digits by nearly half). FLOOR: the chat's stored level caps the run at
  local_only from medical up (only the one-document raise lifts it) and every output is saved at
  least at that level, though the source is later gone.
- THE OPENING STEP (items.id=906): pc-03 writes JSON, store_writer brief_put judges it in CODE. The
  model's `missing` and `proceed` are not read. Blank is empty, "null" or "none". No purpose: publish
  need_purpose and ask only that. Else need_recipient (types with needs_recipient), need_points or
  need_both, one fixed question row each. At most 3 questions per chat (RecordKind::BriefQuestions).
  A go-ahead in the latest message (conductor/go_ahead.rs, whole sentences, never a question) or
  the cap: the brief is made from what there is (no points: the purpose; no purpose: the first
  point; neither: `invalid`, the retry row). brief_state's fallback row is brief_ask_both, which is
  why MAX_GUARD_CLAUSES is 5. Its need is task_type structured_output with its own cells
  (llama3.2:3b below_basic, llama3.1:8b standard, qwen2.5:7b none).
- THE RESTATED BRIEF (items.id=906): brief_reply is a store row, brief_show: no model call. It
  records the stored content_brief between phrases.brief.shown_lead and shown_close as the pass's
  reply, so the user is shown what was stored. It reads only (not consent-gated) and fails the pass
  when there is no brief. shown_close promises a correction reaches the draft: the rows below are
  what keeps that true, within the history window.
- THE USER'S MESSAGES IN THE FIRST DRAFT (items.id=906): draft and draft_again end with the
  user's own messages of the window (cb-12 conversation_var, user_input or absent) under
  phrases.draft.conversation_label, so a correction typed after the brief reaches the draft. In
  such a row {user_input} is NOT the folded history: it is those messages alone, verbatim, one
  blank line apart, with no speaker label and no assistant turn ("[User]" was signed on drafts when
  the labels were there). send_message takes them from the stored rows (build_user_messages,
  FocusRun::set_user_messages, never persisted). A RESUMED run reads them back from the stored
  external_input (conversation_fit::from_fold); limit: a line of a message that begins `User: ` is
  then read as a new message and loses that prefix. The draft checks' user_input source is the
  same text, so an assistant line is no longer support. The executor cuts it to the window on a
  local pick only (conductor/conversation_fit.rs: oldest messages first, the newest cut last; it
  never fails a step). High mode's section_draft reads it too, under
  phrases.draft.conversation_section_label, which keeps a section to its own point; section_check
  takes it as allowed text. section_draft's prompt holds the brief, the point and the messages,
  never the working draft, so a long draft takes none of its window. But the window is the last 10
  messages, and each "next" turn adds two: a correction typed after the brief has left it from
  the sixth section on, and those sections are written from the brief alone.
- THE LIVE VIEW (items.id=906): execute() sends a model step's reply to the chat's live view. A
  reply a store writer parses (brief_put's JSON, lifecycle::output_is_parsed_only) is sent as no
  content; the step's name stays. Block rows (the checks) and store writers send nothing; the
  brief_show reply, the draft and voice rows and the fixed reply rows are sent.
- THE SIGN-OFF, IN CODE (items.id=906, conductor/signoff.rs): a whole line of a model reply that
  is only User or Assistant, or one bracketed form beginning with one of them, becomes
  "[Your name]" (any case, spaces around it kept). Applied in execute_once before the reply is
  recorded, for cb-12, cb-13 and cb-14 rows only, so the draft check, a fallback to the unvoiced
  draft, the stored working draft, the saved message and the shown text are all the same. A line
  that is one of the lines of the user's messages in the window (trimmed, any case) stays. Not a
  prompt rule; a store writer (handoff_ingest included) is never changed. CANNOT DECIDE: a line
  the user typed before the 10-message window (a revision of an older draft), a line from a chosen
  Library document, a resumed run's line that began `User: `, and a sign-off asked for in a
  sentence ("sign it User") are replaced. NOT MATCHED: "Sincerely, User" on one line, "**[User]**".
- MEASURED, NOT FIXED (2026-12-23, local models): 12 of 48 medium and 4 of 10 high drafts were
  signed with a label although no prompt held one (the cause is not established; the rule above
  replaces all of them in those saved drafts). A high-mode "## " heading is the brief's point
  verbatim, written by code, so a corrected or left-out value stays in the headings (old value in
  10 of 10 shown drafts, 2 of 10 bodies), and most sections come out as whole letters.
- KNOWN: the model can drop facts the user gave.
- NOT BUILT: hand-off rows (no selector without a second guarded slot or the run plan), brief adjustment
  (items.id=906), a refine step (nothing consumes voice guidance),
  sender details and writer background (B7a), the screens (items.id=902, 912), a full executor run
  with real models (by hand), Windows and macOS.
