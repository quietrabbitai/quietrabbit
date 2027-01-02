---
paths:
  - "frontend/src/focusScreen/**"
  - "frontend/src/focusTools/**"
  - "frontend/src/navShell/CloudChatAccessPane.tsx"
  - "frontend/src/navShell/unsentChat.ts"
  - "src-tauri/schema/messages_013.sql"
  - "src-tauri/src/commands/chat_focus_tests.rs"
---

## The generic Focus screen (items.id=902, FOCUS_SCREEN_DESIGN_ITEM506_20261114, PLAN_902)
PARTLY BUILT. Writing Assistant opens, runs and reopens in the chat pane (task 237, below). The
rest of the designed screen (the dock region, the selector row, the settings summary and panel, the
plan state, the trail and the needs-you tray frame) is not built yet.
- A CHAT BELONGS TO ONE FOCUS (messages_013.sql, chats.focus_id; NULL is plain chat). The row is made
  with the first reply (finalize_chat_reply) or at sign-in for a cut-off chat (file_unlisted_chats);
  both take the Focus of the chat's run. While a chat has no row, its first run decides. send_message
  refuses another Focus with chat_focus_mismatch before the turn is saved (refuse_other_focus).
- THE WAY IN (decisions.id=1051 point 5): focusScreen/NewChatMenu.tsx, "New chat". It offers Chat and
  each Focus that is in FOCUSES_WITH_A_SCREEN (focusChat.ts) AND in the Persona. A new Focus screen
  starts by adding its id there.
- SET-UP (D3): FocusSetUp.tsx asks the Focus's first asked choice question and nothing else; words and
  options are shipped data. Nothing is preselected. What is asked follows from get_launch_state: no
  stored answer, or a stale one, asks (also in an old chat whose answers the 30-day sweep took). A
  one-time chat goes on with the defaults. run_change is always null here.
- NOTHING IS SENT UNDER A DEFAULT NOBODY CHOSE: while the question stands, loads or could not be read,
  ChatPane gets sendBlocked (no message box, and handleSend returns first). The question is shown
  inside ChatPane, after its messages.
- CloudChatAccessPane never hides, keys or unmounts ChatPane for a Focus: it holds crisis resources
  (decisions.id=607), the copy review's window and refused texts on their way back to the box.
- "Change" shows only while ChatPane reports the chat fresh (read, empty, nothing being sent, no plan
  chooser open).
- BUILT, backend: get_focus_tool_panels (the tools slot data, launch-questions.md "FOCUS TOOLS
  SLOT"), get_document_settings (launch-questions.md "DOCUMENT SETTINGS READ"), the run_change
  clear contract (a submit with run_change null removes the stored change, design D3 A) and
  RunStatusPayload.skipped_steps (diagnostics only, design D4 C plus A).
- BUILT, frontend: the Focus tools slot (focusTools/, mounted by ChatPane in place of the hard
  CollectionConsentSection mount) and three pure modules in focusScreen/, each with a node test:
  focusScreenState.ts (Set up, Plan, Working, Needs you, Done as one function of the launch state,
  the plan flags, the newest run status and the tray count; an unknown status is Working, never
  Done), trail.ts (finished phases, now, and `next` only when certain, which today's payload never
  makes it; it reads no step count, a test scans for that) and runChange.ts (the whole per-run
  change: only the six visible settings, only shipped step ids, only what differs from usual,
  null when nothing differs).
- RULES THE REST MUST KEEP: never "Step N of M" (decisions.id=946 point 3); sends go through
  send_message, never submit_focus_run (design D5); a plan_required send opens items.id=904's
  StrategyChooser (D1 A was superseded by 904 being built first); features that need items.id=905
  stay hidden (D2 B); step labels and hints are Chat-BRAND's wording (en.json, not yet added; the
  newer labels of decisions.id=965 win: Tone Warm/Balanced/Firm, Pacing Brisk/Balanced/Unhurried).
