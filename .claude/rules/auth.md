---
paths:
  - "src-tauri/src/auth/**"
  - "src-tauri/src/commands/auth.rs"
  - "src-tauri/src/commands/key_rotation.rs"
  - "frontend/src/auth/**"
---

## Key Architectural Decisions

- Account creation order (items.id=614, 630): an account row is written only after its first per-account databases (integration_keys.db, cloud_chat_cookies.db) exist, and a failed account creation removes users/<user_id>/ and leaves no row. A later login recreates a missing first database under the same data key.

- First-run Persona (items.id=685, decisions.id=867): finish_login creates "Personal" (standard) only when called with first_run (create_account), when the account has none, under its writer lease and after install_session. One attempt; a failure is logged and never fails the sign-in. Never at a later sign-in: the frontend's empty-state card (navShell/persona/FirstPersonaCard.tsx) covers an account with none, and navShell/firstPersona.ts holds the once-per-load selection of an only Persona (through handleStartNewChat, never by setting the Persona alone). The seeded Focus set is provisional: compare with SEEDED_FOCUS_IDS.

- Recovery key: BIP39 mnemonic of 256-bit recovery entropy, independent of the data key. The app stores only the derived recovery public key and the data key sealed to it; every password change, restore and new recovery phrase rotates the data key. See AUTH_MULTIUSER_ARCHITECTURE.md Sections 4.0 and 5.1.

## Creating the account and confirming the phrase (items.id=637)
- login() creates nothing: an empty install answers `no_account`. create_account makes the first
  account only (a process lock, and an insert that refuses when a users row exists). Display names are
  trimmed and NFC; sign-in, restore and cancel try the typed text first (user_store::find_login_user),
  and lockout is counted under the stored name.
- get_bootstrap_state and create_account run before sign-in (Chat-PM signed off). Nothing else about
  accounts may be added to them.
- CONFIRMED means integration_keys.db holds a row for the LIVE recovery public key (keys_009,
  recovery_confirmation_store). No row, no database, a changed key: not confirmed. A failed check is
  never read as confirmed. The store never creates the database (a restore proves the data key by
  opening an existing one).
- The first phrase stays in KeyRegistry until confirmed or the session ends. A wrong word check says
  nothing about which word and counts toward no lock.
- A new phrase and a restore by phrase record the key BEFORE rotating, under the old data key, so an
  interrupted change finished at sign-in keeps it. Cancelling an interrupted change by phrase records
  nothing.
- The frontend waits behind auth/PhraseGate.tsx after every sign-in and reload. The gate is in the webview
  only: no command refuses an unconfirmed account. The new-phrase flow is forced when there is no first
  phrase to show.
- NOBODY IS SHUT OUT, AND NOBODY SKIPS WHILE A PHRASE CAN BE MADE (Jason). "Open without a phrase for
  now" appears only after a real failure at this sign-in, lasts for the session and is not counted:
  the change refused at either step or stuck on a running task (auth/firstRun.ts isRefusal,
  isStuckPrompt), or the check failing twice (not for a gone session or a key change under way;
  firstRun.ts holds those backend texts). A new way for the flow to fail must be classed there.
- While the app is open without a confirmed phrase, navShell/PhraseReminder.tsx stays at the top. It has
  no dismiss, and it is in the layout column so the native Cloud Chat pane starts under it.
  After a check that never answered it says so and has no button: a new phrase could replace a good one.
- A damaged integration_keys.db is set aside and made again at sign-in and inside a restore (items.id=1083,
  below). Its confirmation row is carried if readable; a restore records it into the new file.
- Nothing exports, imports or syncs the table (a scan test; the salvage of a damaged keys file is the one
  other writer). It goes with the account folder.

## Password-hash cost bounds (items.id=1091)
The cost in user_salts is read from the unencrypted shared.db, so auth/kdf.rs derive_password_key
refuses one outside 19 MiB to 1 GiB, 2 to 10 passes, at most 16 lanes (AuthError::CostOutOfRange),
before it allocates, and never substitutes its own. Every account was written with DEFAULT_ARGON2_*
(64 MiB, 3, 4). Raising a default past a cap needs the cap raised; lowering one under the floor locks
accounts out. The floor is off under cfg(test) (unit tests derive cheaply); the shipped floor is
checked by tests/kdf_cost_bounds.rs. The cap always holds.

## Typed secrets: printing and wiping (items.id=1091, audit L-3)
- A command wraps a typed password or phrase in Zeroizing before anything that can return.
  tests/secret_names.rs reads the source: a password, passphrase, mnemonic or recovery-word name with
  a plain owned type, or on a type that derives Debug, fails it. Its EXCEPTIONS list takes a reason.
- NewRecoveryPhrase and WordAnswer go through the IPC layer as String: redacting Debug, wiped on drop.
- A stored cost outside the bounds answers password_settings_refused from
  commands/key_rotation.rs::verify_password; the document export password check still says internal.

## Account lockout (items.id=632, decisions.id=856 and 975)
- The policy is auth/lockout.rs: 5 counted failures in 15 minutes lock a key for 5 minutes; each further
  lock needs 5 NEW failures and doubles, to 1 hour. No admin override and no switch in the app. Only an
  explicit instance_config auth_lockout_enabled='disabled' turns it off (development).
- An attempt is ON FILE before it is checked (items.id=1028): lockout::begin_attempt writes it, and an
  attempt that cannot be written is not made (`attempt_not_saved`, the same for any password). The
  caller then takes it back (Attempt::discard: right password, or no guess was tested) or counts it
  (Attempt::count, which applies the lock). A lock that could not be written then is applied by the
  next begin_attempt. record_failure is the phrase path's. Count and lock are one transaction.
- A busy shared.db is not a disk failure (items.id=1047): BeginError::Busy answers `attempt_busy` at
  sign-in and the existing Busy for a key change. A successful sign-in resets the lockout while the
  attempt gate is still held.
- A password path holds lockout::attempt_gate across check, derivation and record, and releases it before
  any rotation or writer drain. verify_password takes the guard as an argument.
- Reset: a successful SIGN-IN, and a successful restore or cancel BY PHRASE. Nothing else. A change
  password, export check or cancel by password never resets.
- A wrong recovery phrase is kind='phrase': history, never counted, never blocked.
- A typed name with no account is counted and locked like an account, but filed only as
  'u:' + Argon2id(name, auth_name_salt). shared.db is readable from disk: never store the typed text.
- Signed-out answers (login, cancel by password) each cost one derivation, locked ones included. Do not
  add an early return that skips it. The signed-in check (verify_password) refuses before deriving.
- Failure rows are pruned after 30 days; a lockout row goes once its lock ended that long ago and no
  failure row is left for its key.
- Times are wall clock: a clock moved back must not stretch a lock or hide new failures (counted_from is
  clamped). A row whose locked_until is not after locked_at is a reset, not a lock.
- A crash, or a command future dropped, during a derivation leaves the attempt on file, so it counts.
  Two debug-build instances do not share the gate (release builds are single instance).
- ACCEPTED LIMITS (items.id=1028). Times are wall clock: each jump FORWARD past a lock gives 5 more
  guesses, and a jump past 30 days prunes every account's history. A clock moved BACK leaves earlier
  guesses uncounted. Anyone who can write shared.db can end a lock or remove the rows. The lockout
  slows guessing at the screen; it is no defence against someone who controls the machine.

## Key rotation and files it cannot use (items.id=630, 1028)
- Not reasons to refuse: operating system litter (Thumbs.db, desktop.ini, .DS_Store, ._ files) and a
  quarantined sidecar of a known database. Both are left alone. Stale .tmp files are deleted at the
  start of the forward pass, not in preflight.
- A blob that reads and opens under neither key is logged, left byte-identical and recorded on its
  item row (state committed, note "opens under neither key; left as it is"). It never blocks a
  password change, restore or new recovery phrase. A blob that cannot be READ refuses the rotation
  with nothing changed.
- A DAMAGED database (items.id=1028) is one that fails page authentication (cipher_integrity_check rows
  "HMAC verification failed for page N" or "page N has an invalid size ..."; any other row is an error
  and refuses), or that SQLite calls corrupt or not a database, AFTER stale sidecars are settled, while at least one other database (not
  an empty file) opens under the old key. Busy, I/O and permission errors still refuse. None opening
  refuses (DatabaseUnreadable). It is never written to: its item row gets the note DAMAGED, and after
  promotion (before finish, so resume completes it) it is renamed `<name>.damaged-e<old epoch>` with
  its sidecars, which the inventory ignores. No old key is kept, so it can never be opened again.
- A RESTORE REFUSES a database under another key (items.id=1047): whole pages and none
  authenticates (key_rotation_io::is_under_another_key), a Persona folder copied back from an older
  backup, say. Some pages passing, or a file not whole pages, is damage. A damaged first 16 bytes
  (the salt) reads as another key and is refused too.
- A restore sets damaged databases aside without asking, and so does a resume. A fresh password change
  or new phrase changes nothing and answers `data_damaged` with the list and a token; the call repeated
  with that token proceeds only if the list is still the same.
- `quick_check` failing with every page authentic is NOT damage: re-keyed as usual, and not asked to
  pass quick_check afterwards.
- What was left behind is shown after sign-in until dismissed (user_key_rotation_items.notice_seen,
  shared_052). The rows are the only record. The notice lists both damaged databases and documents
  no key opens (kind saved_result_files).
- An empty replacement database must never permit more than the lost one did. Lost consents, limits
  and provider choices make the app ask or refuse; every catalogued personal field defaults to omit;
  a Persona with no registry entry reads as "protected". Check this for any new restricting setting
  stored in a per-account or per-Persona database.
- Setting aside a Persona's personal.db also deletes its OWNER rows in persona_share_sync_settings
  (integration_keys.db): an empty snapshot would read to a recipient as "everything was deleted". Any
  new push of personal.db content must be stopped here too. Group sync pushes only on a write.
- A recipient's view_cache.db set aside refills only when the sharer's content next changes (push is
  hash-gated).
- After a restore phrase has matched the stored recovery key and opened the seal, NOTHING is recorded
  as a wrong guess.
- A leaked migration_lock of this host and pid under another uuid is reclaimed at once. That is by
  design and matters only where two app instances can share a pid (separate pid namespaces, as
  Flatpak or Snap would give).
- Rollback carries on past a file it cannot undo and reports the first failure at the end.

## The recovery key is proven before anything is sealed to it (items.id=1029, audit M-1)
shared.db is plaintext and writable by anything running as the user.
- shared_051: recovery_key_mac_hex (live) and staged_recovery_key_mac_hex, an HKDF MAC of the
  recovery public key under the data key, bound to user, epoch and format version (data_key.rs).
- Password change: the live MAC must verify under the old data key, else
  KeyRotationError::RecoveryKeyUnverified, nothing changed. An account from before shared_051 has
  none and must create a new recovery phrase (or restore) first. Never write a MAC at unlock for
  whatever key is stored: that would vouch for a planted one.
- Restore: the stored key must equal the one derived from the typed phrase
  (RotationRequest::Restore.recovery_public_key); the MAC is not consulted, and a fresh one is staged.
- New phrase: the key comes from the new words.
- The staged MAC is checked before promotion; the read-back checks the live one. A rotation that
  staged none (promoted before shared_051) owes none, or it could never finish.
- sharing_keypair envelopes refuse a low-order recipient or ephemeral key (was_contributory).

## Damaged account files (items.id=1083)
- Sign-in (auth/account_files.rs): a damaged integration_keys.db or cloud_chat_cookies.db is renamed
  `<name>.damaged-e<epoch>` and made again. Pages that do not authenticate count only when another database
  opens under the key; a structure-only failure proves the key itself. Busy, disk full and a newer schema
  move nothing. Never tell a wrong password as damage.
- auth/keys_salvage.rs copies what can be read, table by table, on a fresh connection each (SQLCipher answers
  nothing more after one bad page). TABLES lists what each table may carry: never a consent, never an
  unattended approval, only refusals of providers, no push hash. A NEW KEYS TABLE MUST BE ADDED THERE (a
  test fails otherwise). The sharing identity (identity_key) and persona_share_keys cross together or not at
  all: a lost record with the identity kept would let an old grant be accepted again. The set-aside file is opened read-only. `.salvage` and `.rebuild` make it
  repeatable after a stop.
- A restore or resume must salvage inside set_aside_damaged, before the old key is gone, and must not replace
  a keys file that already opens under the new key.
- What was lost is told from users/<id>/account_files.notice (codes only), merged into the damaged-data
  notice.
- One damaged Persona file: commands/persona_files.rs, only on the person's click. Setting personal.db aside
  deletes its owner share rows first.
- persistence/shared_spare.rs: instance/shared.spare.db, used only when shared.db is damaged, missing or
  without accounts while account folders exist. Written at startup, sign-in, after a key change, and (in the
  background, `request`) after a change that tightens something: Focus settings, collection consent, provider
  criteria, catalog apply or rollback, group removal or re-key, view-share withdrawal. A NEW USER-DRIVEN WRITE
  TO shared.db THAT TIGHTENS A LIMIT, CONSENT OR SHARE MUST CALL IT. A failed write keeps the old spare,
  except after a key change (its wrap is of a dead key). A withdrawn view share is also recorded in
  instance/shared.withdrawn before the commit and applied again on restore (with status accepted: the sweep
  sends a withdrawal for accepted shares only). Synced shares have no withdrawal yet; one that is added
  needs the same record. No new account is offered or made
  while account folders exist (`account_list_lost`).
- With nothing of a keys file readable the notice is one sentence (`settings_unreadable`), not the list.
- Persona names: persistence/persona_label_store.rs keeps a second copy of name, type and colour in each
  Persona's personal.db (personal_020). persona_registry stays the authority; the copy is read only for a
  Persona with no registry row, at sign-in and after personal.db is set aside, then `names` is in the notice
  only if some stayed lost. Only that file names the table (test), so nothing carries it off the computer.
  Nothing changes a Persona's type today. WHOEVER ADDS A RENAME OR TYPE CHANGE MUST WRITE THE COPY TOO, and
  must not let an older copy restore a looser type.
- No raw database or file-system text reaches a screen: bindings' typedError goes through
  frontend/src/lib/commandError.ts; a `catch` of a thrown error uses `thrownText`.

## Files in use during a key change (items.id=798, review AUTH-7)
- On Windows, OS errors 5, 32 and 33 (another program has the file open) are transient: the item's
  bounded retry (REKEY_ATTEMPTS) takes them, and retry_io does the same for the stale-tmp delete and
  set_aside. An I/O error from a database or blob step stays RotationError::Io so its code is
  visible. A final failure rolls back; if the undo hits the same lock, the rotation resumes at the
  next unlock. Not run on Windows. SQLite's own file errors during PRAGMA rekey are not covered.

## Group-key rotation is two-phase (items.id=635)
auth/group_membership.rs apply_pending_rotations: record the new key as
group_keys.pending_group_key_hex, re-key group.db with key_rotation_io::rekey_db_file, promote, update
the registry, mark the row applied. Which key group.db is under is found by opening it, never assumed.
- A pending key left by a stop is settled before the next rotation and at sign-in
  (rehydrate_group_keys). If promoting it cannot be written, nothing may write another pending key.
- A group's rotations apply in the order queued: after a readable row fails, that group's later rows
  wait. Applying a newer key and then the older one would hand group.db back to a removed member.
- save_group_key clears the pending key: call it only when stating the key group.db is under.

## Group signing and the members table (items.id=659; decisions.id=861, 918, 919, 921)
- Per-Persona, per-group, per-DEK-epoch Ed25519 key: seed = HKDF-SHA256 of the data key, info
  `QuietRabbit-v1|group-signing|<group_id>/<persona_id>|<user_id>|epoch:<n>` (subkeys::derive_signing_seed).
  Never stored, not a DbPurpose; auth/group_signing.rs builds the key. ed25519-dalek is pinned exactly
  (`=3.0.0`); upgrade deliberately.
- The roster is admin-signed canonical bytes (Roster::canonical_bytes, domain `QuietRabbit-v1|group-roster|`).
  verify_roster is strict and needs the pinned admin key. Trust on first use: an invitee pins the admin key
  the snapshot carries (group_member_store::pin_snapshot); later rosters must verify against that pin.
- Member ids (items.id=660 U1, audit L-27): inside a group a member is named by a random 128-bit id its own
  install chose (the creator at creation, the invitee at accept), never by a Persona id. Rosters, invitations and
  sync files carry member ids only. A Persona id stays in two LOCAL columns: group_members.local_persona_id and
  the group_self row. An invited row is keyed `invited:<invitation id>` until the join statement names it.
- group_003.sql: group_members, group_self, group_roster_state, group_key_successors. The admin flag and admin row are
  immutable and there is one admin Persona (decisions.id=921: the creator). An invited member has no key
  (key_epoch 0) and is not in a roster until its join statement exists (step 5, not built).
- Invitation payload is format version 2 and carries the signed roster snapshot; the rotation payload is
  version 1 inside a signed wrapper (below). No v1 invitation parses. send_invitation takes an `Inviter`,
  is admin-only and fails closed when the admin key epoch changed (until step 6, the successor statement).
  Tests that only need a shared.db invitation row use send_invitation_for_test.
- remove_group_member takes `acting_persona_id` (checked with require_persona_of);
  group_membership::authorize_departure: "left" only for oneself, "removed" only by the admin, never of oneself.
  The admin's own "left" is refused while others remain (items.id=1071); `rekey_group` is admin only. A CLOSED group
  (items.id=1073, group-sync.md) refuses both with `GroupClosed`, and so does every signed write, an invitation and a
  rotation; an admin who is alone withdraws her unanswered invitations when she leaves.
- NOT built, must land before items.id=407 or any release build: step 5 (join statements, roster and member
  sync paths) and step 6 (the after_sharing_key_rotation successor statement, pass `&run.old_dek`). Until
  then a late joiner's leave is refused by the roster checks that need step 5, and no screen reaches these commands.
- Signed envelopes (items.id=660 U5, audit R42-1, decisions.id=920 point 5): invitations and rotations are
  wrapped by auth/envelope_signing.rs. The wrapper names the kind (invitation iff reason none), reason (left or
  removed), group id, sender member id and epoch, a u64 key generation, a group-salted recipient tag (no raw
  Persona id on the wire), the recipient sharing public key and the roster hash. The Ed25519 signature
  covers all of it plus SHA-256 of the sealed body, and the same header is the AEAD's associated data, so a
  header change fails both.
- Rotation receive order (group_membership::verify_rotation, then apply_one_rotation): parse, kind is
  rotation, header group id equals the ROW's group id (R42-1c), recipient tag and sharing key are ours, the
  signer is an Active pinned member with a key for that epoch in OUR group.db (candidate keys: the resident
  key and any pending key), a "removed" rotation needs the signer to be the admin, the signature verifies;
  only then decrypt. After settling a half-done earlier rotation the generation is compared with
  `group_keys.key_generation`: lower, or equal with a different key, is `Rollback` (R42-1b); equal with the
  same key is this rotation finished after a stop and is marked applied; more than one higher is `GapHeld` unless
  the signer is the admin (items.id=1071, group-sync.md). A "left" signed by the admin is refused.
- Unknown signer is HOLD (`UnknownSigner`): the row is untouched and stays pending, a visible non-fatal
  error is returned and logged, other rows and files are unaffected. Held, rejected, rollback and unreadable
  rows never make later rotations of the group wait (a planted row cannot stop a real one); only a failure
  of the apply steps does. They are retried and reported on every poll, there is no `rejected` status.
- Generation counter: personal.db `group_keys.key_generation` (personal_014, NOT an edit of personal_005)
  and `pending_key_generation`, moved by `promote_pending_group_key` in the same statement as the key. The
  creator's key is generation 1, an invitee takes the envelope's, a rotation is numbered by `next_generation`
  (group-sync.md) as signed by `RotationSigner`.
- An invitation cannot be verified before it is decrypted, because the admin key it is checked against is
  in the roster snapshot inside it (trust on first use). `open_invitation` decrypts, verifies the snapshot,
  then verifies the wrapper against that admin key and the same roster hash, and nothing is written before.
- `remove_member` takes `acting_persona_id` and builds the signer itself (admin for "removed", the leaver for
  "left", key must equal the pinned key for the current epoch, else `SignerEpochChanged`). Tests that queue
  rotations by hand use `group_invitations::test_admin(group_id)` and `RotationSigner::for_test`.
- Limits, stated not fixed: until step 5 only the admin's key reaches other members, so a rotation signed by
  a non-admin leaver is held on every receiver. Two rotations signed at one generation do not merge: the
  first applied wins and the rival stays pending. The sender chooses recipients (a roster check needs step 5).
- The rotation header names the departing member (items.id=660 U6): a "left" rotation names its own signer and
  cannot be built or parsed otherwise, a "removed" one names the member removed (never the signer) or nobody when
  the admin cannot yet name them, an invitation names nobody. The id is signed and part of the AEAD's associated
  data. A refused or held rotation row is logged once per row per process; a failed apply is logged every poll.
- The recipient's account-wide sharing public key is NOT in the wire header (only a group-salted recipient tag),
  so two envelopes for one person in two groups cannot be linked by it. The mailbox rows stay in this install's
  shared.db and no transport for them exists yet.
- Group documents and manifests are signed by the same member keys: see group-sync.md.
- Step 5 (items.id=659): a join statement and the roster file make a new member known to everyone, see group-sync.md.
  `accept_invitation` runs the pinned-roster check before the registry and personal.db writes. A rotation that names a
  departing member marks them removed (with `removed_at`) when it is applied.
- Step 6 (items.id=659): a data-key rotation signs a successor statement with the old group key for every group of the
  account, after promotion and before `finish_rotation`, on the fresh and the resume path (items.id=1070 M2). A key so
  replaced signs no new rotation, document, manifest or roster (group-sync.md, items.id=1070 H1). The admin's
  own change re-signs the roster at the new admin epoch. See group-sync.md.
- Closing a group (items.id=1073): `Roster::is_closing` lets a removed signer entry verify only when EVERY entry is
  removed; the closed state is derived from the admin's row at the stored admin epoch (`group_member_store::is_closed`),
  and `apply_roster` checks it before anything else. See group-sync.md.
- Step 8 (items.id=659): list_group_members and set_group_member_verified (auth/group_member_view.rs). Fingerprint
  check is display only and local. See group-sync.md.

## Boxes that take a secret (items.id=1076, Jason 2026-12-26)
- Recovery words and passwords are typed into `<input type="password">` only. It is the one mark every webview
  maps itself; a textarea or text box tells the input method nothing, and WebKitGTK hands it the whole box
  content (seen with Fcitx 5). A password box cannot be unmasked by CSS, so what is shown is written
  under it (TypedSecret.tsx). Never switch the type to show text.
- Recovery words: RecoveryWordsField.tsx only (the 24-word boxes and the word check). Words show while typed,
  numbered; one word of the check has no number. PasswordField.tsx: the eye button shows the text under the box.
- In the 24-word box Enter ends the word and never submits (people press it between words); the word check keeps
  Enter.
- Nothing shows under a disabled box. No live region and no `aria-describedby` on that text (`aria-details`),
  not selectable, it wraps.
- Paste and drop into the recovery box are put in by the field (typedSecretRules.pasteInto): line breaks, tabs
  and unusual spaces become one space, and a space is added beside a word. Never leave a line break to the webview.
- auth/secretFields.test.ts scans every input and textarea under src; a new box under auth/ that is not a
  password box needs a line in NOT_SECRET.
- The group names `auth.typedSecret.*` are placeholder wording, Chat-BRAND's.
- Limits: an input method may ignore the mark; XIM carries none (the AppImage's input path is not checked);
  on a Wayland session without GTK_IM_MODULE, GTK 3 sends surrounding text for a password box too (read in
  source), marked sensitive. Windows, macOS, IBus and screen readers are not verified. Passwords typed in
  Cloud Chat panes are covered on their own, by the kind of the focused box in the page (items.id=1076,
  cloud-chat-pane-input.md "Which field has the keyboard").

## Known answers for the stored formats (items.id=1005)
- src-tauri/tests/crypto_known_answers.rs pins the sharing keypair, the v1 and v2 envelopes, the recovery
  keypair, its MAC and seal, group signing, and one stock-age Moving Day file (tests/fixtures/crypto_kat/).
  Every value came from another implementation. NEVER regenerate one from this code: a red test means a stored
  or exchanged value would change, and users would be locked out of it. Run it before any bump of age,
  x25519-dalek, curve25519-dalek, ed25519-dalek, hkdf, sha2 or chacha20poly1305.
- Not pinned there: the items.id=1038 formats (identity code, sharing-key binding, persona share grant and
  update file) and the group signed formats (envelope_signing, group_sync/signed_files).
