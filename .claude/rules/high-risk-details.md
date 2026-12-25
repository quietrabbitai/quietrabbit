---
paths:
  - "src-tauri/src/conductor/privacy/high_risk*.rs"
  - "src-tauri/block_data/restricted_fact_kinds.json"
---

## High-risk details check (items.id=972, decisions.id=1012)

### Pass marks (written before the first run; NEVER MOVE ONE TO MAKE A TEST PASS)
- Facts: 20 or more positives per kind, all found. 500 or more negatives (label and value), no hit.
  At most 3% of 10,000 seeded random digit strings of 9 to 19 digits taken for a card.
- Documents: 20 or more planted details per kind inside ordinary letters, all found. 200 or more
  letters without one, carrying phone, date, order, tracking, invoice, serial, IMEI, ISBN, postcode
  and price numbers: no hit.
- Fixtures are invented: published test card and IBAN numbers, made-up values. Never a real person's.

### What exists (unit U1 only)
`conductor/privacy/high_risk.rs` with its words in `block_data/restricted_fact_kinds.json`. ONE CALLER:
Export to Word calls check_document and reads kinds() (items.id=1051, library-export.md); treatment, facts
and imports have none yet. PURE (no I/O, no model, no log); Findings holds counts only,
never a value or a position. Callers: check_fact(label, value), check_document(text),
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
- Recovery phrase: 12 to 24 list words with a correct checksum, or a run of 12 or more beside
  "recovery", "seed", "mnemonic" or "phrase". Card security code: card wording only.
- LINEAR TIME: every rule looks a bounded distance. Never walk to the end of the text from a match.

### Not caught
Labels in other languages; reworded or dotted numbers; a PIN written in pairs; "Order 4111..." or "Parcel 4111..."; a number typed on a provider's own page. Known false alarms: a number or date shortly after
"passport", "ID card" or "bank account" in one sentence; "password is <ordinary word>" outside the
stop list; "The pin is 2031 model". Also missed: "licence number" without "driving", a bare "visa N".

### Very large texts
Release build, one core (2026-12-24, Garuda): 1 MB 33 ms (letters), 0.4 s (hostile); 100 MB, the largest
import (commands/ingest.rs MAX_INGEST_BYTES), 2.5 s (letters), 33 s (hostile). Debug is about 8 times slower.
check_document is synchronous. A caller with more than about 1 MB must run it off the async and UI
threads (spawn_blocking) and show that it is working. Do not put a timeout on it that lets an export go
on unwarned: if it is cancelled, treat the text as holding details.
