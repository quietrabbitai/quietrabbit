---
paths:
  - "src-tauri/src/conductor/privacy/high_risk*.rs"
  - "src-tauri/src/conductor/privacy/invisible.rs"
  - "src-tauri/src/conductor/privacy/gate3*.rs"
  - "src-tauri/src/conductor/privacy/outgoing_review_tests.rs"
  - "src-tauri/src/conductor/web_search/check.rs"
  - "src-tauri/block_data/restricted_fact_kinds.json"
  - "src-tauri/src/persistence/held_fact_store*.rs"
  - "src-tauri/schema/personal_019.sql"
  - "frontend/src/lib/heldDetail*.ts"
  - "frontend/src/navShell/HeldNotice.tsx"
---

## High-risk details check (items.id=972, decisions.id=1012)

### Pass marks (written before the first run; NEVER MOVE ONE TO MAKE A TEST PASS)
- Facts: 20 or more positives per kind, all found. 500 or more negatives (label and value), no hit.
  At most 3% of 10,000 seeded random digit strings of 9 to 19 digits taken for a card.
- Documents: 20 or more planted details per kind inside ordinary letters, all found. 200 or more
  letters without one, carrying phone, date, order, tracking, invoice, serial, IMEI, ISBN, postcode
  and price numbers: no hit.
- Fixtures are invented: published test card and IBAN numbers, made-up values. Never a real person's.

### What exists
`conductor/privacy/high_risk.rs` with its words in `block_data/restricted_fact_kinds.json`. CALLERS:
Export to Word calls check_document and reads kinds() (items.id=1051, library-export.md); saved facts call
held() (below); gate3 and the web search check call locate() (below); imports have none yet. PURE (no I/O,
no model, no log); Findings holds counts only, never a value or a position. locate() gives positions from
the same scan (never stored or logged; a test holds its counts equal to check_document's). Entry points:
check_fact(label, value), check_document(text), locate(text),
Findings::treatment(route) (one exhaustive match over route and class, so no class can be forgotten),
Kind::may_be_denied, and import_sensitivity (J8).
- Number shapes (card: Luhn, brand prefix and that brand's length; IBAN: country length and mod 97; US
  SSN 3-2-4; UK NI; key prefixes) count wherever they stand. Card, SSN and NI are skipped when a serial,
  order, invoice, tracking or similar word NAMES the number ("order number: N", not "my order with N"),
  or stands in a fact's label (not when "card" is there).
- Passport, licence, national ID, visa, bank account: a naming word, then a value with 5 or more digits
  starting within 40 bytes, same sentence and paragraph ("X is my passport number" too). "account" and
  "account number" count in a document only with a bank word within 120 bytes.
- Password, PIN, key: the name, then ':', '=', "is" or "was" and a value; a PIN may follow directly,
  and so may a password that holds a letter and a digit, or four digits, on the same line.
- SEVERAL WORDS (items.id=1087). A password or passphrase after ':', '=', "is" or "was": a quoted one to its
  closing quote on the line; else plain words, one line, until punctuation, a number, a "Name:" or a joining
  word (ENDS_A_PHRASE), 8 words at most (PHRASE_WORDS). One that opens with a NOT_A_SECRET word needs 4
  plain words ("correct horse battery staple"). PIN: equal groups of 1, 2 or 4 digits one space apart, or
  4 or more digit words, 12 digits at most. Counts change only for what was not found before (those two
  openings), so Export to Word's warning gains only those; held() judges a saved fact by label as before.
- Recovery phrase: 12 to 24 list words with a correct checksum, or a run of 12 or more beside
  "recovery", "seed", "mnemonic" or "phrase". Card security code: card wording only.
- SPACES (items.id=1087). Inside a number every white space that ends no line counts like a plain space
  (is_inline_space; the groups of one number may mix them). '\n', VT, FF, NEL, U+2028 and U+2029 are line
  breaks (UAX 14 breaks a line at each): one per gap between groups; '\r' is the other half of CRLF. A US
  number wants both separators alike (dash, space or line break). A PIN stays on its line and a tab or
  '\r' ends it. OUTSIDE A NUMBER too (items.id=1087 P1): the words of a passphrase (up to three characters
  apart; a lone '\r' ends it), the words of a naming label (any white space, '_' or '-', eight characters
  at most), the connectors "is", "was" and "are" (is_inline_space on both sides; "is" may end its line),
  "to" after a password's name, the owner words and "is" of "X is my passport number", a full stop that
  ends a thought, a space inside a quoted passphrase, a fact's label, a multi-word list entry ("sort
  code", has_word) and a private key's BEGIN header. The near distances (NEAR_AFTER, VETO_NEAR,
  BANK_WORDS_NEAR, the phrase label windows) count such a space as one place (back, ahead), so a wide
  space reaches no shorter; ASCII text is measured as before. A test runs the document pass marks with
  every space an NBSP, U+3000 or U+2009.
- INVISIBLE CHARACTERS (items.id=1087 P2, decision D2 (a)): every entry point (check_document, locate,
  locate_all, check_fact, same_detail_key) reads the text without its Default_Ignorable_Code_Points
  (privacy/invisible.rs Folded; a test holds the list equal to regex's \p{Default_Ignorable_Code_Point}).
  Each range maps back to the original and covers the invisible characters inside it, so Keep private
  removes them too. What is visible and neither white space nor a dash still parts a number.
- LINEAR TIME: every rule looks a bounded distance. Never walk to the end of the text from a match.

### Reviews of outgoing text (items.id=1087 part one, decisions.id=1012 addendum of 2026-12-26)
- gate3 raises every hit as a source span when the caller passes KeptPrivate::RemovesSpans: copy (chat,
  Library), the outbound step review, API Chat. StopsContent (a step's promotion) raises none, so no local
  step starts to stop. Category `qr_high_risk:<kind id>`; a span joined with a filter span or saved detail
  takes it, so the whole is one question.
- ASKED EVERY TIME: no fact_key, so no remember box, nothing filed, no saved or earlier release or
  replacement applies. Only an older keep-private does (found through the filter's and saved details in the
  span, and by the digits under account_number and secret).
- THE SAME DETAIL TWICE is one question (items.id=1087). locate_all adds every other place a found value of
  4 characters or more stands, naming words or not (spacing ignored; white space only for passwords, keys,
  phrases; never part of a longer word or number; a place the scan judged keeps its own kind). Spans with
  one kind and one value carry ConsentSpanItem.same_as (a number within the review, no fact_key), which
  reviewGroups.ts makes one row. A span holding more than the detail is asked by itself. Outgoing text
  takes locate_all; Export to Word and held() do not.
- FAILS AS BEFORE: the patterns run after Check 1b and a filter failure, timeout or length refusal blocks
  as before. Off the Privacy Filter path (dev build, no handle) a hit blocks (Check 2c).
- Web search: every hit is removed from the cleaned text; a cleaned text that would still hold one is not
  offered. "As written" still sends it; the record (disclosure_log.search_query) keeps the kind in
  brackets in its place (web_search/open.rs record_text, decisions.id=1012 addendum (10)).
- TIME (release-level, 2026-12-26): scan 3 ms at 128 KiB, 20 ms at 1 MB (letters). A review of 128 KiB
  without the filter: 2 ms with no hit, 60 ms with 20, 0.6 s with 200 (database lookups per span). Over
  128 KiB the Privacy Filter path still refuses.
  Round two (2026-12-26, optimized test build): scan 4 ms at 128 KiB, 19 to 27 ms at 1 MB (letters), 0.43 s
  hostile at 1 MB; reviews as above, also with one value 200 times.
- outgoing_review_tests.rs pins every gate3 caller and every Privacy Filter call. A new one goes there.
- NOT CHECKED: API Chat history replayed from earlier turns, and replies; a turn's own review is the only one.

### Held back on saved facts (items.id=973, decisions.id=1012)
- ONE TEST: high_risk::held(label, value, mark). The mark is entity_facts.restricted (personal_019):
  empty = judged each time, 1 = this computer only, 0 = the user said it is ordinary. A recovery phrase
  is held whatever the mark says. A trigger refuses to lower a 1. A new row for the same (entity,
  field) inherits 1; only release_conn ("It isn't one", "Allow again") and a copy of its row write 0.
- WRITERS of entity_facts are pinned by held_fact_store_tests (source scan). A new writer must decide
  what the mark does. A writer that copies a row copies the mark (dedup, use again).
- SAVING: a typed or confirmed high-risk value is saved, marked and recorded
  (consent_audit_records, high_sensitivity_storage) in one transaction. A secret or card security code
  is not saved (error fact_not_saved:<kind>), unless the user says it is not one (device form only).
  A value the app found (entity_writer) is refused whole for any kind: asking first is items.id=263.
- READERS that send: personal_fact_bridge (not_permitted at both online tiers, so local steps keep it),
  device_seeding (disclosure never, which also changes the resume pin), load_shared_entity_facts (share,
  sync, view sync). A sync neither replaces nor retires a recipient's row marked 1. A NEW READER THAT
  SENDS A SAVED VALUE ANYWHERE MUST CALL held.
- NEVER filter in the context load: fact matching in review must keep seeing held facts.
- THE COPY REVIEW asks about held facts standing in copied text (held_copy.rs, items.id=1087;
  copy-review.md). Not in the step review or API Chat.
- NOT BUILT: "keep on this computer" chosen by the user, saving a secret, Moving Day (971, 974), documents (263).
- NOT JUDGED: section names (a fact "Number" in a section "Passport" is judged by its value and label
  alone), device names at save time, voice profile and group facts.

### Not caught
Labels in other languages; reworded or dotted numbers; a PIN written in pairs; "Order 4111..." or "Parcel 4111..."; a number typed on a provider's own page. Known false alarms: a number or date shortly after
"passport", "ID card" or "bank account" in one sentence; "password is <ordinary word>" outside the
stop list; "The pin is 2031 model". Removing a hit can leave a naming word's letters behind ("GB" of "GB 123456"), and
a password of several words is bounded as below.
Also missed: "licence number" without "driving", a bare "visa N".
Several words, TOO MUCH: "password is sunflower yellow front door" takes all four. TOO LITTLE: a phrase of
words after a first word with a digit or hyphen, one with a joining word ("horse on the hill"), commas or a
line break; three words opening "correct"; one opening "the"; with no ':' or "is"; "PIN 48-21".

### Very large texts
Release build, one core (2026-12-24, Garuda): 1 MB 33 ms (letters), 0.4 s (hostile); 100 MB, the largest
import (commands/ingest.rs MAX_INGEST_BYTES), 2.5 s (letters), 33 s (hostile). Debug is about 8 times slower.
check_document is synchronous. A caller with more than about 1 MB must run it off the async and UI
threads (spawn_blocking) and show that it is working. Do not put a timeout on it that lets an export go
on unwarned: if it is cancelled, treat the text as holding details.
