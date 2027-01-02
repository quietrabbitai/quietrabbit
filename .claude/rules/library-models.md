---
paths:
  - "src-tauri/src/providers/library_model_name.rs"
  - "src-tauri/src/providers/pin_set*.rs"
  - "src-tauri/src/persistence/user_local_model_store*.rs"
  - "src-tauri/schema/keys_008.sql"
  - "src-tauri/src/providers/registry_manifest*.rs"
  - "src-tauri/src/commands/library_model_preview*.rs"
---

## User-added library models (items.id=1040, decisions.id=1001)
Built (items.id=1061): the name parser, the per-user store and the pin set the pin checks
read. Built (items.id=1062): the manifest request and the preview command. NOTHING WRITES A
ROW, so no added model exists yet. Not built: pull, listing, removal of the blob and any
screen (items.id=1062 to 1066).

### Names
- providers/library_model_name.rs is the only way to make a LibraryModelName, so anything
  taking one has a checked `name:tag`. Re-parse a name read from anywhere.
- name[:tag], "library/" stripped, default tag "latest", each part starts with a letter or
  digit and holds letters, digits, . _ - . At most 128 bytes written out.
- The name part is lower case only. The TAG may hold capitals (q4_K_M).
- Ollama 0.40.19 treats names that differ only in case as one model (checked in source and a
  run), so LibraryModelName's Eq, Ord and Hash ignore case and as_str keeps the spelling.
  A curated tag in another case becomes the compiled spelling.
- /api/tags lists the spelling of the FIRST pull (typed spelling on a fresh pull), which on a
  shared install may be another user's. Any check against a listing, and any pin lookup
  (B0), must compare ignoring case, never the strings as they are.
- The curated OCR model is namespaced and is refused here: reach it through OCR_MODEL_TAG.
- A refusal logs its kind and the input's byte length, never the input (a pasted URL or
  key must not reach the log).

### The preview (commands/library_model_preview.rs)
- One click, one request: the manifest (providers/registry_manifest.rs). It shows Ollama's
  registry the name and the user's address, so the screen says so BEFORE the click. Nothing
  in the background calls it; a source test lists the only caller.
- NO LICENCE TEXT (decisions.id=1052 addendum): the screen has a link to the model's page,
  opened by open_library_model_page, and one sentence. Do not bring back a licence request.
- A refusal is a code (library_model_*, library_registry_unreachable); the screen has the words.
  A name the app has a pin for is refused before any request.
- Space: more than size x 1.1 + 2 GiB free, on the disk of the models folder. Fit: estimated
  from the size alone (recommendation::band_from_size); too_large warns and does not refuse.
- A NAME WITH A SECOND MAC BUILD: the registry answers a list, which is refused
  (library_model_unreadable), or one build while a Mac fetches another. The pull
  (items.id=1063) must settle that before it pins what it got.

### The pin set (providers/pin_set.rs)
- pin_for(tag) is what every pin check asks. A compiled pin wins: a name the app has a pin
  for, in any spelling, never reads a user row, and only the app's own spelling has a pin.
  SEARCH_MODEL_TAG is such a name although the parser accepts it. So is the earlier name of a
  renamed model (curated_models::RENAMED_MODELS): it has no pin at all, and no account's row is
  read for it, because the start-up pass may remove that name from the disk.
- The signed-in account's pins are one process holder. commands/auth.rs install_session
  reads them after the key is in the registry. KeyRegistry clear() and replace() empty it
  under the slot lock, and only KeyRegistry::open_user_pins (same lock) gives the ticket a
  fill needs, so a read that ends after a lock is dropped. Never open or fill it elsewhere.
- Not filled, or a failed read: compiled pins only. A new caller that writes or removes a
  row (Add model, remove) must load the pins again.
- A run that goes on after a lock finds no added pin from then on, so its later calls to an
  added model are refused.
- A user's model name is never logged: a line that can see one uses pin_set::log_name. Only
  ollama_client's pin and unload lines do today; items.id=1062 must check every line that
  prints a model id before an added model can be chosen.
- Outside the set, on purpose: pull_model's allowed names, the resolver, the recommendation
  engine, fallbacks, local_model_reconcile (shared.db rows), and meaning.rs's mark.

### Store (keys_008.sql, integration_keys.db)
- Both key columns are COLLATE NOCASE: one pin and one speed per model, first spelling kept.
- user_local_models: pin is 64 lower case hex, the same form as PINNED_MODEL_DIGESTS; the
  store strips a "sha256:" prefix. A row means a verified pull, so there is no unpinned row.
- Trust on first use: a second, different pin is PinChanged and the row is unchanged.
  remove_conn is the only reset; it also deletes that model's speed, and only for an added
  model (a curated model's speed stays).
- model_speed holds curated and added models. samples_json is at most 4096 characters; its
  shape is items.id=1064's (providers/model_speed.rs: version 1, the last 20 calls, five
  numbers each; anything else reads as no samples). The executor adds a sample after each
  finished local step (8 reply tokens or more), best effort, in one BEGIN IMMEDIATE.
- Never a row of shared.db providers. No command yet: a writer must hold a writer lease.
- Key rotation and restore re-key the file whole. Moving Day does not carry these rows
  (its payload is Personas only). A damaged keys database set aside loses the pins, and an
  unpinned model cannot run.
