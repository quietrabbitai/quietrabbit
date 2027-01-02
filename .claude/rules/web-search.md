---
paths:
  - "src-tauri/src/conductor/web_search/**"
  - "src-tauri/src/commands/web_search.rs"
  - "src-tauri/tests/fixtures/web_search_calibration.json"
  - "src-tauri/tests/web_search_filter_unavailable.rs"
  - "frontend/src/webSearch/**"
---

## Web Search (items.id=939, decisions.id=1007 and its two addenda)
QR drafts a search, the user sees the exact text and approves, edits or cancels, and QR opens it in
DuckDuckGo in the system browser. QR reads and stores no results. No key, account or cost. QR chat
(Focus quiet-rabbit-chat) only.
- PATH. send_message cancels any detection, then after a saved ordinary reply (status awaiting_feedback,
  no crisis flag on the turn) detect.rs runs in its own task: intent call, ceiling, private-detail check,
  card. web-search-card (persona_id, context_key, no text) tells the webview to fetch it.
- ON OR OFF. The ceiling is the stored max_permitted_tier of this Focus (search_allowed), not its own limit,
  which is local. The person sets it in Your Focuses, "Offer web searches" (OFFER_VALUES, items.id=580 with 400).
  One that can't be read stops the search too, with its own line (detect::held_back, all three places): never
  say "turned off" when that is not known.
- DETECTION MODEL. The model that wrote the reply, and only if it is in intent::CALIBRATED_MODELS
  (llama3.1:8b) with no provider id. Any other or unknown model: nothing, silently. Never load a second
  model. Same num_ctx as the reply, or Ollama reloads. Adding a model or changing PROMPT needs the
  60-case calibration again (at least 80% found, at most 10% false cards; web_search/measure.rs).
  llama3.2:3b failed it (29 and 18 false cards of 30).
- INPUT. The user's own last three turns; a latest message over 1,000 characters skips; earlier ones are
  cut to 1,000. A crisis-flagged turn among the three is left out, with no older one in its place
  (decisions.id=1007 addendum 3; the local check is repeated, nothing is stored). Output is one line, NONE or "SEARCH: text"; anything else is no card.
- CANCEL (approval::WebSearchStore, one process-global store). The detection holds no writer lease (it
  writes nothing). It is aborted by a new message (send_message, send_api_chat_message, submit_focus_run,
  resume_run), a left or archived chat, every lock (idle_timeout::lock_session) and writer_gate::begin_drain.
  An epoch counter stops a late detection from starting or publishing. A new lock or clear path must call it.
- CHECK (check.rs). Privacy Filter spans, every current entity_facts value and the high-risk patterns
  (high-risk-details.md). Fails closed in debug
  builds too: no filter, a failure or unreadable values give a one-line notice and nothing to send. Only
  the filter's types, saved values and the patterns are caught (a health topic with no name is not), and a saved
  value under 4 characters is not matched (carry_scan::MIN_VALUE_CHARS). INVISIBLE CHARACTERS
  (items.id=1087 P2): address.rs normalize removes every Default_Ignorable_Code_Point
  (privacy/invisible.rs) before both checks, a joiner between two letters excepted, and the saved
  values pass through it too, so the card shows what is sent and a detail hidden among them is caught.
- CEILING. focus_settings(persona, quiet-rabbit-chat).max_permitted_tier. local_only or unreadable: one line, no
  search; checked again at open. The .focus max_routing_tier is not read here (it would forbid all).
- APPROVAL. Memory only, single use, per user, Persona, chat and run. No command takes an address, and
  answer_web_search takes an id and a button, not text. An edit is checked again and becomes a new offer.
- ADDRESS. address::search_address is the only producer: https://duckduckgo.com/?q= only (no t= tag).
  Opening goes through provider_credentials::opener (a scan pins that only it asks the OS).
- RECORD. The disclosure row is written before the browser opens; no row, no open. disclosure_log.
  search_query (personal_015) keeps the approved text: a RECORDED EXCEPTION to the "no raw value in the
  disclosure log" rule, for this column only. Its high-risk details are NOT kept: each is stored as its
  kind in brackets ([card number]), in DbSearchLog, the one writer (items.id=1087, decisions.id=1012
  addendum (10)); what opens is unchanged. A check that cannot run writes no row, so nothing opens. Rows
  written earlier are not rewritten. A launcher that starts and then fails is not detected, so
  Copy is always shown.
- THE CARD AND THE TRANSCRIPT. The card shortens the transcript. ChatPane's ResizeObserver keeps a
  transcript that showed its end at its end (webSearchRules.keepsEnd) and leaves a scrolled-up one.
- NO LOG carries a search or a message (a scan in open.rs; the measure test checks a marker).
