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
  - "src-tauri/src/spend/model_updates*.rs"
  - "src-tauri/src/commands/model_updates*.rs"
  - "src-tauri/src/persistence/model_update_store.rs"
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

## A newer version, or a model's own change (items.id=1085, model part; GATE-CRITICAL writes)
- REPLACES (shared_062.sql, provider_models.replaces): one older model of the same provider, from the
  vendor's own statement only. Catalog format v1 carries it as an optional field on models and new
  models; a catalog that names it needs min_shared_schema 62. Apply (check_replaces) refuses itself,
  a model the provider does not have, two live successors of one model and a loop; it is governed, so
  rollback restores it. consent_terms lists it as Ignored: it changes no consent.
- THE SUMMARY (spend/model_updates.rs, pure): per used model (any stored selection, or the followed
  model), new_version when a live model replaces it (a chain collapses to the newest live one), and
  own_change when its own terms are worse than its baseline (privacy worse or any price higher).
  Old side = the baseline, else the row; limits from the rows; worst first. A new version blocks
  nothing unless the vendor ended the old model; an own change is blocked by consent_covers rule 6.
- ANSWERS (commands/model_updates.rs): list_model_updates, respond_model_update (keep, update, accept).
  Update and accept quote the new document's hash and need privacy_ticked when privacy is worse
  (Jason 2026-12-24, enforced in the backend); they insert a consent row for that document, set its
  baseline, and update also moves every selection naming the old model and the followed model.
  Keep (model_update_choice, keys_014.sql) is stored with the version and is not asked again for it;
  a later version asks once. A cap is needed when the new model can cost money and the old could not.
- NOT BUILT: moving the provider's open API chats on update with a line in the chat (U7), the summary
  screen and its settings entry, the provider-wide change (handoff 28). record_provider_consent can
  still record worse privacy without a tick (no tick field there).
