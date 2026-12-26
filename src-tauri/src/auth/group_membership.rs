// src-tauri/src/auth/group_membership.rs
//
// Key rotation on member departure (items.id=288, group.db 266f -- last of
// six items.id=266 group.db sub-items). GROUP_DB_DESIGN_20260802.md Section
// 2.5: when a member (or their Persona) leaves or is removed from a group,
// generate a new group key, redistribute it to remaining members via the
// same asymmetric-keypair mechanism items.id=284's invitation flow already
// uses, re-encrypt group.db under the new key. Section 2.5 is explicit this
// is NOT fully scoped -- everything below is this item's own design work.
//
// GENERATIONS (items.id=1071, decisions.id=1005 point 3): each rotation names
// the key generation it creates. A receiver applies only the next one. A
// member's rotation further ahead waits, the admin's fills the gap (so a lost
// one does not stop an install for good, and rekey_group lets the admin send
// one when there is nobody to remove), and next_generation numbers a new one
// by the same rule.
//
// THE ADMIN DOES NOT LEAVE while other members remain (items.id=1071,
// decisions.id=1005 point 4): refused when sending and when receiving.
//
// TWO HALVES, deliberately split at the shared.db/local-file boundary:
//   remove_member: runs on the initiator's install. Records the departure,
//     derives the remaining-members roster, generates a fresh group key,
//     and queues one encrypted rotation envelope per remaining member in
//     shared.db (pending_group_key_rotations, schema/shared_006.sql). Does
//     NOT touch any group.db file directly, including the initiator's own,
//     if they happen to also be a remaining member -- see apply_pending_
//     rotations below for why that's a separate step, not folded in here.
//   apply_pending_rotations: runs on EACH remaining member's own install
//     (including the initiator's, if applicable), independently, whenever
//     it's next polled. Decrypts any pending envelope addressed to that
//     persona, rekeys that persona's own local group.db copy, swaps the
//     resident registry entry, and re-pushes that persona's owned documents
//     under the new key.
//
// WHY NOT do the local rekey synchronously inside remove_member for the
// initiator's own membership: every group.db is a separate per-(persona_id,
// group_id) local file (persistence/group_store.rs's own header) -- there
// is no "the" group.db this function could rekey once and be done.
// Redistribution (shared.db writes) and local rekey (per-install file writes)
// are different operations on different machines in the general case (a
// household's members each run their own QR install), so remove_member can
// only ever do the former; apply_pending_rotations is what makes the latter
// actually happen, on whichever install is polling at the time -- same
// split accept_invitation (shared.db write + registry populate) already
// has relative to this module's own group_invitations.rs sibling.
//
// TRIGGER, decided this session (no existing entry point to hook into --
// confirmed by exhaustive search, nothing named remove/leave/kick/departure
// exists anywhere in this codebase before this item): remove_member is
// called directly by commands::group::remove_group_member, which ships
// ahead of frontend, same as items.id=287's set_group_sync_folder --
// member removal has no internal "save"-style hook the way document CRUD
// did for 283-286; someone must always explicitly initiate it. Rotation
// APPLICATION is poll-driven: main.rs's existing periodic timer (items.id=
// 287's folder-sync loop) gained a call to apply_pending_rotations per
// resident persona, run before that tick's pull sweep -- a rotation must
// land before a pull can usefully decrypt anything pushed under the new
// key. If a remaining member's OLD key isn't currently resident in
// GroupKeyRegistry when polled, the rotation for that persona simply stays
// 'pending' and is retried next poll. items.id=290/decisions.id=718 closed
// the common cause of this (group keys now survive restart -- rehydrated at
// login by commands::auth::finish_login from personal.db's group_keys
// table), but the skip-and-retry behavior itself stays as a safety net --
// rehydration is itself best-effort (a corrupt row/persona is skipped and
// logged rather than blocking login) and only runs at login, not
// continuously.
//
// ROSTER DERIVATION, deliberately NOT a durable membership table
// (items.id=291 stays out of scope, per Jason's brief): "remaining
// members" = every persona_id with an ACCEPTED row in
// pending_group_invitations for this group_id, minus anyone recorded in the
// new group_departures table (schema/shared_006.sql), minus the persona
// currently departing. group_departures stores no keys and answers only
// "who has left," never "who is currently a member" in general -- a
// strictly narrower question than either 290 or 291 would need to answer.
// CREATOR VISIBILITY: a group's creator never receives an invitation, so
// they would otherwise be invisible to this derivation. Resolved by
// items.id=291's auth::group_creation::create_group, which gives the
// creator their own pending_group_invitations row, already
// status='accepted', at creation time -- see that module's own header
// (ROSTER RECONCILIATION) for why that was chosen over a real membership
// table. No query change needed here as a result.
//
// .qrsync RE-PUSH: apply_pending_rotations calls group_sync::engine::
// republish_owned_documents (items.id=288 addition to that module) right
// after a successful local rekey -- every .qrsync file already in the
// shared folder is encrypted under the group key with no key-version
// marker, so it goes stale the instant rotation completes elsewhere. Only
// each document's OWNER can re-push it (push is owner-only, items.id=287's
// own scope), so a departed member's previously-owned documents become
// permanently orphaned after rotation -- known, accepted limitation, no
// ownership-reassignment mechanism is built here.
//
// DEPARTURE SCOPE, forward-only (verified, not just cited, against
// Architecture/AUTH_MULTIUSER_ARCHITECTURE.md Section 10: "SYNCED not
// reliably revocable once independent history exists -- 'leaving' is the
// recipient's own act"): this module does nothing to a departed member's
// already-pulled local content or their own copy of the old key beyond
// evicting that key from THIS install's GroupKeyRegistry, if resident. No
// remote-wipe mechanism exists anywhere in this system to build against.
//
// QUERY STYLE: runtime sqlx::query()/query_as() only -- no query!() macros
// (many-small-encrypted-DB topology, no static DATABASE_URL). shared.db
// access is pooled (items.id=483) -- callers pass a &sqlx::SqlitePool in.

use crate::persistence::savepoint::end_savepoint;
use sqlx::SqliteConnection;
use thiserror::Error;
use x25519_dalek::StaticSecret;

use crate::auth::envelope_payload::{
    decode_rotation, encode_rotation, EnvelopePayloadError, RotationPayload,
};
use crate::auth::envelope_signing::{self, EnvelopeError};
use crate::auth::group_invitations::{self, GroupInvitationError};
use crate::auth::group_signing::{self, SigningError};
use crate::auth::kdf;
use crate::auth::key_rotation_io::{self, DbKeyState};
use crate::auth::registry::{GroupKeyRegistry, KeyRegistry, UnlockedGroupKey};
use crate::auth::sharing_keypair::{self, SharingKeypairError};
use crate::group_sync::engine as group_sync_engine;
use crate::persistence::group_key_store;
use crate::persistence::group_member_store::{self, MemberStoreError};
use crate::persistence::group_store::{self, GroupStoreError};
use crate::persistence::personal_store::PersonalStoreError;

#[derive(Debug, Error)]
pub enum GroupMembershipError {
    #[error("Database error: {0}")]
    Database(#[from] sqlx::Error),
    #[error("Group invitation error: {0}")]
    Invitation(#[from] GroupInvitationError),
    #[error("Sharing keypair error: {0}")]
    Sharing(#[from] SharingKeypairError),
    #[error("Group store error: {0}")]
    Store(#[from] GroupStoreError),
    #[error("Persona '{0}' has already departed group '{1}'")]
    AlreadyDeparted(String, String),
    #[error("User '{0}' has no registered sharing public key")]
    RecipientHasNoSharingKey(String),
    #[error("Could not generate random bytes: {0}")]
    RandomSource(String),
    #[error("Rotation '{0}' has a stored encrypted_group_key that is not valid hex")]
    CorruptStoredEnvelope(String),
    #[error("Rotation '{0}' decrypted to a payload that is not a valid rotation: {1}")]
    CorruptPayload(String, EnvelopePayloadError),
    #[error("Could not build the rotation payload: {0}")]
    Payload(#[from] EnvelopePayloadError),
    #[error("Invalid departure reason '{0}' -- must be 'left' or 'removed'")]
    InvalidReason(String),
    /// items.id=659, decisions.id=921: only the group's admin removes someone,
    /// and a Persona can only record its own departure as leaving.
    #[error("Persona '{0}' may not do this in group '{1}'")]
    NotAuthorized(String, String),
    #[error("Group members error: {0}")]
    Members(#[from] MemberStoreError),
    #[error("Group signing error: {0}")]
    Signing(#[from] SigningError),
    #[error("Signed envelope error: {0}")]
    Envelope(#[from] EnvelopeError),
    /// items.id=660 U5: this Persona holds no key for the group, so it cannot sign.
    #[error("Persona '{0}' has no unlocked key for group '{1}'")]
    NoGroupKey(String, String),
    /// Signing as this member needs the key epoch the group.db has pinned for it.
    #[error("The group pins this member's signing key for another key epoch than the current one")]
    SignerEpochChanged,
    /// HOLD (decisions, items.id=660): the sender's key is not one this install
    /// pins, so the envelope is neither applied nor discarded. It stays pending
    /// and is looked at again on the next poll.
    #[error("Rotation '{0}' is from a sender this group does not pin a key for: held")]
    UnknownSigner(String),
    /// The envelope is signed wrongly, names another group or recipient, or is
    /// from someone who may not rotate this group's key. It is never applied.
    #[error("Rotation '{0}' is refused: {1}")]
    EnvelopeRejected(String, String),
    /// items.id=1071 M5, decisions.id=1005 point 3: the envelope is more than
    /// one generation above the key held and its signer is not the admin. It
    /// stays pending and applies once the generation before it has.
    #[error(
        "Rotation '{0}' is generation {1} and this install holds {2}: it skips a key \
         generation, so it waits for the one before it"
    )]
    GapHeld(String, u64, u64),
    /// items.id=1071 M6, decisions.id=1005 point 4: the admin cannot leave a
    /// group other members are still in. PROVISIONAL text, to be confirmed by
    /// Chat-BRAND.
    #[error(
        "You can't leave this group while other people are still in it, because you look after \
         it. Remove the others first, or close the group to end it for everyone."
    )]
    AdminCannotLeave,
    /// items.id=1073: the admin closed the group, so nothing in it changes.
    /// PROVISIONAL text (S4), to be confirmed by Chat-BRAND.
    #[error("This group is closed, so it can't be changed.")]
    GroupClosed,
    /// No generation is left above the ones already used for this group.
    #[error("Group '{0}' has no next key generation")]
    NoNextGeneration(String),
    /// The envelope's generation is not higher than the key this Persona holds.
    #[error("Rotation '{0}' is generation {1}, not above the held generation {2}: refused")]
    Rollback(String, u64, u64),
    #[error("Failed to durably persist group key: {0}")]
    PersonalStore(#[from] PersonalStoreError),
    /// items.id=635: neither stored key opens the group's database, so the
    /// rotation was left as it is rather than recording a key that might not
    /// open it.
    #[error("Rotation '{0}': group.db opens under neither the current nor the new key")]
    NoStoredKeyOpens(String),
    /// items.id=635: more than one rotation failed in one pass. Each was
    /// logged; every other rotation in the pass was still applied.
    #[error("{} group-key rotations failed: {}", .0.len(), .0.iter().map(|e| e.to_string()).collect::<Vec<_>>().join("; "))]
    SeveralRotationsFailed(Vec<GroupMembershipError>),
}

// ---------------------------------------------------------------------------
// Departure reason
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DepartureReason {
    Left,
    Removed,
}

impl DepartureReason {
    fn as_str(self) -> &'static str {
        match self {
            DepartureReason::Left => "left",
            DepartureReason::Removed => "removed",
        }
    }
}

impl std::str::FromStr for DepartureReason {
    type Err = GroupMembershipError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "left" => Ok(DepartureReason::Left),
            "removed" => Ok(DepartureReason::Removed),
            other => Err(GroupMembershipError::InvalidReason(other.to_owned())),
        }
    }
}

// ---------------------------------------------------------------------------
// DB opener (shared.db -- unencrypted)
// ---------------------------------------------------------------------------

fn hex_decode(context: &str, s: &str) -> Result<Vec<u8>, GroupMembershipError> {
    if !s.len().is_multiple_of(2) {
        return Err(GroupMembershipError::CorruptStoredEnvelope(
            context.to_owned(),
        ));
    }
    (0..s.len())
        .step_by(2)
        .map(|i| {
            u8::from_str_radix(&s[i..i + 2], 16)
                .map_err(|_| GroupMembershipError::CorruptStoredEnvelope(context.to_owned()))
        })
        .collect()
}

fn hex_encode(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

// ---------------------------------------------------------------------------
// Roster derivation
// ---------------------------------------------------------------------------

/// "Remaining members" for a group, excluding `excluding_persona_id` -- see
/// this module's own header (ROSTER DERIVATION) for the full reasoning and
/// its known false-negative (a group's creator never appears here).
pub(crate) async fn remaining_members(
    group_id: &str,
    excluding_persona_id: &str,
    conn: &mut SqliteConnection,
) -> Result<Vec<String>, GroupMembershipError> {
    let rows: Vec<(String,)> = sqlx::query_as(
        "SELECT DISTINCT recipient_persona_id FROM pending_group_invitations
         WHERE group_id = ? AND status = 'accepted'
         AND recipient_persona_id NOT IN (
             SELECT persona_id FROM group_departures WHERE group_id = ?
         )
         AND recipient_persona_id != ?",
    )
    .bind(group_id)
    .bind(group_id)
    .bind(excluding_persona_id)
    .fetch_all(&mut *conn)
    .await?;

    Ok(rows.into_iter().map(|(id,)| id).collect())
}

/// The highest key generation that can be stored (personal.db keeps it as a
/// signed 64-bit integer).
const MAX_GENERATION: u64 = i64::MAX as u64;

// ---------------------------------------------------------------------------
// Remove member (initiator's install)
// ---------------------------------------------------------------------------

/// Who may end a membership (items.id=659 step 7, decisions.id=921):
/// - Left: only the departing Persona itself ("any member may leave").
/// - Removed: only the group's admin, as `acting_persona_id`'s own pinned
///   group.db has it, and never the admin itself (the admin leaves, it is not
///   removed).
///
/// The check reads the acting Persona's own group.db. A Persona with no
/// group.db for the group is not a member and is refused without a file being
/// made. A late joiner's `Left` needs only the first rule.
pub async fn authorize_departure(
    acting_persona_id: &str,
    departing_persona_id: &str,
    reason: DepartureReason,
    group_id: &str,
    group_key: &[u8; crate::auth::kdf::MASTER_KEY_LEN],
) -> Result<(), GroupMembershipError> {
    let refuse =
        || GroupMembershipError::NotAuthorized(acting_persona_id.to_owned(), group_id.to_owned());
    match reason {
        DepartureReason::Left => {
            if acting_persona_id != departing_persona_id {
                return Err(refuse());
            }
            Ok(())
        }
        DepartureReason::Removed => {
            if acting_persona_id == departing_persona_id {
                return Err(refuse());
            }
            if !crate::persistence::group_store::get_group_db_path(acting_persona_id, group_id)
                .map_err(crate::persistence::group_store::GroupStoreError::from)?
                .exists()
            {
                return Err(refuse());
            }
            let mut conn = crate::persistence::group_store::open_group_db(
                acting_persona_id,
                group_id,
                &crate::auth::registry::key_hex(group_key),
            )
            .await?;
            // The admin is a member id (items.id=660 U1): the acting Persona is
            // the admin when its own member in this group.db is the pinned
            // admin row.
            let admin = crate::persistence::group_member_store::admin_member(&mut conn).await?;
            let own = crate::persistence::group_member_store::self_member(&mut conn).await?;
            match (admin, own) {
                (Some(a), Some((own_member, own_persona)))
                    if a.member_id == own_member && own_persona == acting_persona_id =>
                {
                    Ok(())
                }
                _ => Err(refuse()),
            }
        }
    }
}

/// Record `departing_persona_id`'s departure from `group_id`, generate a
/// fresh group key, and queue one encrypted rotation envelope per remaining
/// member. Does NOT rekey any local group.db file -- see this module's own
/// header (TWO HALVES) for why that's apply_pending_rotations' job, run
/// separately on each remaining member's own install.
///
/// IDEMPOTENCY: a second call for an already-departed persona returns
/// AlreadyDeparted rather than silently re-rotating (which would generate
/// and redistribute a second new key, an unnecessary second rotation).
///
/// ATOMICITY: the departure-record insert and every rotation-row insert run
/// inside one SAVEPOINT -- either every remaining member gets queued a
/// rotation envelope, or (on any failure) none do and the departure itself
/// rolls back too, rather than leaving some members redistributed and
/// others silently stranded with only the old key. Mirrors migrations.rs's
/// own bootstrap_lock_table SAVEPOINT-then-ROLLBACK-TO pattern.
/// GroupKeyRegistry::clear (below, outside the SAVEPOINT) is a separate
/// storage system entirely -- no SAVEPOINT could make shared.db and
/// in-memory state atomic together regardless (same reasoning
/// accept_invitation's own doc comment gives for its registry-then-DB
/// ordering).
///
/// PERSONAL.DB SYNC ON EVICT (items.id=290, decisions.id=718): right after
/// evicting the registry entry, this also attempts to delete the matching
/// durable row from personal.db's group_keys table, so the two don't drift
/// apart. Deliberately best-effort (log on failure, never propagated) for a
/// structural reason, not convenience: `remove_member` runs on the
/// *initiator's* install, and `departing_persona_id`'s owning account's
/// master key is only ever resident here (via `key_registry`) when the
/// departing persona IS the currently logged-in account -- true
/// self-departure. For every other case (this account removing someone
/// else's persona), there's nothing local to delete, by construction, not
/// by failure -- see this module's own header ("a household's members each
/// run their own QR install").
#[allow(clippy::too_many_arguments)]
pub async fn remove_member(
    pool: &sqlx::SqlitePool,
    group_id: &str,
    acting_persona_id: &str,
    departing_persona_id: &str,
    reason: DepartureReason,
    sender_label: &str,
    group_key_registry: &GroupKeyRegistry,
    key_registry: &KeyRegistry,
) -> Result<(), GroupMembershipError> {
    // The rotation envelopes are signed by the acting Persona's member key
    // (items.id=660 U5). Everything that can refuse comes first, before the
    // departure is recorded.
    let signer = RotationSigner::for_acting_persona(
        pool,
        group_id,
        acting_persona_id,
        Some(departing_persona_id),
        reason,
        group_key_registry,
        key_registry,
    )
    .await?;
    // items.id=1073 D6: an admin who is alone leaves with nobody invited: an
    // invitation still open would let someone join a group with no admin. Done
    // after every refusal above and before the departure is recorded. With
    // others remaining the leave is refused below, and nothing is withdrawn.
    if reason == DepartureReason::Left && signer.signer_is_admin {
        let mut conn = pool.acquire().await?;
        let alone = remaining_members(group_id, departing_persona_id, &mut conn)
            .await?
            .is_empty();
        drop(conn);
        if alone {
            if let Some(key_hex) = group_key_registry
                .key_hex_for(acting_persona_id, group_id)
                .await
            {
                group_invitations::withdraw_open_invitations(
                    pool,
                    acting_persona_id,
                    group_id,
                    &key_hex,
                )
                .await?;
            }
        }
    }
    remove_member_signed(
        pool,
        group_id,
        departing_persona_id,
        reason,
        sender_label,
        group_key_registry,
        key_registry,
        &signer,
    )
    .await
}

/// Who signs the rotation envelopes of one removal or departure, and what they
/// say: the acting member's id, key and epoch, the generation the new key
/// creates, and the hash of the roster the sender holds.
pub struct RotationSigner {
    member_id: String,
    epoch: u64,
    key: ed25519_dalek::SigningKey,
    generation: u64,
    roster_hash: [u8; 32],
    reason: envelope_signing::Reason,
    /// The member leaving or removed, as the envelope names them.
    departing_member_id: Option<String>,
    /// The signing member is the group's admin.
    signer_is_admin: bool,
}

impl RotationSigner {
    /// The signer for `acting_persona_id`, from its own group.db and the
    /// resident data key. A "removed" rotation needs the acting member to be
    /// the pinned admin, a "left" one needs the acting Persona to be the one
    /// leaving. `departing_persona_id` is None for a re-key, which removes
    /// nobody. The key must be the one pinned for the current key epoch.
    #[allow(clippy::too_many_arguments)]
    async fn for_acting_persona(
        pool: &sqlx::SqlitePool,
        group_id: &str,
        acting_persona_id: &str,
        departing_persona_id: Option<&str>,
        reason: DepartureReason,
        group_key_registry: &GroupKeyRegistry,
        key_registry: &KeyRegistry,
    ) -> Result<Self, GroupMembershipError> {
        let not_authorized = || {
            GroupMembershipError::NotAuthorized(acting_persona_id.to_owned(), group_id.to_owned())
        };
        let group_key = group_key_registry
            .with_key(acting_persona_id, group_id, |k| {
                zeroize::Zeroizing::new(k.group_key)
            })
            .await
            .ok_or_else(|| {
                GroupMembershipError::NoGroupKey(acting_persona_id.to_owned(), group_id.to_owned())
            })?;
        let (user_id, dek, epoch) = key_registry
            .with_key(|k| {
                (
                    k.user_id.clone(),
                    zeroize::Zeroizing::new(k.data_key),
                    k.key_epoch,
                )
            })
            .await
            .ok_or_else(not_authorized)?;
        {
            let mut conn = pool.acquire().await?;
            let owner =
                group_invitations::resolve_persona_owner(acting_persona_id, &mut conn).await?;
            if owner != user_id {
                return Err(not_authorized());
            }
        }
        if reason == DepartureReason::Left && departing_persona_id != Some(acting_persona_id) {
            return Err(not_authorized());
        }

        let mut group_conn = group_store::open_group_db(
            acting_persona_id,
            group_id,
            &crate::auth::registry::key_hex(&group_key),
        )
        .await?;
        let (own_member, own_persona) = group_member_store::self_member(&mut group_conn)
            .await?
            .ok_or_else(not_authorized)?;
        if own_persona != acting_persona_id {
            return Err(not_authorized());
        }
        // items.id=1073: a closed group takes no departure, removal or re-key.
        match group_member_store::ensure_open(&mut group_conn).await {
            Ok(()) => {}
            Err(MemberStoreError::Closed) => return Err(GroupMembershipError::GroupClosed),
            Err(e) => return Err(e.into()),
        }
        let signer_is_admin = group_member_store::is_admin_self(&mut group_conn).await?;
        if reason == DepartureReason::Removed && !signer_is_admin {
            return Err(not_authorized());
        }
        let key = group_signing::signing_key(&dek, group_id, acting_persona_id, &user_id, epoch)?;
        let pinned = group_member_store::pinned_key(&mut group_conn, &own_member, epoch).await?;
        if pinned != Some(key.verifying_key().to_bytes()) {
            return Err(GroupMembershipError::SignerEpochChanged);
        }
        let roster = group_member_store::current_roster(&mut group_conn, group_id)
            .await?
            .ok_or_else(not_authorized)?;

        // The next generation: see next_generation.
        let held = group_key_store::get_group_key(
            &user_id,
            acting_persona_id,
            &crate::auth::registry::key_hex(&dek),
            group_id,
        )
        .await?
        .map_or(0, |row| row.key_generation);
        let generation = next_generation(pool, &mut group_conn, group_id, held).await?;
        // A leaver names themself. For a removal the admin names the member if
        // its own roster can (a joined member's id is known only after step 5's
        // join statement, so until then it may be None).
        let departing_member_id = match reason {
            DepartureReason::Left => Some(own_member.clone()),
            DepartureReason::Removed => match departing_persona_id {
                Some(departing) => group_member_store::wire_id(&mut group_conn, departing).await?,
                None => None,
            },
        };
        Ok(RotationSigner {
            member_id: own_member,
            epoch,
            key,
            generation,
            roster_hash: envelope_signing::roster_hash(&roster)?,
            reason: match reason {
                DepartureReason::Left => envelope_signing::Reason::Left,
                DepartureReason::Removed => envelope_signing::Reason::Removed,
            },
            departing_member_id,
            signer_is_admin,
        })
    }

    #[cfg(test)]
    pub(crate) fn for_test(group_id: &str, generation: u64, reason: DepartureReason) -> Self {
        let (member_id, key) = group_invitations::test_admin(group_id);
        let departing_member_id = (reason == DepartureReason::Left).then(|| member_id.clone());
        RotationSigner {
            member_id,
            epoch: 1,
            key,
            generation,
            roster_hash: [0u8; 32],
            reason: match reason {
                DepartureReason::Left => envelope_signing::Reason::Left,
                DepartureReason::Removed => envelope_signing::Reason::Removed,
            },
            departing_member_id,
            // The test admin's key stands in for the leaver's own.
            signer_is_admin: false,
        }
    }
}

/// The generation a new rotation of `group_id` creates: one above the last one
/// a receiver could have reached from `held` (items.id=1071 M5). The same rule
/// a receiver applies, run over this install's rows of any status: an admin row
/// may jump, another row counts only if it is exactly the next number. A row
/// counts only if its signature verifies against a key `group_conn` pins
/// (replaced keys included, since others may have applied what they signed), so
/// a planted row, or one far ahead, moves nothing.
async fn next_generation(
    pool: &sqlx::SqlitePool,
    group_conn: &mut SqliteConnection,
    group_id: &str,
    held: u64,
) -> Result<u64, GroupMembershipError> {
    let rows: Vec<(String,)> = sqlx::query_as(
        "SELECT encrypted_group_key FROM pending_group_key_rotations WHERE group_id = ?",
    )
    .bind(group_id)
    .fetch_all(pool)
    .await?;
    let members = group_member_store::list_members(group_conn).await?;
    let mut signed: Vec<(u64, bool)> = rows
        .iter()
        .filter_map(|(hex,)| {
            let parsed = envelope_signing::parse(&hex_decode("queued", hex).ok()?).ok()?;
            let header = &parsed.header;
            if header.kind != envelope_signing::Kind::Rotation || header.group_id != group_id {
                return None;
            }
            let signer = members.iter().find(|m| {
                m.member_id == header.sender_member_id && m.key_epoch == header.sender_epoch
            })?;
            if header.reason == envelope_signing::Reason::Removed && !signer.is_admin {
                return None;
            }
            parsed.verify(&signer.signing_public_key?).ok()?;
            Some((header.generation, signer.is_admin))
        })
        .collect();
    signed.sort_unstable();
    let mut tip = held;
    for (generation, by_admin) in signed {
        if generation <= MAX_GENERATION && generation > tip && (by_admin || generation - tip == 1) {
            tip = generation;
        }
    }
    tip.checked_add(1)
        .filter(|next| *next <= MAX_GENERATION)
        .ok_or_else(|| GroupMembershipError::NoNextGeneration(group_id.to_owned()))
}

/// `remove_member` with the signer already decided (see `RotationSigner`).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn remove_member_signed(
    pool: &sqlx::SqlitePool,
    group_id: &str,
    departing_persona_id: &str,
    reason: DepartureReason,
    sender_label: &str,
    group_key_registry: &GroupKeyRegistry,
    key_registry: &KeyRegistry,
    signer: &RotationSigner,
) -> Result<(), GroupMembershipError> {
    let mut conn = pool.acquire().await?;

    sqlx::query("SAVEPOINT remove_member")
        .execute(&mut *conn)
        .await?;

    let result = remove_member_inner(
        pool,
        &mut conn,
        group_id,
        departing_persona_id,
        reason,
        sender_label,
        signer,
    )
    .await;

    // The connection is pooled: end_savepoint RELEASEs on success and
    // otherwise undoes the savepoint (also after a failed RELEASE), so it
    // goes back to the pool outside any transaction (items.id=822). It takes
    // the connection by value, so the owner lookup below acquires its own.
    end_savepoint(conn, "remove_member", result).await?;
    // items.id=1083: an older spare would forget the departure and its new key.
    crate::persistence::shared_spare::request(pool);

    // Outside the SAVEPOINT deliberately -- see this fn's own doc comment
    // (ATOMICITY) on why shared.db and GroupKeyRegistry can't be made
    // atomic together regardless.
    group_key_registry
        .clear(departing_persona_id, group_id)
        .await;

    // See this fn's own doc comment (PERSONAL.DB SYNC ON EVICT) -- only
    // ever reachable when departing_persona_id is this account's own
    // persona; a no-op everywhere else.
    if let Some((current_user_id, current_key_hex)) = key_registry
        .with_key(|k| {
            (
                k.user_id.clone(),
                crate::auth::registry::key_hex(&k.data_key),
            )
        })
        .await
    {
        // end_savepoint consumed the savepoint's connection, so take a fresh
        // one for this read. A lookup or acquire failure means "nothing
        // local to clean up", as a failed lookup always has.
        let owner = match pool.acquire().await {
            Ok(mut owner_conn) => {
                group_invitations::resolve_persona_owner(departing_persona_id, &mut owner_conn)
                    .await
                    .ok()
            }
            Err(e) => {
                log::warn!(
                    "remove_member: no pooled connection to resolve the owner of persona={departing_persona_id}: {e}"
                );
                None
            }
        };
        match owner {
            Some(owner_user_id) if owner_user_id == current_user_id => {
                if let Err(e) = group_key_store::delete_group_key(
                    &current_user_id,
                    departing_persona_id,
                    &current_key_hex,
                    group_id,
                )
                .await
                {
                    log::warn!(
                        "remove_member: couldn't delete stale personal.db group_keys row for \
                         persona={departing_persona_id} group={group_id}: {e}"
                    );
                }
            }
            _ => {} // not this account's own departure -- nothing local to clean up
        }
    }

    Ok(())
}

async fn remove_member_inner(
    pool: &sqlx::SqlitePool,
    conn: &mut SqliteConnection,
    group_id: &str,
    departing_persona_id: &str,
    reason: DepartureReason,
    sender_label: &str,
    signer: &RotationSigner,
) -> Result<(), GroupMembershipError> {
    let already_departed: Option<(String,)> = sqlx::query_as(
        "SELECT persona_id FROM group_departures WHERE group_id = ? AND persona_id = ?",
    )
    .bind(group_id)
    .bind(departing_persona_id)
    .fetch_optional(&mut *conn)
    .await?;
    if already_departed.is_some() {
        return Err(GroupMembershipError::AlreadyDeparted(
            departing_persona_id.to_owned(),
            group_id.to_owned(),
        ));
    }

    let remaining = remaining_members(group_id, departing_persona_id, conn).await?;
    // items.id=1071 M6: before anything is recorded. A "left" is the signer's
    // own departure, so this is the admin walking out on the others.
    if reason == DepartureReason::Left && signer.signer_is_admin && !remaining.is_empty() {
        return Err(GroupMembershipError::AdminCannotLeave);
    }

    sqlx::query(
        "INSERT INTO group_departures (group_id, persona_id, departed_at, reason)
         VALUES (?, ?, ?, ?)",
    )
    .bind(group_id)
    .bind(departing_persona_id)
    .bind(crate::providers::utils::now())
    .bind(reason.as_str())
    .execute(&mut *conn)
    .await?;

    queue_new_key(pool, conn, group_id, remaining, sender_label, signer).await
}

/// Make a new group key and queue one signed envelope of it for each of
/// `recipients`.
async fn queue_new_key(
    pool: &sqlx::SqlitePool,
    conn: &mut SqliteConnection,
    group_id: &str,
    recipients: Vec<String>,
    sender_label: &str,
    signer: &RotationSigner,
) -> Result<(), GroupMembershipError> {
    let mut new_group_key = [0u8; kdf::MASTER_KEY_LEN];
    getrandom::fill(&mut new_group_key)
        .map_err(|e| GroupMembershipError::RandomSource(e.to_string()))?;

    for member_persona_id in recipients {
        let owner_user_id =
            group_invitations::resolve_persona_owner(&member_persona_id, conn).await?;
        let recipient_public_key = sharing_keypair::get_public_key(pool, &owner_user_id)
            .await?
            .ok_or_else(|| GroupMembershipError::RecipientHasNoSharingKey(owner_user_id.clone()))?;
        // The sender's label is inside the encrypted payload, not in a
        // plaintext column of shared.db (items.id=661).
        let payload = encode_rotation(&RotationPayload {
            group_key: new_group_key,
            sender_label: sender_label.to_owned(),
        })?;
        let header = envelope_signing::Header {
            kind: envelope_signing::Kind::Rotation,
            reason: signer.reason,
            group_id: group_id.to_owned(),
            sender_member_id: signer.member_id.clone(),
            sender_epoch: signer.epoch,
            generation: signer.generation,
            recipient_tag: envelope_signing::recipient_tag(group_id, &member_persona_id),
            roster_hash: signer.roster_hash,
            departing_member_id: signer.departing_member_id.clone(),
        };
        let envelope =
            envelope_signing::seal(&header, &recipient_public_key, &payload, &signer.key)?;

        sqlx::query(
            "INSERT INTO pending_group_key_rotations
             (id, recipient_persona_id, group_id, encrypted_group_key, status, created_at)
             VALUES (?, ?, ?, ?, 'pending', ?)",
        )
        .bind(uuid::Uuid::new_v4().to_string())
        .bind(&member_persona_id)
        .bind(group_id)
        .bind(hex_encode(&envelope))
        .bind(crate::providers::utils::now())
        .execute(&mut *conn)
        .await?;
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Re-key (the admin's install)
// ---------------------------------------------------------------------------

/// Give every remaining member a new group key without removing anyone
/// (items.id=1071, decisions.id=1005 addendum): the admin's way to bring up a
/// member that missed a generation when there is nobody to remove. Admin only.
/// On the wire it is a removal that names nobody, which receivers already
/// require the admin to have signed. The admin's own Persona is a recipient
/// like any other and takes the key on its next poll.
pub async fn rekey_group(
    pool: &sqlx::SqlitePool,
    group_id: &str,
    acting_persona_id: &str,
    sender_label: &str,
    group_key_registry: &GroupKeyRegistry,
    key_registry: &KeyRegistry,
) -> Result<(), GroupMembershipError> {
    let signer = RotationSigner::for_acting_persona(
        pool,
        group_id,
        acting_persona_id,
        None,
        DepartureReason::Removed,
        group_key_registry,
        key_registry,
    )
    .await?;

    let mut conn = pool.acquire().await?;
    sqlx::query("SAVEPOINT rekey_group")
        .execute(&mut *conn)
        .await?;
    let result = async {
        // Nobody is departing, so nobody is left out.
        let recipients = remaining_members(group_id, "", &mut conn).await?;
        queue_new_key(pool, &mut conn, group_id, recipients, sender_label, &signer).await
    }
    .await;
    end_savepoint(conn, "rekey_group", result).await?;
    crate::persistence::shared_spare::request(pool);
    Ok(())
}

// ---------------------------------------------------------------------------
// Apply pending rotations (each remaining member's own install)
// ---------------------------------------------------------------------------

/// Decrypt and apply every rotation envelope currently pending for
/// `persona_id`, across all of that persona's groups. Called from main.rs's
/// periodic poll loop, once per resident persona per tick, before that
/// tick's folder-sync pull sweep -- see this module's own header (TRIGGER)
/// for the full cadence reasoning.
///
/// A rotation whose OLD key isn't currently resident in
/// `group_key_registry` is skipped, not errored -- it stays 'pending' and
/// is retried next poll. See this module's own header (TRIGGER) for why
/// this inherits items.id=290's already-accepted limitation rather than
/// introducing a new failure mode.
///
/// Per-rotation failures (a corrupt envelope, a rekey I/O error) no longer
/// stop the sweep (items.id=635): each is logged, the persona's other
/// rotations are still applied (except later ones of a group whose readable
/// rotation failed, which wait so keys are applied in the order they were
/// made), and the failures are returned together at
/// the end (one error as itself, more as SeveralRotationsFailed). A failed
/// row stays 'pending' and is retried next poll. It is still an Err, unlike
/// group_sync::engine's push/pull, because a bad rotation row is a
/// correctness problem worth surfacing to the caller's log.
///
/// TWO-PHASE ROTATION (items.id=635; replaces the items.id=290 /
/// decisions.id=718 "save the new key first" order). Saving the new key over
/// the old one before re-keying group.db, or re-keying before saving, both
/// had a point where group.db was under a key personal.db no longer held.
/// Each rotation now runs in these steps, every one safe to stop after:
///   (a) record the new key as personal.db's PENDING key for the group,
///       leaving the current key in place (group_key_store::
///       save_pending_group_key);
///   (b) re-key group.db with the checked sequence (group_store::
///       rekey_group_db), unless it is already under the new key;
///   (c) that sequence reopens group.db under the new key and checks it;
///   (d) move the pending key into place and clear it
///       (group_key_store::promote_pending_group_key);
///   (e) replace the registry entry;
///   (f) mark the rotation row 'applied'.
/// Which key group.db is really under is found by opening it
/// (key_rotation_io::db_key_state), never assumed. Recovery runs before each
/// rotation (a pending key left by an earlier stopped rotation is settled
/// first) and at login (rehydrate_group_keys).
pub async fn apply_pending_rotations(
    pool: &sqlx::SqlitePool,
    persona_id: &str,
    group_key_registry: &GroupKeyRegistry,
    sharing_private_key: &StaticSecret,
    personal_key_hex: &str,
) -> Result<(), GroupMembershipError> {
    let mut conn = pool.acquire().await?;

    let mut rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT id, group_id, encrypted_group_key FROM pending_group_key_rotations
         WHERE recipient_persona_id = ? AND status = 'pending'
         ORDER BY rowid",
    )
    .bind(persona_id)
    .fetch_all(&mut *conn)
    .await?;

    let owner_user_id = group_invitations::resolve_persona_owner(persona_id, &mut conn).await?;

    // Lowest generation first (items.id=1071 M5), so held + 1 and held + 2
    // queued the other way round both apply in this pass. The header read here
    // is unverified: it only orders the rows, and each is verified before
    // anything is applied. Equal generations and unreadable rows keep their
    // queued order.
    rows.sort_by_cached_key(|(_, _, hex)| {
        hex_decode("queued", hex)
            .ok()
            .and_then(|bytes| envelope_signing::parse(&bytes).ok())
            .map_or(0, |parsed| parsed.header.generation)
    });

    let mut failures = Vec::new();
    // Groups whose later rotations wait for an earlier, retryable failure:
    // applying a newer key first and the older one on the next poll would put
    // group.db back under a key a member removed since still holds.
    let mut waiting = std::collections::HashSet::new();
    for (rotation_id, group_id, encrypted_hex) in rows {
        if waiting.contains(&group_id) {
            continue;
        }
        let ctx = RotationCtx {
            persona_id,
            owner_user_id: &owner_user_id,
            personal_key_hex,
            registry: group_key_registry,
        };
        // items.id=1073: a closed group is never re-keyed. The row stays as it
        // is, said once, and holds nothing back.
        if rotation_group_is_closed(&ctx, &group_id).await {
            crate::group_sync::engine::warn_once(
                format!("rotation-closed/{rotation_id}"),
                &format!(
                    "apply_pending_rotations: rotation {rotation_id} for persona={persona_id} \
                     group={group_id} is not applied: the group is closed"
                ),
            );
            continue;
        }
        // A row that is refused, held for an unknown sender, or unreadable can
        // not be applied now, and holds nothing back: a planted row must not
        // be able to stop the group's real rotations. Only a failure of the
        // apply steps themselves makes the group's later rotations wait.
        let outcome = apply_one_rotation(
            &ctx,
            &mut conn,
            &rotation_id,
            &group_id,
            &encrypted_hex,
            sharing_private_key,
        )
        .await;
        if let Err(e) = &outcome {
            if e.blocks_later_rotations() {
                waiting.insert(group_id.clone());
            }
        }
        if let Err(e) = outcome {
            let message = format!(
                "apply_pending_rotations: rotation {rotation_id} for persona={persona_id} \
                 group={group_id} failed and stays pending: {e}"
            );
            // A row that is refused or held is polled again every cycle and
            // would say the same thing each time, so it is logged once per row
            // per process. A failed apply is a real retry and is logged each time.
            if e.blocks_later_rotations() {
                log::warn!("{message}");
            } else {
                crate::group_sync::engine::warn_once(format!("rotation/{rotation_id}"), &message);
            }
            failures.push(e);
        }
    }

    match failures.len() {
        0 => Ok(()),
        1 => Err(failures.remove(0)),
        _ => Err(GroupMembershipError::SeveralRotationsFailed(failures)),
    }
}

/// True when this Persona's group.db for the group exists, opens under the
/// resident key and is closed (items.id=1073). A group.db that does not open
/// here (a half-finished rotation leaves it under another key) is not closed
/// for this purpose: the rotation's own checks decide.
async fn rotation_group_is_closed(ctx: &RotationCtx<'_>, group_id: &str) -> bool {
    let Some(key_hex) = ctx.registry.key_hex_for(ctx.persona_id, group_id).await else {
        return false;
    };
    crate::group_sync::engine::group_is_closed(ctx.persona_id, group_id, &key_hex)
        .await
        .unwrap_or(false)
}

struct RotationCtx<'a> {
    persona_id: &'a str,
    owner_user_id: &'a str,
    personal_key_hex: &'a str,
    registry: &'a GroupKeyRegistry,
}

impl GroupMembershipError {
    /// True for a failure of the apply steps (re-keying, saving a key), which
    /// makes the group's later rotations wait. False for a row that was refused,
    /// held or unreadable before anything was applied.
    fn blocks_later_rotations(&self) -> bool {
        !matches!(
            self,
            GroupMembershipError::UnknownSigner(_)
                | GroupMembershipError::EnvelopeRejected(_, _)
                | GroupMembershipError::Rollback(_, _, _)
                | GroupMembershipError::GapHeld(_, _, _)
                | GroupMembershipError::CorruptPayload(_, _)
                | GroupMembershipError::CorruptStoredEnvelope(_)
                | GroupMembershipError::Envelope(_)
        )
    }
}

/// A rotation envelope that passed every check: its generation and the new key.
struct VerifiedRotation {
    generation: u64,
    /// The signer is the group's admin, who alone may skip a generation.
    signer_is_admin: bool,
    /// The member the signed header names as leaving or removed, if it names one.
    departing_member_id: Option<String>,
    group_key: [u8; kdf::MASTER_KEY_LEN],
}

/// Check one stored rotation envelope BEFORE opening it (audit R42-1,
/// decisions.id=920 point 5): it names this group and this recipient, its
/// sender is a member this group.db pins a key for (the admin, for a removal),
/// and the signature verifies. Only then is it decrypted. An unknown sender is
/// HELD: UnknownSigner, nothing applied or discarded.
///
/// `candidate_keys` are the keys group.db may be under: the resident key and,
/// when a rotation was left half done, its pending key.
async fn verify_rotation(
    ctx: &RotationCtx<'_>,
    rotation_id: &str,
    group_id: &str,
    encrypted_hex: &str,
    sharing_private_key: &StaticSecret,
    candidate_keys: &[String],
) -> Result<VerifiedRotation, GroupMembershipError> {
    let refuse =
        |why: &str| GroupMembershipError::EnvelopeRejected(rotation_id.to_owned(), why.to_owned());
    let bytes = hex_decode(rotation_id, encrypted_hex)?;
    let parsed = envelope_signing::parse(&bytes)?;
    let header = &parsed.header;
    if header.kind != envelope_signing::Kind::Rotation {
        return Err(refuse("it is not a rotation"));
    }
    // R42-1c: an envelope moved from another group's row.
    if header.group_id != group_id {
        return Err(refuse("it was made for another group"));
    }
    if header.recipient_tag != envelope_signing::recipient_tag(group_id, ctx.persona_id) {
        return Err(refuse("it was made for another recipient"));
    }

    // items.id=1071 M5: refused before anything is saved. A number that can
    // not be stored would otherwise fail the apply and make the group wait.
    if header.generation > MAX_GENERATION {
        return Err(refuse("its key generation is out of range"));
    }

    let path =
        group_store::get_group_db_path(ctx.persona_id, group_id).map_err(GroupStoreError::from)?;
    if !path.exists() {
        // No pinned members: no sender can be known.
        return Err(GroupMembershipError::UnknownSigner(rotation_id.to_owned()));
    }
    let mut opening = None;
    for key in candidate_keys {
        if key_rotation_io::db_opens_under(&path, key).await {
            opening = Some(key);
            break;
        }
    }
    let opening =
        opening.ok_or_else(|| GroupMembershipError::NoStoredKeyOpens(rotation_id.to_owned()))?;
    let mut conn = group_store::open_group_db(ctx.persona_id, group_id, opening).await?;
    let signer = group_member_store::list_members(&mut conn)
        .await?
        .into_iter()
        .find(|m| {
            m.member_id == header.sender_member_id
                && m.key_epoch == header.sender_epoch
                && m.status == group_member_store::MemberStatus::Active
        })
        .and_then(|m| m.signing_public_key.map(|k| (k, m.is_admin)));
    let Some((signer_key, signer_is_admin)) = signer else {
        return Err(GroupMembershipError::UnknownSigner(rotation_id.to_owned()));
    };
    // items.id=1070 H1: a rotation signed with a replaced key is refused. The
    // poll applies pending rotations before its members sweep, so one queued
    // before the sender's key changed is applied before this install learns of
    // the change (group_membership's own tests pin that order).
    if group_member_store::is_superseded(&mut conn, &header.sender_member_id, header.sender_epoch)
        .await?
    {
        return Err(refuse("it is signed with a key its member has replaced"));
    }
    // decisions.id=921: only the admin removes. A rotation for a departure is
    // signed by the one who left, and any active member may leave.
    if header.reason == envelope_signing::Reason::Removed && !signer_is_admin {
        return Err(refuse("a removal must be signed by the group admin"));
    }
    // items.id=1071 M6: this install is a member still in the group, so an
    // admin's departure is never applied here.
    if header.reason == envelope_signing::Reason::Left && signer_is_admin {
        return Err(refuse(
            "the group's admin cannot leave while other members remain",
        ));
    }
    parsed
        .verify(&signer_key)
        .map_err(|_| refuse("its signature does not verify"))?;

    let plaintext = parsed.open(sharing_private_key)?;
    let payload = decode_rotation(&plaintext)
        .map_err(|e| GroupMembershipError::CorruptPayload(rotation_id.to_owned(), e))?;
    Ok(VerifiedRotation {
        generation: header.generation,
        signer_is_admin,
        departing_member_id: header.departing_member_id.clone(),
        group_key: payload.group_key,
    })
}

async fn apply_one_rotation(
    ctx: &RotationCtx<'_>,
    conn: &mut SqliteConnection,
    rotation_id: &str,
    group_id: &str,
    encrypted_hex: &str,
    sharing_private_key: &StaticSecret,
) -> Result<(), GroupMembershipError> {
    let persona_id = ctx.persona_id;
    let Some(mut old_key_hex) = ctx.registry.key_hex_for(persona_id, group_id).await else {
        return Ok(());
    };

    // Verify before anything is written or decrypted (items.id=660 U5). A
    // half-finished earlier rotation may have left group.db under its pending
    // key, so that key is a candidate too.
    let mut candidates = vec![old_key_hex.to_string()];
    if let Some(row) = group_key_store::get_group_key(
        ctx.owner_user_id,
        persona_id,
        ctx.personal_key_hex,
        group_id,
    )
    .await?
    {
        candidates.extend(row.pending_group_key_hex);
    }
    let verified = verify_rotation(
        ctx,
        rotation_id,
        group_id,
        encrypted_hex,
        sharing_private_key,
        &candidates,
    )
    .await?;
    let new_group_key = verified.group_key;
    let new_key_hex = crate::auth::registry::key_hex(&new_group_key);

    // Recovery first: a pending key left by an earlier stopped rotation is
    // settled before this one records its own, so it is never overwritten
    // while group.db may be under it.
    if let Some(row) = group_key_store::get_group_key(
        ctx.owner_user_id,
        persona_id,
        ctx.personal_key_hex,
        group_id,
    )
    .await?
    {
        if let Some(pending) = row.pending_group_key_hex.filter(|p| *p != *new_key_hex) {
            match settle_pending_key(
                ctx.owner_user_id,
                persona_id,
                ctx.personal_key_hex,
                group_id,
                &row.group_key_hex,
                &pending,
            )
            .await
            {
                Settled::Pending => {
                    replace_registry_key(ctx.registry, persona_id, group_id, &pending).await;
                    old_key_hex = zeroize::Zeroizing::new(pending);
                }
                Settled::Current => {}
                // Going on would write this rotation's pending key over the
                // only record of the key group.db is under.
                Settled::PendingUnrecorded(e) => {
                    replace_registry_key(ctx.registry, persona_id, group_id, &pending).await;
                    return Err(e.into());
                }
                Settled::Unknown => {
                    return Err(GroupMembershipError::NoStoredKeyOpens(
                        rotation_id.to_owned(),
                    ));
                }
            }
        }
    }

    // R42-1b: the key must be a newer generation than the one held. The same
    // generation with the same key is this very rotation, applied before a stop
    // and not yet marked applied, so it goes on to be marked.
    let held_generation = group_key_store::get_group_key(
        ctx.owner_user_id,
        persona_id,
        ctx.personal_key_hex,
        group_id,
    )
    .await?
    .map_or(0, |row| row.key_generation);
    if verified.generation < held_generation
        || (verified.generation == held_generation && new_key_hex != old_key_hex)
        || verified.generation == 0
    {
        return Err(GroupMembershipError::Rollback(
            rotation_id.to_owned(),
            verified.generation,
            held_generation,
        ));
    }
    // items.id=1071 M5, decisions.id=1005 point 3 and its addendum: the next
    // generation only, except that the admin's rotation fills a gap, so one
    // that never arrives does not stop this install for good.
    if !verified.signer_is_admin && verified.generation > held_generation.saturating_add(1) {
        return Err(GroupMembershipError::GapHeld(
            rotation_id.to_owned(),
            verified.generation,
            held_generation,
        ));
    }

    let path =
        group_store::get_group_db_path(persona_id, group_id).map_err(GroupStoreError::from)?;
    if new_key_hex != old_key_hex {
        let now = crate::providers::utils::now();
        // (a)
        group_key_store::save_pending_group_key_at_generation(
            ctx.owner_user_id,
            persona_id,
            ctx.personal_key_hex,
            group_id,
            &old_key_hex,
            &new_key_hex,
            &now,
            Some(verified.generation),
        )
        .await?;
        // (b) and (c). A group.db that doesn't exist yet has nothing to
        // re-key: it is created under whatever key is current when first
        // opened.
        if path.exists() {
            match key_rotation_io::db_key_state(&path, &old_key_hex, &new_key_hex)
                .await
                .map_err(GroupStoreError::from)?
            {
                DbKeyState::Old => {
                    group_store::rekey_group_db(persona_id, group_id, &old_key_hex, &new_key_hex)
                        .await?;
                }
                // Re-keyed before a stop that came before (d).
                DbKeyState::New => {}
                DbKeyState::Neither => {
                    return Err(GroupMembershipError::NoStoredKeyOpens(
                        rotation_id.to_owned(),
                    ));
                }
            }
        }
        // (d)
        group_key_store::promote_pending_group_key(
            ctx.owner_user_id,
            persona_id,
            ctx.personal_key_hex,
            group_id,
            &new_key_hex,
            &crate::providers::utils::now(),
        )
        .await?;
    }

    // The rotation names who left or was removed (items.id=659 step 5): mark
    // that member removed here, with the time this install learned of it, so
    // their later files are judged by decisions.id=920's rule. Idempotent, and
    // a failure leaves the row pending so it is tried again.
    if let Some(departing) = &verified.departing_member_id {
        record_departure(ctx, group_id, &new_key_hex, departing).await?;
    }

    // (e)
    replace_registry_key(ctx.registry, persona_id, group_id, &new_key_hex).await;

    // (f)
    sqlx::query(
        "UPDATE pending_group_key_rotations SET status = 'applied', applied_at = ? \
         WHERE id = ?",
    )
    .bind(crate::providers::utils::now())
    .bind(rotation_id)
    .execute(&mut *conn)
    .await?;

    // Best-effort, same failure-handling contract as every other
    // group_sync call site -- a re-push failure must not turn an
    // otherwise-successful rotation apply into an Err.
    // Sync settings are in the owner's encrypted integration_keys.db
    // (items.id=661): the account's id and DATA key, not the group key.
    let sync_ctx = crate::group_sync::settings_store::GroupSyncCtx {
        user_id: ctx.owner_user_id,
        data_key_hex: ctx.personal_key_hex,
    };
    if let Err(e) =
        group_sync_engine::republish_owned_documents(&sync_ctx, persona_id, group_id, &new_key_hex)
            .await
    {
        log::warn!(
            "apply_pending_rotations: republish_owned_documents failed for \
             persona={persona_id} group={group_id}: {e}"
        );
    }

    Ok(())
}

/// Mark `departing_member_id` removed in this Persona's group.db (under
/// `group_key_hex`, the key it is under now). When this install is the group's
/// admin the roster is re-signed too, and published by the next members sweep.
/// A group.db that does not exist, or has no signed roster, has nothing to mark.
async fn record_departure(
    ctx: &RotationCtx<'_>,
    group_id: &str,
    group_key_hex: &str,
    departing_member_id: &str,
) -> Result<(), GroupMembershipError> {
    let path =
        group_store::get_group_db_path(ctx.persona_id, group_id).map_err(GroupStoreError::from)?;
    if !path.exists() {
        return Ok(());
    }
    let mut conn = group_store::open_group_db(ctx.persona_id, group_id, group_key_hex).await?;
    if group_member_store::roster_state(&mut conn).await?.is_none() {
        return Ok(());
    }
    // The admin row is never marked (a group has one admin and no successor
    // yet): an admin who leaves still changes the key for everyone else, and
    // the group is left with an admin who has no key in it. Said once.
    if group_member_store::admin_member(&mut conn)
        .await?
        .is_some_and(|a| a.member_id == departing_member_id)
    {
        crate::group_sync::engine::warn_once(
            format!("admin-departure/{group_id}/{}", ctx.persona_id),
            &format!(
                "apply_pending_rotations: the admin of group={group_id} left or was named in a \
                 rotation: the admin row stays and the group has no admin who holds its key"
            ),
        );
        return Ok(());
    }
    let admin_key = if group_member_store::is_admin_self(&mut conn).await? {
        let dek = crate::auth::subkeys::decode_dek_hex(ctx.personal_key_hex)
            .map_err(group_signing::SigningError::from)?;
        let own = group_member_store::self_member(&mut conn)
            .await?
            .map(|(member_id, _)| member_id);
        let epoch = match own {
            Some(member_id) => group_member_store::list_members(&mut conn)
                .await?
                .into_iter()
                .filter(|m| m.member_id == member_id && m.signing_public_key.is_some())
                .map(|m| m.key_epoch)
                .max(),
            None => None,
        };
        match epoch {
            Some(epoch) => {
                let key = group_signing::signing_key(
                    &dek,
                    group_id,
                    ctx.persona_id,
                    ctx.owner_user_id,
                    epoch,
                )?;
                // Only the pinned admin key may sign: a changed key leaves the
                // member marked locally and the roster for a person to sort out.
                let pinned = group_member_store::admin_member(&mut conn)
                    .await?
                    .and_then(|a| a.signing_public_key);
                (pinned == Some(key.verifying_key().to_bytes())).then_some(key)
            }
            None => None,
        }
    } else {
        None
    };
    group_member_store::mark_departed(
        &mut conn,
        group_id,
        departing_member_id,
        &crate::providers::utils::now(),
        admin_key.as_ref(),
    )
    .await?;
    Ok(())
}

async fn replace_registry_key(
    registry: &GroupKeyRegistry,
    persona_id: &str,
    group_id: &str,
    key_hex: &str,
) {
    let Some(group_key) = decode_key_hex(key_hex) else {
        return;
    };
    registry
        .replace(
            persona_id,
            group_id,
            UnlockedGroupKey {
                group_id: group_id.to_owned(),
                group_key,
                unlocked_at: crate::providers::utils::now(),
            },
        )
        .await;
}

/// A stored group key as raw bytes, or None if it isn't 64 hex digits.
fn decode_key_hex(s: &str) -> Option<[u8; kdf::MASTER_KEY_LEN]> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    let bytes: Option<Vec<u8>> = (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok())
        .collect();
    bytes?.try_into().ok()
}

/// Which of a group's two stored keys to use after a stopped rotation
/// (items.id=635).
#[derive(Debug)]
enum Settled {
    /// group.db is under the pending key, which is now promoted.
    Pending,
    /// group.db is under the pending key, but recording that failed: it is
    /// still on record only as pending.
    PendingUnrecorded(PersonalStoreError),
    /// group.db is under the current key (or doesn't exist yet). The pending
    /// key is kept, so the rotation row still pending re-runs (b) to (f).
    Current,
    /// Neither key could be confirmed (busy, unreadable, or neither opens).
    /// Nothing was changed.
    Unknown,
}

async fn settle_pending_key(
    owner_user_id: &str,
    persona_id: &str,
    personal_key_hex: &str,
    group_id: &str,
    current_key_hex: &str,
    pending_key_hex: &str,
) -> Settled {
    let path = match group_store::get_group_db_path(persona_id, group_id) {
        Ok(p) => p,
        Err(_) => return Settled::Unknown,
    };
    if !path.exists() {
        return Settled::Current;
    }
    match key_rotation_io::db_key_state(&path, current_key_hex, pending_key_hex).await {
        Ok(DbKeyState::New) => {
            match group_key_store::promote_pending_group_key(
                owner_user_id,
                persona_id,
                personal_key_hex,
                group_id,
                pending_key_hex,
                &crate::providers::utils::now(),
            )
            .await
            {
                Ok(()) => Settled::Pending,
                Err(e) => {
                    log::warn!(
                        "group key recovery: couldn't record the finished rotation for \
                         persona={persona_id} group={group_id}: {e}"
                    );
                    // group.db is under the pending key either way.
                    Settled::PendingUnrecorded(e)
                }
            }
        }
        Ok(DbKeyState::Old) => Settled::Current,
        Ok(DbKeyState::Neither) => {
            log::warn!(
                "group key recovery: group.db for persona={persona_id} group={group_id} \
                 opens under neither stored key"
            );
            Settled::Unknown
        }
        Err(e) => {
            log::warn!(
                "group key recovery: couldn't check group.db for persona={persona_id} \
                 group={group_id}: {e}"
            );
            Settled::Unknown
        }
    }
}

/// Load one Persona's durable group keys into `registry` at login
/// (items.id=290), settling any rotation that a stop left half done
/// (items.id=635): where group.db already opens under the pending key, that
/// key is promoted and loaded; otherwise the current key is loaded and the
/// still-pending rotation row finishes it on the next poll. Best-effort per
/// row, as before: a malformed key is logged and skipped. Returns Err only
/// when personal.db's keys can't be read at all.
pub async fn rehydrate_group_keys(
    user_id: &str,
    persona_id: &str,
    personal_key_hex: &str,
    registry: &GroupKeyRegistry,
    now: &str,
) -> Result<(), PersonalStoreError> {
    for row in group_key_store::list_group_keys(user_id, persona_id, personal_key_hex).await? {
        let mut key_hex = row.group_key_hex.clone();
        if let Some(pending) = row
            .pending_group_key_hex
            .as_deref()
            .filter(|p| *p != row.group_key_hex)
        {
            if decode_key_hex(pending).is_some()
                && matches!(
                    settle_pending_key(
                        user_id,
                        persona_id,
                        personal_key_hex,
                        &row.group_id,
                        &row.group_key_hex,
                        pending,
                    )
                    .await,
                    Settled::Pending | Settled::PendingUnrecorded(_)
                )
            {
                key_hex = pending.to_owned();
            }
        }
        let Some(group_key) = decode_key_hex(&key_hex) else {
            log::warn!(
                "finish_login: malformed group_key_hex for persona={} group={} -- skipping this row",
                persona_id,
                row.group_id
            );
            continue;
        };
        registry
            .replace(
                persona_id,
                &row.group_id,
                UnlockedGroupKey {
                    group_id: row.group_id.clone(),
                    group_key,
                    unlocked_at: now.to_owned(),
                },
            )
            .await;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::persistence::persona_store;
    use crate::test_support::ENV_MUTEX;

    const PERSONAL_KEY_HEX: &str =
        "aabbccddeeff00112233445566778899aabbccddeeff0011223344556677aabb";

    struct TestEnv {
        _tempdir: tempfile::TempDir,
        _lock: tokio::sync::MutexGuard<'static, ()>,
        saved_root: Option<String>,
        pool: sqlx::SqlitePool,
    }

    impl Drop for TestEnv {
        fn drop(&mut self) {
            match &self.saved_root {
                Some(v) => std::env::set_var("QR_DATA_ROOT", v),
                None => std::env::remove_var("QR_DATA_ROOT"),
            }
        }
    }

    async fn setup() -> TestEnv {
        let lock = ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();

        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        crate::persistence::migrations::migrate_shared_db()
            .await
            .expect("shared.db migration must succeed in test setup");

        let pool =
            sqlx::SqlitePool::connect_with(crate::providers::utils::connect_options_unencrypted(
                &crate::providers::utils::db_path_shared(),
            ))
            .await
            .expect("shared.db pool must connect");

        TestEnv {
            _tempdir: tempdir,
            _lock: lock,
            saved_root,
            pool,
        }
    }

    /// Same fixture shape as group_invitations.rs's own test module --
    /// duplicated deliberately (test-only, zero-divergence-risk).
    async fn make_user_with_persona(
        pool: &sqlx::SqlitePool,
        display_name: &str,
        master_key_fill: u8,
    ) -> (String, String, StaticSecret) {
        let user_id = uuid::Uuid::new_v4().to_string();
        let master_key = [master_key_fill; kdf::MASTER_KEY_LEN];
        let (sharing_private_key, sharing_public_key) =
            sharing_keypair::derive_sharing_keypair(&master_key, &user_id, 1);

        crate::auth::user_store::create_user(
            pool,
            &user_id,
            display_name,
            "user",
            false,
            b"test-salt",
            1024,
            1,
            1,
            sharing_public_key.as_bytes(),
        )
        .await
        .expect("create_user must succeed");

        let persona_id = uuid::Uuid::new_v4().to_string();
        persona_store::create_persona_anchor_for_test(pool, &persona_id, &user_id)
            .await
            .expect("create_persona must succeed");

        (user_id, persona_id, sharing_private_key)
    }

    // -- remaining_members ---------------------------------------------------

    #[tokio::test]
    async fn remaining_members_excludes_departed_and_self() {
        let _env = setup().await;
        let pool = &_env.pool;
        let (_sender_user, sender_persona, _) = make_user_with_persona(pool, "Sender", 0x11).await;
        let (_b_user, b_persona, _) = make_user_with_persona(pool, "Bob", 0x22).await;
        let (_c_user, c_persona, _) = make_user_with_persona(pool, "Carol", 0x33).await;

        let group_id = "group-roster-1";
        let group_key = [0x55u8; kdf::MASTER_KEY_LEN];

        let mut conn = pool.acquire().await.unwrap();

        for persona in [&b_persona, &c_persona] {
            let invitation_id = group_invitations::send_invitation_for_test(
                pool,
                persona,
                group_id,
                "Test Group",
                &sender_persona,
                &group_key,
            )
            .await
            .unwrap();
            sqlx::query("UPDATE pending_group_invitations SET status = 'accepted' WHERE id = ?")
                .bind(&invitation_id)
                .execute(&mut *conn)
                .await
                .unwrap();
        }

        sqlx::query(
            "INSERT INTO group_departures (group_id, persona_id, departed_at, reason)
             VALUES (?, ?, ?, ?)",
        )
        .bind(group_id)
        .bind(&b_persona)
        .bind(crate::providers::utils::now())
        .bind("left")
        .execute(&mut *conn)
        .await
        .unwrap();

        let roster = remaining_members(group_id, "someone-else", &mut conn)
            .await
            .expect("remaining_members must succeed");
        assert_eq!(
            roster,
            vec![c_persona.clone()],
            "departed Bob must be excluded, Carol must remain"
        );

        let roster_excluding_carol = remaining_members(group_id, &c_persona, &mut conn)
            .await
            .unwrap();
        assert!(
            roster_excluding_carol.is_empty(),
            "excluding_persona_id must also be excluded from its own roster"
        );
    }

    // -- remove_member --------------------------------------------------------

    #[tokio::test]
    async fn remove_member_is_idempotent_for_already_departed_persona() {
        let _env = setup().await;
        let pool = &_env.pool;
        let (_sender_user, sender_persona, _) = make_user_with_persona(pool, "Sender", 0x44).await;
        let (_b_user, b_persona, _) = make_user_with_persona(pool, "Bob", 0x55).await;

        let group_id = "group-idempotent-1";
        let registry = GroupKeyRegistry::default();

        remove_member_signed(
            pool,
            group_id,
            &b_persona,
            DepartureReason::Left,
            &sender_persona,
            &registry,
            &KeyRegistry::default(),
            &RotationSigner::for_test(group_id, 2, DepartureReason::Left),
        )
        .await
        .expect("first remove_member must succeed");

        let second = remove_member_signed(
            pool,
            group_id,
            &b_persona,
            DepartureReason::Left,
            &sender_persona,
            &registry,
            &KeyRegistry::default(),
            &RotationSigner::for_test(group_id, 2, DepartureReason::Left),
        )
        .await;
        assert!(matches!(
            second,
            Err(GroupMembershipError::AlreadyDeparted(_, _))
        ));
    }

    #[tokio::test]
    async fn remove_member_queues_rotation_for_remaining_members_and_evicts_registry() {
        let _env = setup().await;
        let pool = &_env.pool;
        let (_sender_user, sender_persona, _) = make_user_with_persona(pool, "Sender", 0x66).await;
        let (_b_user, b_persona, b_private_key) = make_user_with_persona(pool, "Bob", 0x77).await;
        let (_c_user, c_persona, c_private_key) = make_user_with_persona(pool, "Carol", 0x88).await;

        let group_id = "group-remove-1";
        let group_key = [0x99u8; kdf::MASTER_KEY_LEN];
        let registry = GroupKeyRegistry::default();

        let b_invitation = group_invitations::send_invitation_for_test(
            pool,
            &b_persona,
            group_id,
            "Test Group",
            &sender_persona,
            &group_key,
        )
        .await
        .unwrap();
        group_invitations::accept_invitation(
            pool,
            &b_invitation,
            &b_persona,
            &b_private_key,
            &registry,
            PERSONAL_KEY_HEX,
        )
        .await
        .unwrap();

        let c_invitation = group_invitations::send_invitation_for_test(
            pool,
            &c_persona,
            group_id,
            "Test Group",
            &sender_persona,
            &group_key,
        )
        .await
        .unwrap();
        group_invitations::accept_invitation(
            pool,
            &c_invitation,
            &c_persona,
            &c_private_key,
            &registry,
            PERSONAL_KEY_HEX,
        )
        .await
        .unwrap();

        assert!(registry.is_occupied(&b_persona, group_id).await);
        assert!(registry.is_occupied(&c_persona, group_id).await);

        remove_member_signed(
            pool,
            group_id,
            &b_persona,
            DepartureReason::Removed,
            &sender_persona,
            &registry,
            &KeyRegistry::default(),
            &RotationSigner::for_test(group_id, 2, DepartureReason::Removed),
        )
        .await
        .expect("remove_member must succeed");

        assert!(
            !registry.is_occupied(&b_persona, group_id).await,
            "the departed persona's key must be evicted locally"
        );
        assert!(
            registry.is_occupied(&c_persona, group_id).await,
            "Carol's OLD key stays resident until apply_pending_rotations runs -- \
             remove_member only queues redistribution"
        );

        let mut conn = pool.acquire().await.unwrap();
        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT recipient_persona_id, encrypted_group_key \
             FROM pending_group_key_rotations WHERE group_id = ?",
        )
        .bind(group_id)
        .fetch_all(&mut *conn)
        .await
        .unwrap();
        assert_eq!(
            rows.len(),
            1,
            "only Carol should receive a rotation envelope"
        );
        assert_eq!(rows[0].0, c_persona);

        let envelope = hex_decode("test", &rows[0].1).unwrap();
        let parsed = envelope_signing::parse(&envelope).unwrap();
        let (admin_member, admin_key) = group_invitations::test_admin(group_id);
        assert_eq!(parsed.header.sender_member_id, admin_member);
        assert_eq!(
            parsed.header.generation, 2,
            "the invitation was generation 1"
        );
        assert_eq!(parsed.header.reason, envelope_signing::Reason::Removed);
        parsed
            .verify(&admin_key.verifying_key().to_bytes())
            .unwrap();
        let decrypted = parsed.open(&c_private_key).unwrap();
        let payload = decode_rotation(&decrypted).expect("a rotation payload");
        assert_ne!(
            payload.group_key, group_key,
            "rotated key must be freshly generated, not the original group key resent"
        );
        // items.id=661: the label is inside the ciphertext.
        assert_eq!(payload.sender_label, sender_persona);

        let columns: Vec<(i64, String, String, i64, Option<String>, i64)> =
            sqlx::query_as("PRAGMA table_info(pending_group_key_rotations)")
                .fetch_all(&mut *conn)
                .await
                .unwrap();
        assert!(
            !columns.iter().any(|c| c.1 == "sender_label"),
            "no plaintext sender_label column"
        );
    }

    /// A rotation envelope holding just a key (the old format) is not applied:
    /// the row stays pending and the registry keeps the old key.
    #[tokio::test]
    async fn a_bare_key_rotation_envelope_is_refused_and_stays_pending() {
        let _env = setup().await;
        let pool = &_env.pool;
        let (_s_user, sender_persona, _) = make_user_with_persona(pool, "Sender", 0xc1).await;
        let (_b_user, b_persona, b_private_key) = make_user_with_persona(pool, "Bob", 0xc2).await;

        let group_id = "group-bare-rotation-1";
        let group_key = [0xc3u8; kdf::MASTER_KEY_LEN];
        let registry = GroupKeyRegistry::default();
        let invitation = group_invitations::send_invitation_for_test(
            pool,
            &b_persona,
            group_id,
            "Test Group",
            &sender_persona,
            &group_key,
        )
        .await
        .unwrap();
        group_invitations::accept_invitation(
            pool,
            &invitation,
            &b_persona,
            &b_private_key,
            &registry,
            PERSONAL_KEY_HEX,
        )
        .await
        .unwrap();

        let public = x25519_dalek::PublicKey::from(&b_private_key);
        let bare = sharing_keypair::encrypt_to_public_key(
            public.as_bytes(),
            &[0xc4u8; kdf::MASTER_KEY_LEN],
        )
        .unwrap();
        sqlx::query(
            "INSERT INTO pending_group_key_rotations
             (id, recipient_persona_id, group_id, encrypted_group_key, status, created_at)
             VALUES ('rot-bare', ?, ?, ?, 'pending', '2026-01-01T00:00:00Z')",
        )
        .bind(&b_persona)
        .bind(group_id)
        .bind(hex_encode(&bare))
        .execute(pool)
        .await
        .unwrap();

        let result = apply_pending_rotations(
            pool,
            &b_persona,
            &registry,
            &b_private_key,
            PERSONAL_KEY_HEX,
        )
        .await;
        assert!(
            matches!(result, Err(GroupMembershipError::Envelope(_))),
            "{result:?}"
        );
        let status: String = sqlx::query_scalar(
            "SELECT status FROM pending_group_key_rotations WHERE id = 'rot-bare'",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        assert_eq!(status, "pending");
        assert_eq!(
            registry
                .with_key(&b_persona, group_id, |k| k.group_key)
                .await,
            Some(group_key),
            "the old key is still resident"
        );
    }

    /// items.id=822: when remove_member's RELEASE fails (a deferred foreign
    /// key failing at commit), the savepoint must be undone and the pooled
    /// connection handed back outside any transaction. Two connections
    /// because remove_member_inner takes a second one for the sharing-key
    /// lookup; both are armed so whichever the call uses fails at RELEASE.
    #[tokio::test]
    async fn a_failed_release_in_remove_member_leaves_the_pooled_connections_clean() {
        let _env = setup().await;
        let pool = &_env.pool;
        let (_sender_user, sender_persona, _) = make_user_with_persona(pool, "Sender", 0xa1).await;
        let (_b_user, b_persona, b_private_key) = make_user_with_persona(pool, "Bob", 0xa2).await;
        let (_c_user, c_persona, c_private_key) = make_user_with_persona(pool, "Carol", 0xa3).await;

        let group_id = "group-release-fail-1";
        let group_key = [0xa4u8; kdf::MASTER_KEY_LEN];
        let registry = GroupKeyRegistry::default();
        for (persona, private_key) in [(&b_persona, &b_private_key), (&c_persona, &c_private_key)] {
            let invitation = group_invitations::send_invitation_for_test(
                pool,
                persona,
                group_id,
                "Test Group",
                &sender_persona,
                &group_key,
            )
            .await
            .unwrap();
            group_invitations::accept_invitation(
                pool,
                &invitation,
                persona,
                private_key,
                &registry,
                PERSONAL_KEY_HEX,
            )
            .await
            .unwrap();
        }

        let two = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(2)
            .connect_with(crate::providers::utils::connect_options_unencrypted(
                &crate::providers::utils::db_path_shared(),
            ))
            .await
            .unwrap();
        {
            let mut a = two.acquire().await.unwrap();
            let mut b = two.acquire().await.unwrap();
            crate::persistence::savepoint::arm_release_failure(&mut a, "group_departures").await;
            crate::persistence::savepoint::arm_release_failure(&mut b, "group_departures").await;
        }

        let result = remove_member_signed(
            &two,
            group_id,
            &b_persona,
            DepartureReason::Removed,
            &sender_persona,
            &registry,
            &KeyRegistry::default(),
            &RotationSigner::for_test(group_id, 2, DepartureReason::Removed),
        )
        .await;
        assert!(
            matches!(result, Err(GroupMembershipError::Database(_))),
            "{result:?}"
        );

        // Every pooled connection is outside a transaction, the write undone.
        let mut a = two.acquire().await.unwrap();
        let mut b = two.acquire().await.unwrap();
        for conn in [&mut a, &mut b] {
            sqlx::query("BEGIN IMMEDIATE")
                .execute(&mut **conn)
                .await
                .expect("a pooled connection was left inside a transaction");
            sqlx::query("ROLLBACK").execute(&mut **conn).await.unwrap();
        }
        let (n,): (i64,) =
            sqlx::query_as("SELECT count(*) FROM group_departures WHERE group_id = ?")
                .bind(group_id)
                .fetch_one(&mut *a)
                .await
                .unwrap();
        assert_eq!(n, 0, "the departure must have been rolled back");
    }

    #[tokio::test]
    async fn remove_member_self_departure_deletes_personal_db_row() {
        // items.id=290, decisions.id=718: the departing persona's own
        // account (its master key resident in KeyRegistry) must have its
        // durable group_keys row cleaned up alongside the in-memory
        // eviction -- see remove_member's own doc comment (PERSONAL.DB
        // SYNC ON EVICT).
        let _env = setup().await;
        let pool = &_env.pool;
        let (_sender_user, sender_persona, _) = make_user_with_persona(pool, "Sender", 0xE0).await;

        let departing_master_key = [0xE1u8; kdf::MASTER_KEY_LEN];
        let (departing_user, departing_persona, departing_private_key) =
            make_user_with_persona(pool, "Departing", 0xE1).await;
        let departing_key_hex = crate::auth::registry::key_hex_plain(&departing_master_key);

        let group_id = "group-self-departure-1";
        let group_key = [0xE2u8; kdf::MASTER_KEY_LEN];
        let registry = GroupKeyRegistry::default();

        let invitation = group_invitations::send_invitation_for_test(
            pool,
            &departing_persona,
            group_id,
            "Test Group",
            &sender_persona,
            &group_key,
        )
        .await
        .unwrap();
        group_invitations::accept_invitation(
            pool,
            &invitation,
            &departing_persona,
            &departing_private_key,
            &registry,
            &departing_key_hex,
        )
        .await
        .unwrap();

        let rows_before = crate::persistence::group_key_store::list_group_keys(
            &departing_user,
            &departing_persona,
            &departing_key_hex,
        )
        .await
        .unwrap();
        assert_eq!(
            rows_before.len(),
            1,
            "durable row must exist before departure"
        );

        let key_registry = KeyRegistry::default();
        key_registry
            .replace(crate::auth::registry::UnlockedKey {
                user_id: departing_user.clone(),
                data_key: departing_master_key,
                key_epoch: 1,
                sharing_private_key: departing_private_key.to_bytes(),
                unlocked_at: "2026-01-01T00:00:00Z".to_owned(),
            })
            .await;

        remove_member_signed(
            pool,
            group_id,
            &departing_persona,
            DepartureReason::Left,
            &sender_persona,
            &registry,
            &key_registry,
            &RotationSigner::for_test(group_id, 2, DepartureReason::Left),
        )
        .await
        .expect("remove_member must succeed");

        let rows_after = crate::persistence::group_key_store::list_group_keys(
            &departing_user,
            &departing_persona,
            &departing_key_hex,
        )
        .await
        .unwrap();
        assert!(
            rows_after.is_empty(),
            "self-departure must delete the durable personal.db row"
        );
    }

    #[tokio::test]
    async fn remove_member_of_someone_else_does_not_touch_their_personal_db() {
        // The structural no-op case (this module's own doc comment) -- the
        // initiator's install has no way to reach a different account's
        // personal.db (no resident key for it), so the delete attempt must
        // be silently skipped, not error, when key_registry holds a
        // DIFFERENT account than departing_persona_id's owner.
        let _env = setup().await;
        let pool = &_env.pool;
        let (_sender_user, sender_persona, _) = make_user_with_persona(pool, "Sender", 0xE3).await;

        let departing_master_key = [0xE4u8; kdf::MASTER_KEY_LEN];
        let (departing_user, departing_persona, departing_private_key) =
            make_user_with_persona(pool, "Departing", 0xE4).await;
        let departing_key_hex = crate::auth::registry::key_hex_plain(&departing_master_key);

        let group_id = "group-remote-departure-1";
        let group_key = [0xE5u8; kdf::MASTER_KEY_LEN];
        let registry = GroupKeyRegistry::default();

        let invitation = group_invitations::send_invitation_for_test(
            pool,
            &departing_persona,
            group_id,
            "Test Group",
            &sender_persona,
            &group_key,
        )
        .await
        .unwrap();
        group_invitations::accept_invitation(
            pool,
            &invitation,
            &departing_persona,
            &departing_private_key,
            &registry,
            &departing_key_hex,
        )
        .await
        .unwrap();

        // The initiator's own resident session -- a DIFFERENT account from
        // the departing persona's owner.
        let (initiator_user, _initiator_persona, initiator_private_key) =
            make_user_with_persona(pool, "Initiator", 0xE6).await;
        let initiator_master_key = [0xE6u8; kdf::MASTER_KEY_LEN];
        let key_registry = KeyRegistry::default();
        key_registry
            .replace(crate::auth::registry::UnlockedKey {
                user_id: initiator_user,
                data_key: initiator_master_key,
                key_epoch: 1,
                sharing_private_key: initiator_private_key.to_bytes(),
                unlocked_at: "2026-01-01T00:00:00Z".to_owned(),
            })
            .await;

        remove_member_signed(pool, group_id, &departing_persona, DepartureReason::Removed, &sender_persona, &registry, &key_registry, &RotationSigner::for_test(group_id, 2, DepartureReason::Removed))
        .await
        .expect("remove_member must succeed even when it can't reach the departing persona's own personal.db");

        let rows_after = crate::persistence::group_key_store::list_group_keys(
            &departing_user,
            &departing_persona,
            &departing_key_hex,
        )
        .await
        .unwrap();
        assert_eq!(
            rows_after.len(),
            1,
            "a different account's own personal.db row must be untouched"
        );
    }

    // -- apply_pending_rotations -----------------------------------------------

    #[tokio::test]
    async fn apply_pending_rotations_rekeys_group_db_and_swaps_registry_key() {
        let _env = setup().await;
        let pool = &_env.pool;
        let (_sender_user, sender_persona, _) = make_user_with_persona(pool, "Sender", 0xAA).await;
        let (_recipient_user, recipient_persona, recipient_private_key) =
            make_user_with_persona(pool, "Recipient", 0xBB).await;
        let (_departing_user, departing_persona, departing_private_key) =
            make_user_with_persona(pool, "Departing", 0xCC).await;

        let group_id = "group-apply-1";
        let old_group_key = [0x11u8; kdf::MASTER_KEY_LEN];
        let registry = GroupKeyRegistry::default();

        let recipient_invitation = group_invitations::send_invitation_for_test(
            pool,
            &recipient_persona,
            group_id,
            "Test Group",
            &sender_persona,
            &old_group_key,
        )
        .await
        .unwrap();
        group_invitations::accept_invitation(
            pool,
            &recipient_invitation,
            &recipient_persona,
            &recipient_private_key,
            &registry,
            PERSONAL_KEY_HEX,
        )
        .await
        .unwrap();
        let old_key_hex = registry
            .key_hex_for(&recipient_persona, group_id)
            .await
            .unwrap();
        group_store::create_document(
            &recipient_persona,
            group_id,
            &old_key_hex,
            &recipient_persona,
            "Doc",
            "v1",
        )
        .await
        .unwrap();

        let departing_invitation = group_invitations::send_invitation_for_test(
            pool,
            &departing_persona,
            group_id,
            "Test Group",
            &sender_persona,
            &old_group_key,
        )
        .await
        .unwrap();
        group_invitations::accept_invitation(
            pool,
            &departing_invitation,
            &departing_persona,
            &departing_private_key,
            &registry,
            PERSONAL_KEY_HEX,
        )
        .await
        .unwrap();

        remove_member_signed(
            pool,
            group_id,
            &departing_persona,
            DepartureReason::Removed,
            &sender_persona,
            &registry,
            &KeyRegistry::default(),
            &RotationSigner::for_test(group_id, 2, DepartureReason::Removed),
        )
        .await
        .unwrap();

        apply_pending_rotations(
            pool,
            &recipient_persona,
            &registry,
            &recipient_private_key,
            PERSONAL_KEY_HEX,
        )
        .await
        .expect("apply_pending_rotations must succeed");

        let new_key_hex = registry
            .key_hex_for(&recipient_persona, group_id)
            .await
            .expect("registry must still hold a key for recipient after rotation");
        assert_ne!(
            new_key_hex, old_key_hex,
            "registry must hold the NEW key after rotation, not the old one"
        );

        let docs = group_store::list_documents(&recipient_persona, group_id, &new_key_hex)
            .await
            .expect("group.db must open under the new key after rekey");
        assert_eq!(docs.len(), 1);
        assert_eq!(
            docs[0].content, "v1",
            "the document written under the old key must survive the rekey"
        );

        let mut conn = pool.acquire().await.unwrap();
        let status: (String,) = sqlx::query_as(
            "SELECT status FROM pending_group_key_rotations \
             WHERE recipient_persona_id = ? AND group_id = ?",
        )
        .bind(&recipient_persona)
        .bind(group_id)
        .fetch_one(&mut *conn)
        .await
        .unwrap();
        assert_eq!(status.0, "applied");
    }

    #[tokio::test]
    async fn apply_pending_rotations_skips_when_old_key_not_resident() {
        let _env = setup().await;
        let pool = &_env.pool;
        let (_sender_user, sender_persona, _) = make_user_with_persona(pool, "Sender", 0xDD).await;
        let (_recipient_user, recipient_persona, recipient_private_key) =
            make_user_with_persona(pool, "Recipient", 0xEE).await;
        let (_departing_user, departing_persona, departing_private_key) =
            make_user_with_persona(pool, "Departing", 0xFF).await;

        let group_id = "group-apply-2";
        let old_group_key = [0x22u8; kdf::MASTER_KEY_LEN];
        let registry = GroupKeyRegistry::default();

        let recipient_invitation = group_invitations::send_invitation_for_test(
            pool,
            &recipient_persona,
            group_id,
            "Test Group",
            &sender_persona,
            &old_group_key,
        )
        .await
        .unwrap();
        group_invitations::accept_invitation(
            pool,
            &recipient_invitation,
            &recipient_persona,
            &recipient_private_key,
            &registry,
            PERSONAL_KEY_HEX,
        )
        .await
        .unwrap();

        let departing_invitation = group_invitations::send_invitation_for_test(
            pool,
            &departing_persona,
            group_id,
            "Test Group",
            &sender_persona,
            &old_group_key,
        )
        .await
        .unwrap();
        group_invitations::accept_invitation(
            pool,
            &departing_invitation,
            &departing_persona,
            &departing_private_key,
            &registry,
            PERSONAL_KEY_HEX,
        )
        .await
        .unwrap();

        remove_member_signed(
            pool,
            group_id,
            &departing_persona,
            DepartureReason::Left,
            &sender_persona,
            &registry,
            &KeyRegistry::default(),
            &RotationSigner::for_test(group_id, 2, DepartureReason::Left),
        )
        .await
        .unwrap();

        // Simulate recipient's key not being resident this session (e.g.
        // app restarted) by evicting it before polling.
        registry.clear(&recipient_persona, group_id).await;

        apply_pending_rotations(
            pool,
            &recipient_persona,
            &registry,
            &recipient_private_key,
            PERSONAL_KEY_HEX,
        )
        .await
        .expect("apply_pending_rotations must not error when the old key isn't resident");

        let mut conn = pool.acquire().await.unwrap();
        let status: (String,) = sqlx::query_as(
            "SELECT status FROM pending_group_key_rotations \
             WHERE recipient_persona_id = ? AND group_id = ?",
        )
        .bind(&recipient_persona)
        .bind(group_id)
        .fetch_one(&mut *conn)
        .await
        .unwrap();
        assert_eq!(
            status.0, "pending",
            "a rotation must stay pending, retried next poll, when the old key isn't resident"
        );
    }

    #[test]
    fn departure_reason_round_trips_through_str() {
        assert_eq!(
            "left".parse::<DepartureReason>().unwrap(),
            DepartureReason::Left
        );
        assert_eq!(
            "removed".parse::<DepartureReason>().unwrap(),
            DepartureReason::Removed
        );
        assert!(matches!(
            "bogus".parse::<DepartureReason>(),
            Err(GroupMembershipError::InvalidReason(_))
        ));
    }

    // -- items.id=635: two-phase group-key rotation ---------------------------

    /// A Persona that has joined `group_id` under a fresh old key, with one
    /// document in its group.db. Returns (user_id, persona_id, private key).
    async fn i635_member(
        pool: &sqlx::SqlitePool,
        registry: &GroupKeyRegistry,
        group_id: &str,
        fill: u8,
    ) -> (String, String, StaticSecret) {
        let (_sender_user, sender, _) = make_user_with_persona(pool, "Sender", fill).await;
        let (user, persona, private_key) =
            make_user_with_persona(pool, "Member", fill.wrapping_add(1)).await;
        i635_join(
            pool,
            registry,
            &persona,
            &private_key,
            &sender,
            group_id,
            fill,
        )
        .await;
        (user, persona, private_key)
    }

    async fn i635_join(
        pool: &sqlx::SqlitePool,
        registry: &GroupKeyRegistry,
        persona: &str,
        private_key: &StaticSecret,
        sender: &str,
        group_id: &str,
        fill: u8,
    ) {
        let old_key = [fill; kdf::MASTER_KEY_LEN];
        let invitation = group_invitations::send_invitation_for_test(
            pool,
            persona,
            group_id,
            "Test Group",
            sender,
            &old_key,
        )
        .await
        .unwrap();
        group_invitations::accept_invitation(
            pool,
            &invitation,
            persona,
            private_key,
            registry,
            PERSONAL_KEY_HEX,
        )
        .await
        .unwrap();
        let old_key_hex = registry.key_hex_for(persona, group_id).await.unwrap();
        group_store::create_document(persona, group_id, &old_key_hex, persona, "Doc", "v1")
            .await
            .unwrap();
    }

    /// Queue a rotation of `group_id` to `new_key` for `persona`, the way
    /// remove_member does. Returns the rotation's id.
    async fn i635_queue_rotation(
        pool: &sqlx::SqlitePool,
        user: &str,
        persona: &str,
        group_id: &str,
        new_key: &[u8; kdf::MASTER_KEY_LEN],
    ) -> String {
        let payload = encode_rotation(&RotationPayload {
            group_key: *new_key,
            sender_label: "Sender".to_owned(),
        })
        .unwrap();
        let public = sharing_keypair::get_public_key(pool, user)
            .await
            .unwrap()
            .unwrap();
        // Signed by the group's test admin, one generation above the last one
        // queued here (joining was generation 1).
        let queued: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM pending_group_key_rotations
             WHERE recipient_persona_id = ? AND group_id = ?",
        )
        .bind(persona)
        .bind(group_id)
        .fetch_one(pool)
        .await
        .unwrap();
        let (admin_member, admin_key) = group_invitations::test_admin(group_id);
        let header = envelope_signing::Header {
            kind: envelope_signing::Kind::Rotation,
            reason: envelope_signing::Reason::Removed,
            group_id: group_id.to_owned(),
            sender_member_id: admin_member,
            sender_epoch: 1,
            generation: 2 + queued as u64,
            recipient_tag: envelope_signing::recipient_tag(group_id, persona),
            roster_hash: [0u8; 32],
            departing_member_id: None,
        };
        let envelope = envelope_signing::seal(&header, &public, &payload, &admin_key).unwrap();
        let id = uuid::Uuid::new_v4().to_string();
        sqlx::query(
            "INSERT INTO pending_group_key_rotations
             (id, recipient_persona_id, group_id, encrypted_group_key, status, created_at)
             VALUES (?, ?, ?, ?, 'pending', ?)",
        )
        .bind(&id)
        .bind(persona)
        .bind(group_id)
        .bind(hex_encode(&envelope))
        .bind(crate::providers::utils::now())
        .execute(pool)
        .await
        .unwrap();
        id
    }

    fn i635_group_db(persona: &str, group_id: &str) -> std::path::PathBuf {
        crate::persistence::path_segment::group_dir(persona, group_id)
            .unwrap()
            .join("group.db")
    }

    /// Every key personal.db records for the group: what a restart has to
    /// open group.db with.
    async fn i635_recorded_keys(user: &str, persona: &str, group_id: &str) -> Vec<String> {
        group_key_store::list_group_keys(user, persona, PERSONAL_KEY_HEX)
            .await
            .unwrap()
            .into_iter()
            .filter(|row| row.group_id == group_id)
            .flat_map(|row| std::iter::once(row.group_key_hex).chain(row.pending_group_key_hex))
            .collect()
    }

    async fn i635_some_recorded_key_opens(user: &str, persona: &str, group_id: &str) -> bool {
        let path = i635_group_db(persona, group_id);
        for key in i635_recorded_keys(user, persona, group_id).await {
            if crate::auth::key_rotation_io::db_opens_under(&path, &key).await {
                return true;
            }
        }
        false
    }

    async fn i635_status(pool: &sqlx::SqlitePool, rotation_id: &str) -> String {
        sqlx::query_scalar("SELECT status FROM pending_group_key_rotations WHERE id = ?")
            .bind(rotation_id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    /// The reported defect: the new key was saved over the old one before
    /// group.db was re-keyed, so a stop between the two left group.db under a
    /// key personal.db no longer holds. Holding group.db open stands in for
    /// the app dying after the save: the re-key step can't run.
    #[tokio::test]
    async fn i635_a_rotation_stopped_before_the_rekey_leaves_a_key_that_opens_group_db() {
        let env = setup().await;
        let pool = &env.pool;
        let registry = GroupKeyRegistry::default();
        let group_id = "group-635-a";
        let (user, persona, private_key) = i635_member(pool, &registry, group_id, 0x41).await;
        let old_key_hex = crate::auth::registry::unwiped_copy(
            &registry.key_hex_for(&persona, group_id).await.unwrap(),
        );
        let new_key = [0x4fu8; kdf::MASTER_KEY_LEN];
        let new_key_hex = crate::auth::registry::key_hex_plain(&new_key);
        let rotation_id = i635_queue_rotation(pool, &user, &persona, group_id, &new_key).await;

        let mut holder = group_store::open_group_db(&persona, group_id, &old_key_hex)
            .await
            .unwrap();
        sqlx::query("BEGIN EXCLUSIVE")
            .execute(&mut holder)
            .await
            .unwrap();
        let held =
            apply_pending_rotations(pool, &persona, &registry, &private_key, PERSONAL_KEY_HEX)
                .await;
        assert!(
            held.is_err(),
            "the re-key must fail while group.db is held: {held:?}"
        );
        sqlx::query("ROLLBACK").execute(&mut holder).await.unwrap();
        sqlx::Connection::close(holder).await.unwrap();

        assert!(
            i635_some_recorded_key_opens(&user, &persona, group_id).await,
            "after a stop before the re-key, personal.db must still hold a key that opens group.db"
        );
        assert_eq!(i635_status(pool, &rotation_id).await, "pending");

        // The next poll finishes the rotation.
        apply_pending_rotations(pool, &persona, &registry, &private_key, PERSONAL_KEY_HEX)
            .await
            .expect("the retried rotation must finish");
        assert_eq!(
            i635_recorded_keys(&user, &persona, group_id).await,
            vec![new_key_hex.clone()]
        );
        assert_eq!(
            registry
                .key_hex_for(&persona, group_id)
                .await
                .unwrap()
                .as_str(),
            new_key_hex
        );
        let docs = group_store::list_documents(&persona, group_id, &new_key_hex)
            .await
            .unwrap();
        assert_eq!(docs.len(), 1);
        assert_eq!(i635_status(pool, &rotation_id).await, "applied");
    }

    /// One bad rotation row must not stop the Persona's other rotations.
    #[tokio::test]
    async fn i635_a_bad_rotation_row_does_not_stop_the_next_one() {
        let env = setup().await;
        let pool = &env.pool;
        let registry = GroupKeyRegistry::default();
        let (user, persona, private_key) =
            i635_member(pool, &registry, "group-635-good", 0x51).await;
        let (_other_user, other_sender, _) = make_user_with_persona(pool, "Other", 0x58).await;
        i635_join(
            pool,
            &registry,
            &persona,
            &private_key,
            &other_sender,
            "group-635-bad",
            0x59,
        )
        .await;

        // The bad row is queued first, so it is reached first.
        sqlx::query(
            "INSERT INTO pending_group_key_rotations
             (id, recipient_persona_id, group_id, encrypted_group_key, status, created_at)
             VALUES ('rot-635-bad', ?, 'group-635-bad', 'not hex', 'pending', '2026-01-01T00:00:00Z')",
        )
        .bind(&persona)
        .execute(pool)
        .await
        .unwrap();
        let new_key = [0x5fu8; kdf::MASTER_KEY_LEN];
        let good = i635_queue_rotation(pool, &user, &persona, "group-635-good", &new_key).await;

        let result =
            apply_pending_rotations(pool, &persona, &registry, &private_key, PERSONAL_KEY_HEX)
                .await;
        assert!(
            matches!(result, Err(GroupMembershipError::CorruptStoredEnvelope(_))),
            "the bad row's error is still returned: {result:?}"
        );
        assert_eq!(i635_status(pool, "rot-635-bad").await, "pending");
        assert_eq!(
            i635_status(pool, &good).await,
            "applied",
            "the good rotation after the bad one must still be applied"
        );
    }

    /// A stop after step (a) alone: personal.db holds the new key as pending,
    /// group.db is untouched. A restart loads the current key, which opens
    /// group.db, and the next poll finishes the rotation.
    #[tokio::test]
    async fn i635_a_stop_after_recording_the_pending_key_finishes_on_the_next_poll() {
        let env = setup().await;
        let pool = &env.pool;
        let registry = GroupKeyRegistry::default();
        let group_id = "group-635-phase-a";
        let (user, persona, private_key) = i635_member(pool, &registry, group_id, 0x61).await;
        let old_key_hex = crate::auth::registry::unwiped_copy(
            &registry.key_hex_for(&persona, group_id).await.unwrap(),
        );
        let new_key = [0x6fu8; kdf::MASTER_KEY_LEN];
        let new_key_hex = crate::auth::registry::key_hex_plain(&new_key);
        let rotation_id = i635_queue_rotation(pool, &user, &persona, group_id, &new_key).await;
        group_key_store::save_pending_group_key(
            &user,
            &persona,
            PERSONAL_KEY_HEX,
            group_id,
            &old_key_hex,
            &new_key_hex,
            "t",
        )
        .await
        .unwrap();

        // Restart.
        let registry = GroupKeyRegistry::default();
        rehydrate_group_keys(&user, &persona, PERSONAL_KEY_HEX, &registry, "t")
            .await
            .unwrap();
        assert_eq!(
            registry
                .key_hex_for(&persona, group_id)
                .await
                .unwrap()
                .as_str(),
            old_key_hex,
            "group.db is still under the old key, so the old key is loaded"
        );
        assert_eq!(
            i635_recorded_keys(&user, &persona, group_id).await,
            vec![old_key_hex.clone(), new_key_hex.clone()],
            "the pending key stays for the rotation to finish"
        );

        apply_pending_rotations(pool, &persona, &registry, &private_key, PERSONAL_KEY_HEX)
            .await
            .unwrap();
        assert_eq!(
            i635_recorded_keys(&user, &persona, group_id).await,
            vec![new_key_hex.clone()]
        );
        assert!(
            crate::auth::key_rotation_io::db_opens_under(
                &i635_group_db(&persona, group_id),
                &new_key_hex
            )
            .await
        );
        assert_eq!(i635_status(pool, &rotation_id).await, "applied");
    }

    /// A stop after step (b): group.db is already under the new key, which
    /// personal.db holds only as pending. A restart promotes it and loads it.
    #[tokio::test]
    async fn i635_a_stop_after_the_rekey_is_settled_at_login() {
        let env = setup().await;
        let pool = &env.pool;
        let registry = GroupKeyRegistry::default();
        let group_id = "group-635-phase-b";
        let (user, persona, private_key) = i635_member(pool, &registry, group_id, 0x71).await;
        let old_key_hex = crate::auth::registry::unwiped_copy(
            &registry.key_hex_for(&persona, group_id).await.unwrap(),
        );
        let new_key = [0x7fu8; kdf::MASTER_KEY_LEN];
        let new_key_hex = crate::auth::registry::key_hex_plain(&new_key);
        let rotation_id = i635_queue_rotation(pool, &user, &persona, group_id, &new_key).await;
        group_key_store::save_pending_group_key(
            &user,
            &persona,
            PERSONAL_KEY_HEX,
            group_id,
            &old_key_hex,
            &new_key_hex,
            "t",
        )
        .await
        .unwrap();
        group_store::rekey_group_db(&persona, group_id, &old_key_hex, &new_key_hex)
            .await
            .unwrap();

        // Restart.
        let registry = GroupKeyRegistry::default();
        rehydrate_group_keys(&user, &persona, PERSONAL_KEY_HEX, &registry, "t")
            .await
            .unwrap();
        assert_eq!(
            registry
                .key_hex_for(&persona, group_id)
                .await
                .unwrap()
                .as_str(),
            new_key_hex
        );
        assert_eq!(
            i635_recorded_keys(&user, &persona, group_id).await,
            vec![new_key_hex.clone()],
            "the pending key is promoted and cleared"
        );

        // The rotation row is still pending; the next poll just marks it.
        apply_pending_rotations(pool, &persona, &registry, &private_key, PERSONAL_KEY_HEX)
            .await
            .unwrap();
        assert_eq!(i635_status(pool, &rotation_id).await, "applied");
        let docs = group_store::list_documents(&persona, group_id, &new_key_hex)
            .await
            .unwrap();
        assert_eq!(docs.len(), 1);
    }

    /// A stop after step (b) while the app keeps running (the registry still
    /// holds the old key): the next poll sees group.db is already under the
    /// new key and finishes without re-keying again.
    #[tokio::test]
    async fn i635_a_stop_after_the_rekey_finishes_on_the_next_poll_without_a_restart() {
        let env = setup().await;
        let pool = &env.pool;
        let registry = GroupKeyRegistry::default();
        let group_id = "group-635-phase-b2";
        let (user, persona, private_key) = i635_member(pool, &registry, group_id, 0x81).await;
        let old_key_hex = crate::auth::registry::unwiped_copy(
            &registry.key_hex_for(&persona, group_id).await.unwrap(),
        );
        let new_key = [0x8fu8; kdf::MASTER_KEY_LEN];
        let new_key_hex = crate::auth::registry::key_hex_plain(&new_key);
        let rotation_id = i635_queue_rotation(pool, &user, &persona, group_id, &new_key).await;
        group_key_store::save_pending_group_key(
            &user,
            &persona,
            PERSONAL_KEY_HEX,
            group_id,
            &old_key_hex,
            &new_key_hex,
            "t",
        )
        .await
        .unwrap();
        group_store::rekey_group_db(&persona, group_id, &old_key_hex, &new_key_hex)
            .await
            .unwrap();

        apply_pending_rotations(pool, &persona, &registry, &private_key, PERSONAL_KEY_HEX)
            .await
            .unwrap();
        assert_eq!(i635_status(pool, &rotation_id).await, "applied");
        assert_eq!(
            i635_recorded_keys(&user, &persona, group_id).await,
            vec![new_key_hex.clone()]
        );
        assert_eq!(
            registry
                .key_hex_for(&persona, group_id)
                .await
                .unwrap()
                .as_str(),
            new_key_hex
        );
    }

    /// A pending key left by an earlier rotation that did re-key group.db is
    /// settled before the next rotation records its own, so it is never
    /// overwritten while group.db is under it.
    #[tokio::test]
    async fn i635_an_earlier_unfinished_rotation_is_settled_before_the_next_one() {
        let env = setup().await;
        let pool = &env.pool;
        let registry = GroupKeyRegistry::default();
        let group_id = "group-635-two";
        let (user, persona, private_key) = i635_member(pool, &registry, group_id, 0x91).await;
        let first_key_hex = registry.key_hex_for(&persona, group_id).await.unwrap();
        let second_key_hex = crate::auth::registry::key_hex_plain(&[0x92u8; kdf::MASTER_KEY_LEN]);
        let third_key = [0x93u8; kdf::MASTER_KEY_LEN];
        let third_key_hex = crate::auth::registry::key_hex_plain(&third_key);

        // An earlier rotation to the second key re-keyed group.db and then
        // stopped before recording it; its row is gone (say the member was
        // later removed and re-added), and the registry still holds the first.
        group_key_store::save_pending_group_key(
            &user,
            &persona,
            PERSONAL_KEY_HEX,
            group_id,
            &first_key_hex,
            &second_key_hex,
            "t",
        )
        .await
        .unwrap();
        group_store::rekey_group_db(&persona, group_id, &first_key_hex, &second_key_hex)
            .await
            .unwrap();
        let rotation_id = i635_queue_rotation(pool, &user, &persona, group_id, &third_key).await;

        apply_pending_rotations(pool, &persona, &registry, &private_key, PERSONAL_KEY_HEX)
            .await
            .expect("the earlier rotation is settled, then this one runs");
        assert_eq!(i635_status(pool, &rotation_id).await, "applied");
        assert_eq!(
            i635_recorded_keys(&user, &persona, group_id).await,
            vec![third_key_hex.clone()]
        );
        let docs = group_store::list_documents(&persona, group_id, &third_key_hex)
            .await
            .unwrap();
        assert_eq!(docs.len(), 1);
    }

    /// Run `sql` in the member's personal.db.
    async fn i635_personal_sql(user: &str, persona: &str, sql: &str) {
        let mut conn =
            crate::persistence::personal_store::open_personal_db(user, persona, PERSONAL_KEY_HEX)
                .await
                .unwrap();
        sqlx::query(sql).execute(&mut conn).await.unwrap();
    }

    /// A rotation that fails but can be retried holds back the later ones of
    /// its group: applied after them, it would put group.db back under an
    /// older key, one a member removed since still holds.
    #[tokio::test]
    async fn i635_a_failed_rotation_is_never_applied_after_a_newer_one() {
        let env = setup().await;
        let pool = &env.pool;
        let registry = GroupKeyRegistry::default();
        let group_id = "group-635-order";
        let (user, persona, private_key) = i635_member(pool, &registry, group_id, 0x91).await;
        let first_key = [0x92u8; kdf::MASTER_KEY_LEN];
        let newest_key = [0x93u8; kdf::MASTER_KEY_LEN];
        let first = i635_queue_rotation(pool, &user, &persona, group_id, &first_key).await;
        let newest = i635_queue_rotation(pool, &user, &persona, group_id, &newest_key).await;
        // The first rotation can't record its pending key, once.
        i635_personal_sql(
            &user,
            &persona,
            &format!(
                "CREATE TRIGGER i635_block BEFORE UPDATE OF pending_group_key_hex ON group_keys
                 WHEN NEW.pending_group_key_hex = '{}'
                 BEGIN SELECT RAISE(ABORT, 'blocked'); END",
                crate::auth::registry::key_hex_plain(&first_key)
            ),
        )
        .await;
        apply_pending_rotations(pool, &persona, &registry, &private_key, PERSONAL_KEY_HEX)
            .await
            .expect_err("the first rotation fails");
        assert_eq!(i635_status(pool, &first).await, "pending");
        assert_eq!(
            i635_status(pool, &newest).await,
            "pending",
            "the newer rotation waits for the older one"
        );

        i635_personal_sql(&user, &persona, "DROP TRIGGER i635_block").await;
        apply_pending_rotations(pool, &persona, &registry, &private_key, PERSONAL_KEY_HEX)
            .await
            .unwrap();
        let newest_hex = crate::auth::registry::key_hex_plain(&newest_key);
        assert_eq!(
            registry
                .key_hex_for(&persona, group_id)
                .await
                .unwrap()
                .as_str(),
            newest_hex
        );
        assert!(
            crate::auth::key_rotation_io::db_opens_under(
                &i635_group_db(&persona, group_id),
                &newest_hex
            )
            .await
        );
        assert_eq!(i635_status(pool, &newest).await, "applied");
    }

    /// group.db is under the pending key and recording that fails: the next
    /// rotation must not write its own pending key over the only record of it.
    #[tokio::test]
    async fn i635_an_unrecorded_recovered_key_is_not_overwritten() {
        let env = setup().await;
        let pool = &env.pool;
        let registry = GroupKeyRegistry::default();
        let group_id = "group-635-unrecorded";
        let (user, persona, private_key) = i635_member(pool, &registry, group_id, 0xa1).await;
        let old_key_hex = crate::auth::registry::unwiped_copy(
            &registry.key_hex_for(&persona, group_id).await.unwrap(),
        );
        let pending_hex = crate::auth::registry::key_hex_plain(&[0xa2u8; kdf::MASTER_KEY_LEN]);
        group_key_store::save_pending_group_key(
            &user,
            &persona,
            PERSONAL_KEY_HEX,
            group_id,
            &old_key_hex,
            &pending_hex,
            "t",
        )
        .await
        .unwrap();
        group_store::rekey_group_db(&persona, group_id, &old_key_hex, &pending_hex)
            .await
            .unwrap();
        i635_personal_sql(
            &user,
            &persona,
            "CREATE TRIGGER i635_block BEFORE UPDATE OF group_key_hex ON group_keys
             BEGIN SELECT RAISE(ABORT, 'blocked'); END",
        )
        .await;
        let next_key = [0xa3u8; kdf::MASTER_KEY_LEN];
        let rotation = i635_queue_rotation(pool, &user, &persona, group_id, &next_key).await;

        apply_pending_rotations(pool, &persona, &registry, &private_key, PERSONAL_KEY_HEX)
            .await
            .expect_err("the recovered key can't be recorded");

        assert_eq!(
            i635_recorded_keys(&user, &persona, group_id).await,
            vec![old_key_hex, pending_hex.clone()],
            "the key group.db is under stays on record"
        );
        assert!(
            crate::auth::key_rotation_io::db_opens_under(
                &i635_group_db(&persona, group_id),
                &pending_hex
            )
            .await
        );
        assert_eq!(i635_status(pool, &rotation).await, "pending");
    }

    // ---- items.id=660 U5: signed rotation envelopes (audit R42-1) ----------

    /// A stored rotation row built field by field, so a test can damage exactly
    /// one thing. `row_group` is the group the ROW names, `header.group_id`
    /// the group the envelope was made for.
    #[allow(clippy::too_many_arguments)]
    async fn u5_row(
        pool: &sqlx::SqlitePool,
        user: &str,
        persona: &str,
        row_group: &str,
        new_key: &[u8; kdf::MASTER_KEY_LEN],
        signer_member: &str,
        signer_key: &ed25519_dalek::SigningKey,
        generation: u64,
        reason: envelope_signing::Reason,
        tweak: impl Fn(&mut envelope_signing::Header),
    ) -> String {
        let payload = encode_rotation(&RotationPayload {
            group_key: *new_key,
            sender_label: "Sender".to_owned(),
        })
        .unwrap();
        let public = sharing_keypair::get_public_key(pool, user)
            .await
            .unwrap()
            .unwrap();
        let mut header = envelope_signing::Header {
            kind: envelope_signing::Kind::Rotation,
            reason,
            group_id: row_group.to_owned(),
            sender_member_id: signer_member.to_owned(),
            sender_epoch: 1,
            generation,
            recipient_tag: envelope_signing::recipient_tag(row_group, persona),
            roster_hash: [0u8; 32],
            departing_member_id: (reason == envelope_signing::Reason::Left)
                .then(|| signer_member.to_owned()),
        };
        tweak(&mut header);
        let envelope = envelope_signing::seal(&header, &public, &payload, signer_key).unwrap();
        let id = uuid::Uuid::new_v4().to_string();
        sqlx::query(
            "INSERT INTO pending_group_key_rotations
             (id, recipient_persona_id, group_id, encrypted_group_key, status, created_at)
             VALUES (?, ?, ?, ?, 'pending', ?)",
        )
        .bind(&id)
        .bind(persona)
        .bind(row_group)
        .bind(hex_encode(&envelope))
        .bind(crate::providers::utils::now())
        .execute(pool)
        .await
        .unwrap();
        id
    }

    async fn u5_current_key(registry: &GroupKeyRegistry, persona: &str, group: &str) -> String {
        registry
            .key_hex_for(persona, group)
            .await
            .unwrap()
            .to_string()
    }

    /// R42-1a, inverted. A rotation made by someone who is not a member of the
    /// group is NOT applied: it stays pending, the key does not change.
    #[tokio::test]
    async fn r42_1a_a_rotation_planted_by_a_non_member_is_held_not_applied() {
        let env = setup().await;
        let pool = &env.pool;
        let registry = GroupKeyRegistry::default();
        let group_id = "group-r42-1a";
        let (user, persona, private_key) = i635_member(pool, &registry, group_id, 0x51).await;
        let before = u5_current_key(&registry, &persona, group_id).await;

        let outsider = group_signing::signing_key(&[7u8; 32], group_id, "x", "y", 1).unwrap();
        let planted = u5_row(
            pool,
            &user,
            &persona,
            group_id,
            &[0x5fu8; kdf::MASTER_KEY_LEN],
            &"f".repeat(32),
            &outsider,
            9,
            envelope_signing::Reason::Removed,
            |_| {},
        )
        .await;

        let result =
            apply_pending_rotations(pool, &persona, &registry, &private_key, PERSONAL_KEY_HEX)
                .await;
        assert!(
            matches!(result, Err(GroupMembershipError::UnknownSigner(_))),
            "a held row is reported, not silent: {result:?}"
        );
        assert_eq!(i635_status(pool, &planted).await, "pending");
        assert_eq!(u5_current_key(&registry, &persona, group_id).await, before);
        assert!(
            crate::auth::key_rotation_io::db_opens_under(
                &i635_group_db(&persona, group_id),
                &before
            )
            .await,
            "group.db is untouched"
        );
    }

    /// A planted row holds nothing back: a real rotation queued after it, in
    /// the same group, is still applied. (Unknown signer is HOLD, other files
    /// unaffected.)
    #[tokio::test]
    async fn a_held_row_does_not_stop_the_groups_real_rotation() {
        let env = setup().await;
        let pool = &env.pool;
        let registry = GroupKeyRegistry::default();
        let group_id = "group-u5-held";
        let (user, persona, private_key) = i635_member(pool, &registry, group_id, 0x51).await;
        let outsider = group_signing::signing_key(&[7u8; 32], group_id, "x", "y", 1).unwrap();
        let planted = u5_row(
            pool,
            &user,
            &persona,
            group_id,
            &[0x5fu8; kdf::MASTER_KEY_LEN],
            &"f".repeat(32),
            &outsider,
            9,
            envelope_signing::Reason::Removed,
            |_| {},
        )
        .await;
        let real = i635_queue_rotation(
            pool,
            &user,
            &persona,
            group_id,
            &[0x60u8; kdf::MASTER_KEY_LEN],
        )
        .await;

        let _ = apply_pending_rotations(pool, &persona, &registry, &private_key, PERSONAL_KEY_HEX)
            .await;
        assert_eq!(i635_status(pool, &planted).await, "pending");
        assert_eq!(i635_status(pool, &real).await, "applied");
        assert_eq!(
            u5_current_key(&registry, &persona, group_id).await,
            *crate::auth::registry::key_hex(&[0x60u8; kdf::MASTER_KEY_LEN])
        );
    }

    /// R42-1b, inverted. An applied rotation set back to 'pending' is NOT
    /// applied again: its generation is below the one the group holds.
    #[tokio::test]
    async fn r42_1b_an_applied_rotation_set_back_to_pending_is_refused_as_a_rollback() {
        let env = setup().await;
        let pool = &env.pool;
        let registry = GroupKeyRegistry::default();
        let group_id = "group-r42-1b";
        let (user, persona, private_key) = i635_member(pool, &registry, group_id, 0x61).await;

        let first = i635_queue_rotation(
            pool,
            &user,
            &persona,
            group_id,
            &[0x62u8; kdf::MASTER_KEY_LEN],
        )
        .await;
        apply_pending_rotations(pool, &persona, &registry, &private_key, PERSONAL_KEY_HEX)
            .await
            .unwrap();
        let after_removal = [0x63u8; kdf::MASTER_KEY_LEN];
        i635_queue_rotation(pool, &user, &persona, group_id, &after_removal).await;
        apply_pending_rotations(pool, &persona, &registry, &private_key, PERSONAL_KEY_HEX)
            .await
            .unwrap();
        let current = u5_current_key(&registry, &persona, group_id).await;
        assert_eq!(current, *crate::auth::registry::key_hex(&after_removal));

        sqlx::query("UPDATE pending_group_key_rotations SET status = 'pending' WHERE id = ?")
            .bind(&first)
            .execute(pool)
            .await
            .unwrap();
        let result =
            apply_pending_rotations(pool, &persona, &registry, &private_key, PERSONAL_KEY_HEX)
                .await;
        assert!(
            matches!(result, Err(GroupMembershipError::Rollback(_, 2, 3))),
            "{result:?}"
        );
        assert_eq!(i635_status(pool, &first).await, "pending");
        assert_eq!(u5_current_key(&registry, &persona, group_id).await, current);
        assert!(
            crate::auth::key_rotation_io::db_opens_under(
                &i635_group_db(&persona, group_id),
                &current
            )
            .await,
            "group.db is still under the newest key"
        );
    }

    /// The same generation with a DIFFERENT key is refused too: two rotations
    /// at one generation are not told apart by number, so the held key wins.
    #[tokio::test]
    async fn a_second_key_at_the_same_generation_is_refused() {
        let env = setup().await;
        let pool = &env.pool;
        let registry = GroupKeyRegistry::default();
        let group_id = "group-u5-same-gen";
        let (user, persona, private_key) = i635_member(pool, &registry, group_id, 0x61).await;
        let (member, key) = group_invitations::test_admin(group_id);
        let first = u5_row(
            pool,
            &user,
            &persona,
            group_id,
            &[0x62u8; kdf::MASTER_KEY_LEN],
            &member,
            &key,
            5,
            envelope_signing::Reason::Removed,
            |_| {},
        )
        .await;
        apply_pending_rotations(pool, &persona, &registry, &private_key, PERSONAL_KEY_HEX)
            .await
            .unwrap();
        let held = u5_current_key(&registry, &persona, group_id).await;
        let rival = u5_row(
            pool,
            &user,
            &persona,
            group_id,
            &[0x63u8; kdf::MASTER_KEY_LEN],
            &member,
            &key,
            5,
            envelope_signing::Reason::Removed,
            |_| {},
        )
        .await;
        let result =
            apply_pending_rotations(pool, &persona, &registry, &private_key, PERSONAL_KEY_HEX)
                .await;
        assert!(
            matches!(result, Err(GroupMembershipError::Rollback(_, 5, 5))),
            "{result:?}"
        );
        assert_eq!(i635_status(pool, &first).await, "applied");
        assert_eq!(i635_status(pool, &rival).await, "pending");
        assert_eq!(u5_current_key(&registry, &persona, group_id).await, held);
    }

    /// R42-1c, inverted. An envelope made for one group, moved onto a row of
    /// another group the recipient is also in, is refused.
    #[tokio::test]
    async fn r42_1c_an_envelope_for_one_group_is_refused_on_another_groups_row() {
        let env = setup().await;
        let pool = &env.pool;
        let registry = GroupKeyRegistry::default();
        let (user, persona, private_key) =
            i635_member(pool, &registry, "group-r42-1c-a", 0x71).await;
        let (_other_user, other_sender, _) = make_user_with_persona(pool, "Other", 0x78).await;
        i635_join(
            pool,
            &registry,
            &persona,
            &private_key,
            &other_sender,
            "group-r42-1c-b",
            0x79,
        )
        .await;
        let before_b = u5_current_key(&registry, &persona, "group-r42-1c-b").await;

        // Group A's own admin signs a perfectly good rotation for A...
        let (a_member, a_key) = group_invitations::test_admin("group-r42-1c-a");
        let moved = u5_row(
            pool,
            &user,
            &persona,
            "group-r42-1c-b",
            &[0x7fu8; kdf::MASTER_KEY_LEN],
            &a_member,
            &a_key,
            9,
            envelope_signing::Reason::Removed,
            // ...and the envelope still names group A, but sits on B's row.
            |h| {
                h.group_id = "group-r42-1c-a".into();
                h.recipient_tag = envelope_signing::recipient_tag("group-r42-1c-a", &persona);
            },
        )
        .await;
        let result =
            apply_pending_rotations(pool, &persona, &registry, &private_key, PERSONAL_KEY_HEX)
                .await;
        assert!(
            matches!(result, Err(GroupMembershipError::EnvelopeRejected(_, _))),
            "{result:?}"
        );
        assert_eq!(i635_status(pool, &moved).await, "pending");
        assert_eq!(
            u5_current_key(&registry, &persona, "group-r42-1c-b").await,
            before_b
        );
    }

    /// A rotation with any one thing wrong is refused and nothing changes.
    #[tokio::test]
    async fn a_rotation_with_one_thing_wrong_is_refused_and_applies_nothing() {
        let env = setup().await;
        let pool = &env.pool;
        let registry = GroupKeyRegistry::default();
        let group_id = "group-u5-hostile";
        let (user, persona, private_key) = i635_member(pool, &registry, group_id, 0x51).await;
        let before = u5_current_key(&registry, &persona, group_id).await;
        let (admin, admin_key) = group_invitations::test_admin(group_id);
        let other_key = group_signing::signing_key(&[3u8; 32], group_id, "q", "r", 1).unwrap();

        type Tweak = Box<dyn Fn(&mut envelope_signing::Header)>;
        let cases: Vec<(&str, &ed25519_dalek::SigningKey, Tweak)> = vec![
            ("signed with another key", &other_key, Box::new(|_| {})),
            (
                "made for another recipient",
                &admin_key,
                Box::new(|h| h.recipient_tag = [1u8; 16]),
            ),
            (
                "an invitation, not a rotation",
                &admin_key,
                Box::new(|h| {
                    h.kind = envelope_signing::Kind::Invitation;
                    h.reason = envelope_signing::Reason::None;
                }),
            ),
            (
                // Signed by the real admin over the damaged header, with the
                // recipient tag the row's group expects: only the group id
                // check refuses it.
                "an envelope that names another group",
                &admin_key,
                Box::new(|h| h.group_id = "group-elsewhere".into()),
            ),
            (
                "a signer epoch the roster does not pin",
                &admin_key,
                Box::new(|h| h.sender_epoch = 4),
            ),
        ];
        for (what, key, tweak) in cases {
            let row = u5_row(
                pool,
                &user,
                &persona,
                group_id,
                &[0x5fu8; kdf::MASTER_KEY_LEN],
                &admin,
                key,
                9,
                envelope_signing::Reason::Removed,
                |h| tweak(h),
            )
            .await;
            let result =
                apply_pending_rotations(pool, &persona, &registry, &private_key, PERSONAL_KEY_HEX)
                    .await;
            assert!(
                matches!(
                    result,
                    Err(GroupMembershipError::EnvelopeRejected(_, _))
                        | Err(GroupMembershipError::UnknownSigner(_))
                        | Err(GroupMembershipError::Envelope(_))
                ),
                "{what}: {result:?}"
            );
            assert_eq!(i635_status(pool, &row).await, "pending", "{what}");
            assert_eq!(
                u5_current_key(&registry, &persona, group_id).await,
                before,
                "{what}"
            );
            sqlx::query("DELETE FROM pending_group_key_rotations WHERE id = ?")
                .bind(&row)
                .execute(pool)
                .await
                .unwrap();
        }
    }

    /// decisions.id=921: a removal signed by a member who is not the admin is
    /// refused, but the same member may sign a rotation for their own leaving.
    #[tokio::test]
    async fn a_removal_must_come_from_the_admin_but_a_leaving_may_come_from_any_member() {
        let env = setup().await;
        let pool = &env.pool;
        let registry = GroupKeyRegistry::default();
        let group_id = "group-u5-admin-only";
        let (user, persona, private_key) = i635_member(pool, &registry, group_id, 0x51).await;

        // The receiving Persona itself is a pinned, non-admin member.
        let mut conn = group_store::open_group_db(
            &persona,
            group_id,
            &u5_current_key(&registry, &persona, group_id).await,
        )
        .await
        .unwrap();
        let (own_member, _) = group_member_store::self_member(&mut conn)
            .await
            .unwrap()
            .unwrap();
        let own_key =
            group_signing::signing_key(&[0x42u8; 32], group_id, &persona, &user, 1).unwrap();
        sqlx::query("UPDATE group_members SET signing_public_key = ? WHERE member_id = ?")
            .bind(own_key.verifying_key().to_bytes().to_vec())
            .bind(&own_member)
            .execute(&mut conn)
            .await
            .unwrap();
        drop(conn);

        let removal = u5_row(
            pool,
            &user,
            &persona,
            group_id,
            &[0x5fu8; kdf::MASTER_KEY_LEN],
            &own_member,
            &own_key,
            9,
            envelope_signing::Reason::Removed,
            |_| {},
        )
        .await;
        let result =
            apply_pending_rotations(pool, &persona, &registry, &private_key, PERSONAL_KEY_HEX)
                .await;
        assert!(
            matches!(result, Err(GroupMembershipError::EnvelopeRejected(_, _))),
            "{result:?}"
        );
        assert_eq!(i635_status(pool, &removal).await, "pending");
        sqlx::query("DELETE FROM pending_group_key_rotations WHERE id = ?")
            .bind(&removal)
            .execute(pool)
            .await
            .unwrap();

        let leaving = u5_row(
            pool,
            &user,
            &persona,
            group_id,
            &[0x5eu8; kdf::MASTER_KEY_LEN],
            &own_member,
            &own_key,
            2,
            envelope_signing::Reason::Left,
            |_| {},
        )
        .await;
        apply_pending_rotations(pool, &persona, &registry, &private_key, PERSONAL_KEY_HEX)
            .await
            .unwrap();
        assert_eq!(i635_status(pool, &leaving).await, "applied");
    }

    /// The generation moves with the key, in the same step: after a rotation
    /// the personal.db row holds the envelope's generation.
    #[tokio::test]
    async fn applying_a_rotation_moves_the_generation_with_the_key() {
        let env = setup().await;
        let pool = &env.pool;
        let registry = GroupKeyRegistry::default();
        let group_id = "group-u5-gen";
        let (user, persona, private_key) = i635_member(pool, &registry, group_id, 0x51).await;
        let at = |user: String, persona: String| async move {
            group_key_store::get_group_key(&user, &persona, PERSONAL_KEY_HEX, group_id)
                .await
                .unwrap()
                .unwrap()
        };
        let row = at(user.clone(), persona.clone()).await;
        assert_eq!(row.key_generation, 1, "joining set generation 1");
        i635_queue_rotation(
            pool,
            &user,
            &persona,
            group_id,
            &[0x60u8; kdf::MASTER_KEY_LEN],
        )
        .await;
        apply_pending_rotations(pool, &persona, &registry, &private_key, PERSONAL_KEY_HEX)
            .await
            .unwrap();
        let row = at(user, persona).await;
        assert_eq!(row.key_generation, 2);
        assert_eq!(row.pending_key_generation, None);
    }

    /// Pin an extra active member in `persona`'s group.db for a test, with a key
    /// derived from `seed`. Returns its member id and key.
    async fn step5_pin_member(
        persona: &str,
        group_id: &str,
        key_hex: &str,
        seed: u8,
    ) -> (String, ed25519_dalek::SigningKey) {
        let id = group_signing::new_member_id().unwrap();
        let key = group_signing::signing_key(&[seed; 32], group_id, "x", "y", 1).unwrap();
        let mut conn = group_store::open_group_db(persona, group_id, key_hex)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO group_members
             (member_id, key_epoch, signing_public_key, status, added_by_member_id,
              is_admin, first_seen_at)
             VALUES (?, 1, ?, 'active', 'x', 0, 't')",
        )
        .bind(&id)
        .bind(key.verifying_key().to_bytes().to_vec())
        .execute(&mut conn)
        .await
        .unwrap();
        (id, key)
    }

    async fn step5_status(
        persona: &str,
        group_id: &str,
        key_hex: &str,
        member: &str,
    ) -> (String, Option<String>) {
        let mut conn = group_store::open_group_db(persona, group_id, key_hex)
            .await
            .unwrap();
        sqlx::query_as("SELECT status, removed_at FROM group_members WHERE member_id = ?")
            .bind(member)
            .fetch_one(&mut conn)
            .await
            .unwrap()
    }

    /// items.id=659 step 5: applying a rotation that names a departing member
    /// marks that member removed and sets removed_at.
    #[tokio::test]
    async fn applying_a_removal_marks_the_named_member_removed_with_a_time() {
        let env = setup().await;
        let pool = &env.pool;
        let registry = GroupKeyRegistry::default();
        let group_id = "group-step5-removal";
        let (user, persona, private_key) = i635_member(pool, &registry, group_id, 0x51).await;
        let old = u5_current_key(&registry, &persona, group_id).await;
        let (carol, _) = step5_pin_member(&persona, group_id, &old, 0x31).await;
        let (dave, _) = step5_pin_member(&persona, group_id, &old, 0x32).await;
        let (admin, admin_key) = group_invitations::test_admin(group_id);
        let named = carol.clone();
        u5_row(
            pool,
            &user,
            &persona,
            group_id,
            &[0x70u8; kdf::MASTER_KEY_LEN],
            &admin,
            &admin_key,
            2,
            envelope_signing::Reason::Removed,
            move |h| h.departing_member_id = Some(named.clone()),
        )
        .await;
        apply_pending_rotations(pool, &persona, &registry, &private_key, PERSONAL_KEY_HEX)
            .await
            .unwrap();
        let new = u5_current_key(&registry, &persona, group_id).await;
        assert_ne!(new, old);
        let (status, at) = step5_status(&persona, group_id, &new, &carol).await;
        assert_eq!(status, "removed");
        assert!(at.is_some(), "removed_at is set");
        assert_eq!(
            step5_status(&persona, group_id, &new, &dave).await.0,
            "active"
        );
        assert_eq!(
            step5_status(&persona, group_id, &new, &admin).await.0,
            "active"
        );
    }

    #[tokio::test]
    async fn a_leaver_is_marked_removed_by_the_rotation_they_signed() {
        let env = setup().await;
        let pool = &env.pool;
        let registry = GroupKeyRegistry::default();
        let group_id = "group-step5-left";
        let (user, persona, private_key) = i635_member(pool, &registry, group_id, 0x51).await;
        let old = u5_current_key(&registry, &persona, group_id).await;
        let (erin, erin_key) = step5_pin_member(&persona, group_id, &old, 0x33).await;
        u5_row(
            pool,
            &user,
            &persona,
            group_id,
            &[0x71u8; kdf::MASTER_KEY_LEN],
            &erin,
            &erin_key,
            2,
            envelope_signing::Reason::Left,
            |_| {},
        )
        .await;
        apply_pending_rotations(pool, &persona, &registry, &private_key, PERSONAL_KEY_HEX)
            .await
            .unwrap();
        let new = u5_current_key(&registry, &persona, group_id).await;
        let (status, at) = step5_status(&persona, group_id, &new, &erin).await;
        assert_eq!(status, "removed");
        assert!(at.is_some());
    }

    /// A removal that names nobody, or somebody this install does not know, or
    /// the admin, marks nothing and does not stop the key from changing.
    #[tokio::test]
    async fn a_removal_that_names_nobody_known_marks_nothing() {
        let env = setup().await;
        let pool = &env.pool;
        let registry = GroupKeyRegistry::default();
        let group_id = "group-step5-nobody";
        let (user, persona, private_key) = i635_member(pool, &registry, group_id, 0x51).await;
        let old = u5_current_key(&registry, &persona, group_id).await;
        let (carol, _) = step5_pin_member(&persona, group_id, &old, 0x31).await;
        let (admin, admin_key) = group_invitations::test_admin(group_id);
        u5_row(
            pool,
            &user,
            &persona,
            group_id,
            &[0x72u8; kdf::MASTER_KEY_LEN],
            &admin,
            &admin_key,
            2,
            envelope_signing::Reason::Removed,
            |h| h.departing_member_id = Some("f".repeat(32)),
        )
        .await;
        apply_pending_rotations(pool, &persona, &registry, &private_key, PERSONAL_KEY_HEX)
            .await
            .unwrap();
        let new = u5_current_key(&registry, &persona, group_id).await;
        assert_ne!(new, old);
        assert_eq!(
            step5_status(&persona, group_id, &new, &carol).await.0,
            "active"
        );
    }

    /// The admin's install re-signs the roster when a rotation names a departing
    /// member, and the new roster verifies against the admin's pinned key.
    #[tokio::test]
    async fn the_admin_re_signs_the_roster_when_a_rotation_names_a_departure() {
        let _env = setup().await;
        let group_id = "group-step5-admin";
        let user = "admin-user";
        let persona = "admin-persona";
        let dek = crate::auth::subkeys::decode_dek_hex(PERSONAL_KEY_HEX).unwrap();
        let key_hex = crate::auth::registry::key_hex(&[0x77u8; 32]);
        let admin_key = group_signing::signing_key(&dek, group_id, persona, user, 1).unwrap();
        let admin_member = group_signing::new_member_id().unwrap();
        let mut conn = group_store::open_group_db(persona, group_id, &key_hex)
            .await
            .unwrap();
        group_member_store::seed_creator(
            &mut conn,
            group_id,
            persona,
            &admin_member,
            1,
            &admin_key,
            "t",
        )
        .await
        .unwrap();
        drop(conn);
        let (carol, _) = step5_pin_member(persona, group_id, &key_hex, 0x31).await;
        let registry = GroupKeyRegistry::default();
        let ctx = RotationCtx {
            persona_id: persona,
            owner_user_id: user,
            personal_key_hex: PERSONAL_KEY_HEX,
            registry: &registry,
        };
        record_departure(&ctx, group_id, &key_hex, &carol)
            .await
            .unwrap();
        let mut conn = group_store::open_group_db(persona, group_id, &key_hex)
            .await
            .unwrap();
        let state = group_member_store::roster_state(&mut conn)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(state.generation, 2, "the roster moved one generation");
        let roster = group_member_store::current_roster(&mut conn, group_id)
            .await
            .unwrap()
            .unwrap();
        group_signing::verify_roster(
            &roster,
            &state.signature,
            &admin_key.verifying_key().to_bytes(),
        )
        .expect("the new roster verifies against the admin key");
        assert!(roster
            .entries
            .iter()
            .any(|e| e.member_id == carol && e.status == group_signing::RosterStatus::Removed));
    }

    /// A member who has been removed no longer counts as a signer: a rotation
    /// signed by their old key is held like any unknown sender's.
    #[tokio::test]
    async fn a_rotation_signed_by_a_removed_member_is_held() {
        let env = setup().await;
        let pool = &env.pool;
        let registry = GroupKeyRegistry::default();
        let group_id = "group-u5-removed-signer";
        let (user, persona, private_key) = i635_member(pool, &registry, group_id, 0x51).await;
        let mut conn = group_store::open_group_db(
            &persona,
            group_id,
            &u5_current_key(&registry, &persona, group_id).await,
        )
        .await
        .unwrap();
        let (own_member, _) = group_member_store::self_member(&mut conn)
            .await
            .unwrap()
            .unwrap();
        let own_key =
            group_signing::signing_key(&[0x42u8; 32], group_id, &persona, &user, 1).unwrap();
        sqlx::query(
            "UPDATE group_members SET signing_public_key = ?, status = 'removed' WHERE member_id = ?",
        )
        .bind(own_key.verifying_key().to_bytes().to_vec())
        .bind(&own_member)
        .execute(&mut conn)
        .await
        .unwrap();
        drop(conn);
        let row = u5_row(
            pool,
            &user,
            &persona,
            group_id,
            &[0x5fu8; kdf::MASTER_KEY_LEN],
            &own_member,
            &own_key,
            9,
            envelope_signing::Reason::Left,
            |_| {},
        )
        .await;
        let result =
            apply_pending_rotations(pool, &persona, &registry, &private_key, PERSONAL_KEY_HEX)
                .await;
        assert!(
            matches!(result, Err(GroupMembershipError::UnknownSigner(_))),
            "{result:?}"
        );
        assert_eq!(i635_status(pool, &row).await, "pending");
    }

    // --- items.id=1070 H1: rotations and a replaced key ---------------------

    /// The member's group.db learns that the test admin replaced its key.
    async fn i1070_admin_replaces_its_key(persona: &str, group_id: &str, key_hex: &str) {
        let (member_id, old_key) = group_invitations::test_admin(group_id);
        let stmt = group_signing::SuccessorStatement {
            group_id: group_id.to_owned(),
            member_id,
            old_epoch: 1,
            new_epoch: 2,
            new_public_key: group_signing::signing_key(&[0x98u8; 32], group_id, "a", "b", 2)
                .unwrap()
                .verifying_key()
                .to_bytes(),
        };
        let signature = group_signing::sign_successor(&stmt, &old_key).unwrap();
        let mut conn = group_store::open_group_db(persona, group_id, key_hex)
            .await
            .unwrap();
        group_member_store::apply_successor(&mut conn, group_id, &stmt, &signature, "t")
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_rotation_signed_with_a_replaced_key_is_refused() {
        let env = setup().await;
        let pool = &env.pool;
        let registry = GroupKeyRegistry::default();
        let group_id = "group-1070-rot";
        let (user, persona, private_key) = i635_member(pool, &registry, group_id, 0x51).await;
        let before = u5_current_key(&registry, &persona, group_id).await;
        i1070_admin_replaces_its_key(&persona, group_id, &before).await;
        let id = i635_queue_rotation(
            pool,
            &user,
            &persona,
            group_id,
            &[0x5fu8; kdf::MASTER_KEY_LEN],
        )
        .await;
        let result =
            apply_pending_rotations(pool, &persona, &registry, &private_key, PERSONAL_KEY_HEX)
                .await;
        assert!(
            matches!(result, Err(GroupMembershipError::EnvelopeRejected(_, _))),
            "{result:?}"
        );
        assert_eq!(i635_status(pool, &id).await, "pending");
        assert_eq!(u5_current_key(&registry, &persona, group_id).await, before);
    }

    /// The order a poll tick gives (the scan below): the rotation is applied
    /// while the sender's old key is still its current one, and learning of the
    /// change afterwards undoes nothing.
    #[tokio::test]
    async fn a_rotation_applied_before_the_successor_is_learned_stays_applied() {
        let env = setup().await;
        let pool = &env.pool;
        let registry = GroupKeyRegistry::default();
        let group_id = "group-1070-order";
        let (user, persona, private_key) = i635_member(pool, &registry, group_id, 0x51).await;
        let id = i635_queue_rotation(
            pool,
            &user,
            &persona,
            group_id,
            &[0x5fu8; kdf::MASTER_KEY_LEN],
        )
        .await;
        apply_pending_rotations(pool, &persona, &registry, &private_key, PERSONAL_KEY_HEX)
            .await
            .unwrap();
        let new = u5_current_key(&registry, &persona, group_id).await;
        i1070_admin_replaces_its_key(&persona, group_id, &new).await;
        apply_pending_rotations(pool, &persona, &registry, &private_key, PERSONAL_KEY_HEX)
            .await
            .unwrap();
        assert_eq!(i635_status(pool, &id).await, "applied");
        assert_eq!(u5_current_key(&registry, &persona, group_id).await, new);
    }

    // --- items.id=1071 M5: the next generation only --------------------------

    /// A "left" rotation signed by a pinned non-admin member, at `generation`.
    async fn i1071_leaves(
        pool: &sqlx::SqlitePool,
        user: &str,
        persona: &str,
        group_id: &str,
        signer: &(String, ed25519_dalek::SigningKey),
        generation: u64,
        fill: u8,
    ) -> String {
        u5_row(
            pool,
            user,
            persona,
            group_id,
            &[fill; kdf::MASTER_KEY_LEN],
            &signer.0,
            &signer.1,
            generation,
            envelope_signing::Reason::Left,
            |_| {},
        )
        .await
    }

    /// A removal signed by the test admin, at `generation`.
    async fn i1071_admin_row(
        pool: &sqlx::SqlitePool,
        user: &str,
        persona: &str,
        group_id: &str,
        generation: u64,
        fill: u8,
    ) -> String {
        let (member, key) = group_invitations::test_admin(group_id);
        u5_row(
            pool,
            user,
            persona,
            group_id,
            &[fill; kdf::MASTER_KEY_LEN],
            &member,
            &key,
            generation,
            envelope_signing::Reason::Removed,
            |_| {},
        )
        .await
    }

    fn i1071_hex(fill: u8) -> String {
        crate::auth::registry::key_hex_plain(&[fill; kdf::MASTER_KEY_LEN])
    }

    #[tokio::test]
    async fn a_rotation_two_generations_ahead_waits_and_both_apply_in_one_pass() {
        let env = setup().await;
        let pool = &env.pool;
        let registry = GroupKeyRegistry::default();
        let group_id = "group-1071-gap";
        let (user, persona, private_key) = i635_member(pool, &registry, group_id, 0x51).await;
        let old = u5_current_key(&registry, &persona, group_id).await;
        let erin = step5_pin_member(&persona, group_id, &old, 0x33).await;
        let frank = step5_pin_member(&persona, group_id, &old, 0x34).await;

        let ahead = i1071_leaves(pool, &user, &persona, group_id, &erin, 3, 0x73).await;
        let result =
            apply_pending_rotations(pool, &persona, &registry, &private_key, PERSONAL_KEY_HEX)
                .await;
        assert!(
            matches!(result, Err(GroupMembershipError::GapHeld(_, 3, 1))),
            "{result:?}"
        );
        assert_eq!(i635_status(pool, &ahead).await, "pending");
        assert_eq!(u5_current_key(&registry, &persona, group_id).await, old);

        // The missing generation is queued AFTER the one waiting for it.
        let next = i1071_leaves(pool, &user, &persona, group_id, &frank, 2, 0x72).await;
        apply_pending_rotations(pool, &persona, &registry, &private_key, PERSONAL_KEY_HEX)
            .await
            .unwrap();
        assert_eq!(i635_status(pool, &next).await, "applied");
        assert_eq!(i635_status(pool, &ahead).await, "applied");
        assert_eq!(
            u5_current_key(&registry, &persona, group_id).await,
            i1071_hex(0x73)
        );
    }

    /// Admin-signed on purpose: a member's would be held by the gap rule and
    /// hide a missing range check.
    #[tokio::test]
    async fn a_generation_that_can_not_be_stored_is_refused_and_blocks_nothing() {
        let env = setup().await;
        let pool = &env.pool;
        let registry = GroupKeyRegistry::default();
        let group_id = "group-1071-range";
        let (user, persona, private_key) = i635_member(pool, &registry, group_id, 0x51).await;
        let huge = i1071_admin_row(pool, &user, &persona, group_id, MAX_GENERATION + 1, 0x74).await;
        let result =
            apply_pending_rotations(pool, &persona, &registry, &private_key, PERSONAL_KEY_HEX)
                .await;
        assert!(
            matches!(result, Err(GroupMembershipError::EnvelopeRejected(_, _))),
            "{result:?}"
        );
        let honest = i1071_admin_row(pool, &user, &persona, group_id, 2, 0x75).await;
        let _ = apply_pending_rotations(pool, &persona, &registry, &private_key, PERSONAL_KEY_HEX)
            .await;
        assert_eq!(i635_status(pool, &huge).await, "pending");
        assert_eq!(i635_status(pool, &honest).await, "applied");
    }

    #[tokio::test]
    async fn the_admins_rotation_fills_a_gap_and_the_waiting_one_is_then_a_rollback() {
        let env = setup().await;
        let pool = &env.pool;
        let registry = GroupKeyRegistry::default();
        let group_id = "group-1071-fill";
        let (user, persona, private_key) = i635_member(pool, &registry, group_id, 0x51).await;
        let old = u5_current_key(&registry, &persona, group_id).await;
        let erin = step5_pin_member(&persona, group_id, &old, 0x33).await;
        let waiting = i1071_leaves(pool, &user, &persona, group_id, &erin, 3, 0x73).await;
        let admins = i1071_admin_row(pool, &user, &persona, group_id, 4, 0x74).await;

        let _ = apply_pending_rotations(pool, &persona, &registry, &private_key, PERSONAL_KEY_HEX)
            .await;
        assert_eq!(i635_status(pool, &admins).await, "applied");
        assert_eq!(
            u5_current_key(&registry, &persona, group_id).await,
            i1071_hex(0x74)
        );
        let result =
            apply_pending_rotations(pool, &persona, &registry, &private_key, PERSONAL_KEY_HEX)
                .await;
        assert!(
            matches!(result, Err(GroupMembershipError::Rollback(_, 3, 4))),
            "{result:?}"
        );
        assert_eq!(i635_status(pool, &waiting).await, "pending");
    }

    /// A lower row refused because its key was replaced holds nothing back.
    #[tokio::test]
    async fn a_refused_lower_row_does_not_stop_the_admins_next_one() {
        let env = setup().await;
        let pool = &env.pool;
        let registry = GroupKeyRegistry::default();
        let group_id = "group-1071-stuck";
        let (user, persona, private_key) = i635_member(pool, &registry, group_id, 0x51).await;
        let before = u5_current_key(&registry, &persona, group_id).await;
        i1070_admin_replaces_its_key(&persona, group_id, &before).await;
        let stuck = i1071_admin_row(pool, &user, &persona, group_id, 2, 0x72).await;
        let (admin, _) = group_invitations::test_admin(group_id);
        let new_key = group_signing::signing_key(&[0x98u8; 32], group_id, "a", "b", 2).unwrap();
        let next = u5_row(
            pool,
            &user,
            &persona,
            group_id,
            &[0x73u8; kdf::MASTER_KEY_LEN],
            &admin,
            &new_key,
            3,
            envelope_signing::Reason::Removed,
            |h| h.sender_epoch = 2,
        )
        .await;
        let _ = apply_pending_rotations(pool, &persona, &registry, &private_key, PERSONAL_KEY_HEX)
            .await;
        assert_eq!(i635_status(pool, &stuck).await, "pending");
        assert_eq!(i635_status(pool, &next).await, "applied");
    }

    /// A lower row whose apply FAILED still makes the group wait, the admin's
    /// gap-filling rotation included.
    #[tokio::test]
    async fn a_failed_lower_row_still_makes_the_admins_higher_one_wait() {
        let env = setup().await;
        let pool = &env.pool;
        let registry = GroupKeyRegistry::default();
        let group_id = "group-1071-wait";
        let (user, persona, private_key) = i635_member(pool, &registry, group_id, 0x51).await;
        let old = u5_current_key(&registry, &persona, group_id).await;
        let erin = step5_pin_member(&persona, group_id, &old, 0x33).await;
        let higher = i1071_admin_row(pool, &user, &persona, group_id, 3, 0x73).await;
        let lower = i1071_leaves(pool, &user, &persona, group_id, &erin, 2, 0x72).await;
        i635_personal_sql(
            &user,
            &persona,
            &format!(
                "CREATE TRIGGER i1071_block BEFORE UPDATE OF pending_group_key_hex ON group_keys
                 WHEN NEW.pending_group_key_hex = '{}'
                 BEGIN SELECT RAISE(ABORT, 'blocked'); END",
                i1071_hex(0x72)
            ),
        )
        .await;
        apply_pending_rotations(pool, &persona, &registry, &private_key, PERSONAL_KEY_HEX)
            .await
            .expect_err("the lower rotation fails");
        assert_eq!(i635_status(pool, &lower).await, "pending");
        assert_eq!(i635_status(pool, &higher).await, "pending");

        i635_personal_sql(&user, &persona, "DROP TRIGGER i1071_block").await;
        apply_pending_rotations(pool, &persona, &registry, &private_key, PERSONAL_KEY_HEX)
            .await
            .unwrap();
        assert_eq!(i635_status(pool, &lower).await, "applied");
        assert_eq!(i635_status(pool, &higher).await, "applied");
        assert_eq!(
            u5_current_key(&registry, &persona, group_id).await,
            i1071_hex(0x73)
        );
    }

    /// The sender's numbering walks the receiver's rule, so a member's row far
    /// ahead moves nothing and the admin's jump does.
    #[tokio::test]
    async fn a_new_rotation_is_numbered_from_rows_a_receiver_would_apply() {
        let env = setup().await;
        let pool = &env.pool;
        let registry = GroupKeyRegistry::default();
        let group_id = "group-1071-next";
        let (user, persona, _) = i635_member(pool, &registry, group_id, 0x51).await;
        let key_hex = u5_current_key(&registry, &persona, group_id).await;
        let erin = step5_pin_member(&persona, group_id, &key_hex, 0x33).await;
        let mut conn = group_store::open_group_db(&persona, group_id, &key_hex)
            .await
            .unwrap();

        i1071_leaves(pool, &user, &persona, group_id, &erin, 50, 0x71).await;
        assert_eq!(
            next_generation(pool, &mut conn, group_id, 1).await.unwrap(),
            2
        );
        i1071_admin_row(pool, &user, &persona, group_id, 7, 0x72).await;
        assert_eq!(
            next_generation(pool, &mut conn, group_id, 1).await.unwrap(),
            8
        );
        i1071_leaves(pool, &user, &persona, group_id, &erin, 8, 0x73).await;
        assert_eq!(
            next_generation(pool, &mut conn, group_id, 1).await.unwrap(),
            9
        );
        assert!(matches!(
            next_generation(pool, &mut conn, group_id, MAX_GENERATION).await,
            Err(GroupMembershipError::NoNextGeneration(_))
        ));
    }

    /// items.id=1071 M6, the receiver: an admin's "left" is never applied.
    #[tokio::test]
    async fn a_received_admin_departure_is_refused() {
        let env = setup().await;
        let pool = &env.pool;
        let registry = GroupKeyRegistry::default();
        let group_id = "group-1071-adminleft";
        let (user, persona, private_key) = i635_member(pool, &registry, group_id, 0x51).await;
        let before = u5_current_key(&registry, &persona, group_id).await;
        let admin = group_invitations::test_admin(group_id);
        let row = i1071_leaves(pool, &user, &persona, group_id, &admin, 2, 0x72).await;
        let result =
            apply_pending_rotations(pool, &persona, &registry, &private_key, PERSONAL_KEY_HEX)
                .await;
        assert!(
            matches!(result, Err(GroupMembershipError::EnvelopeRejected(_, _))),
            "{result:?}"
        );
        assert_eq!(i635_status(pool, &row).await, "pending");
        assert_eq!(u5_current_key(&registry, &persona, group_id).await, before);
    }

    /// items.id=1070: the background poll applies pending rotations before its
    /// pull sweep (which learns successors). A rotation queued before its
    /// sender's key changed depends on that order.
    #[test]
    fn the_poll_applies_rotations_before_it_pulls() {
        let main = include_str!("../main.rs");
        let apply = main.find("group_membership::apply_pending_rotations(");
        let pull = main.find("group_sync::engine::pull_if_newer(");
        assert!(apply.is_some() && pull.is_some());
        assert!(apply < pull, "rotations are applied before the sweep");
    }
}
