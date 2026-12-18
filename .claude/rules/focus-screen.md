---
paths:
  - "frontend/src/focusScreen/**"
  - "frontend/src/focusTools/**"
---

## The generic Focus screen (items.id=902, FOCUS_SCREEN_DESIGN_ITEM506_20261114, PLAN_902)
PARTLY BUILT. What exists is the data and the pure logic the screen needs; the screen itself
(the dock region, the selector row, launch questions, settings summary and panel, the plan state,
the trail and the needs-you tray frame, PLAN_902 steps 5 to 10 and 12) is not built yet.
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
