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
use crate::auth::group_invitations::{self, GroupInvitationError};
use crate::auth::kdf;
use crate::auth::key_rotation_io::{self, DbKeyState};
use crate::auth::registry::{GroupKeyRegistry, KeyRegistry, UnlockedGroupKey};
use crate::auth::sharing_keypair::{self, SharingKeypairError};
use crate::group_sync::engine as group_sync_engine;
use crate::persistence::group_key_store;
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
    Members(#[from] crate::persistence::group_member_store::MemberStoreError),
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
pub async fn remove_member(
    pool: &sqlx::SqlitePool,
    group_id: &str,
    departing_persona_id: &str,
    reason: DepartureReason,
    sender_label: &str,
    group_key_registry: &GroupKeyRegistry,
    key_registry: &KeyRegistry,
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
    )
    .await;

    // The connection is pooled: end_savepoint RELEASEs on success and
    // otherwise undoes the savepoint (also after a failed RELEASE), so it
    // goes back to the pool outside any transaction (items.id=822). It takes
    // the connection by value, so the owner lookup below acquires its own.
    end_savepoint(conn, "remove_member", result).await?;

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

    let mut new_group_key = [0u8; kdf::MASTER_KEY_LEN];
    getrandom::fill(&mut new_group_key)
        .map_err(|e| GroupMembershipError::RandomSource(e.to_string()))?;

    for member_persona_id in remaining {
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
        let envelope = sharing_keypair::encrypt_to_public_key(&recipient_public_key, &payload)?;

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

    let rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT id, group_id, encrypted_group_key FROM pending_group_key_rotations
         WHERE recipient_persona_id = ? AND status = 'pending'
         ORDER BY rowid",
    )
    .bind(persona_id)
    .fetch_all(&mut *conn)
    .await?;

    let owner_user_id = group_invitations::resolve_persona_owner(persona_id, &mut conn).await?;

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
        // A row whose envelope can't be read can never be applied, so it holds
        // nothing back.
        let outcome = match read_rotation_key(sharing_private_key, &rotation_id, &encrypted_hex) {
            Ok(new_group_key) => {
                let applied =
                    apply_one_rotation(&ctx, &mut conn, &rotation_id, &group_id, new_group_key)
                        .await;
                if applied.is_err() {
                    waiting.insert(group_id.clone());
                }
                applied
            }
            Err(e) => Err(e),
        };
        if let Err(e) = outcome {
            log::warn!(
                "apply_pending_rotations: rotation {rotation_id} for persona={persona_id} \
                 group={group_id} failed and stays pending: {e}"
            );
            failures.push(e);
        }
    }

    match failures.len() {
        0 => Ok(()),
        1 => Err(failures.remove(0)),
        _ => Err(GroupMembershipError::SeveralRotationsFailed(failures)),
    }
}

struct RotationCtx<'a> {
    persona_id: &'a str,
    owner_user_id: &'a str,
    personal_key_hex: &'a str,
    registry: &'a GroupKeyRegistry,
}

/// The new group key a rotation row carries, opened with the Persona's
/// sharing key.
fn read_rotation_key(
    sharing_private_key: &StaticSecret,
    rotation_id: &str,
    encrypted_hex: &str,
) -> Result<[u8; kdf::MASTER_KEY_LEN], GroupMembershipError> {
    let envelope = hex_decode(rotation_id, encrypted_hex)?;
    let plaintext = sharing_keypair::decrypt_own_envelope(sharing_private_key, &envelope)?;
    Ok(decode_rotation(&plaintext)
        .map_err(|e| GroupMembershipError::CorruptPayload(rotation_id.to_owned(), e))?
        .group_key)
}

async fn apply_one_rotation(
    ctx: &RotationCtx<'_>,
    conn: &mut SqliteConnection,
    rotation_id: &str,
    group_id: &str,
    new_group_key: [u8; kdf::MASTER_KEY_LEN],
) -> Result<(), GroupMembershipError> {
    let persona_id = ctx.persona_id;
    let Some(mut old_key_hex) = ctx.registry.key_hex_for(persona_id, group_id).await else {
        return Ok(());
    };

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

    let path =
        group_store::get_group_db_path(persona_id, group_id).map_err(GroupStoreError::from)?;
    if new_key_hex != old_key_hex {
        let now = crate::providers::utils::now();
        // (a)
        group_key_store::save_pending_group_key(
            ctx.owner_user_id,
            persona_id,
            ctx.personal_key_hex,
            group_id,
            &old_key_hex,
            &new_key_hex,
            &now,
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

        remove_member(
            pool,
            group_id,
            &b_persona,
            DepartureReason::Left,
            &sender_persona,
            &registry,
            &KeyRegistry::default(),
        )
        .await
        .expect("first remove_member must succeed");

        let second = remove_member(
            pool,
            group_id,
            &b_persona,
            DepartureReason::Left,
            &sender_persona,
            &registry,
            &KeyRegistry::default(),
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

        remove_member(
            pool,
            group_id,
            &b_persona,
            DepartureReason::Removed,
            &sender_persona,
            &registry,
            &KeyRegistry::default(),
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
        let decrypted = sharing_keypair::decrypt_own_envelope(&c_private_key, &envelope).unwrap();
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
            matches!(result, Err(GroupMembershipError::CorruptPayload(_, _))),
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

        let result = remove_member(
            &two,
            group_id,
            &b_persona,
            DepartureReason::Removed,
            &sender_persona,
            &registry,
            &KeyRegistry::default(),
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

        remove_member(
            pool,
            group_id,
            &departing_persona,
            DepartureReason::Left,
            &sender_persona,
            &registry,
            &key_registry,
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

        remove_member(pool,
            group_id,
            &departing_persona,
            DepartureReason::Removed,
            &sender_persona,
            &registry,
            &key_registry,
        )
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

        remove_member(
            pool,
            group_id,
            &departing_persona,
            DepartureReason::Left,
            &sender_persona,
            &registry,
            &KeyRegistry::default(),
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

        remove_member(
            pool,
            group_id,
            &departing_persona,
            DepartureReason::Left,
            &sender_persona,
            &registry,
            &KeyRegistry::default(),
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
        let envelope = sharing_keypair::encrypt_to_public_key(&public, &payload).unwrap();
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
}
