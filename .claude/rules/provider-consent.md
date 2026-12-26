---
paths:
  - "src-tauri/src/spend/consent_terms.rs"
  - "src-tauri/src/spend/consent_check.rs"
  - "src-tauri/src/spend/gate.rs"
  - "src-tauri/src/commands/provider_spend.rs"
  - "src-tauri/src/conductor/model_selection.rs"
  - "src-tauri/src/conductor/model_resolver_input.rs"
  - "src-tauri/src/provider_catalog/apply.rs"
  - "src-tauri/schema/shared_*.sql"
---

## Consent is judged per model (items.id=731, GATE-CRITICAL)
- THE RULE is spend/consent_terms.rs consent_covers (first match wins, listed in its header). The
  gate, the resolver, the disclosure and set_model_selection all ask it through
  spend/consent_check.rs judge. Do not compare hashes anywhere else: the only equality check left is
  record_provider_consent, which compares the hash the screen showed.
- WHAT IS COMPARED is read from the providers and provider_models rows at each call, so a signed
  catalog, a release migration and a hand edit of shared.db are all seen, and nothing runs on changed
  rows after an app update.
- EVERY COLUMN of both tables is in PROVIDER_COLUMNS or MODEL_COLUMNS as Asks, Told or Ignored. A test
  fails on an unlisted one. A column that decides where a user's text goes must be Asks.
- STORES (integration_keys.db, keys_011): provider_consent holds the document agreed (its SHA-256 is
  attributes_hash). A row with no document asks once. model_baseline holds what a model looked like
  when agreed, chosen or first used; only an explicit consent may move an existing one. model_followed
  keeps a user with no selection on their model when the catalog default moves. Revoke deletes the
  provider's baselines.
- CURATOR RULES for provider_models: never delete a row (a consented model without one asks again; a
  test refuses a new DELETE in schema/). Set status retired only when the vendor ends the model. Never
  reuse a model id.
- Version updates ('replaces', carry-over, the summary) are items.id=1085 and are not built.
