---
paths:
  - "src-tauri/src/providers/library_model_name.rs"
  - "src-tauri/src/persistence/user_local_model_store*.rs"
  - "src-tauri/schema/keys_008.sql"
---

## User-added library models (items.id=1040, decisions.id=1001)
Built (items.id=1061, B1 and B2): the name parser and the per-user store. NOTHING CALLS
EITHER. Not built: the pin set the pin checks read (B0, providers/pin_set.rs), the manifest
fetch, pull, preview, listing, removal of the blob and any screen (items.id=1062 to 1066).

### Names
- providers/library_model_name.rs is the only way to make a LibraryModelName, so anything
  taking one has a checked `name:tag`. Re-parse a name read from anywhere.
- name[:tag], "library/" stripped, default tag "latest", lower case only, each part starts
  with a letter or digit and holds letters, digits, . _ - . At most 128 bytes written out.
- The curated OCR model is namespaced and is refused here: reach it through OCR_MODEL_TAG.
- A refusal logs its kind and the input's byte length, never the input (a pasted URL or
  key must not reach the log).

### Store (keys_008.sql, integration_keys.db)
- user_local_models: pin is 64 lower case hex, the same form as PINNED_MODEL_DIGESTS; the
  store strips a "sha256:" prefix. A row means a verified pull, so there is no unpinned row.
- Trust on first use: a second, different pin is PinChanged and the row is unchanged.
  remove_conn is the only reset; it also deletes that model's speed, and only for an added
  model (a curated model's speed stays).
- model_speed holds curated and added models. samples_json is at most 4096 characters; its
  shape is items.id=1064's.
- Never a row of shared.db providers. No command yet: a writer must hold a writer lease.
- Key rotation and restore re-key the file whole. Moving Day does not carry these rows
  (its payload is Personas only). A damaged keys database set aside loses the pins, and an
  unpinned model cannot run.
