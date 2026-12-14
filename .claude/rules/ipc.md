---
paths:
  - "src-tauri/src/commands/**"
  - "src-tauri/src/ipc.rs"
  - "frontend/src/bindings.ts"
---

## Rust/Tauri Architecture

### Tauri IPC command conventions
IPC surface defined in HANDOFF_IPC_SURFACE.md — read before building any IPC layer.
Command count grows regularly (20 groups as of 2026-08-29) -- do not rely on a
stated number here; count `commands::` entries in src-tauri/src/ipc.rs's
specta_builder() for the current live surface.
All command structs derive Serialize, Deserialize, specta::Type.
TypeScript types via tauri-specta (2.0.0-rc.25).
Run type export after any command struct change.
Raw PersonalTrack values never cross into IPC response layer.
Tauri event listeners must be explicitly detached on SPA view unmount.

### Session and Persona guard (items.id=638, decisions.id=855)
- WHO THE CALLER IS COMES FROM THE KEY REGISTRY. No command takes a user_id from the webview:
  no user_id argument, and a request struct's user_id is `#[serde(skip)]`, filled from
  `auth::session::require_session` before anything else.
- Every registered command calls require_session, or takes a writer lease and propagates its
  error with `?`, unless listed in SESSION_EXEMPT (commands/session_guard.rs). A new entry
  needs a reason and Chat-PM sign-off (`signed_off: false` until then; a test pins the list).
  A command that takes KeyRegistry only for the check also goes in COMMAND_EXEMPT in
  auth/writer_gate.rs.
- Every persona_id, argument or request field (an Option one when present), goes through
  `require_persona_of` / `check_persona`: a canonical UUID that the account is a member of.
  Malformed, missing and foreign all answer persona_not_found; a failed lookup answers
  persona_lookup_unavailable. Path builders keep their wider segment rule.
- Debug rig only: open_cloud_chat_panes, set_active_pane and set_pane_layout have
  `*_unguarded` bodies, because the rig drives panes logged out. After a sign-out or lock the
  webview's hide calls are refused; session_hygiene's on_key_leave hook closes every pane.
- Friction gate: update_focus_settings puts a nonce in FrictionGateDetail
  (commands/friction_nonce.rs: in memory, 10 minutes, newest only, bound to the account,
  Persona, Focus and the three gate fields). ANY submit_friction_gate_decision attempt uses
  it up, so the frontend closes the confirmation on a failed answer.
- Key material: key_hex, GroupKeyRegistry::key_hex_for, personal_key_hex and the session key
  are Zeroizing<String>; sharing_private_key is Zeroizing<[u8; 32]>. A registry closure never
  returns a raw key field, bare or in a tuple. Residual, pinned by a scan test:
  registry::unwiped_copy sites (run state, disclosure logger). Also not wiped: sqlx's PRAGMA
  text, IPC buffers, the mnemonic in the response, and by-value key parameters and locals
  (finish_login, install_session, accept_invitation).
- Error text: codes many commands can return get copy in frontend/src/i18n/sharedErrorText.ts,
  and every error render outside the sign-in screens passes through it (its test).
