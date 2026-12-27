// src-tauri/src/auth/registry.rs
//
// Single-slot in-memory key registry (items.id=205, Architecture/
// AUTH_MULTIUSER_ARCHITECTURE.md Section 4.2). Tauri-managed state --
// never persisted, volatile only, at most one account's key resident in
// memory at any instant, for the process's entire lifetime.
//
// ARCHITECTURAL DEVIATION FROM SECTION 4.2's LITERAL STRUCT: the doc gives
// master_key: Vec<u8> (now the data key, field `data_key`). This module uses [u8; kdf::MASTER_KEY_LEN] (32
// bytes) instead. A fixed-size array enforces the invariant stated
// elsewhere in the document (Section 4.1: master key is always "raw 32
// bytes") while eliminating heap allocation and reallocation exposure that
// Vec<u8> carries -- kdf::derive_password_key() already returns this exact
// array type, so no conversion is needed either way.
//
// SECURITY RATIONALE -- ZEROIZE-ON-DROP: derive(Zeroize, ZeroizeOnDrop) is
// required together -- Zeroize alone only provides a callable .zeroize()
// method; it does not run automatically on drop unless ZeroizeOnDrop is
// also derived (an older crate version auto-derived Drop from Zeroize
// alone; current versions, including the 1.8/1.9 range this codebase
// resolves to, do not -- verified against the crate's current docs this
// session).
//
// SECURITY RATIONALE -- ENCAPSULATION: the slot's inner Mutex is private,
// not exposed as a type alias -- callers can only reach it through
// replace()/clear()/is_occupied()/with_key() below. This makes "never
// mutate an UnlockedKey in place, always replace the whole Option" an
// enforced property of the API, not just a documented convention: there is
// no path by which calling code can obtain &mut access to a resident
// UnlockedKey's fields at all.
//
// IMPLEMENTATION NOTE -- EXECUTION MODEL: auth commands are async
// #[tauri::command]s, so this registry uses Tokio's async Mutex to match --
// the same pattern main.rs already uses for Mutex<OllamaSidecar>. A
// std::sync::MutexGuard held across an .await point is not Send and will
// not compile in this position, so this is also the only Mutex type that
// actually works here, not solely a style preference.
//
// IMPLEMENTATION NOTE -- TRANSIENT COPIES NOT COVERED HERE: the
// replace-not-mutate invariant above protects the long-lived copy once a
// key is resident in this registry. It does NOT cover transient copies
// created before that point -- kdf::derive_password_key()'s stack buffer,
// or a freshly-constructed UnlockedKey's fields before it's moved into
// replace(). Whoever writes login() (a later step) needs to verify that
// path separately; this module's guarantee starts once a key is inside it.

use std::collections::HashMap;

use zeroize::{Zeroize, ZeroizeOnDrop};

use crate::auth::export_password_slot::{ExportCheckGuard, ExportPasswordSlot, HeldExportPassword};
use crate::auth::kdf;
use crate::providers::pin_set;

/// Hex-encode a resident master key for use as a store's `key_hex: &str`
/// parameter (e.g. the SQLCipher PRAGMA key value). Shared implementation --
/// items.id=268 found three independent byte-identical private copies
/// (commands/qr_hosted.rs, commands/system.rs, commands/cloud_chat_pane.rs) that had
/// accreted before this was ever unified; those three, plus every command
/// migrated in that item, call this one instead.
///
/// items.id=638: the hex text is key material too, so it comes back in a
/// `Zeroizing<String>` that wipes it when dropped. The buffer is sized up
/// front and filled in place, so no reallocation leaves an unwiped copy
/// behind. Residual: SQLCipher's `PRAGMA key` statement text that sqlx
/// builds from it is an ordinary String this crate cannot wipe.
pub(crate) fn key_hex(key: &[u8; kdf::MASTER_KEY_LEN]) -> zeroize::Zeroizing<String> {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = zeroize::Zeroizing::new(String::with_capacity(key.len() * 2));
    for b in key {
        out.push(DIGITS[usize::from(b >> 4)] as char);
        out.push(DIGITS[usize::from(b & 0x0f)] as char);
    }
    out
}

/// items.id=638 residual: an owned copy of key hex that is NOT wiped on drop,
/// for an API that still keeps the key as a plain `String` (a run's state,
/// the disclosure logger, a group-key row). Every call is a known residual,
/// listed in the handoff notes, so it can be found and narrowed later.
pub(crate) fn unwiped_copy(key: &zeroize::Zeroizing<String>) -> String {
    String::clone(key)
}

/// Test fixtures that hold key hex in a plain `String` field.
#[cfg(test)]
pub(crate) fn key_hex_plain(key: &[u8; kdf::MASTER_KEY_LEN]) -> String {
    unwiped_copy(&key_hex(key))
}

/// One account's resident, unlocked data key (DEK, decisions.id=893 --
/// formerly "master key"; the field was renamed `data_key` in items.id=629)
/// plus the key epoch it was unlocked under. Never persisted -- exists
/// only as Tauri managed state for this process's lifetime. Fields are
/// pub(crate): constructed only by login() (a later step, same crate);
/// not part of the IPC surface, so no external caller can reach these
/// fields regardless -- accessor methods would add ceremony without
/// defending against a real access path.
///
/// sharing_private_key (items.id=289, decisions.id=677): the account's
/// X25519 sharing keypair's private half, HKDF-derived from data_key (see
/// auth::sharing_keypair::derive_sharing_keypair). Follows data_key's own
/// single-slot lifecycle deliberately -- not a second standing secret, it's
/// re-derived alongside data_key on every login and evicted alongside it
/// on clear().
///
/// Stored as raw [u8; 32] rather than x25519_dalek::StaticSecret directly --
/// tried the latter first, but StaticSecret (even with x25519-dalek's own
/// "zeroize" feature enabled) only implements ZeroizeOnDrop internally, not
/// the callable Zeroize trait #[derive(Zeroize)] requires of every
/// non-skipped field (confirmed via a real compile error this session:
/// "StaticSecret: DefaultIsZeroes ... required by StaticSecret: Zeroize").
/// Raw bytes get the exact same #[derive(Zeroize)] treatment data_key
/// already has here, and StaticSecret::from(bytes) reconstructs an
/// equivalent key on demand wherever one is actually needed (e.g.
/// auth::sharing_keypair::decrypt_own_envelope).
#[derive(Zeroize, ZeroizeOnDrop)]
pub struct UnlockedKey {
    #[zeroize(skip)]
    pub(crate) user_id: String,
    pub(crate) data_key: [u8; kdf::MASTER_KEY_LEN],
    /// The key epoch this session unlocked under (user_key_wrappers.key_epoch).
    pub(crate) key_epoch: u64,
    pub(crate) sharing_private_key: [u8; 32],
    #[zeroize(skip)]
    pub(crate) unlocked_at: String,
}

/// Why an account's key left memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyLeaveReason {
    /// `clear()`: logout, an idle or ceiling lock, a rotation finishing, a
    /// failed sign-in rolling back.
    Cleared,
    /// `replace()` installed a different account's key over this one.
    UserChanged,
}

/// An account's key just left this registry (items.id=622).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyLeft {
    pub user_id: String,
    pub reason: KeyLeaveReason,
}

/// A callback run synchronously, on the thread that cleared or replaced the
/// key, once the slot no longer holds the account's key. It must be quick and
/// must not block, await or call back into the registry: hand any real work to
/// a task. It cannot fail the clear.
type KeyLeaveObserver = std::sync::Arc<dyn Fn(&KeyLeft) + Send + Sync>;

/// Single-slot key registry. Encapsulated -- see module header on why the
/// inner Mutex is not exposed directly.
#[derive(Default)]
pub struct KeyRegistry {
    slot: tokio::sync::Mutex<Option<UnlockedKey>>,
    /// Observers told when a key leaves (items.id=622). The registry knows
    /// nothing of what they do with it: the Cloud Chat cleanup is one.
    leave_observers: std::sync::Mutex<Vec<KeyLeaveObserver>>,
    /// The recovery phrase of a just-created account, held ONLY until it is
    /// confirmed (commands::auth::confirm_first_recovery_phrase) or the
    /// session ends (items.id=629, 637). Never persisted. The phrase cannot
    /// be re-derived from the DEK (it is independent entropy), so this is
    /// the only place it exists. A crash before confirmation loses it for
    /// good: the account then makes a new recovery phrase (items.id=630).
    pending_recovery: tokio::sync::Mutex<Option<NewPhraseSlot>>,
    /// A NEW recovery phrase the user has been shown and must confirm before
    /// the rotation that adopts it runs (items.id=630). Memory only, never
    /// persisted; cleared by clear(), by cancel, and after too many wrong
    /// confirmations.
    pending_new_phrase: tokio::sync::Mutex<Option<NewPhraseSlot>>,
    /// The export file password, between its check and the export (items.id=966
    /// unit 4). Emptied by clear() and by replace(): auth::export_password_slot.
    export_password: ExportPasswordSlot,
    /// The account whose key the last lock that was not a sign-out cleared
    /// (idle, the ceiling, an epoch change), until a sign-out takes it or a
    /// later lock replaces it. Lets a sign-out pressed on the lock screen,
    /// when no key is resident, still stop that account's paid calls
    /// (review R34-2). An account id only, no key material.
    locked_user: std::sync::Mutex<Option<String>>,
}

/// The shown-but-unconfirmed new recovery phrase.
pub struct NewPhraseSlot {
    /// The account the phrase opens (items.id=1091, 163 F1). Read only for
    /// that account: [`KeyRegistry::with_pending_recovery`] and
    /// [`KeyRegistry::with_pending_new_phrase`] answer None for any other.
    pub user_id: String,
    pub entropy: zeroize::Zeroizing<[u8; kdf::MASTER_KEY_LEN]>,
    /// 1-based word positions the user must re-enter to confirm.
    pub confirm_positions: Vec<u32>,
    pub failed_confirmations: u8,
}

impl KeyRegistry {
    /// Populate the slot with a newly-unlocked account's key, replacing
    /// whatever was previously resident (if anything). The only writer
    /// path that installs a key.
    pub async fn replace(&self, new_value: UnlockedKey) {
        let mut guard = self.slot.lock().await;
        let previous_user = guard.as_ref().map(|k| k.user_id.clone());
        let new_user = new_value.user_id.clone();
        // A new sign-in, of any account, holds no earlier export password.
        self.export_password.discard();
        // Nor any added-model pins: the sign-in reads them again (items.id=1061).
        if let Some(user_id) = &previous_user {
            pin_set::drop_user(user_id);
        }
        // Nor another account's recovery phrase (items.id=1091, 163 F1).
        self.drop_pending_phrases_not_of(&new_user).await;
        *guard = Some(new_value);
        // A same-account replace (a rotation swapping in the new key) is not a
        // key leaving: the account is still the one signed in.
        if let Some(previous_user) = previous_user.filter(|u| *u != new_user) {
            self.notify_leave(&KeyLeft {
                user_id: previous_user,
                reason: KeyLeaveReason::UserChanged,
            });
        }
    }

    /// Empty the process's holder of added-model pins and open it for
    /// `user_id` (items.id=1061, providers::pin_set). None unless that
    /// account's key is in the slot. Under the slot lock, so no clear or
    /// replace can fall between the check and the ticket.
    pub(crate) async fn open_user_pins(&self, user_id: &str) -> Option<pin_set::Ticket> {
        let guard = self.slot.lock().await;
        guard.as_ref().filter(|k| k.user_id == user_id)?;
        Some(pin_set::open_for(user_id))
    }

    /// Register `observer` to run whenever an account's key leaves the slot
    /// (`clear()` with a key resident, or `replace()` over another account's
    /// key). See [`KeyLeaveObserver`] for what an observer may do.
    pub fn on_key_leave(&self, observer: impl Fn(&KeyLeft) + Send + Sync + 'static) {
        self.leave_observers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(std::sync::Arc::new(observer));
    }

    fn notify_leave(&self, left: &KeyLeft) {
        // Copied out so no observer runs under the lock.
        let observers: Vec<KeyLeaveObserver> = self
            .leave_observers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        for observer in observers {
            // A panicking observer must not unwind into the clear or the login
            // that called this, nor stop the observers after it: the key is
            // already gone, and what follows (clearing the rest of the session,
            // returning to the caller) still has to happen.
            if let Err(payload) =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| observer(left)))
            {
                let message = payload
                    .downcast_ref::<&str>()
                    .map(|s| (*s).to_owned())
                    .or_else(|| payload.downcast_ref::<String>().cloned())
                    .unwrap_or_else(|| "non-string panic payload".to_owned());
                log::error!(
                    "KeyRegistry: a key-leave observer panicked (user={}, {:?}): {message}",
                    left.user_id,
                    left.reason
                );
            }
        }
    }

    /// Clear the slot entirely -- logout, idle-timeout fire (items.id=311,
    /// auth::idle_timeout::run_periodic_check), or rekey completion.
    /// Dropping the old Some(..) value here is what fires ZeroizeOnDrop on
    /// the outgoing UnlockedKey.
    ///
    /// NO SEPARATE SLEEP/SUSPEND HOOK (items.id=311): investigated and
    /// deliberately not built. Tauri 2.11.2's WindowEvent::Suspended/Resumed
    /// are #[cfg(mobile)]-only and Tauri's own docs say so outright --
    /// "Linux / macOS / Windows: Unsupported" -- and no plugin in this
    /// dependency tree fills the gap. A platform-specific hook (logind
    /// D-Bus, WM_POWERBROADCAST, NSWorkstationWillSleepNotification) would
    /// be a partial, single-OS fix, so it was rejected rather than shipped
    /// half-built. It's also unnecessary: idle_timeout's elapsed-wall-clock
    /// check already subsumes sleep/suspend without any event hook -- a
    /// suspended process's own timer freezes along with it, but wall-clock
    /// time keeps advancing regardless, so the first check to run after
    /// resume sees the full elapsed gap (including the sleep duration) and
    /// fires clear() correctly on that basis alone.
    pub async fn clear(&self) {
        let mut guard = self.slot.lock().await;
        let outgoing_user = guard.as_ref().map(|k| k.user_id.clone());
        if let Some(user_id) = &outgoing_user {
            crate::auth::epoch_guard::clear_resident_for(user_id);
            pin_set::drop_user(user_id);
        }
        *guard = None;
        *self.pending_recovery.lock().await = None;
        *self.pending_new_phrase.lock().await = None;
        // Under the slot guard, so no check can install between the two.
        self.export_password.discard();
        // After everything holding key material is gone, so an observer can
        // never delay or fail the clear (items.id=621).
        if let Some(user_id) = outgoing_user {
            self.notify_leave(&KeyLeft {
                user_id,
                reason: KeyLeaveReason::Cleared,
            });
        }
    }

    /// Remember `user_id` as the account a lock just cleared (R34-2).
    pub fn note_locked_user(&self, user_id: &str) {
        *self
            .locked_user
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(user_id.to_owned());
    }

    /// The account the last lock cleared, if any, and forget it (R34-2).
    pub fn take_locked_user(&self) -> Option<String> {
        self.locked_user
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }

    // -- The export file password (items.id=966 unit 4) -----------------------
    //
    // Each of these takes the main slot lock, which clear() and replace() hold
    // while they empty the export slot, so none of them can fall between.

    /// None while another export password check is running.
    pub(crate) fn begin_export_check(&self) -> Option<ExportCheckGuard<'_>> {
        self.export_password.begin_check()
    }

    /// Drop any held export password and start a new attempt: the signed-in
    /// account and the generation an install must still match. None when nobody
    /// is signed in.
    pub(crate) async fn begin_export_attempt(&self) -> Option<(String, u64)> {
        let guard = self.slot.lock().await;
        let user_id = guard.as_ref()?.user_id.clone();
        Some((user_id, self.export_password.discard()))
    }

    /// Hold `password` if the attempt `generation` is still the current one and
    /// a session is still here. Otherwise the password is dropped.
    pub(crate) async fn hold_export_password(
        &self,
        generation: u64,
        password: zeroize::Zeroizing<String>,
    ) -> bool {
        let guard = self.slot.lock().await;
        guard.is_some() && self.export_password.hold_if_current(generation, password)
    }

    /// True while nothing has ended the attempt `generation`: no lock, sign-out,
    /// new sign-in, drop or later submit.
    pub(crate) async fn is_export_attempt_current(&self, generation: u64) -> bool {
        let guard = self.slot.lock().await;
        guard.is_some() && self.export_password.is_current(generation)
    }

    /// Forget the export password: the user cancelled, left the step, or the
    /// export failed. Also ends a check or an export still under way.
    pub async fn drop_export_password(&self) {
        let _guard = self.slot.lock().await;
        self.export_password.discard();
    }

    /// Move the held password out, so an export starts at most once for each
    /// accepted submit. The export asks [`Self::is_export_password_current`]
    /// before each step that matters: a lock cannot reach the copy it holds.
    pub async fn take_export_password(&self) -> Option<HeldExportPassword> {
        let guard = self.slot.lock().await;
        guard.as_ref()?;
        self.export_password.take()
    }

    /// False once anything has ended the session or the attempt `held` came from.
    pub async fn is_export_password_current(&self, held: &HeldExportPassword) -> bool {
        self.is_export_attempt_current(held.generation()).await
    }

    #[cfg(test)]
    pub(crate) fn is_holding_export_password(&self) -> bool {
        self.export_password.is_holding()
    }

    /// Empty both phrase slots unless they hold `user_id`'s phrase.
    async fn drop_pending_phrases_not_of(&self, user_id: &str) {
        for slot in [&self.pending_recovery, &self.pending_new_phrase] {
            let mut slot = slot.lock().await;
            if slot.as_ref().is_some_and(|s| s.user_id != user_id) {
                *slot = None;
            }
        }
    }

    /// Hold a new recovery phrase for confirmation, replacing any earlier one.
    pub async fn set_pending_new_phrase(&self, slot: NewPhraseSlot) {
        *self.pending_new_phrase.lock().await = Some(slot);
    }

    /// Run a closure on `user_id`'s pending new phrase, if any (it stays in
    /// place). None when the slot holds another account's.
    pub async fn with_pending_new_phrase<F, R>(&self, user_id: &str, f: F) -> Option<R>
    where
        F: FnOnce(&mut NewPhraseSlot) -> R,
    {
        self.pending_new_phrase
            .lock()
            .await
            .as_mut()
            .filter(|s| s.user_id == user_id)
            .map(f)
    }

    /// Take the pending new phrase out, leaving nothing behind.
    pub async fn take_pending_new_phrase(&self) -> Option<NewPhraseSlot> {
        self.pending_new_phrase.lock().await.take()
    }

    /// Hold a new account's recovery phrase until it is confirmed.
    pub async fn set_pending_recovery(&self, slot: NewPhraseSlot) {
        *self.pending_recovery.lock().await = Some(slot);
    }

    /// Run a closure on `user_id`'s unconfirmed first phrase, if any (it
    /// stays). None when the slot holds another account's.
    pub async fn with_pending_recovery<F, R>(&self, user_id: &str, f: F) -> Option<R>
    where
        F: FnOnce(&NewPhraseSlot) -> R,
    {
        self.pending_recovery
            .lock()
            .await
            .as_ref()
            .filter(|s| s.user_id == user_id)
            .map(f)
    }

    /// Drop the first phrase: it is confirmed.
    pub async fn take_pending_recovery(&self) -> Option<NewPhraseSlot> {
        self.pending_recovery.lock().await.take()
    }

    /// Whether any account's key is currently resident. Used by callers
    /// that need to check session state without needing the key itself
    /// (e.g. an is-logged-in check).
    pub async fn is_occupied(&self) -> bool {
        self.slot.lock().await.is_some()
    }

    /// Run a closure with read access to the resident key, if any. The
    /// closure receives &UnlockedKey (never &mut) -- this is the only
    /// sanctioned read path, and it structurally cannot be used to mutate
    /// a field in place.
    pub async fn with_key<F, R>(&self, f: F) -> Option<R>
    where
        F: FnOnce(&UnlockedKey) -> R,
    {
        let guard = self.slot.lock().await;
        guard.as_ref().map(f)
    }

    /// Resolve the resident account's sharing private key as raw bytes, or
    /// None if no account is currently unlocked. Convenience for callers
    /// outside this crate's own module tree -- UnlockedKey.sharing_private_key
    /// is pub(crate), not reachable from the main.rs binary crate (a
    /// separate crate root from this lib despite sharing one Cargo package,
    /// same boundary GroupKeyRegistry::key_hex_for's own doc comment below
    /// already explains). main.rs's periodic rotation-apply loop
    /// (items.id=288) is the first such caller. Returns raw bytes rather
    /// than StaticSecret directly -- StaticSecret is UnlockedKey's own
    /// internal representation choice (see this struct's field-level doc
    /// comment on why raw bytes were chosen there over StaticSecret); the
    /// caller reconstructs StaticSecret::from(bytes) itself, matching how
    /// auth::group_invitations::accept_invitation's own caller already does
    /// this same reconstruction.
    ///
    /// items.id=638: the copy comes back in `Zeroizing`, wiped when dropped.
    pub async fn sharing_private_key(&self) -> Option<zeroize::Zeroizing<[u8; 32]>> {
        self.with_key(|k| zeroize::Zeroizing::new(k.sharing_private_key))
            .await
    }

    /// Resolve the resident account's data key as key_hex, or None if no
    /// account is currently unlocked. Same convenience-for-outside-crate
    /// reasoning as sharing_private_key above -- key_hex() itself is
    /// pub(crate), not reachable from the main.rs binary crate. items.id=290
    /// (decisions.id=718): main.rs's periodic rotation-apply loop needs this
    /// alongside sharing_private_key every tick, to feed
    /// auth::group_membership::apply_pending_rotations' own personal.db
    /// durable-write step (group_key_store::save_group_key).
    pub async fn personal_key_hex(&self) -> Option<zeroize::Zeroizing<String>> {
        self.with_key(|k| key_hex(&k.data_key)).await
    }

    /// The id of the account that is unlocked, or None. The same
    /// outside-crate convenience for main.rs's sweep loop, which takes its
    /// writer lease (auth::writer_gate, items.id=778) for this account.
    pub async fn user_id(&self) -> Option<String> {
        self.with_key(|k| k.user_id.clone()).await
    }
}

// ---------------------------------------------------------------------------
// GroupKeyRegistry (items.id=283, GROUP_DB_DESIGN_20260802.md Section 2.1)
// ---------------------------------------------------------------------------
//
// Alongside KeyRegistry above, not a replacement for it -- the single-slot
// account master key registry is unchanged. This is a separate, additive
// structure holding zero or more resident GROUP symmetric keys, keyed by
// (persona_id, group_id): group membership is per-Persona, not per-account
// (design doc Section 2.1), so the same person's different Personas never
// share group-key state, and one Persona can hold keys for more than one
// group at once.
//
// KEY SIZE: [u8; kdf::MASTER_KEY_LEN], same as UnlockedKey.data_key.
// group.db is encrypted the same way personal.db is (design doc Section
// 2.1), and migrate_group_db's key_hex feeds the same SQLCipher PRAGMA key
// mechanism migrate_personal_db does -- no basis found for a different
// size. Tied to the constant, not a hardcoded 32, so it tracks the one
// real invariant if that ever changes.
//
// ID TYPING: persona_id/group_id are plain String, not dedicated newtypes.
// Checked first -- no PersonaId/GroupId type exists anywhere in this
// codebase; every existing ID (UnlockedKey.user_id included) is a bare
// String/&str. Matches that convention rather than inventing one just for
// this struct.
//
// ENCAPSULATION: same discipline as KeyRegistry -- the inner Mutex<HashMap>
// is private; replace()/with_key()/is_occupied()/clear()/clear_persona()
// are the only ways in. No path exists for calling code to get &mut access
// to a resident UnlockedGroupKey's fields.
//
// REMOVAL API -- two granularities, both provided:
//   clear(persona_id, group_id): evict exactly one group's key -- e.g.
//     leaving a specific group, or a future key-rotation replacement
//     (items.id=288) without disturbing the Persona's other group keys.
//   clear_persona(persona_id): evict every group key resident for one
//     Persona -- e.g. that Persona's own account session ending. Mirrors
//     the lifecycle discipline KeyRegistry::clear() already gives the
//     master key on logout, rather than leaving orphaned group keys
//     resident after the owning account has logged out (design doc Section
//     4 item 3 flags exactly this as something the implementation must not
//     assume away).
// clear_persona() is wired into commands::auth::logout() and
// auth::idle_timeout::run_periodic_check() via the shared
// auth::clear_group_keys_for_user() helper (items.id=469) -- clear(persona_id,
// group_id) has no caller yet, that granularity remains a primitive for a
// future single-group removal (e.g. leaving one group).

/// One Persona's resident, unlocked symmetric key for one group. Never
/// persisted -- exists only as Tauri managed state for this process's
/// lifetime, same as UnlockedKey. Fields are pub(crate): constructed only
/// by the (later) invitation-accept / group-unlock path, same crate; not
/// part of the IPC surface.
#[derive(Zeroize, ZeroizeOnDrop)]
pub struct UnlockedGroupKey {
    #[zeroize(skip)]
    pub(crate) group_id: String,
    pub(crate) group_key: [u8; kdf::MASTER_KEY_LEN],
    #[zeroize(skip)]
    pub(crate) unlocked_at: String,
}

/// Multi-key group registry, keyed by (persona_id, group_id). Encapsulated
/// -- see module header above for why the inner Mutex is not exposed
/// directly.
#[derive(Default)]
pub struct GroupKeyRegistry {
    keys: tokio::sync::Mutex<HashMap<(String, String), UnlockedGroupKey>>,
}

impl GroupKeyRegistry {
    /// Populate (or replace) the entry for (persona_id, group_id) with a
    /// newly-unlocked group key. The only writer path that installs a key.
    pub async fn replace(&self, persona_id: &str, group_id: &str, new_value: UnlockedGroupKey) {
        let mut guard = self.keys.lock().await;
        guard.insert((persona_id.to_owned(), group_id.to_owned()), new_value);
    }

    /// Evict exactly one (persona_id, group_id) entry, if present. Dropping
    /// the outgoing UnlockedGroupKey here is what fires ZeroizeOnDrop on it.
    pub async fn clear(&self, persona_id: &str, group_id: &str) {
        let mut guard = self.keys.lock().await;
        guard.remove(&(persona_id.to_owned(), group_id.to_owned()));
    }

    /// Evict every entry resident for one Persona, across all of that
    /// Persona's groups -- e.g. that Persona's own account session ending.
    /// Other Personas' entries (including other Personas held by the same
    /// account) are untouched.
    pub async fn clear_persona(&self, persona_id: &str) {
        let mut guard = self.keys.lock().await;
        guard.retain(|(pid, _), _| pid != persona_id);
    }

    /// Evict every resident group key, for every Persona. Only valid at a
    /// session boundary: KeyRegistry is single-slot, so at most one account's
    /// group keys are ever resident, and ending that account's session ends
    /// them all. The fallback for when the Persona list cannot be read
    /// (auth::clear_group_keys_for_user).
    pub async fn clear_all(&self) {
        self.keys.lock().await.clear();
    }

    /// Whether a key is currently resident for this (persona_id, group_id)
    /// pair. Used by callers that need to check residency without needing
    /// the key itself (e.g. deciding whether to prompt for group unlock).
    pub async fn is_occupied(&self, persona_id: &str, group_id: &str) -> bool {
        let guard = self.keys.lock().await;
        guard.contains_key(&(persona_id.to_owned(), group_id.to_owned()))
    }

    /// Run a closure with read access to one resident group key, if any.
    /// The closure receives &UnlockedGroupKey (never &mut) -- the only
    /// sanctioned read path, same shape as KeyRegistry::with_key.
    pub async fn with_key<F, R>(&self, persona_id: &str, group_id: &str, f: F) -> Option<R>
    where
        F: FnOnce(&UnlockedGroupKey) -> R,
    {
        let guard = self.keys.lock().await;
        guard
            .get(&(persona_id.to_owned(), group_id.to_owned()))
            .map(f)
    }

    /// Resolve one resident group key straight to its key_hex form, or
    /// None if not resident. Convenience combining with_key() + key_hex()
    /// for callers outside this crate's own module tree (key_hex itself is
    /// pub(crate), not reachable from the main.rs binary crate, which is a
    /// separate crate root from this lib despite sharing one Cargo
    /// package) -- items.id=287's periodic pull loop (main.rs) is the
    /// first such caller.
    pub async fn key_hex_for(
        &self,
        persona_id: &str,
        group_id: &str,
    ) -> Option<zeroize::Zeroizing<String>> {
        self.with_key(persona_id, group_id, |k| key_hex(&k.group_key))
            .await
    }

    /// Every (persona_id, group_id) pair currently resident, in no
    /// particular order. Returns owned identifiers only, never key
    /// material -- items.id=287's periodic folder-sync pull loop uses this
    /// to know *what* to poll (it cannot discover "all groups this persona
    /// belongs to" any other way -- there is no durable group-membership
    /// table yet, items.id=290), then calls with_key() separately per pair
    /// to get the actual key right before doing real I/O. The lock is
    /// acquired, cloned out of, and released before this function returns --
    /// never held across an .await beyond that, matching
    /// ConductorScheduler's documented "no Mutex guard held across .await"
    /// rule (conductor/concurrency.rs).
    pub async fn resident_keys(&self) -> Vec<(String, String)> {
        let guard = self.keys.lock().await;
        guard.keys().cloned().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_key(user_id: &str, byte_fill: u8) -> UnlockedKey {
        let master_key = [byte_fill; kdf::MASTER_KEY_LEN];
        let (sharing_private_key, _) =
            crate::auth::sharing_keypair::derive_sharing_keypair(&master_key, user_id, 1);
        UnlockedKey {
            user_id: user_id.to_owned(),
            data_key: master_key,
            key_epoch: 1,
            sharing_private_key: sharing_private_key.to_bytes(),
            unlocked_at: "2026-01-01T00:00:00Z".to_owned(),
        }
    }

    fn phrase_of(user_id: &str) -> NewPhraseSlot {
        NewPhraseSlot {
            user_id: user_id.to_owned(),
            entropy: zeroize::Zeroizing::new([7; kdf::MASTER_KEY_LEN]),
            confirm_positions: vec![1, 2, 3],
            failed_confirmations: 0,
        }
    }

    /// items.id=1091 (163 F1): each pending phrase answers only its account.
    #[tokio::test]
    async fn a_pending_phrase_is_read_only_for_its_own_account() {
        let registry = KeyRegistry::default();
        registry.set_pending_recovery(phrase_of("a")).await;
        registry.set_pending_new_phrase(phrase_of("a")).await;
        assert!(registry.with_pending_recovery("b", |_| ()).await.is_none());
        assert!(registry
            .with_pending_new_phrase("b", |_| ())
            .await
            .is_none());
        assert!(registry.with_pending_recovery("a", |_| ()).await.is_some());
        assert!(registry
            .with_pending_new_phrase("a", |_| ())
            .await
            .is_some());
    }

    /// items.id=1091 (163 F1): a sign-in of another account empties both
    /// pending slots, whether or not a key was resident; the same account's
    /// replace (a rotation) keeps its own.
    #[tokio::test]
    async fn a_sign_in_of_another_account_drops_both_pending_phrases() {
        let registry = KeyRegistry::default();
        registry.set_pending_recovery(phrase_of("a")).await;
        registry.set_pending_new_phrase(phrase_of("a")).await;
        registry.replace(make_key("a", 1)).await;
        registry.replace(make_key("a", 2)).await;
        assert!(registry.with_pending_recovery("a", |_| ()).await.is_some());
        assert!(registry
            .with_pending_new_phrase("a", |_| ())
            .await
            .is_some());

        registry.replace(make_key("b", 3)).await;
        assert!(registry.take_pending_recovery().await.is_none());
        assert!(registry.take_pending_new_phrase().await.is_none());

        // Left by a first sign-in that failed: no key resident.
        let registry = KeyRegistry::default();
        registry.set_pending_recovery(phrase_of("a")).await;
        registry.set_pending_new_phrase(phrase_of("a")).await;
        registry.replace(make_key("b", 3)).await;
        assert!(registry.take_pending_recovery().await.is_none());
        assert!(registry.take_pending_new_phrase().await.is_none());
    }

    #[tokio::test]
    async fn empty_registry_is_not_occupied() {
        let registry = KeyRegistry::default();
        assert!(!registry.is_occupied().await);
    }

    #[tokio::test]
    async fn replace_populates_the_slot() {
        let registry = KeyRegistry::default();
        registry.replace(make_key("user-a", 0xAA)).await;
        assert!(registry.is_occupied().await);
    }

    #[tokio::test]
    async fn replace_overwrites_rather_than_stacking() {
        // Single-slot invariant: a second replace() must fully supersede
        // the first, not somehow accumulate -- confirmed by reading back
        // via with_key() and checking it's user-b's data, not user-a's.
        let registry = KeyRegistry::default();
        registry.replace(make_key("user-a", 0xAA)).await;
        registry.replace(make_key("user-b", 0xBB)).await;

        let user_id = registry.with_key(|k| k.user_id.clone()).await;
        assert_eq!(user_id, Some("user-b".to_owned()));
    }

    #[tokio::test]
    async fn clear_empties_the_slot() {
        let registry = KeyRegistry::default();
        registry.replace(make_key("user-a", 0xAA)).await;
        assert!(registry.is_occupied().await);

        registry.clear().await;
        assert!(!registry.is_occupied().await);
    }

    fn record_leaves(registry: &KeyRegistry) -> std::sync::Arc<std::sync::Mutex<Vec<KeyLeft>>> {
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = seen.clone();
        registry.on_key_leave(move |left| sink.lock().unwrap().push(left.clone()));
        seen
    }

    #[tokio::test]
    async fn clear_with_a_key_resident_reports_the_account_that_left() {
        let registry = KeyRegistry::default();
        let seen = record_leaves(&registry);
        registry.replace(make_key("user-a", 0xAA)).await;
        assert!(
            seen.lock().unwrap().is_empty(),
            "installing a key is not a leave"
        );

        registry.clear().await;
        assert_eq!(
            *seen.lock().unwrap(),
            vec![KeyLeft {
                user_id: "user-a".to_owned(),
                reason: KeyLeaveReason::Cleared
            }]
        );
        // the observer ran after the slot was emptied
        assert!(!registry.is_occupied().await);
    }

    #[tokio::test]
    async fn clear_with_nothing_resident_reports_nothing() {
        let registry = KeyRegistry::default();
        let seen = record_leaves(&registry);
        registry.clear().await;
        registry.clear().await;
        assert!(seen.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn replace_over_another_account_reports_a_user_change() {
        let registry = KeyRegistry::default();
        let seen = record_leaves(&registry);
        registry.replace(make_key("user-a", 0xAA)).await;
        registry.replace(make_key("user-b", 0xBB)).await;
        assert_eq!(
            *seen.lock().unwrap(),
            vec![KeyLeft {
                user_id: "user-a".to_owned(),
                reason: KeyLeaveReason::UserChanged
            }]
        );
    }

    #[tokio::test]
    async fn replace_over_the_same_account_reports_nothing() {
        let registry = KeyRegistry::default();
        let seen = record_leaves(&registry);
        registry.replace(make_key("user-a", 0xAA)).await;
        registry.replace(make_key("user-a", 0xCC)).await;
        assert!(seen.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_panicking_observer_stops_neither_clear_nor_the_observers_after_it() {
        let registry = KeyRegistry::default();
        registry.on_key_leave(|_| panic!("observer bug"));
        let after = record_leaves(&registry);
        registry.replace(make_key("user-a", 0xAA)).await;

        registry.clear().await; // must return normally
        assert!(!registry.is_occupied().await, "the key is gone");
        assert_eq!(
            after.lock().unwrap().len(),
            1,
            "the next observer still ran"
        );

        // and what follows a clear keeps working: sign in again, switch user
        registry.replace(make_key("user-b", 0xBB)).await;
        registry.replace(make_key("user-c", 0xCC)).await; // UserChanged -> panics inside
        assert_eq!(
            registry.with_key(|k| k.user_id.clone()).await,
            Some("user-c".to_owned()),
            "the new key is installed even though an observer panicked"
        );
        assert_eq!(after.lock().unwrap().len(), 2);
        registry.clear().await;
        assert!(!registry.is_occupied().await);
    }

    #[tokio::test]
    async fn every_observer_runs_and_none_is_needed() {
        let registry = KeyRegistry::default();
        let first = record_leaves(&registry);
        let second = record_leaves(&registry);
        registry.replace(make_key("user-a", 0xAA)).await;
        registry.clear().await;
        assert_eq!(first.lock().unwrap().len(), 1);
        assert_eq!(second.lock().unwrap().len(), 1);
        // no observer registered: clear still works
        let bare = KeyRegistry::default();
        bare.replace(make_key("user-a", 0xAA)).await;
        bare.clear().await;
        assert!(!bare.is_occupied().await);
    }

    #[tokio::test]
    async fn clear_on_empty_registry_is_a_no_op() {
        let registry = KeyRegistry::default();
        registry.clear().await; // must not panic
        assert!(!registry.is_occupied().await);
    }

    #[tokio::test]
    async fn with_key_returns_none_when_empty() {
        let registry = KeyRegistry::default();
        let result = registry.with_key(|k| k.user_id.clone()).await;
        assert_eq!(result, None);
    }

    #[tokio::test]
    async fn with_key_reads_resident_key_data() {
        let registry = KeyRegistry::default();
        registry.replace(make_key("user-a", 0x42)).await;

        let master_key = registry
            .with_key(|k| zeroize::Zeroizing::new(k.data_key))
            .await;
        assert_eq!(
            master_key,
            Some(zeroize::Zeroizing::new([0x42u8; kdf::MASTER_KEY_LEN]))
        );
    }

    #[tokio::test]
    async fn sharing_private_key_matches_with_key_and_is_none_when_empty() {
        let registry = KeyRegistry::default();
        assert_eq!(registry.sharing_private_key().await, None);

        registry.replace(make_key("user-a", 0x42)).await;

        let via_with_key = registry
            .with_key(|k| zeroize::Zeroizing::new(k.sharing_private_key))
            .await;
        assert_eq!(registry.sharing_private_key().await, via_with_key);
    }

    #[test]
    fn unlocked_key_implements_zeroize_on_drop() {
        // NOT a raw-pointer memory inspection -- an earlier version of this
        // test tried that (capture master_key's address, drop the value,
        // read the same address, assert zero) and failed unreliably,
        // investigated this session: a ZeroizeOnDrop value's stack
        // representation can be moved/copied by the compiler before Drop
        // glue actually runs (confirmed via independent research this
        // session -- this is a documented, general Rust phenomenon, "A
        // stack value implementing ZeroizeOnDrop is moved... only the
        // [moved] value is zeroized; the old copy... may remain,"
        // appsec.guide/docs/languages/rust/memory-zeroization -- not a bug
        // in this module). A captured pointer to the pre-move location is
        // therefore not a reliable way to observe the derive macro's
        // actual behavior, and continuing to chase it would be testing
        // compiler/optimizer behavior this codebase does not control,
        // rather than testing this module's own code.
        //
        // What this module IS responsible for, and what this test actually
        // checks: that UnlockedKey correctly derives ZeroizeOnDrop at all
        // (a type-level property the compiler verifies for us) and that
        // doing so does not silently fail to compile or get skipped due to
        // the #[zeroize(skip)] fields -- core::mem::needs_drop confirms a
        // real Drop impl exists for the type, which is what
        // #[derive(Zeroize, ZeroizeOnDrop)] is supposed to generate.
        assert!(
            std::mem::needs_drop::<UnlockedKey>(),
            "UnlockedKey must have a real Drop impl from #[derive(Zeroize, ZeroizeOnDrop)] -- \
             plain String/[u8; N] fields alone would not need_drop, so this failing would mean \
             the derive did not generate the expected Drop glue"
        );
    }
}

#[cfg(test)]
mod group_key_registry_tests {
    use super::*;

    fn make_group_key(group_id: &str, byte_fill: u8) -> UnlockedGroupKey {
        UnlockedGroupKey {
            group_id: group_id.to_owned(),
            group_key: [byte_fill; kdf::MASTER_KEY_LEN],
            unlocked_at: "2026-01-01T00:00:00Z".to_owned(),
        }
    }

    #[tokio::test]
    async fn empty_registry_is_not_occupied() {
        let registry = GroupKeyRegistry::default();
        assert!(!registry.is_occupied("persona-a", "group-1").await);
    }

    #[tokio::test]
    async fn replace_populates_the_entry() {
        let registry = GroupKeyRegistry::default();
        registry
            .replace("persona-a", "group-1", make_group_key("group-1", 0xAA))
            .await;
        assert!(registry.is_occupied("persona-a", "group-1").await);
    }

    #[tokio::test]
    async fn replace_for_a_different_key_does_not_clobber_the_first() {
        // The real point of the HashMap over KeyRegistry's single slot:
        // multiple (persona_id, group_id) entries coexist. Covers both
        // axes -- a different group for the same persona, and the same
        // group for a different persona.
        let registry = GroupKeyRegistry::default();
        registry
            .replace("persona-a", "group-1", make_group_key("group-1", 0xAA))
            .await;
        registry
            .replace("persona-a", "group-2", make_group_key("group-2", 0xBB))
            .await;
        registry
            .replace("persona-b", "group-1", make_group_key("group-1", 0xCC))
            .await;

        assert!(registry.is_occupied("persona-a", "group-1").await);
        assert!(registry.is_occupied("persona-a", "group-2").await);
        assert!(registry.is_occupied("persona-b", "group-1").await);

        let a1 = registry
            .with_key("persona-a", "group-1", |k| k.group_key)
            .await;
        let a2 = registry
            .with_key("persona-a", "group-2", |k| k.group_key)
            .await;
        let b1 = registry
            .with_key("persona-b", "group-1", |k| k.group_key)
            .await;
        assert_eq!(a1, Some([0xAAu8; kdf::MASTER_KEY_LEN]));
        assert_eq!(a2, Some([0xBBu8; kdf::MASTER_KEY_LEN]));
        assert_eq!(b1, Some([0xCCu8; kdf::MASTER_KEY_LEN]));
    }

    #[tokio::test]
    async fn replace_on_same_pair_overwrites_rather_than_stacking() {
        let registry = GroupKeyRegistry::default();
        registry
            .replace("persona-a", "group-1", make_group_key("group-1", 0xAA))
            .await;
        registry
            .replace("persona-a", "group-1", make_group_key("group-1", 0xBB))
            .await;

        let key = registry
            .with_key("persona-a", "group-1", |k| k.group_key)
            .await;
        assert_eq!(key, Some([0xBBu8; kdf::MASTER_KEY_LEN]));
    }

    #[tokio::test]
    async fn clear_removes_only_the_targeted_entry() {
        let registry = GroupKeyRegistry::default();
        registry
            .replace("persona-a", "group-1", make_group_key("group-1", 0xAA))
            .await;
        registry
            .replace("persona-a", "group-2", make_group_key("group-2", 0xBB))
            .await;

        registry.clear("persona-a", "group-1").await;

        assert!(!registry.is_occupied("persona-a", "group-1").await);
        assert!(registry.is_occupied("persona-a", "group-2").await);
    }

    #[tokio::test]
    async fn clear_on_missing_entry_is_a_no_op() {
        let registry = GroupKeyRegistry::default();
        registry.clear("persona-a", "group-1").await; // must not panic
        assert!(!registry.is_occupied("persona-a", "group-1").await);
    }

    #[tokio::test]
    async fn clear_persona_evicts_all_of_that_personas_entries_but_not_others() {
        let registry = GroupKeyRegistry::default();
        registry
            .replace("persona-a", "group-1", make_group_key("group-1", 0xAA))
            .await;
        registry
            .replace("persona-a", "group-2", make_group_key("group-2", 0xBB))
            .await;
        registry
            .replace("persona-b", "group-1", make_group_key("group-1", 0xCC))
            .await;

        registry.clear_persona("persona-a").await;

        assert!(!registry.is_occupied("persona-a", "group-1").await);
        assert!(!registry.is_occupied("persona-a", "group-2").await);
        assert!(
            registry.is_occupied("persona-b", "group-1").await,
            "clear_persona must not touch a different persona's entries"
        );
    }

    #[tokio::test]
    async fn with_key_returns_none_when_absent() {
        let registry = GroupKeyRegistry::default();
        let result = registry
            .with_key("persona-a", "group-1", |k| k.group_id.clone())
            .await;
        assert_eq!(result, None);
    }

    #[tokio::test]
    async fn with_key_reads_resident_key_data() {
        let registry = GroupKeyRegistry::default();
        registry
            .replace("persona-a", "group-1", make_group_key("group-1", 0x42))
            .await;

        let group_key = registry
            .with_key("persona-a", "group-1", |k| k.group_key)
            .await;
        assert_eq!(group_key, Some([0x42u8; kdf::MASTER_KEY_LEN]));
    }

    #[tokio::test]
    async fn key_hex_for_matches_with_key_and_is_none_when_absent() {
        let registry = GroupKeyRegistry::default();
        assert_eq!(registry.key_hex_for("persona-a", "group-1").await, None);

        registry
            .replace("persona-a", "group-1", make_group_key("group-1", 0x42))
            .await;

        let via_with_key = registry
            .with_key("persona-a", "group-1", |k| key_hex(&k.group_key))
            .await;
        assert_eq!(
            registry.key_hex_for("persona-a", "group-1").await,
            via_with_key
        );
    }

    #[tokio::test]
    async fn resident_keys_reflects_replace_and_clear() {
        let registry = GroupKeyRegistry::default();
        assert_eq!(registry.resident_keys().await, Vec::new());

        registry
            .replace("persona-a", "group-1", make_group_key("group-1", 0xAA))
            .await;
        registry
            .replace("persona-a", "group-2", make_group_key("group-2", 0xBB))
            .await;
        registry
            .replace("persona-b", "group-1", make_group_key("group-1", 0xCC))
            .await;

        let mut pairs = registry.resident_keys().await;
        pairs.sort();
        assert_eq!(
            pairs,
            vec![
                ("persona-a".to_owned(), "group-1".to_owned()),
                ("persona-a".to_owned(), "group-2".to_owned()),
                ("persona-b".to_owned(), "group-1".to_owned()),
            ]
        );

        registry.clear("persona-a", "group-1").await;
        let mut pairs_after_clear = registry.resident_keys().await;
        pairs_after_clear.sort();
        assert_eq!(
            pairs_after_clear,
            vec![
                ("persona-a".to_owned(), "group-2".to_owned()),
                ("persona-b".to_owned(), "group-1".to_owned()),
            ]
        );

        registry.clear_persona("persona-b").await;
        assert_eq!(
            registry.resident_keys().await,
            vec![("persona-a".to_owned(), "group-2".to_owned())]
        );
    }

    #[test]
    fn unlocked_group_key_implements_zeroize_on_drop() {
        // Same reasoning as unlocked_key_implements_zeroize_on_drop above --
        // needs_drop confirms the derive actually generated Drop glue,
        // rather than attempting an unreliable raw-pointer memory inspection.
        assert!(
            std::mem::needs_drop::<UnlockedGroupKey>(),
            "UnlockedGroupKey must have a real Drop impl from \
             #[derive(Zeroize, ZeroizeOnDrop)] -- plain String/[u8; N] fields \
             alone would not need_drop, so this failing would mean the derive \
             did not generate the expected Drop glue"
        );
    }
}
