---
paths:
  - "src-tauri/src/group_sync/**"
  - "src-tauri/schema/group_004.sql"
  - "src-tauri/src/persistence/group_store.rs"
---

## Group sync: signed documents and permission manifests (items.id=660 U2, U3, U4, U6)

Decisions: decisions.id=920 (signed documents, versions, owner by signature, removed members), 1000 (manifest
bound by document id, per-group member ids; audit L-25, L-27), 919 and 921 (roster, admin). Audit R42-3.

- **What is signed.** group_sync/signed_files.rs, pure functions. A document file is signed over: group id,
  document id, version, owner member id, title, content, created_at, updated_at, extra_metadata. A manifest is
  signed over: group id, document id, ITS OWN version, owner member id, and every grant sorted by member id. Each
  field is length-prefixed. The signer is a member key for the epoch the file names (Ed25519, the same per-group
  key the roster pins). The file carries signer member id, signer epoch and signature.
- **Member ids on the wire, never Persona ids.** `documents.owner_persona_id` and `document_permissions.persona_id`
  keep their column names but hold this install's own Persona id for itself and a MEMBER ID for everyone else.
  `group_member_store::wire_id` maps out (own Persona to own member id, an invited Persona by its local row; a
  Persona with no member id cannot be signed for and the push is refused). `local_id` maps in (own member id back
  to own Persona id so the existing owner and tier checks still see "this Persona"). A member id is 32 hex digits,
  a Persona id is a UUID, so they never collide.
- **Versions are the pin.** `group_004.sql`: `documents.version` (content) and `documents.permissions_version`
  (manifest), both pinned here. A pulled file is applied only if its version is STRICTLY higher, so a replay, a
  rollback and a same-version rewrite change nothing (and are skipped silently). Creating a document makes
  version 1, `update_document` adds one, grant and revoke add one to the manifest version. Existing rows were set
  to 1 by the migration. A manifest version 0 is never pushed (no grant was ever made).
- **Pull order** (`apply_one_synced_file`, `apply_one_synced_permissions_file`): file name equals the document id
  inside, times parse and are not in the future, version is higher, the signer is pinned, signature verifies, the
  signer may write it, then apply. A document this install has not seen must be signed by its own owner. A
  manifest must be signed by the document's CURRENT owner as this install has it, and name that owner.
- **Unknown signer is HOLD.** `GroupSyncError::UnknownSigner`: the file is left untouched, never applied, counted
  as skipped, logged once per file per process (`warn_once`), and tried again every sweep, so it applies once the
  member is pinned. Other files in the same sweep are unaffected. A file that is refused for another reason
  (bad signature, wrong signer, not the owner) is logged once too and stays in the folder.
- **No signed roster, no sync.** A group.db with no `group_self` row (made before 659) has no member identity.
  Pushing it is refused with `NoIdentity` (logged, local write succeeds), and pulling into it is refused.
  Documents in such a group stay local. There is no migration of these groups: step 5 (join statements and roster
  sync) is where a pre-659 group would be given one.
- **Owner changes (U4).** A file whose owner differs from the local owner is applied only if either (a) it is
  signed by the CURRENT owner and the new owner is an Active member (`transfer_and_push_owner`), or (b) it is
  signed by the pinned admin, names the admin as owner, and the previous owner has a Removed row here
  (`claim_document_as_admin`, which itself refuses unless this Persona is the admin and the owner is removed).
  Nobody else can take or re-take a document. The old owner's later files, and a member's self-signed
  takeover, are refused.
- **Removed members (decisions.id=920).** A removed signer's file counts only if its signed `updated_at` is before
  `group_members.removed_at`, the time this install first learned of the removal (set by `pin_snapshot`). A
  removed signer's MANIFEST is always refused (it has no time to compare).

### Where the removal point is (stated, not claimed fixed)

Confirmed in code: every sweep (`main.rs`, `accept_invitation`) opens files with the registry's CURRENT group key
only. `apply_one_rotation` replaces that key (`replace_registry_key`) before anything else reads it, and
`republish_owned_documents` re-pushes only the documents the Persona owns, under the new key. So once an install
has applied a rotation, a file sealed under the old key does not open (it is skipped with a logged error), and a
removed member, who does not have the new key, cannot write one that does. A removed member's own documents are
not re-published by anyone, so they become unreadable to the group after the rotation (an existing, accepted
limit from items.id=288).

What remains is a WINDOW, per receiving install, from the removal until that install applies the rotation. In it,
that install still opens old-key files, and the removed member's signature is judged by that install's roster:
if the roster does not show the removal yet the file is accepted as an active member's, and if it does, the
signed time decides, which the removed member chose, so they can back-date. The window closes for an install the
moment it applies the rotation. It is not closed by anything in this item. It shortens only as fast as step 5's
roster sync and the rotation poll deliver the removal.

### Limits (state them, do not call them fixed)

- Invitations and rotations are checked as `.claude/rules/auth.md` says. Two rotations at one generation do not merge.
- Until step 5, only the admin's key reaches other members, so a document or manifest signed by a non-admin member
  is HELD on every other install, and a "left" rotation by a non-admin is held too. Steps 5 and 6 must land before
  items.id=407 or any release build.
- A removal names the departing member only when the admin's roster can (`departing_member_id` is None for a
  member who has not sent a join statement, which is step 5).
- Stale vault documents not edited here: HANDOFF_IPC_SURFACE.md, GROUP_DB_DESIGN_20260802.md (Section 2.4 "owner" and
  "newer" comparison), AUTH_MULTIUSER_ARCHITECTURE.md (envelopes, members).
