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
