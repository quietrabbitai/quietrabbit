---
paths:
  - "src-tauri/src/persona_sync/**"
  - "src-tauri/src/persona_view_sync/**"
  - "src-tauri/src/auth/persona_sharing.rs"
  - "src-tauri/src/persistence/untrusted_folder_io.rs"
  - "src-tauri/src/commands/persona_sync.rs"
  - "src-tauri/src/commands/persona_view_sync.rs"
---

## Persona sharing and its folder (items.id=1038)
- Not reachable yet: only the folder set and get commands are registered; no screen, send, accept or
  revoke command exists.
- persona_sync is for share_type 'synced' ONLY, persona_view_sync for 'view_only' only. Both use one
  file and, on the owner's side, one settings row: a query that takes both corrupts both. Each accept
  path refuses the other's type.
- The share folder is read and written only through persistence/untrusted_folder_io.rs (its header
  has the rules): held directory handles on unix, identity compared before and after on Windows, a
  file judged by its open handle, 4 MiB both ways, the share id checked as a folder name.
- The app never creates the chosen folder. Choosing it writes quietrabbit/folder.marker; a folder or
  marker that is not there is `Paused`: the sweep records the sentence in last_error, records no hash,
  and carries on by itself. The pull sweeps clear an old last_error once the folder is back.
- Choosing a folder, the same one too, clears last_content_hash (NET-5).
- WHO SENT IT (decisions.id=1015). One random Ed25519 identity key per account, in
  integration_keys.db (keys_010), never derived from the data key, so password, phrase and restore
  leave it. auth/persona_identity.rs publishes it in shared.db with a signed binding of the sharing
  key; a key is used only after its code was typed (8 groups of 4 hex) and only the pinned one. A
  database set aside keeps identity and share keys only if both can be read whole (items.id=1083,
  auth/keys_salvage.rs); otherwise both go: a new code, shares made again. Checked codes are kept when
  readable.
- A GRANT (auth/persona_grant.rs, payload version 2.0) is signed and carries the share's own key K.
  Both accept paths go through persona_grant::open. No consent is carried or applied.
- ACCEPT ORDER, both paths: content, then the recipient's record, then shared.db, then
  accept_completed_at on the record (persona_grant::complete; the pull of an accepted share sets it
  too). A record without it is an unfinished accept: a retry does only what is left and imports
  nothing. A new write in an accept goes in that order and must be safe to repeat. With the mark, or
  an applied update, the share is refused however shared.db reads.
- UPDATES AND REVOKES (auth/persona_update.rs, file format 3) are sealed under K, signed, and carry a
  sequence number that only rises. persona_share_keys (keys_010), not shared.db, says with whom, which
  Persona, and whether revoked: a row in shared.db with no record there does nothing. A new push,
  pull or accept path goes through these modules.
- A recipient whose code changed gets nothing, a revoke included, until the new code is typed.
- Sharing that could reach another computer reopens "one identity per account" first; an external
  re-review comes before first ship.
- group_sync/engine.rs open_pulled_file still checks by path and then opens by path (items.id=657).
