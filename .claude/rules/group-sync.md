---
paths:
  - "src-tauri/src/group_sync/**"
  - "src-tauri/src/persistence/group_member_store.rs"
  - "src-tauri/schema/group_004.sql"
  - "src-tauri/src/persistence/group_store.rs"
---

## Group sync: signed documents and permission manifests (items.id=660 U2, U3, U4, U6; items.id=659 step 5)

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

### Join statements and roster sync (items.id=659 step 5)

`group_sync/roster_sync.rs`, run at the start of every `pull_if_newer` (so every periodic sweep and the post-accept
pull). Two file kinds in `groups/<group>/members/`: `roster.qrsync` (the admin's latest signed roster) and
`join-<member id>.qrsync` (one new member's statement).

- **Join statement.** A member that accepted an invitation signs, with its own new key,
  `(group id, invitation id, member id, key epoch, public key)` (`group_signing::JoinStatement`, its own domain tag).
  It proves the sender holds that key and makes nobody a member. It is written once, until the admin's roster lists the
  member. The invitation id is how the admin matches it to the `invited:<invitation id>` row it made, so no Persona id
  travels. A statement under another member's file name, for an invitation this install never made, with a member id
  already used (by a different key), with epoch 0 or for another group is not applied (logged once per file).
- **Admin applies it** (`group_member_store::apply_join`, admin only): the invited row becomes the member's row
  (member id, key, epoch, active, local Persona kept) and the roster is re-signed at generation + 1. One generation per
  join. The roster file is rewritten when it is behind what the admin holds.
- **Members apply the roster** (`apply_roster`): it must name the pinned admin, verify against the PINNED admin key
  (never one the file carries), have a strictly higher generation, name no second admin, and agree with every key
  already pinned. A roster never changes a key (key changes are successor statements), never makes a
  removed member active again, and a replayed older one is skipped. New entries are added active, removed ones marked
  removed with `removed_at` = now, once. This is how a non-admin's key reaches the others, so their documents stop being
  held as unknown signers. Its `admin_epoch` may not be below the stored one, nor name a superseded key.
- **What a roster may add** (items.id=1070 M1, decisions.id=1005 point 2): keys only under a member id this install has
  no row for (collected before the roster is read, so a new member may come with several epochs). A new epoch for a
  known member, removed entries included, is skipped and said once; the rest applies. That epoch arrives by the
  member's successor statement. items.id=659 step 10 attaches in two places in `apply_roster`, both named in the code:
  the skip, and the "changes a key already pinned" refusal (plus a `NOT_CONFLICTED` exception).
- **A rotation that names a departing member** (`apply_one_rotation`, after the re-key, before the row is marked
  applied): that member is marked removed with `removed_at`. On the admin's install the roster is re-signed too and the
  next sweep publishes it. A failure leaves the row pending (retried). A name this install does not know marks nothing.
  The admin row is never marked. There is no successor admin, and the admin cannot leave while others remain (below).
- **New document ids** are `<creator member id>-<uuid>` (`signed_files::new_document_id`). A first-seen file is applied
  only if its id starts with its owner's member id, so no other member can claim an id the creator has not pushed yet.
  An owner change keeps the id. Documents made before this step (plain uuid ids) are not accepted as new by other
  installs: a limit for development databases only, no release has shipped them.
- **A lower-version file** is not applied and is warned once per file per process (`lower-version/<path>`). An equal
  version is the normal echo and stays silent.
- **`accept_invitation`** opens the invitee's group.db and runs the "different roster already pinned" check BEFORE the
  group key reaches the registry or personal.db, so a refused invitation leaves neither behind.

### Key successors (items.id=659 step 6)

A password change, a restore or a new recovery phrase rotates the data key, and every per-group signing key is
derived from it with the key epoch, so every group key of the account changes. `group_signing::SuccessorStatement`
`(group id, member id, old epoch, new epoch, new key)` is signed by the OLD key (own domain tag) and checked against the
key the reader already pins for (member, old epoch), never one it carries. The new epoch must be higher. Only an
active member has a successor.

- **Making one.** The old key can be derived only while the old data key is at hand, so
  `auth/group_key_successor.rs::after_epoch_change` runs after promotion and BEFORE `finish_rotation` clears the
  staged old key (items.id=1070 M2), on a fresh rotation and a resumed one (a second run changes nothing), for every
  Persona of the account and every group in its personal.db. The store openers refuse the account while
  it rotates, so personal.db is read directly (`key_rotation_io::read_group_keys`, read only). A group whose own pinned
  key is not the one the old data key derives, or with no member identity (pre-659), is skipped and logged: a group never
  fails the rotation. The statement is applied locally at once (`record_own_successor`).
- **Applying one** (`group_member_store::apply_successor`): the new key is pinned active at the new epoch, copying the
  old row's standing (admin flag, local Persona, who added them). The old row stays pinned, superseded (the admin's is
  also marked removed, below).
- **Conflict.** A different statement for the same old key, or a new epoch already pinned to another key, marks every
  statement for that old key `conflict` (group_key_successors.conflict). No side is picked, because a stolen old key can
  always sign a rival. `NOT_CONFLICTED` leaves a conflicted key out of `list_members` and `pinned_key`, so its files are
  HELD like an unknown signer's, the roster this install signs does not carry it, and it is never chosen as this
  install's own signing key. The old key is superseded too, so the member is fully held. Said once per member per
  process. Nothing resolves it: a person removes the member and invites them again under a new member id (step 8 shows
  the fingerprints).
- **The admin's own change** (`record_own_successor` when the member is the admin at the roster's admin epoch): the
  roster's `admin_epoch` moves to the new epoch, every REPLACED admin epoch is marked removed
  (`retire_replaced_admin_epochs`, task 155 M2), and the roster is re-signed with the NEW key at generation + 1. An
  install that applies that roster refuses a rival statement made with a replaced admin key ("a removed member has no
  successor"), so a stolen replaced admin key can no longer freeze the group or its close there; it is not a close
  (only the stored admin epoch counts). An install that reads a rival BEFORE that roster still marks a conflict (limit
  below). The genuine statement read again is `AlreadyKnown`.
  `send_invitation` then passes its pinned-admin-epoch check at the new epoch (and not at the old one), and an invitation
  carries a roster the invitee verifies against the new admin entry. `apply_roster` now carries `admin_epoch` too.
- **Carriage** (`roster_sync.rs`): statements are `members/successor-<member>-<old>-<new>-<key tag>.qrsync` files. A
  sweep applies every statement BEFORE the roster and the joins, so a roster signed at a new admin epoch verifies once its
  statement is pinned, and waits (not applied, retried) until then. A member publishes its own statements once. When the
  admin pins another member's new key it re-signs the roster at the next generation, so the roster carries it too.

Limits: a member whose group was skipped at rotation (see above), or whose install was down for the whole rotation, has
no statement and is held until removed and invited again. A key change on an install that never ran the sweep is seen by
others only after it does. Two statements that conflict are never merged.
An install that reads a rival admin statement before the admin's roster at the new epoch (both in the folder at once,
or the roster not yet written) still marks the conflict and then takes no new roster; step 10 excludes the admin
(task 153 D6), so there the remedy is a new group. A member's replaced epoch is not retired (only the admin's).

### Rotation generations and the admin's departure (items.id=1071, decisions.id=1005 points 3, 4)

- **Next generation only.** A receiver applies held + 1. A member's rotation further ahead is `GapHeld`: it stays
  pending and holds no other row back. The ADMIN's applies at any higher number. Above `i64::MAX` is refused before
  anything is saved. One poll applies rows lowest first (unverified header, each still verified).
- **The sender's number** (`next_generation`): from held, walk the group's rows of any status whose signature verifies
  against a pinned key, replaced keys included. An admin row may jump, another counts only if exactly the next one.
  Never go back to a plain maximum: a planted row would push the admin's next rotation out of reach.
- **Re-key** (`rekey_group`, command of the same name, admin only, no screen yet): a new key to every remaining member,
  the admin included. On the wire it is `removed` with no departing member, so nothing is marked.
- **The admin's departure** is refused while other accepted members remain (`AdminCannotLeave`, text provisional until
  Chat-BRAND confirms), and a received admin `left` is refused. An admin alone may leave. The way to end a group for
  the others is closing it (next section).

Limits, stated not fixed:
- A member that missed a generation AND the admin's data-key change in the same gap holds the admin's rotation as an
  unknown signer (the successor file is under a key it lacks): remove and re-invite.
- A held `left` row the admin's rotation overtakes becomes a rollback, and that install never marks the leaver.
- Nobody tells the admin a member is behind.
- An invitation sent while a rotation is queued carries the old generation, and its invitee is not a recipient.
- A refused, held or rollback row is retried every poll. There is no rejected status.
- An admin who is alone withdraws the invitations nobody answered when she leaves (items.id=1073, below), so nobody
  can join a group with no admin. The count of "others" is still accepted members only.

### Closing the group (items.id=1073, decisions.id=1005 point 4)

The admin ends a group for everyone with one signed statement: a final roster at the next generation in which EVERY
entry, the admin's own included, is removed (`group_member_store::close_roster`, `Roster::is_closing`). No new key, no
SQL, and the signed bytes are the ones every roster has. `group_signing::admin_entry` accepts a removed signer entry
ONLY in a closing roster; an open roster with a removed admin entry is still refused.

- **Closed is derived** (`group_member_store::is_closed`, `pub(crate)`): the admin's own row AT THE STORED ADMIN EPOCH is
  removed. An ordinary roster may mark a REPLACED admin epoch removed, which is not a close. The app must NOT infer
  "closed" from the admin's entry in `list_group_members`; the authoritative flag and the `close_group` command land
  together in the items.id=407 UI batch (ipc.rs and bindings.ts are not touched by this item). A group with no roster
  (made before items.id=659) is open.
- **GATE-CRITICAL, `apply_roster`:** the closed refusal comes FIRST, before the generation test and the admin-epoch floor,
  so a "newer" roster never reopens a group. items.id=659 step 10's two attach points sit after those checks: they
  may override only the per-entry key mismatch and the skipped new epoch for a known member, never the closed
  refusal, the generation test, the floor, the superseded check or "a removed member made active again".
- **A closing roster marks EVERY active row removed** (`mark_all_removed`), listed or not: an invitee the admin never
  listed has an active row on its own install. Rows with no key (invited) stay invited (the CHECK in group_003.sql).
  A closing roster is not a valid invitation snapshot (`verify_snapshot` needs an active admin entry).
- **What refuses on a closed group:** `apply_roster`, `apply_join`, `apply_successor` (so `record_own_successor`),
  `mark_departed`, `mark_invited`, `re_sign_roster`, a second close; every write in group_store (`ensure_open_conn`:
  create, update, grant, revoke, checkout, force unlock, owner transfer and claim, and applying a synced document or
  manifest; READS stay, so the local copy stays readable and the group key row is kept); `load_signer` (so every signed
  file); `remove_member` and `rekey_group` (`GroupClosed`); `send_invitation`. `pull_if_newer` and
  `pull_permissions_if_newer` stop after the members step. A rotation queued before the close is not applied, stays
  pending and is said once (`apply_pending_rotations`).
- **`sync_members` on a closed group** comes before the successors and the signer, and needs no signer. The admin's
  install writes the stored closing roster again ONLY when the folder's copy is missing or is another roster (not
  every sweep), and only if it verifies. A member writes nothing and no join statement. An admin install that is behind
  the folder (a restored backup) applies ANY newer roster from the folder that verifies against its own pinned admin
  key (`learn_close`, task 155 M1), on every sweep before it signs, so a close it then signs is newer than its
  members' roster. `close_group` (items.id=407, not built) must run it before `close_roster`.
- **Files in flight (D2):** files signed before the close and not yet applied are never applied by an install that has
  seen it, and nothing deletes them: the folder is the members' storage.
- **Withdrawing invitations (D6)** (`group_invitations::withdraw_open_invitations`): every pending invitation of the group
  becomes `declined` (the table's CHECK has no other status; `responded_at` stays NULL, so a withdrawn one is told from
  a decline), and the admin's `invited:` row is taken back. Run when an admin who is alone leaves. Closing runs it
  before signing once the `close_group` function lands with items.id=407; today `close_roster` is built and tested, the
  composition (withdraw, close, write the roster) is not.

Limits, stated not fixed:
- RESIDUAL (decisions.id=1005 point 4, ruled by Jason): a stolen admin key of an epoch a receiver still pins (the
  successor statement withheld from the folder by the same attacker) can sign a close that receiver accepts, and the
  close is permanent there. There is NO reopen path; the remedy is a new group. The same key can already sign removals.
- The close reaches other Personas only through the roster file in the sync folder (no rotation envelope carries it), so
  a group with no folder configured never propagates it, and an install that never reads the folder keeps syncing alone.
  Whoever can write the folder can hide the roster; the admin's install writes it again when it notices.
- An install without this item refuses the closing roster (its admin entry is removed) and keeps syncing alone.
- A rotation row queued for a closed group stays pending forever (said once).
- A close is not applied by the unanswered invitation's own install: an invitee who accepts after it pins the open
  snapshot and reads the closed state at its first sync (reproduced in a test).

### A replaced key signs nothing new (items.id=1070 H1, decisions.id=1005 point 1)

- **Superseded** (`group_member_store::is_superseded`, derived, no column): a successor statement names (member, epoch)
  as its old key, conflicted or not, OR a trusted row for that member has a higher epoch (a newcomer's snapshot).
- **Refused** when signed with a superseded key: documents and manifests (`pinned_signer_for`), rotations
  (`verify_rotation`), rosters (`apply_roster`). What was applied stays. Not applied to `list_members`, `pinned_key` or
  `apply_successor`: a rival statement is verified against the old key and must still reach the conflict rule.
- **Signing again** (`engine::resign_replaced_epoch_files`, every members sweep, after this member's statement is
  published): each folder file this member signed at an earlier epoch is written again from the local row at the SAME
  version. Never over a newer file. A handed-over document only at the file's version and owner.
- **Rotations are not re-issued.** The poll applies all pending rotations before any sweep (a test scans main.rs), a
  leaver makes no successor for the group left (its `group_keys` row is deleted, best effort), and a removal's sender
  publishes its statement under the new group key once it has applied the removal.

Limits, stated not fixed:
- A rotation whose apply fails with a retryable error in a tick whose sweep then learns the sender's new key stays
  pending and is refused from then on. Nothing re-issues it.
- A handed-over document signed again is refused by an install that never saw the document ("a new document must be
  signed by its owner"), as the hand-over file itself was.
- A successor file is written once, under the group key of that moment. A peer that applies a later group-key rotation
  before reading it cannot open it, and holds that member's newer files.
- An invitation signed with an admin's old key is first contact: there is nothing pinned to compare.
- A group skipped during a key change (busy or unreadable group.db) still gets no statement.

### The member list and the fingerprint check (items.id=659 step 8)

`auth/group_member_view.rs` is what a person sees of a group's members. Its commands (`list_group_members`,
`set_group_member_verified`) are registered in ipc.rs, take `acting_persona_id`, and open only that Persona's own
group.db (never creating one: a group it does not have gives the same fixed refusal as one that does not exist).

- **List**: one entry per member, the admin first. The current key is the newest TRUSTED row (a key named by two
  conflicting statements is not trusted, `list_all_rows` is for display only and no trust read uses it). It shows the
  key's fingerprint (`member_fingerprint`), `verified`, `key_changed`, `previous_fingerprint` and
  `conflicted` with both disputed candidate fingerprints. A name appears only for a Persona on this install (no label
  is stored for any other member). An invited row has NO member id and no invitation id. A Persona id never appears.
- **`key_changed`** is true while the member has more than one trusted epoch, and stays true after the new key is
  checked. `previous_fingerprint` is always the key immediately before the current one.
- **Verify** (`set_verified`): the typed fingerprint (spaces and case ignored) is compared with the current epoch's
  key this install pins. Wrong gives one fixed text and writes nothing. Refused: own key, an unknown or invited member, a
  removed member, a disputed member ("remove them and invite them again"), a pre-659 group (no member list), and another
  Persona's group. It writes one column of the local group.db. It is LOCAL: no roster, statement or sync file carries
  it (test: roster, state and statements are unchanged by it).
- **What `verified` gates: nothing.** No apply, invitation or sync path reads it. A gate would break every group at first
  contact, since nobody starts verified. A successor row is inserted unverified, so a changed key shows unverified until
  checked again (the old row keeps its flag as history).
- **The conflict hold is unchanged.** decisions.id=919 point 4 says a person verifies the fingerprint. What is built holds
  the member's files until removal and re-invitation, and verifying one of two disputed candidates is not possible (neither
  is pinned). The list shows both so a person can see what is disputed. Choosing one would need the admin to re-sign
  the roster: a design question, not built.
- **Not built (note for the cross-install design)**: `remove_group_member` takes a departing Persona id and finds the member
  through `local_persona_id`, which only a Persona on this install has. The admin cannot remove a member who lives on
  another install by this command. A remove-by-member-id path is needed before the items.id=407 screen can offer removal.

### A group made before signed rosters (no admin row)

Such a group.db has documents and no `group_self`, no roster and no admin row. It is NOT migrated and never gets one.
It keeps working as a local store (documents read, made and edited as before, plain uuid ids). Nobody in it can invite
(`NotGroupAdmin`), a member cannot leave or be removed through the signed path (`NotAuthorized`), nothing is pushed or
pulled (`NoIdentity`), and `sync_members` does nothing. The way out is to make a new group and copy documents by hand.
Only development installs have such groups: no release has carried groups.

### Limits (state them, do not call them fixed)

- Invitations and rotations are checked as `.claude/rules/auth.md` says. Two rotations at one generation do not merge.
- A non-admin's key reaches another install only after the admin's install has run a sweep and published the roster,
  and the other install has pulled it. Until then their files are HELD (retried every sweep, never lost). The remaining items.id=659 steps (step 8, the fingerprint check) must land before items.id=407 or any release build.
- A removal names the departing member only when the admin's roster can: `departing_member_id` is None for an invited
  member who has not joined. Their later join statement is then applied as usual, and a removed Persona that never
  joined is simply not in the roster.
- There is one roster file. A stale writer can put an older one back (members skip it as not newer), and two rosters of
  one generation do not merge.
- Stale vault documents not edited here: HANDOFF_IPC_SURFACE.md, GROUP_DB_DESIGN_20260802.md (Section 2.4 "owner" and
  "newer" comparison), AUTH_MULTIUSER_ARCHITECTURE.md (envelopes, members).
