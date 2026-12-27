---
paths:
  - "frontend/src/copyReview/**"
  - "frontend/src/chat/copyDecisions.ts"
  - "frontend/src/chat/ChatPane.tsx"
  - "frontend/src/library/LibraryPane.tsx"
  - "src-tauri/src/commands/consent.rs"
---

## Copy review: copying saved text (items.id=416, 501, 498, decisions.id=1011)
- COPYING IS SHARING, so it is reviewed. Callers: chat (selection and Copy last response) and the
  Library (selection in an open document and Copy document). There is no backend copy command: the
  text goes to request_chat_copy_gate3_review and the frontend writes the clipboard. Imported
  documents follow the same rules.
- A NEW SCREEN uses all four in frontend/src/copyReview/: useCopyReview(personaId, slow),
  CopyReviewNotice, CopyReviewModal (labels.focusContext when the default sentence is wrong) and,
  for selectable text, useCopyGestures (copy event, drag-out, PRIMARY; see transcript-selection).
  Add the screen to the callers list in chat/transcriptDragOut.test.ts. Drop a pending review with
  reset() when the text it was for leaves the screen.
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
- NOT REVIEWED: My Facts and the device library (items.id=1087); web search text and the review
  window's originals stay copyable (Jason); collapsed chat snippet and titles.
- The creation-time output scan (lifecycle.rs output()) still runs and nothing reads its pg_scan_*
  columns to decide anything; items.id=1086 removes it. Export is not this review.
