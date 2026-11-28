---
paths:
  - "src-tauri/src/moving_day/**"
  - "src-tauri/src/auth/export_password_slot.rs"
  - "src-tauri/src/persistence/export_event_store*.rs"
  - "src-tauri/src/persistence/persona_import_alias_store*.rs"
  - "src-tauri/schema/keys_007.sql"
  - "src-tauri/tests/moving_day_age_interop.rs"
  - "src-tauri/tests/fixtures/moving_day/**"
---

## Moving Day: the export file and its account support (items.id=966, decisions.id=971 to 975)
Built: the file format and the account support. NOT BUILT: any command, screen, the export run, import
(items.id=971, 974, 975). Nothing in the app reaches this code until 971 adds a command.

THE FILE-FORMAT SPECIFICATION is a separate, unpublished document kept outside this repository. This
repository is public: DO NOT ADD IT (decisions.id=973). No reader is built.

### Code map
- moving_day/container.rs: bytes in, bytes out. A preamble line, then an age v1 passphrase file.
  probe, seal, open; four open states.
- moving_day/payload.rs: the model, the rules (check), encode, decode, write, read.
- moving_day/render.rs: the readable text.
- moving_day/export_password.rs and auth/export_password_slot.rs: the password check and its slot.
- schema/keys_007.sql, persistence/export_event_store.rs, persona_import_alias_store.rs.

### The container
- ONLY age's passphrase (scrypt) functions. The deny.toml ignores for RUSTSEC-2026-0387 and -0374
  rest on that, and a source scan pins it. RECHECK BOTH on any age bump, any new age API, or any new
  use of crypto-bigint 0.5.5 or basic-toml. age is pinned exactly.
- NEVER REGENERATE a file under tests/fixtures/moving_day/ except for a new format version. If one
  stops opening, files users already made stop opening.
- The age header must end within 4 KiB, checked before age parses it: age 0.12.1 re-reads the header
  after every line, so its cost grows with the square of the length. Do not remove the bound.
- The work factor written is fixed and the accepted maximum is pinned. Nothing is returned before the
  stream is read to its end.
- tests/moving_day_age_interop.rs runs the stock `age` tool both ways. It skips without `age` and
  `expect`, except with QR_REQUIRE_STOCK_AGE=1 (CI's check job).

### The payload
- Only the last two lines are read. The two-line framing, the marker and the top-level integer
  format_version are FROZEN. Version 1 is strict: ANY format change, an added field included, raises
  the version.
- Writer and reader run one set of rules (payload::check). No rule is tighter than the store: free
  text has no cap of its own and no banned character, because an export must carry what the app holds.
- SECTION AND FACT IDS ARE UNTRUSTED TEXT of any length: persona share and sync copy the sender's ids.
  Never use one as a path or print one. Persona ids and the export id stay narrow (narrow_id).
- Text is exact in the data. WHOEVER SHOWS A FILE'S TEXT MUST NEUTRALISE control and direction
  characters; render.rs does it for the readable part only.
- render.rs's `wording` block is the one home of the readable text's fixed words. They are placeholders
  (items.id=977) and must be final before an export ships. Changing them is not a format change.
- A device is never unowned: focus_subject requires owner_focus.
- No error or Debug output carries content or an id.

### keys_007 (in the account's encrypted integration_keys.db)
- integration_keys.db is migrated at EVERY open, sign-in included: a failing migration blocks the
  account. keys_007 is creation only. items.id=633 folds it into the keys baseline.
- Tables hold ids, times and counts. NO CONTENT COLUMN, ever.
- export_event_store is append-only (a scan). Times are fixed-width UTC so text order is time order.
  The tie-break is rowid: if any code ever compacts integration_keys.db (VACUUM), add a sequence
  column first.
- persona_import_aliases has no foreign key to persona_registry on purpose (upsert_conn is INSERT OR
  REPLACE). persona_registry_store::delete_conn removes the aliases pointing at a Persona.
- A lookup is not proof: the caller checks that the target exists and the user is a member.
- No new file or DbPurpose, so key rotation carries these tables with the database.

### The export password
- check_and_hold is the ONLY way a password enters the slot. Order: one at a time, drop any held
  password, the account password rules, verify_password, hold only if the generation is unchanged.
- EVERY SUBMIT THAT GETS AN ANSWER ABOUT THE ACCOUNT WRITES EXACTLY ONE auth_failures ROW, a match
  included (this amends decisions.id=856 for export). A submit the rules reject is not counted. If the
  row cannot be written there is no answer. A password that opens the account is "the same" whatever
  data key it gives.
- THE LOCKOUT IS NOT BUILT (items.id=632), so guessing is unlimited until it is, and the export ships
  after it. 632 must put its threshold and lock writing inside record_failed_attempt, count and lock in
  one transaction, count every row, and reset only on a successful sign-in.
- The one-at-a-time guard serialises export checks only, and releases on every exit.
- The slot is emptied by KeyRegistry::clear (every lock), replace, the next submit,
  drop_export_password and take. A held or taken password has NO Debug and NO Clone (Zeroizing's own
  Debug prints the text), and nothing that touches it logs. There is no maximum age.
- A lock cannot reach a copy already taken: ask is_export_password_current before each step that
  matters.
- NOT ZEROIZED: Argon2's working memory (the crate feature is off for every derivation,
  items.id=980) and the command's incoming message. Not verified: scrypt's internal buffers.

### What items.id=971 and 974 must do
- 971: take the password with take_export_password (no command argument carries it to the run). Check
  it is still current before each Persona and before the final rename, else delete the temporary file.
  drop_export_password on cancel, error and leaving the step. Wrap the command's password argument in
  Zeroizing at once.
- 971: write under a random temporary name beside the destination. Never name the export .db, .enc,
  .db- or .enc. and refuse saving inside the app's data folder: key rotation reads such names as
  encrypted files it does not know and stops.
- 971: record the export event only after the file was reopened, checked and put in place, on a
  one-shot persona_registry_store::open connection.
- 971: send no Persona type when the registry entry is missing (the store's "standard" would be a
  silent default). Use CopiedFrom::of, and valid_from falls back to created_at.
- 974: import creates a new Persona id and records the file's id as an alias; "add to existing" is
  remembered too, and the user sees which Persona was found and can change it. Treat all file text as
  hostile; apply the device owner allow-list.

### Open before the format ships
Timing and memory of scrypt work factors 18 and 19 on minimum hardware, and what happens if the
allocation fails; the RUSTSEC-2026-0387 reachability claim on a linked binary (it rests on source
reading); Windows and macOS interop, at the release gate.
