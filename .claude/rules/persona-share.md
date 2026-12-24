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
- STILL OPEN, the next commits of items.id=1038: updates and grants have no sender proof, the
  recipient's key is re-read from shared.db, and accept copies the sender's floor consent. No sharing
  screen ships before them.
- group_sync/engine.rs open_pulled_file still checks by path and then opens by path (items.id=657).
