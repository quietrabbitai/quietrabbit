---
paths:
  - "frontend/src/copyReview/**"
  - "frontend/src/chat/copyDecisions.ts"
  - "frontend/src/chat/ChatPane.tsx"
  - "frontend/src/library/LibraryPane.tsx"
  - "frontend/src/navShell/MyFactsView.tsx"
  - "frontend/src/chat/DeviceLibrary.tsx"
  - "src-tauri/src/conductor/privacy/held_copy.rs"
  - "src-tauri/src/commands/consent.rs"
---

## Copy review: copying saved text (items.id=416, 501, 498, decisions.id=1011)
- COPYING IS SHARING, so it is reviewed. Callers: chat (selection and Copy last response), the
  Library (selection in an open document and Copy document), My Facts and the device library
  (selection, items.id=1087). There is no backend copy command: the
  text goes to request_chat_copy_gate3_review and the frontend writes the clipboard. Imported
  documents follow the same rules.
- A NEW SCREEN uses all four in frontend/src/copyReview/: useCopyReview(personaId, slow),
  CopyReviewNotice, CopyReviewModal (labels.focusContext when the default sentence is wrong) and,
  for selectable text, useCopyGestures (copy event, drag-out, PRIMARY; see transcript-selection).
  Put the window OUTSIDE the guarded element. Drop a pending review with
  reset() when the text it was for leaves the screen.
- THE SCAN (copyReview/savedTextScan.test.ts): every .tsx file stands in one list: guarded, drawn
  inside a guarded screen, unselectable (with its class), a named exception with its reason, or no
  saved text. A new file fails until listed. It does not notice a "no saved text" file that starts
  to show some. A guarded file never writes the clipboard itself: a selection can reach past
  its element, so every copy its guard takes is reviewed.
- ONE COPY, ONE REVIEW: the device library sits inside ChatPane. useCopyGestures leaves a copy event
  another guard has already taken, which reviews the whole selection.
- HELD FACTS (items.id=1087). Every saved fact kept on this computer (high_risk::held) that stands in
  the copied text is asked about: conductor/privacy/held_copy.rs, rows from
  personal_store::list_fact_marks (this Persona only; device, earlier and removed facts included).
  Per (entity, field, value) the active row is judged, else the newest; on a tie held wins. Category
  qr_held_fact, shown "Kept on this computer"; like a high-risk detail it has no fact_key and is
  never remembered, and an earlier keep-private still counts. Matching is NFC and case, and an
  invisible character on either side is read as nothing (carry_scan::occurrences, items.id=1087 P2):
  another space or dash, full-width letters, part of a value and values under 4 visible characters are
  missed; a value inside a longer word is asked about too. API Chat: items.id=744.
- `slow`: the clipboard takes a write only within about 4.9 s of a click. 'fail' (chat) gives up at
  4 s; 'offer' (Library) lets the check finish and asks for one "Copy now" click. copyReviewFlow.ts
  holds the state machine and its node test; it has no React in it.
- KEPT PRIVATE (KeptPrivate::RemovesSpans): the copy goes through with each such detail as [removed]
  and says so, for a remembered answer on a silent Ctrl+C too. When no letter or digit is left
  outside the removed places (copyDecisions.resolveCopyText) nothing is written and the clipboard
  stays as it was.
- SAVED DETAILS (items.id=1089). The Persona's saved city, job title, employer and industry are
  asked about wherever they occur in the copied text, with or without the Privacy Filter
  (carry_scan::saved_detail_hits, passed to gate3 as source spans). All three answers; nothing is
  removed without one. Text match only; a value under 4 characters is missed. A dev build with no
  filter blocks a copy that holds one (Check 2c). Unreadable facts refuse the copy. A remembered
  answer for copies is kept apart from online answers; keep private counts everywhere.
- HIGH-RISK DETAILS (items.id=1087, high-risk-details.md) are asked about every time, never remembered.
- Over 128 KiB the review refuses (gate3 MAX_REVIEW_BYTES); a smaller selection works.
- NOT REVIEWED, ON PURPOSE (Jason): the device library's Edit and Rename boxes (inputs; opened to
  edit that detail); web search text; the review window's originals. UNSELECTABLE instead: collapsed
  chat snippet, chat titles, Board topic names, Library document names, past-chat search.
- The creation-time output scan (lifecycle.rs output()) still runs and nothing reads its pg_scan_*
  columns to decide anything; items.id=1086 removes it. Export is not this review.
