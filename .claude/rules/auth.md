---
paths:
  - "src-tauri/src/auth/**"
  - "src-tauri/src/commands/auth.rs"
  - "src-tauri/src/commands/key_rotation.rs"
---

## Key Architectural Decisions

- Account creation order (items.id=614, 630): an account row is written only after its first per-account databases (integration_keys.db, cloud_chat_cookies.db) exist, and a failed first-run bootstrap removes users/<user_id>/ and leaves no row. A later login recreates a missing first database under the same data key.

- Recovery key: BIP39 mnemonic of 256-bit recovery entropy, independent of the data key. The app stores only the derived recovery public key and the data key sealed to it; every password change, restore and new recovery phrase rotates the data key. See AUTH_MULTIUSER_ARCHITECTURE.md Sections 4.0 and 5.1.

## Account lockout (items.id=632, decisions.id=856 and 975)
- The policy is auth/lockout.rs: 5 counted failures in 15 minutes lock a key for 5 minutes; each further
  lock needs 5 NEW failures and doubles, to 1 hour. No admin override and no switch in the app. Only an
  explicit instance_config auth_lockout_enabled='disabled' turns it off (development).
- Count and lock are one transaction in lockout::record_failure. Every password path records through it.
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
- A command future dropped during a derivation releases the gate and records nothing (the app never drops
  one). Two debug-build instances do not share the gate (release builds are single instance).

## Key rotation and files it cannot use (items.id=630, 1028)
- Not reasons to refuse: operating system litter (Thumbs.db, desktop.ini, .DS_Store, ._ files) and a
  quarantined sidecar of a known database. Both are left alone. Stale .tmp files are deleted at the
  start of the forward pass, not in preflight.
- A blob that reads and opens under neither key is logged, left byte-identical and recorded on its
  item row (state committed, note "opens under neither key; left as it is"). It never blocks a
  password change, restore or new recovery phrase. A blob that cannot be READ refuses the rotation
  with nothing changed. A database that will not open refuses.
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
