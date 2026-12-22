// src-tauri/src/auth/group_invitations.rs
//
// group.db invitation flow: encrypt, transport, accept (items.id=284, third
// of six items.id=266 sub-items). Wires together three pieces items.id=283
// and items.id=289 built as foundation only: auth::sharing_keypair's
// encrypt/decrypt primitives, shared.db's pending_group_invitations table
// (schema/shared_003.sql), and auth::registry::GroupKeyRegistry.
//
// MODULE PLACEMENT: not persistence/ (that tier is CRUD-only against a
// single db, e.g. persona_store.rs) and not auth/user_store.rs (also
// CRUD-only) -- this module composes crypto (sharing_keypair) + a resident
// registry (GroupKeyRegistry) + shared.db CRUD, the same shape
// commands/auth.rs::login() composes user_store + sharing_keypair +
// KeyRegistry. login()'s independently-opening-connections-per-call style
// (no shared transaction across composed store calls) is the real
// precedent this module follows -- but there is no #[tauri::command] layer
// here to hold that composition (see SCOPE below), so it lives as a plain
// library module instead, alongside sharing_keypair.rs.
//
// SCOPE, decided this session: library functions only, no #[tauri::command].
// GROUP_DB_DESIGN_20260802.md Section 4 item 1 explicitly defers "concrete
// invitation-flow mechanics -- how a person is addressed/found to invite
// into a group at all... UX-level, not architecture-blocking." No invite-UI
// item exists yet to specify what an IPC command here should even look like.
// group_store.rs::open_group_db (items.id=283) set the exact precedent:
// build the primitive, mark it #[allow(dead_code)], flag it for "its first
// real caller" later. Every pub fn below follows that same convention.
//
// PERSONA -> USER_ID RESOLUTION (user_personas, shared_001.sql): the table
// is schema-level many-to-many (PRIMARY KEY(user_id, persona_id)), and
// persistence::persona_store::add_user_to_persona() already exists to add a
// second user to a persona -- but no #[tauri::command] anywhere in this
// codebase calls it (checked this session). So today, in practice, every
// persona has exactly one owning row -- the one create_persona() inserts
// atomically alongside the persona itself. That single-row case is real but
// not schema-guaranteed, so resolve_persona_owner() below queries and
// checks explicitly rather than assuming it: 0 rows is a real error
// (persona exists with no owner -- should be impossible given
// create_persona's atomicity, but not assumed), and >1 DISTINCT user_id
// rows fails loudly (PersonaOwnershipAmbiguous) rather than silently taking
// the first one. That second case is unreachable today (nothing calls
// add_user_to_persona), but the schema and the store API both genuinely
// allow it, so this function does not pretend otherwise.
//
// FORMER GAP, closed by items.id=290 (decisions.id=718): GroupKeyRegistry is
// explicitly volatile Tauri-managed state (see its own header in
// auth/registry.rs) -- after accept_invitation populates it, that in-memory
// slot used to be the ONLY place the decrypted group key existed. On app
// restart or logout, the key was gone, pending_group_invitations.status
// still read 'accepted', and nothing re-derived it -- the invitation
// envelope itself isn't a durable secret store, it's only decryptable via
// the exact flow that already ran once. accept_invitation now also writes
// the key to personal.db's group_keys table (group_key_store.rs) right
// after populating the registry; commands::auth::finish_login reads it back
// at login to rehydrate the registry.
//
// ENVELOPE CONTENT (items.id=661, decisions.id=862): the encrypted payload is
// an envelope_payload::InvitationPayload (the group key, the group's display
// name and the sender's label), not the bare key. shared.db is readable without
// the password, so the name and label are NOT stored in plaintext columns any
// more: the pending_group_invitations row keeps ids, status and timestamps, and
// its `encrypted_group_key` column (name kept to limit churn) holds the whole
// payload. A recipient reads the name and label only by decrypting with their
// own resident sharing key (list_pending_invitations takes it), and the name
// becomes durable in the Persona's encrypted personal.db at accept time.
//
// QUERY STYLE: runtime sqlx::query() only -- no query!() macros. shared.db
// is unencrypted -- no PRAGMA key required (same as persona_store.rs).

use sqlx::Row;
use sqlx::SqliteConnection;
use thiserror::Error;
use x25519_dalek::StaticSecret;

use crate::auth::envelope_payload::{
    decode_invitation, encode_invitation, EnvelopePayloadError, InvitationPayload, RosterSnapshot,
};
use crate::auth::envelope_signing::{self, EnvelopeError};
use crate::auth::group_signing::{self, Roster, SigningError};
use crate::auth::kdf;
use crate::auth::registry::{GroupKeyRegistry, UnlockedGroupKey};
use crate::auth::sharing_keypair::{self, SharingKeypairError};
use crate::auth::subkeys::{self, SubkeyError};
use crate::persistence::group_key_store;
use crate::persistence::group_member_store::{self, MemberStoreError};
use crate::persistence::group_store::{self, GroupStoreError};
use crate::persistence::personal_store::PersonalStoreError;

#[derive(Debug, Error)]
pub enum GroupInvitationError {
    #[error("Database error: {0}")]
    Database(#[from] sqlx::Error),
    #[error("Sharing keypair error: {0}")]
    Sharing(#[from] SharingKeypairError),
    #[error("Persona '{0}' has no owning user in user_personas")]
    PersonaHasNoOwningUser(String),
    #[error("Persona '{0}' resolves to more than one owning user -- ambiguous")]
    PersonaOwnershipAmbiguous(String),
    #[error("User '{0}' has no registered sharing public key")]
    RecipientHasNoSharingKey(String),
    #[error("Invitation '{0}' has a stored encrypted_group_key that is not valid hex")]
    CorruptStoredEnvelope(String),
    #[error("Invitation '{0}' decrypted to a payload that is not a valid invitation: {1}")]
    CorruptPayload(String, EnvelopePayloadError),
    #[error("Could not build the invitation payload: {0}")]
    Payload(#[from] EnvelopePayloadError),
    #[error("Invitation '{0}' not found")]
    NotFound(String),
    #[error("Invitation '{0}' is not pending (status: {1})")]
    NotPending(String, String),
    #[error("Failed to durably persist group key: {0}")]
    PersonalStore(#[from] PersonalStoreError),
    /// decisions.id=921: only the group's creator, its admin, may invite.
    #[error("Persona '{0}' is not this group's admin, so it cannot invite")]
    NotGroupAdmin(String),
    /// The admin's signing key is pinned for another key epoch than the one
    /// this session signs under. Until the successor statement exists
    /// (items.id=659 step 6) the admin cannot sign a roster after a password
    /// change, so it cannot invite: fail closed.
    #[error(
        "The admin's signing key is pinned for epoch {pinned}, not the current epoch {current}"
    )]
    AdminKeyEpochChanged { pinned: u64, current: u64 },
    #[error("Invitation '{0}' carries a roster that does not verify: {1}")]
    RosterRejected(String, String),
    #[error("Invitation '{0}' is refused: {1}")]
    EnvelopeRejected(String, String),
    #[error("Signed envelope error: {0}")]
    Envelope(#[from] EnvelopeError),
    #[error("Group database error: {0}")]
    GroupStore(#[from] GroupStoreError),
    #[error("Group members error: {0}")]
    Members(#[from] MemberStoreError),
    /// items.id=1073: the admin closed the group. PROVISIONAL text (S4), to be
    /// confirmed by Chat-BRAND.
    #[error("This group is closed, so it can't be changed.")]
    GroupClosed,
    #[error("Group signing error: {0}")]
    Signing(#[from] SigningError),
    #[error("Key derivation error: {0}")]
    Subkey(#[from] SubkeyError),
}

fn hex_decode(context: &str, s: &str) -> Result<Vec<u8>, GroupInvitationError> {
    if !s.len().is_multiple_of(2) {
        return Err(GroupInvitationError::CorruptStoredEnvelope(
            context.to_owned(),
        ));
    }
    (0..s.len())
        .step_by(2)
        .map(|i| {
            u8::from_str_radix(&s[i..i + 2], 16)
                .map_err(|_| GroupInvitationError::CorruptStoredEnvelope(context.to_owned()))
        })
        .collect()
}

fn hex_encode(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

// ---------------------------------------------------------------------------
// persona -> owning user_id resolution
// ---------------------------------------------------------------------------

/// pub(crate), not private: items.id=288's group_membership module also
/// needs to resolve a remaining member's owning account before it can look
/// up their public key for a rotation envelope -- same lookup this module's
/// own send_invitation already does, no reason to duplicate the query.
pub(crate) async fn resolve_persona_owner(
    persona_id: &str,
    conn: &mut SqliteConnection,
) -> Result<String, GroupInvitationError> {
    let rows: Vec<(String,)> =
        sqlx::query_as("SELECT DISTINCT user_id FROM user_personas WHERE persona_id = ?")
            .bind(persona_id)
            .fetch_all(&mut *conn)
            .await?;

    match rows.len() {
        0 => Err(GroupInvitationError::PersonaHasNoOwningUser(
            persona_id.to_owned(),
        )),
        1 => Ok(rows.into_iter().next().expect("length checked above").0),
        _ => Err(GroupInvitationError::PersonaOwnershipAmbiguous(
            persona_id.to_owned(),
        )),
    }
}

// ---------------------------------------------------------------------------
// Data type
// ---------------------------------------------------------------------------

/// One pending invitation as the recipient sees it. The name and label come
/// from decrypting the envelope, so they are None when this install cannot open
/// it (the sharing key rotated since it was sent, or the payload is damaged).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct PendingInvitation {
    pub id: String,
    pub group_id: String,
    pub group_display_name: Option<String>,
    pub sender_label: Option<String>,
    pub created_at: String,
}

// ---------------------------------------------------------------------------
// Send
// ---------------------------------------------------------------------------

/// Who sends an invitation: the inviting Persona, the data key its signing key
/// is derived from, and the key epoch that key belongs to.
pub struct Inviter<'a> {
    pub persona_id: &'a str,
    pub dek: &'a [u8; kdf::MASTER_KEY_LEN],
    pub key_epoch: u64,
}

/// Send a group invitation (items.id=659, decisions.id=919 and 921): the
/// inviter must be this group's admin as the inviter's own group.db has it
/// pinned. The invitation carries the admin-signed roster snapshot the invitee
/// pins on accept, and the invitee is recorded as 'invited' (no key yet) in the
/// inviter's members table. Resolves `recipient_persona_id`'s owning account's
/// public key (via user_personas), encrypts the payload to it, and writes a new
/// pending_group_invitations row. Returns the new invitation's id.
///
/// ORDER: everything that can refuse comes before anything is written (the
/// admin check, the signature, the recipient's key, the encryption), then the
/// 'invited' row, then the shared.db row; if the shared.db write fails the
/// invited row is taken back.
///
/// Presupposes the group's symmetric key already exists and the inviter has a
/// group.db with its roster (auth::group_creation::create_group seeds both).
#[allow(dead_code)] // items.id=284: ahead of its first real caller (invite-UI item, not yet scoped)
pub async fn send_invitation(
    pool: &sqlx::SqlitePool,
    inviter: &Inviter<'_>,
    recipient_persona_id: &str,
    group_id: &str,
    group_display_name: &str,
    sender_label: &str,
    group_symmetric_key: &[u8; kdf::MASTER_KEY_LEN],
) -> Result<String, GroupInvitationError> {
    let mut conn = pool.acquire().await?;
    let inviter_user_id = resolve_persona_owner(inviter.persona_id, &mut conn).await?;
    let owner_user_id = resolve_persona_owner(recipient_persona_id, &mut conn).await?;

    // The authority check, on the inviter's own pinned view of the group.
    let group_key_hex = crate::auth::registry::key_hex(group_symmetric_key);
    // A Persona with no group.db for this group is no member, let alone the
    // admin: refuse without making an empty file for it.
    if !group_store::get_group_db_path(inviter.persona_id, group_id)
        .map_err(GroupStoreError::from)?
        .exists()
    {
        return Err(GroupInvitationError::NotGroupAdmin(
            inviter.persona_id.to_owned(),
        ));
    }
    let mut group_conn =
        group_store::open_group_db(inviter.persona_id, group_id, &group_key_hex).await?;
    // The admin is a member id (items.id=660 U1): the inviter is the admin when
    // this group.db's own member, for this Persona, is the pinned admin row.
    let admin = group_member_store::admin_member(&mut group_conn).await?;
    let own = group_member_store::self_member(&mut group_conn).await?;
    let admin = match (admin, own) {
        (Some(a), Some((own_member, own_persona)))
            if a.member_id == own_member && own_persona == inviter.persona_id =>
        {
            a
        }
        _ => {
            return Err(GroupInvitationError::NotGroupAdmin(
                inviter.persona_id.to_owned(),
            ))
        }
    };
    // items.id=1073: a closed group invites nobody.
    match group_member_store::ensure_open(&mut group_conn).await {
        Ok(()) => {}
        Err(MemberStoreError::Closed) => return Err(GroupInvitationError::GroupClosed),
        Err(e) => return Err(e.into()),
    }
    if admin.key_epoch != inviter.key_epoch {
        return Err(GroupInvitationError::AdminKeyEpochChanged {
            pinned: admin.key_epoch,
            current: inviter.key_epoch,
        });
    }
    let roster = group_member_store::current_roster(&mut group_conn, group_id)
        .await?
        .ok_or_else(|| GroupInvitationError::NotGroupAdmin(inviter.persona_id.to_owned()))?;
    let admin_key = group_signing::signing_key(
        inviter.dek,
        group_id,
        inviter.persona_id,
        &inviter_user_id,
        inviter.key_epoch,
    )?;
    // Refuses a key that is not the pinned admin key (a wrong data key).
    let signature = group_signing::sign_roster(&roster, &admin_key)?;

    // Own connection, matching login()'s independently-opening-calls style
    // -- no shared transaction with the INSERT below, none needed (a public
    // key lookup and an invitation write are not one logical operation).
    let recipient_public_key = sharing_keypair::get_public_key(pool, &owner_user_id)
        .await?
        .ok_or_else(|| GroupInvitationError::RecipientHasNoSharingKey(owner_user_id.clone()))?;

    let payload = encode_invitation(&InvitationPayload {
        group_key: *group_symmetric_key,
        group_display_name: group_display_name.to_owned(),
        sender_label: sender_label.to_owned(),
        roster: RosterSnapshot::from_roster(&roster, signature),
    })?;
    // Signed by the admin (items.id=660 U5): the header names the group, the
    // recipient, the roster this invitation carries and the key generation.
    let generation = group_key_store::get_group_key(
        &inviter_user_id,
        inviter.persona_id,
        &crate::auth::registry::key_hex(inviter.dek),
        group_id,
    )
    .await?
    .map_or(1, |row| row.key_generation.max(1));
    let header = envelope_signing::Header {
        kind: envelope_signing::Kind::Invitation,
        reason: envelope_signing::Reason::None,
        group_id: group_id.to_owned(),
        sender_member_id: admin.member_id.clone(),
        sender_epoch: inviter.key_epoch,
        generation,
        recipient_tag: envelope_signing::recipient_tag(group_id, recipient_persona_id),
        roster_hash: envelope_signing::roster_hash(&roster)?,
        departing_member_id: None,
    };
    let envelope = envelope_signing::seal(&header, &recipient_public_key, &payload, &admin_key)?;

    let id = uuid::Uuid::new_v4().to_string();
    let created_at = crate::providers::utils::now();

    group_member_store::mark_invited(
        &mut group_conn,
        recipient_persona_id,
        &admin.member_id,
        &id,
        &created_at,
    )
    .await?;

    let inserted = sqlx::query(
        "INSERT INTO pending_group_invitations
         (id, recipient_persona_id, group_id, encrypted_group_key, status, created_at)
         VALUES (?, ?, ?, ?, 'pending', ?)",
    )
    .bind(&id)
    .bind(recipient_persona_id)
    .bind(group_id)
    .bind(hex_encode(&envelope))
    .bind(&created_at)
    .execute(&mut *conn)
    .await;
    if let Err(e) = inserted {
        if let Err(undo) = group_member_store::forget_invited(&mut group_conn, &id).await {
            log::warn!("send_invitation: could not take back the invited row for {id}: {undo}");
        }
        return Err(e.into());
    }

    Ok(id)
}

/// TEST ONLY. The made-up admin of a group whose invitations come from
/// `send_invitation_for_test`: the same member id and key for one group id, so
/// rotation envelopes the tests sign verify against the roster the invitees
/// pinned.
#[cfg(test)]
pub(crate) fn test_admin(group_id: &str) -> (String, ed25519_dalek::SigningKey) {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(format!("QuietRabbit-test-admin|{group_id}").as_bytes());
    let member_id: String = digest[..16].iter().map(|b| format!("{b:02x}")).collect();
    let key = group_signing::signing_key(
        &[0x99u8; kdf::MASTER_KEY_LEN],
        group_id,
        "test-admin-persona",
        "test-admin-user",
        1,
    )
    .expect("test admin key");
    (member_id, key)
}

/// TEST ONLY. The old shape of `send_invitation`, for the tests that use an
/// invitation as a shared.db row (membership, departures, privacy) and never
/// look at who may invite: it writes a valid version 2 invitation whose roster
/// is a made-up admin's, with no group.db and no authority check. The tests of
/// the real flow call `send_invitation`.
#[cfg(test)]
pub(crate) async fn send_invitation_for_test(
    pool: &sqlx::SqlitePool,
    recipient_persona_id: &str,
    group_id: &str,
    group_display_name: &str,
    sender_label: &str,
    group_symmetric_key: &[u8; kdf::MASTER_KEY_LEN],
) -> Result<String, GroupInvitationError> {
    let mut conn = pool.acquire().await?;
    let owner_user_id = resolve_persona_owner(recipient_persona_id, &mut conn).await?;
    let recipient_public_key = sharing_keypair::get_public_key(pool, &owner_user_id)
        .await?
        .ok_or_else(|| GroupInvitationError::RecipientHasNoSharingKey(owner_user_id.clone()))?;

    let (admin_member, admin_key) = test_admin(group_id);
    let roster = group_signing::Roster {
        group_id: group_id.to_owned(),
        generation: 1,
        admin_member_id: admin_member.clone(),
        admin_epoch: 1,
        entries: vec![group_signing::RosterEntry {
            member_id: admin_member.clone(),
            key_epoch: 1,
            status: group_signing::RosterStatus::Active,
            is_admin: true,
            public_key: admin_key.verifying_key().to_bytes(),
        }],
    };
    let signature = group_signing::sign_roster(&roster, &admin_key)?;
    let payload = encode_invitation(&InvitationPayload {
        group_key: *group_symmetric_key,
        group_display_name: group_display_name.to_owned(),
        sender_label: sender_label.to_owned(),
        roster: RosterSnapshot::from_roster(&roster, signature),
    })?;
    let header = envelope_signing::Header {
        kind: envelope_signing::Kind::Invitation,
        reason: envelope_signing::Reason::None,
        group_id: group_id.to_owned(),
        sender_member_id: admin_member,
        sender_epoch: 1,
        generation: 1,
        recipient_tag: envelope_signing::recipient_tag(group_id, recipient_persona_id),
        roster_hash: envelope_signing::roster_hash(&roster)?,
        departing_member_id: None,
    };
    let envelope = envelope_signing::seal(&header, &recipient_public_key, &payload, &admin_key)?;

    let id = uuid::Uuid::new_v4().to_string();
    sqlx::query(
        "INSERT INTO pending_group_invitations
         (id, recipient_persona_id, group_id, encrypted_group_key, status, created_at)
         VALUES (?, ?, ?, ?, 'pending', ?)",
    )
    .bind(&id)
    .bind(recipient_persona_id)
    .bind(group_id)
    .bind(hex_encode(&envelope))
    .bind(crate::providers::utils::now())
    .execute(&mut *conn)
    .await?;
    Ok(id)
}

// ---------------------------------------------------------------------------
// List
// ---------------------------------------------------------------------------

#[allow(dead_code)] // items.id=284: ahead of its first real caller (invite-UI item, not yet scoped)
pub async fn list_pending_invitations(
    pool: &sqlx::SqlitePool,
    recipient_persona_id: &str,
    sharing_private_key: &StaticSecret,
) -> Result<Vec<PendingInvitation>, GroupInvitationError> {
    let mut conn = pool.acquire().await?;

    let rows = sqlx::query(
        "SELECT id, group_id, encrypted_group_key, created_at
         FROM pending_group_invitations
         WHERE recipient_persona_id = ? AND status = 'pending'
         ORDER BY created_at",
    )
    .bind(recipient_persona_id)
    .fetch_all(&mut *conn)
    .await?;

    let mut out = Vec::with_capacity(rows.len());
    for r in rows {
        let id: String = r.get("id");
        let stored: String = r.get("encrypted_group_key");
        // A row this install cannot open still lists, without its text: the
        // user can see an invitation exists and decline it.
        let group_id: String = r.get("group_id");
        let opened = open_invitation(
            &id,
            &group_id,
            recipient_persona_id,
            sharing_private_key,
            &stored,
        )
        .ok()
        .map(|o| o.payload);
        out.push(PendingInvitation {
            id,
            group_id,
            group_display_name: opened.as_ref().map(|p| p.group_display_name.clone()),
            sender_label: opened.as_ref().map(|p| p.sender_label.clone()),
            created_at: r.get("created_at"),
        });
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Accept / decline
// ---------------------------------------------------------------------------

struct InvitationRow {
    group_id: String,
    encrypted_group_key: String,
}

async fn fetch_pending_invitation(
    invitation_id: &str,
    recipient_persona_id: &str,
    conn: &mut SqliteConnection,
) -> Result<InvitationRow, GroupInvitationError> {
    let row = sqlx::query(
        "SELECT group_id, encrypted_group_key, status
         FROM pending_group_invitations
         WHERE id = ? AND recipient_persona_id = ?",
    )
    .bind(invitation_id)
    .bind(recipient_persona_id)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or_else(|| GroupInvitationError::NotFound(invitation_id.to_owned()))?;

    let status: String = row.get("status");
    if status != "pending" {
        return Err(GroupInvitationError::NotPending(
            invitation_id.to_owned(),
            status,
        ));
    }

    Ok(InvitationRow {
        group_id: row.get("group_id"),
        encrypted_group_key: row.get("encrypted_group_key"),
    })
}

/// An invitation opened and checked, nothing written yet.
struct OpenedInvitation {
    payload: InvitationPayload,
    generation: u64,
    snapshot_roster: Roster,
}

/// Parse, decrypt and check one stored invitation (items.id=660 U5). It cannot
/// be verified before it is decrypted, because the admin's key is in the
/// roster snapshot inside it (trust on first use, decisions.id=919); so the
/// order is: parse the signed wrapper, check it is for this group and this
/// recipient, decrypt, read the payload, verify the roster snapshot against
/// the admin key it carries, then verify the wrapper's signature against that
/// same key and check it is the admin's, for this very roster. A caller writes
/// nothing before this returns.
fn open_invitation(
    invitation_id: &str,
    invitation_group_id: &str,
    recipient_persona_id: &str,
    sharing_private_key: &StaticSecret,
    stored_hex: &str,
) -> Result<OpenedInvitation, GroupInvitationError> {
    let refuse = |why: &str| {
        GroupInvitationError::EnvelopeRejected(invitation_id.to_owned(), why.to_owned())
    };
    let bytes = hex_decode(invitation_id, stored_hex)?;
    let parsed = envelope_signing::parse(&bytes)?;
    let header = parsed.header.clone();
    if header.kind != envelope_signing::Kind::Invitation {
        return Err(refuse("it is not an invitation"));
    }
    if header.group_id != invitation_group_id {
        return Err(refuse("it was made for another group"));
    }
    if header.recipient_tag
        != envelope_signing::recipient_tag(invitation_group_id, recipient_persona_id)
    {
        return Err(refuse("it was made for another recipient"));
    }
    if header.generation == 0 {
        return Err(refuse("it has no key generation"));
    }

    let plaintext = parsed.open(sharing_private_key)?;
    let payload = decode_invitation(&plaintext)
        .map_err(|e| GroupInvitationError::CorruptPayload(invitation_id.to_owned(), e))?;

    let snapshot_roster = payload.roster.to_roster(invitation_group_id);
    group_member_store::verify_snapshot(
        invitation_group_id,
        &snapshot_roster,
        &payload.roster.signature,
    )
    .map_err(|e| GroupInvitationError::RosterRejected(invitation_id.to_owned(), e.to_string()))?;

    // The wrapper must be the admin's own, for this roster.
    let admin_key = snapshot_roster
        .entries
        .iter()
        .find(|e| {
            e.member_id == snapshot_roster.admin_member_id
                && e.key_epoch == snapshot_roster.admin_epoch
                && e.is_admin
        })
        .map(|e| e.public_key)
        .ok_or_else(|| refuse("its roster has no admin"))?;
    if header.sender_member_id != snapshot_roster.admin_member_id
        || header.sender_epoch != snapshot_roster.admin_epoch
    {
        return Err(refuse("it is not signed by the roster's admin"));
    }
    if header.roster_hash != envelope_signing::roster_hash(&snapshot_roster)? {
        return Err(refuse("it names a different roster"));
    }
    parsed
        .verify(&admin_key)
        .map_err(|_| refuse("its signature does not verify"))?;

    Ok(OpenedInvitation {
        generation: header.generation,
        payload,
        snapshot_roster,
    })
}

/// Accept a pending invitation: decrypt its envelope with the recipient's
/// own resident sharing private key (KeyRegistry::with_key exposes it as
/// UnlockedKey.sharing_private_key -- reconstruct via
/// StaticSecret::from(unlocked_key.sharing_private_key)), populate
/// GroupKeyRegistry, durably persist the key to personal.db (items.id=290,
/// decisions.id=718), and mark the row accepted.
///
/// ORDERING, deliberate: decrypt (step 2) happens before ANY row mutation --
/// on tamper/wrong-key it returns Err(GroupInvitationError::Sharing(
/// SharingKeypairError::DecryptionFailed)) unchanged and the row is left
/// exactly as it was (still 'pending'), not silently marked accepted or
/// declined. The personal.db write (items.id=290) happens after the
/// registry populate but BEFORE the status UPDATE below, and its failure
/// propagates as Err -- durable storage is this function's actual point,
/// not a nice-to-have, so a write failure must leave the invitation
/// 'pending' for retry rather than silently completing without it. No
/// SAVEPOINT wraps registry populate / personal.db write / status UPDATE:
/// three different storage systems (memory, personal.db, shared.db), so no
/// SAVEPOINT could make them atomic together regardless. What actually
/// makes this safe is idempotency, not atomicity -- decrypt_own_envelope is
/// a pure function of the stored ciphertext and the caller's private key,
/// and group_key_store::save_group_key upserts on group_id, so a crash at
/// any point before the final status UPDATE just leaves the row 'pending';
/// retrying accept_invitation on that still-pending row reproduces the
/// identical group key and re-overwrites the same registry slot / personal.db
/// row, rather than producing a different or corrupted result.
#[allow(dead_code)] // items.id=284: ahead of its first real caller (invite-UI item, not yet scoped)
pub async fn accept_invitation(
    pool: &sqlx::SqlitePool,
    invitation_id: &str,
    recipient_persona_id: &str,
    sharing_private_key: &StaticSecret,
    group_key_registry: &GroupKeyRegistry,
    personal_key_hex: &str,
) -> Result<(), GroupInvitationError> {
    let mut conn = pool.acquire().await?;
    let invitation =
        fetch_pending_invitation(invitation_id, recipient_persona_id, &mut conn).await?;

    let opened = open_invitation(
        invitation_id,
        &invitation.group_id,
        recipient_persona_id,
        sharing_private_key,
        &invitation.encrypted_group_key,
    )?;
    let payload = opened.payload;
    let snapshot_roster = opened.snapshot_roster;
    let generation = opened.generation;
    // The payload wipes its key on drop, so it cannot be partly moved out of:
    // copy the key and clone the name.
    let group_key: [u8; kdf::MASTER_KEY_LEN] = payload.group_key;
    let group_display_name = payload.group_display_name.clone();

    // The group.db check comes FIRST (items.id=659 step 5): a roster that is
    // not the one already pinned here refuses the invitation before the group
    // key is made resident or saved to personal.db, so a refused invitation
    // leaves neither behind. Opening a group.db that does not exist yet only
    // makes an empty one.
    let owner_user_id = resolve_persona_owner(recipient_persona_id, &mut conn).await?;
    let dek = subkeys::decode_dek_hex(personal_key_hex)?;
    let own_epoch = subkeys::resident_or_initial_epoch(&owner_user_id)?;
    let own_public_key = group_signing::public_key(
        &dek,
        &invitation.group_id,
        recipient_persona_id,
        &owner_user_id,
        own_epoch,
    )?;
    let mut group_conn = group_store::open_group_db(
        recipient_persona_id,
        &invitation.group_id,
        &crate::auth::registry::key_hex(&group_key),
    )
    .await?;
    let already_pinned = match group_member_store::roster_state(&mut group_conn).await? {
        None => false,
        Some(state)
            if state.signature == payload.roster.signature
                && state.generation == payload.roster.generation =>
        {
            true
        }
        Some(_) => {
            return Err(GroupInvitationError::RosterRejected(
                invitation_id.to_owned(),
                "this group already has a different roster pinned".to_owned(),
            ))
        }
    };

    let unlocked_at = crate::providers::utils::now();
    group_key_registry
        .replace(
            recipient_persona_id,
            &invitation.group_id,
            UnlockedGroupKey {
                group_id: invitation.group_id.clone(),
                group_key,
                unlocked_at: unlocked_at.clone(),
            },
        )
        .await;

    // items.id=290, decisions.id=718: durable backing for the registry
    // entry just populated above -- without this, the key above is gone the
    // instant this process restarts, with pending_group_invitations still
    // reading 'accepted' and no way to re-derive it. Hard requirement (see
    // this fn's own doc comment on ORDERING) -- a failure here must abort
    // before the row is marked accepted, not complete silently without it.
    group_key_store::save_group_key_at_generation(
        &owner_user_id,
        recipient_persona_id,
        personal_key_hex,
        &invitation.group_id,
        &crate::auth::registry::key_hex(&group_key),
        &unlocked_at,
        Some(&group_display_name),
        generation,
    )
    .await?;

    // Pin the snapshot and the invitee's own key into this Persona's group.db.
    // A retry after a stop between this and the status UPDATE below finds the
    // same snapshot already pinned and goes on.
    if !already_pinned {
        // The invitee names itself inside the group: a random id of its own,
        // chosen here and never one it was handed (items.id=660 U1).
        let own_member_id = group_signing::new_member_id()?;
        group_member_store::pin_snapshot(
            &mut group_conn,
            &invitation.group_id,
            &snapshot_roster,
            &payload.roster.signature,
            recipient_persona_id,
            &own_member_id,
            own_epoch,
            &own_public_key,
            invitation_id,
            &crate::providers::utils::now(),
        )
        .await?;
    }
    drop(group_conn);

    sqlx::query(
        "UPDATE pending_group_invitations
         SET status = 'accepted', responded_at = ?
         WHERE id = ?",
    )
    .bind(crate::providers::utils::now())
    .bind(invitation_id)
    .execute(&mut *conn)
    .await?;

    // items.id=287 "app-start" pull cadence, per-group: the registry starts
    // empty at process boot (nothing is unlocked before login), so a
    // literal process-boot pull would find nothing to poll. The moment that
    // actually matters is right here -- a group's key just became resident
    // for the first time this session. main.rs's periodic timer covers the
    // steady-state case; this covers the immediate one. Best-effort, same
    // as every other push/pull call site -- a sync failure must not turn
    // an otherwise-successful accept_invitation into an Err.
    let group_key_hex = crate::auth::registry::key_hex(&group_key);
    // The sync settings are in the recipient's encrypted integration_keys.db
    // (items.id=661): the engine needs the account's id and DATA key, which
    // are the owner id resolved above and `personal_key_hex`. The group key
    // above is a different key.
    let sync_ctx = crate::group_sync::settings_store::GroupSyncCtx {
        user_id: &owner_user_id,
        data_key_hex: personal_key_hex,
    };
    if let Err(e) = crate::group_sync::engine::pull_if_newer(
        &sync_ctx,
        recipient_persona_id,
        &invitation.group_id,
        &group_key_hex,
    )
    .await
    {
        log::warn!(
            "accept_invitation: post-accept pull failed for persona={recipient_persona_id} \
             group={}: {e}",
            invitation.group_id
        );
    }
    if let Err(e) = crate::group_sync::engine::pull_permissions_if_newer(
        &sync_ctx,
        recipient_persona_id,
        &invitation.group_id,
        &group_key_hex,
    )
    .await
    {
        log::warn!(
            "accept_invitation: post-accept permissions pull failed for \
             persona={recipient_persona_id} group={}: {e}",
            invitation.group_id
        );
    }

    Ok(())
}

/// Withdraw every invitation of `group_id` that nobody has answered
/// (items.id=1073, decisions.id=1005 point 4, D6). Called for the admin of the
/// group before it closes the group, and before an admin who is alone leaves:
/// an invitation still open would let someone join a group with no admin.
///
/// The invitation's status becomes 'declined', the one status that stops an
/// accept (the table's CHECK allows only pending, accepted and declined, and no
/// migration is made). `responded_at` stays NULL, so a withdrawn invitation can
/// be told from one the invitee declined. The admin's own 'invited:' row for it
/// is taken back (`forget_invited`). The group.db side goes first, so a failure
/// part way leaves the invitations pending and the call can simply be made again.
/// Invitations already accepted are not touched. Returns how many were withdrawn.
pub(crate) async fn withdraw_open_invitations(
    pool: &sqlx::SqlitePool,
    admin_persona_id: &str,
    group_id: &str,
    group_key_hex: &str,
) -> Result<usize, GroupInvitationError> {
    let mut conn = pool.acquire().await?;
    let ids: Vec<(String,)> = sqlx::query_as(
        "SELECT id FROM pending_group_invitations WHERE group_id = ? AND status = 'pending'",
    )
    .bind(group_id)
    .fetch_all(&mut *conn)
    .await?;
    if ids.is_empty() {
        return Ok(0);
    }
    let mut group_conn =
        group_store::open_group_db(admin_persona_id, group_id, group_key_hex).await?;
    for (id,) in &ids {
        group_member_store::forget_invited(&mut group_conn, id).await?;
    }
    sqlx::query(
        "UPDATE pending_group_invitations SET status = 'declined'
         WHERE group_id = ? AND status = 'pending'",
    )
    .bind(group_id)
    .execute(&mut *conn)
    .await?;
    Ok(ids.len())
}

/// Decline a pending invitation. No decryption -- just a status update.
#[allow(dead_code)] // items.id=284: ahead of its first real caller (invite-UI item, not yet scoped)
pub async fn decline_invitation(
    pool: &sqlx::SqlitePool,
    invitation_id: &str,
    recipient_persona_id: &str,
) -> Result<(), GroupInvitationError> {
    let mut conn = pool.acquire().await?;
    // fetch_pending_invitation's NotFound/NotPending distinction applies
    // identically here -- reused rather than duplicating the same
    // SELECT-and-classify logic for a second time.
    fetch_pending_invitation(invitation_id, recipient_persona_id, &mut conn).await?;

    sqlx::query(
        "UPDATE pending_group_invitations
         SET status = 'declined', responded_at = ?
         WHERE id = ?",
    )
    .bind(crate::providers::utils::now())
    .bind(invitation_id)
    .execute(&mut *conn)
    .await?;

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
    use sqlx::Column;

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

    /// Creates a user + one persona owned by that user, returning
    /// (user_id, persona_id, sharing_private_key). Mirrors user_store.rs /
    /// persona_store.rs test fixture conventions.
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

    #[tokio::test]
    async fn round_trip_accept_populates_group_key_registry() {
        let _env = setup().await;
        let pool = &_env.pool;
        let (_sender_user, sender_persona, _) = make_user_with_persona(pool, "Alice", 0x11).await;
        let (_recipient_user, recipient_persona, recipient_private_key) =
            make_user_with_persona(pool, "Bob", 0x22).await;

        let group_id = "group-1";
        let group_key = [0x99u8; kdf::MASTER_KEY_LEN];

        let invitation_id = send_invitation_for_test(
            pool,
            &recipient_persona,
            group_id,
            "Family Documents",
            &sender_persona,
            &group_key,
        )
        .await
        .expect("send_invitation must succeed");

        let pending = list_pending_invitations(pool, &recipient_persona, &recipient_private_key)
            .await
            .expect("list_pending_invitations must succeed");
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].id, invitation_id);
        assert_eq!(
            pending[0].group_display_name.as_deref(),
            Some("Family Documents")
        );
        assert_eq!(
            pending[0].sender_label.as_deref(),
            Some(sender_persona.as_str())
        );

        let registry = GroupKeyRegistry::default();
        accept_invitation(
            pool,
            &invitation_id,
            &recipient_persona,
            &recipient_private_key,
            &registry,
            PERSONAL_KEY_HEX,
        )
        .await
        .expect("accept_invitation must succeed");

        let stored_key = registry
            .with_key(&recipient_persona, group_id, |k| k.group_key)
            .await;
        assert_eq!(stored_key, Some(group_key));

        // Accepted invitation must no longer show up as pending.
        let pending_after =
            list_pending_invitations(pool, &recipient_persona, &recipient_private_key)
                .await
                .expect("list_pending_invitations must succeed");
        assert!(pending_after.is_empty());
    }

    #[tokio::test]
    async fn accept_invitation_durably_persists_the_group_key_to_personal_db() {
        // items.id=290, decisions.id=718: the whole point of the durable
        // write -- prove it actually lands in personal.db's group_keys
        // table, not just the in-memory registry.
        let _env = setup().await;
        let pool = &_env.pool;
        let (_sender_user, sender_persona, _) = make_user_with_persona(pool, "Alice", 0xA1).await;
        let (recipient_user, recipient_persona, recipient_private_key) =
            make_user_with_persona(pool, "Bob", 0xA2).await;

        let group_id = "group-durable-1";
        let group_key = [0xE1u8; kdf::MASTER_KEY_LEN];

        let invitation_id = send_invitation_for_test(
            pool,
            &recipient_persona,
            group_id,
            "Durable Test Group",
            &sender_persona,
            &group_key,
        )
        .await
        .expect("send_invitation must succeed");

        let registry = GroupKeyRegistry::default();
        accept_invitation(
            pool,
            &invitation_id,
            &recipient_persona,
            &recipient_private_key,
            &registry,
            PERSONAL_KEY_HEX,
        )
        .await
        .expect("accept_invitation must succeed");

        let rows = crate::persistence::group_key_store::list_group_keys(
            &recipient_user,
            &recipient_persona,
            PERSONAL_KEY_HEX,
        )
        .await
        .expect("list_group_keys must succeed");

        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].group_id, group_id);
        assert_eq!(
            rows[0].group_key_hex,
            crate::auth::registry::key_hex_plain(&group_key)
        );
        // items.id=661: the group's name is durable in the Persona's
        // encrypted personal.db once the invitation is accepted.
        assert_eq!(rows[0].group_display_name, "Durable Test Group");
    }

    /// items.id=661: the name and label are inside the ciphertext. The
    /// shared.db row has no column for either, and a distinctive name and label
    /// appear nowhere in it, in plaintext or hex.
    #[tokio::test]
    async fn the_name_and_label_are_not_in_any_plaintext_column() {
        let _env = setup().await;
        let pool = &_env.pool;
        let (_s, sender_persona, _) = make_user_with_persona(pool, "Alice", 0xB1).await;
        let (_r, recipient_persona, _) = make_user_with_persona(pool, "Bob", 0xB2).await;

        let invitation_id = send_invitation_for_test(
            pool,
            &recipient_persona,
            "group-9",
            "SENTINEL-GROUP-NAME",
            "SENTINEL-SENDER-LABEL",
            &[0x42u8; kdf::MASTER_KEY_LEN],
        )
        .await
        .unwrap();
        let _ = sender_persona;

        let columns: Vec<(i64, String, String, i64, Option<String>, i64)> =
            sqlx::query_as("PRAGMA table_info(pending_group_invitations)")
                .fetch_all(pool)
                .await
                .unwrap();
        let names: Vec<&str> = columns.iter().map(|c| c.1.as_str()).collect();
        assert!(!names.contains(&"group_display_name"), "{names:?}");
        assert!(!names.contains(&"sender_label"), "{names:?}");

        let row = sqlx::query("SELECT * FROM pending_group_invitations WHERE id = ?")
            .bind(&invitation_id)
            .fetch_one(pool)
            .await
            .unwrap();
        for c in sqlx::Row::columns(&row) {
            let text: Option<String> = sqlx::Row::try_get(&row, c.ordinal()).ok();
            if let Some(text) = text {
                assert!(!text.contains("SENTINEL"), "column {} leaks", c.name());
                // Hex of the plaintext would also be a leak.
                assert!(!text.contains(&hex_encode(b"SENTINEL-GROUP-NAME")));
            }
        }
    }

    /// A row this install cannot open still lists, with no text.
    #[tokio::test]
    async fn an_invitation_that_cannot_be_opened_lists_without_its_text() {
        let _env = setup().await;
        let pool = &_env.pool;
        let (_s, sender_persona, _) = make_user_with_persona(pool, "Alice", 0xB3).await;
        let (_r, recipient_persona, _) = make_user_with_persona(pool, "Bob", 0xB4).await;
        send_invitation_for_test(
            pool,
            &recipient_persona,
            "group-10",
            "Hidden Name",
            &sender_persona,
            &[0x43u8; kdf::MASTER_KEY_LEN],
        )
        .await
        .unwrap();

        let stranger = StaticSecret::from([0x5au8; 32]);
        let listed = list_pending_invitations(pool, &recipient_persona, &stranger)
            .await
            .unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].group_display_name, None);
        assert_eq!(listed[0].sender_label, None);
    }

    /// The old format (a bare 32-byte key) is not accepted: nothing parses it
    /// as an invitation, and the row stays pending.
    #[tokio::test]
    async fn a_bare_key_envelope_is_refused_and_leaves_the_row_pending() {
        let _env = setup().await;
        let pool = &_env.pool;
        let (_s, sender_persona, _) = make_user_with_persona(pool, "Alice", 0xB5).await;
        let (_r, recipient_persona, recipient_private_key) =
            make_user_with_persona(pool, "Bob", 0xB6).await;
        let invitation_id = send_invitation_for_test(
            pool,
            &recipient_persona,
            "group-11",
            "X",
            &sender_persona,
            &[0x44u8; kdf::MASTER_KEY_LEN],
        )
        .await
        .unwrap();

        // Replace the stored envelope with one holding just the key.
        let public = x25519_dalek::PublicKey::from(&recipient_private_key);
        let legacy = sharing_keypair::encrypt_to_public_key(
            public.as_bytes(),
            &[0x44u8; kdf::MASTER_KEY_LEN],
        )
        .unwrap();
        sqlx::query("UPDATE pending_group_invitations SET encrypted_group_key = ? WHERE id = ?")
            .bind(hex_encode(&legacy))
            .bind(&invitation_id)
            .execute(pool)
            .await
            .unwrap();

        let registry = GroupKeyRegistry::default();
        let result = accept_invitation(
            pool,
            &invitation_id,
            &recipient_persona,
            &recipient_private_key,
            &registry,
            PERSONAL_KEY_HEX,
        )
        .await;
        assert!(
            matches!(result, Err(GroupInvitationError::Envelope(_))),
            "{result:?}"
        );
        let pending = list_pending_invitations(pool, &recipient_persona, &recipient_private_key)
            .await
            .unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].group_display_name, None);
    }

    #[tokio::test]
    async fn decline_updates_status_without_touching_registry() {
        let _env = setup().await;
        let pool = &_env.pool;
        let (_sender_user, sender_persona, _) = make_user_with_persona(pool, "Alice", 0x33).await;
        let (_recipient_user, recipient_persona, recipient_private_key) =
            make_user_with_persona(pool, "Bob", 0x44).await;

        let group_key = [0x77u8; kdf::MASTER_KEY_LEN];
        let invitation_id = send_invitation_for_test(
            pool,
            &recipient_persona,
            "group-2",
            "Business Docs",
            &sender_persona,
            &group_key,
        )
        .await
        .expect("send_invitation must succeed");

        decline_invitation(pool, &invitation_id, &recipient_persona)
            .await
            .expect("decline_invitation must succeed");

        let registry = GroupKeyRegistry::default();
        assert!(!registry.is_occupied(&recipient_persona, "group-2").await);

        let pending = list_pending_invitations(pool, &recipient_persona, &recipient_private_key)
            .await
            .expect("list_pending_invitations must succeed");
        assert!(
            pending.is_empty(),
            "declined invitation must not be pending"
        );
    }

    #[tokio::test]
    async fn tampered_envelope_fails_with_decryption_failed_and_leaves_row_pending() {
        let _env = setup().await;
        let pool = &_env.pool;
        let (_sender_user, sender_persona, _) = make_user_with_persona(pool, "Alice", 0x55).await;
        let (_recipient_user, recipient_persona, recipient_private_key) =
            make_user_with_persona(pool, "Bob", 0x66).await;

        let group_key = [0x88u8; kdf::MASTER_KEY_LEN];
        let invitation_id = send_invitation_for_test(
            pool,
            &recipient_persona,
            "group-3",
            "Tampered Group",
            &sender_persona,
            &group_key,
        )
        .await
        .expect("send_invitation must succeed");

        // Flip a bit inside the stored hex-encoded envelope.
        let mut conn = pool.acquire().await.unwrap();
        let (encrypted_hex,): (String,) = sqlx::query_as(
            "SELECT encrypted_group_key FROM pending_group_invitations WHERE id = ?",
        )
        .bind(&invitation_id)
        .fetch_one(&mut *conn)
        .await
        .unwrap();
        let mut bytes = hex_decode("test", &encrypted_hex).unwrap();
        // A byte inside the sealed ciphertext (the signature is the last 64).
        let inside_ciphertext = bytes.len() - 64 - 1;
        bytes[inside_ciphertext] ^= 0xFF;
        sqlx::query("UPDATE pending_group_invitations SET encrypted_group_key = ? WHERE id = ?")
            .bind(hex_encode(&bytes))
            .bind(&invitation_id)
            .execute(&mut *conn)
            .await
            .unwrap();

        let registry = GroupKeyRegistry::default();
        let result = accept_invitation(
            pool,
            &invitation_id,
            &recipient_persona,
            &recipient_private_key,
            &registry,
            PERSONAL_KEY_HEX,
        )
        .await;

        assert!(
            matches!(
                result,
                Err(GroupInvitationError::Envelope(EnvelopeError::Sharing(
                    SharingKeypairError::DecryptionFailed
                )))
            ),
            "expected DecryptionFailed, got {result:?}"
        );

        // Row must still be pending -- accept must not have mutated it.
        let pending = list_pending_invitations(pool, &recipient_persona, &recipient_private_key)
            .await
            .expect("list_pending_invitations must succeed");
        assert_eq!(pending.len(), 1, "tampered accept must leave row pending");
        assert!(!registry.is_occupied(&recipient_persona, "group-3").await);
    }

    #[tokio::test]
    async fn ambiguous_persona_ownership_is_rejected_not_silently_resolved() {
        let _env = setup().await;
        let pool = &_env.pool;
        let (_sender_user, sender_persona, _) = make_user_with_persona(pool, "Alice", 0x77).await;
        let (_recipient_user, recipient_persona, _) =
            make_user_with_persona(pool, "Bob", 0x88).await;

        // Prove the schema-reachable multi-owner case is actually exercised,
        // not just asserted in a comment: add a second user to the
        // recipient persona via the existing (currently uncalled-by-any-
        // command) persona_store::add_user_to_persona.
        let second_user_id = uuid::Uuid::new_v4().to_string();
        let master_key = [0x99u8; kdf::MASTER_KEY_LEN];
        let (_priv, pub_key) =
            sharing_keypair::derive_sharing_keypair(&master_key, &second_user_id, 1);
        crate::auth::user_store::create_user(
            pool,
            &second_user_id,
            "Carol",
            "user",
            false,
            b"another-salt",
            1024,
            1,
            1,
            pub_key.as_bytes(),
        )
        .await
        .expect("create_user must succeed");
        persona_store::add_user_to_persona(pool, &second_user_id, &recipient_persona)
            .await
            .expect("add_user_to_persona must succeed");

        let group_key = [0xAAu8; kdf::MASTER_KEY_LEN];
        let result = send_invitation_for_test(
            pool,
            &recipient_persona,
            "group-4",
            "Ambiguous Group",
            &sender_persona,
            &group_key,
        )
        .await;

        assert!(
            matches!(
                result,
                Err(GroupInvitationError::PersonaOwnershipAmbiguous(_))
            ),
            "expected PersonaOwnershipAmbiguous, got {result:?}"
        );
    }

    #[tokio::test]
    async fn accept_unknown_invitation_id_is_not_found() {
        let _env = setup().await;
        let pool = &_env.pool;
        let (_user, persona_id, private_key) = make_user_with_persona(pool, "Solo", 0xBB).await;
        let registry = GroupKeyRegistry::default();

        let result = accept_invitation(
            pool,
            "nonexistent-id",
            &persona_id,
            &private_key,
            &registry,
            PERSONAL_KEY_HEX,
        )
        .await;
        assert!(matches!(result, Err(GroupInvitationError::NotFound(_))));
    }

    #[tokio::test]
    async fn accept_already_accepted_invitation_is_not_pending() {
        let _env = setup().await;
        let pool = &_env.pool;
        let (_sender_user, sender_persona, _) = make_user_with_persona(pool, "Alice", 0xCC).await;
        let (_recipient_user, recipient_persona, recipient_private_key) =
            make_user_with_persona(pool, "Bob", 0xDD).await;

        let group_key = [0x11u8; kdf::MASTER_KEY_LEN];
        let invitation_id = send_invitation_for_test(
            pool,
            &recipient_persona,
            "group-5",
            "Twice",
            &sender_persona,
            &group_key,
        )
        .await
        .expect("send_invitation must succeed");

        let registry = GroupKeyRegistry::default();
        accept_invitation(
            pool,
            &invitation_id,
            &recipient_persona,
            &recipient_private_key,
            &registry,
            PERSONAL_KEY_HEX,
        )
        .await
        .expect("first accept must succeed");

        let second = accept_invitation(
            pool,
            &invitation_id,
            &recipient_persona,
            &recipient_private_key,
            &registry,
            PERSONAL_KEY_HEX,
        )
        .await;
        assert!(matches!(
            second,
            Err(GroupInvitationError::NotPending(_, _))
        ));
    }

    #[test]
    fn hex_decode_rejects_odd_length() {
        let result = hex_decode("inv-1", "abc");
        assert!(matches!(
            result,
            Err(GroupInvitationError::CorruptStoredEnvelope(_))
        ));
    }

    #[test]
    fn hex_decode_rejects_non_hex_characters() {
        let result = hex_decode("inv-1", "zzzz");
        assert!(matches!(
            result,
            Err(GroupInvitationError::CorruptStoredEnvelope(_))
        ));
    }

    #[test]
    fn hex_decode_round_trips_with_hex_encode() {
        let original = vec![0x00, 0xFF, 0x42, 0xAB, 0xCD];
        let encoded = hex_encode(&original);
        let decoded = hex_decode("inv-1", &encoded).unwrap();
        assert_eq!(decoded, original);
    }

    // -- items.id=659 step 4: the signed invitation round trip ----------------

    const ALICE_DEK: [u8; 32] = [0xA1u8; 32];
    const BOB_DEK: [u8; 32] = [0xB2u8; 32];

    struct Admin {
        user_id: String,
        persona_id: String,
        group_id: String,
        group_key: [u8; kdf::MASTER_KEY_LEN],
    }

    /// Alice, logged in, creates a real group (a real group.db with her as the
    /// admin and a signed roster).
    async fn alice_creates_a_group(pool: &sqlx::SqlitePool) -> Admin {
        let (user_id, persona_id, private) = make_user_with_persona(pool, "Alice", 0xA1).await;
        let key_registry = crate::auth::registry::KeyRegistry::default();
        key_registry
            .replace(crate::auth::registry::UnlockedKey {
                user_id: user_id.clone(),
                data_key: ALICE_DEK,
                key_epoch: 1,
                sharing_private_key: private.to_bytes(),
                unlocked_at: crate::providers::utils::now(),
            })
            .await;
        let group_registry = GroupKeyRegistry::default();
        let group_id = crate::auth::group_creation::create_group(
            pool,
            &persona_id,
            "Family",
            "Alice",
            &group_registry,
            &key_registry,
        )
        .await
        .expect("create_group must succeed");
        let group_key = group_registry
            .with_key(&persona_id, &group_id, |k| k.group_key)
            .await
            .unwrap();
        Admin {
            user_id,
            persona_id,
            group_id,
            group_key,
        }
    }

    fn alice<'a>(a: &'a Admin) -> Inviter<'a> {
        Inviter {
            persona_id: &a.persona_id,
            dek: &ALICE_DEK,
            key_epoch: 1,
        }
    }

    async fn member_id_of(persona_id: &str, group_id: &str, group_key: &[u8; 32]) -> String {
        let mut conn = group_store::open_group_db(
            persona_id,
            group_id,
            &crate::auth::registry::key_hex(group_key),
        )
        .await
        .unwrap();
        group_member_store::self_member(&mut conn)
            .await
            .unwrap()
            .expect("a joined Persona has a self row")
            .0
    }

    async fn members_of(
        persona_id: &str,
        group_id: &str,
        group_key: &[u8; 32],
    ) -> Vec<group_member_store::Member> {
        let mut conn = group_store::open_group_db(
            persona_id,
            group_id,
            &crate::auth::registry::key_hex(group_key),
        )
        .await
        .unwrap();
        group_member_store::list_members(&mut conn).await.unwrap()
    }

    #[tokio::test]
    async fn the_admin_invites_the_invitee_accepts_and_both_group_dbs_agree() {
        let _env = setup().await;
        let pool = &_env.pool;
        let a = alice_creates_a_group(pool).await;
        let (bob_user, bob, bob_private) = make_user_with_persona(pool, "Bob", 0xB2).await;

        let inv = send_invitation(
            pool,
            &alice(&a),
            &bob,
            &a.group_id,
            "Family",
            "Alice",
            &a.group_key,
        )
        .await
        .expect("the admin may invite");

        // Alice's side: Bob is 'invited', with no key yet.
        let alice_view = members_of(&a.persona_id, &a.group_id, &a.group_key).await;
        let alice_mid = member_id_of(&a.persona_id, &a.group_id, &a.group_key).await;
        assert_eq!(alice_view.len(), 2);
        let invited = alice_view
            .iter()
            .find(|m| m.local_persona_id.as_deref() == Some(bob.as_str()))
            .unwrap();
        // It has no member id yet: the invitee picks its own when it joins.
        assert_eq!(invited.member_id, format!("invited:{inv}"));
        assert_eq!(invited.status, group_member_store::MemberStatus::Invited);
        assert_eq!(invited.signing_public_key, None);
        assert_eq!(invited.invitation_id.as_deref(), Some(inv.as_str()));
        assert_eq!(invited.added_by_member_id, alice_mid);

        // Bob accepts.
        let registry = GroupKeyRegistry::default();
        accept_invitation(
            pool,
            &inv,
            &bob,
            &bob_private,
            &registry,
            &crate::auth::registry::key_hex_plain(&BOB_DEK),
        )
        .await
        .expect("accept must succeed");

        // Bob's side: Alice pinned as the admin with her real key, himself active.
        let bob_view = members_of(&bob, &a.group_id, &a.group_key).await;
        assert_eq!(bob_view.len(), 2);
        let alice_row = bob_view.iter().find(|m| m.member_id == alice_mid).unwrap();
        assert!(alice_row.is_admin && !alice_row.verified);
        assert_eq!(
            alice_row.signing_public_key,
            Some(
                group_signing::public_key(&ALICE_DEK, &a.group_id, &a.persona_id, &a.user_id, 1)
                    .unwrap()
            )
        );
        let own = bob_view
            .iter()
            .find(|m| m.local_persona_id.as_deref() == Some(bob.as_str()))
            .unwrap();
        // Bob chose his own id: random, his, and neither Alice's nor his Persona id.
        assert!(group_signing::is_member_id(&own.member_id));
        assert_ne!(own.member_id, alice_mid);
        assert_ne!(own.member_id, bob);
        // Nothing Bob holds about the group names a Persona: Alice's row carries
        // her member id and no local Persona (Bob does not know it).
        assert_eq!(alice_row.local_persona_id, None);
        assert!(bob_view
            .iter()
            .all(|m| m.member_id != a.persona_id && m.added_by_member_id != a.persona_id));
        assert_eq!(own.status, group_member_store::MemberStatus::Active);
        assert!(!own.is_admin);
        assert_eq!(
            own.signing_public_key,
            Some(group_signing::public_key(&BOB_DEK, &a.group_id, &bob, &bob_user, 1).unwrap())
        );
        // He holds the roster's generation, and the invitation is accepted.
        let mut conn = group_store::open_group_db(
            &bob,
            &a.group_id,
            &crate::auth::registry::key_hex(&a.group_key),
        )
        .await
        .unwrap();
        assert_eq!(
            group_member_store::roster_state(&mut conn)
                .await
                .unwrap()
                .unwrap()
                .generation,
            1
        );
        let status: String =
            sqlx::query_scalar("SELECT status FROM pending_group_invitations WHERE id = ?")
                .bind(&inv)
                .fetch_one(pool)
                .await
                .unwrap();
        assert_eq!(status, "accepted");
    }

    /// items.id=659 step 5: a group.db that already pins another roster
    /// refuses the invitation BEFORE the group key reaches the registry or
    /// personal.db, so a refused invitation leaves neither behind.
    #[tokio::test]
    async fn a_different_roster_already_pinned_refuses_before_any_key_is_kept() {
        let _env = setup().await;
        let pool = &_env.pool;
        let a = alice_creates_a_group(pool).await;
        let (bob_user, bob, bob_private) = make_user_with_persona(pool, "Bob", 0xB2).await;
        let inv = send_invitation(pool, &alice(&a), &bob, &a.group_id, "F", "A", &a.group_key)
            .await
            .unwrap();
        // Bob's group.db for this group already holds a roster signed by someone else.
        let mut conn = group_store::open_group_db(
            &bob,
            &a.group_id,
            &crate::auth::registry::key_hex(&a.group_key),
        )
        .await
        .unwrap();
        let other = group_signing::new_member_id().unwrap();
        let other_key =
            group_signing::signing_key(&BOB_DEK, &a.group_id, "x", &bob_user, 1).unwrap();
        group_member_store::seed_creator(&mut conn, &a.group_id, "x", &other, 1, &other_key, "t")
            .await
            .unwrap();
        drop(conn);

        let registry = GroupKeyRegistry::default();
        let err = accept_invitation(
            pool,
            &inv,
            &bob,
            &bob_private,
            &registry,
            &crate::auth::registry::key_hex_plain(&BOB_DEK),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, GroupInvitationError::RosterRejected(_, _)),
            "{err:?}"
        );
        assert!(
            !registry.is_occupied(&bob, &a.group_id).await,
            "no key in the registry"
        );
        assert!(
            group_key_store::get_group_key(
                &bob_user,
                &bob,
                &crate::auth::registry::key_hex_plain(&BOB_DEK),
                &a.group_id
            )
            .await
            .unwrap()
            .is_none(),
            "no key saved to personal.db"
        );
        let status: String =
            sqlx::query_scalar("SELECT status FROM pending_group_invitations WHERE id = ?")
                .bind(&inv)
                .fetch_one(pool)
                .await
                .unwrap();
        assert_eq!(status, "pending");
    }

    /// items.id=659 step 5: what a group made before signed rosters (a group.db
    /// with documents and no admin row) can still do. It keeps working as a
    /// local store, and it is never given an admin, so it cannot invite, and
    /// nothing in it syncs. There is no migration: such a group is recreated.
    #[tokio::test]
    async fn a_group_with_no_admin_row_keeps_its_documents_but_cannot_invite() {
        let _env = setup().await;
        let pool = &_env.pool;
        let (_u, dave, _) = make_user_with_persona(pool, "Dave", 0xD4).await;
        let (_c_user, carol, _) = make_user_with_persona(pool, "Carol", 0xC3).await;
        let group_id = "group-before-signed-rosters";
        let key = [0x66u8; 32];
        let key_hex = crate::auth::registry::key_hex(&key);
        let doc = group_store::create_document(&dave, group_id, &key_hex, &dave, "Old", "text")
            .await
            .unwrap();
        // A plain id: there is no member id to bind it to.
        assert!(!group_signing::is_member_id(doc.split('-').next().unwrap()));
        let mut conn = group_store::open_group_db(&dave, group_id, &key_hex)
            .await
            .unwrap();
        assert!(group_member_store::admin_member(&mut conn)
            .await
            .unwrap()
            .is_none());
        assert!(group_member_store::roster_state(&mut conn)
            .await
            .unwrap()
            .is_none());
        drop(conn);
        let as_dave = Inviter {
            persona_id: &dave,
            dek: &[0xD4u8; 32],
            key_epoch: 1,
        };
        let refused = send_invitation(pool, &as_dave, &carol, group_id, "F", "Dave", &key).await;
        assert!(
            matches!(refused, Err(GroupInvitationError::NotGroupAdmin(_))),
            "{refused:?}"
        );
        // The local document is still there and still editable.
        group_store::update_document(&dave, group_id, &key_hex, &doc, "edited")
            .await
            .unwrap();
    }

    /// items.id=659 step 6: the admin's own key changes (a password change or a
    /// key rotation). The successor is recorded, the roster moves to the new admin
    /// epoch and is re-signed with the new key, and the admin can invite again at
    /// the new epoch (and not at the old one). A member who joins then pins the
    /// new admin key from the roster the invitation carries.
    #[tokio::test]
    async fn the_admin_can_invite_again_after_its_own_key_changes() {
        let _env = setup().await;
        let pool = &_env.pool;
        let a = alice_creates_a_group(pool).await;
        let (_bob_user, bob, bob_private) = make_user_with_persona(pool, "Bob", 0xB2).await;
        let (_carol_user, carol, _) = make_user_with_persona(pool, "Carol", 0xC3).await;

        let recorded = crate::auth::group_key_successor::record_for_group(
            &a.user_id,
            &a.persona_id,
            &a.group_id,
            &crate::auth::registry::key_hex(&a.group_key),
            &ALICE_DEK,
            &ALICE_DEK,
            1,
            2,
        )
        .await
        .expect("the successor is recorded");
        assert!(recorded);

        // The old epoch is no longer the admin's.
        let stale =
            send_invitation(pool, &alice(&a), &bob, &a.group_id, "F", "A", &a.group_key).await;
        assert!(
            matches!(
                stale,
                Err(GroupInvitationError::AdminKeyEpochChanged { .. })
            ),
            "{stale:?}"
        );
        // The new one is, and the invitation carries a roster the invitee accepts.
        let at_two = Inviter {
            persona_id: &a.persona_id,
            dek: &ALICE_DEK,
            key_epoch: 2,
        };
        let inv = send_invitation(pool, &at_two, &bob, &a.group_id, "F", "A", &a.group_key)
            .await
            .expect("the admin invites at its new epoch");
        accept_invitation(
            pool,
            &inv,
            &bob,
            &bob_private,
            &GroupKeyRegistry::default(),
            &crate::auth::registry::key_hex_plain(&BOB_DEK),
        )
        .await
        .expect("a roster at the new admin epoch is accepted");
        let mut conn = group_store::open_group_db(
            &bob,
            &a.group_id,
            &crate::auth::registry::key_hex(&a.group_key),
        )
        .await
        .unwrap();
        let state = group_member_store::roster_state(&mut conn)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(state.admin_epoch, 2);
        assert_eq!(state.generation, 2, "the re-sign moved the generation");
        let admin = group_member_store::admin_member(&mut conn)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(admin.key_epoch, 2);
        assert_eq!(
            admin.signing_public_key,
            Some(
                group_signing::public_key(&ALICE_DEK, &a.group_id, &a.persona_id, &a.user_id, 2)
                    .unwrap()
            )
        );
        let _ = carol;
    }

    /// A group made before signed rosters has no member identity: a key change
    /// records nothing for it and does not fail.
    #[tokio::test]
    async fn a_key_change_leaves_a_group_with_no_member_identity_alone() {
        let _env = setup().await;
        let pool = &_env.pool;
        let (user, dave, _) = make_user_with_persona(pool, "Dave", 0xD4).await;
        let dek = [0xD4u8; 32];
        let group_key = [0x66u8; 32];
        group_key_store::save_group_key_at_generation(
            &user,
            &dave,
            &crate::auth::registry::key_hex_plain(&dek),
            "old-group",
            &crate::auth::registry::key_hex(&group_key),
            &crate::providers::utils::now(),
            Some("Old"),
            1,
        )
        .await
        .unwrap();
        group_store::create_document(
            &dave,
            "old-group",
            &crate::auth::registry::key_hex(&group_key),
            &dave,
            "Doc",
            "x",
        )
        .await
        .unwrap();
        let recorded = crate::auth::group_key_successor::record_for_group(
            &user,
            &dave,
            "old-group",
            &crate::auth::registry::key_hex(&group_key),
            &dek,
            &dek,
            1,
            2,
        )
        .await
        .unwrap();
        assert!(!recorded, "no member identity, nothing recorded");
    }

    /// A successor is only made for the key the old data key really derives, and
    /// only for the Persona the group.db says it is.
    #[tokio::test]
    async fn a_successor_is_refused_for_a_key_that_is_not_the_pinned_one() {
        let _env = setup().await;
        let pool = &_env.pool;
        let a = alice_creates_a_group(pool).await;
        let key_hex = crate::auth::registry::key_hex(&a.group_key);
        // The wrong old data key: derives another key than the one pinned.
        let wrong = crate::auth::group_key_successor::record_for_group(
            &a.user_id,
            &a.persona_id,
            &a.group_id,
            &key_hex,
            &[0x13u8; 32],
            &ALICE_DEK,
            1,
            2,
        )
        .await;
        // items.id=1069 T4 (Duet task 131, mutation M21): it is this install's
        // own check that refuses it, before any statement is signed. Without it
        // apply_successor would still refuse the statement (its signature fails
        // against the pinned key), so only the reason tells the two apart.
        let reason = wrong
            .expect_err("a key that is not the pinned one")
            .to_string();
        assert_eq!(
            reason, "the key the old data key derives is not the one pinned for this member",
            "{reason}"
        );
        let mut conn = group_store::open_group_db(&a.persona_id, &a.group_id, &key_hex)
            .await
            .unwrap();
        assert!(
            group_member_store::list_successors(&mut conn, &a.group_id)
                .await
                .unwrap()
                .is_empty(),
            "no statement was recorded"
        );
        drop(conn);
        // Opened as a Persona that is not the one the group.db's identity names.
        let (_u, other, _) = make_user_with_persona(pool, "Other", 0xE5).await;
        let mut conn = group_store::open_group_db(&other, &a.group_id, &key_hex)
            .await
            .unwrap();
        sqlx::query("INSERT INTO group_self (id, persona_id, member_id) VALUES (1, ?, ?)")
            .bind("someone-else")
            .bind(group_signing::new_member_id().unwrap())
            .execute(&mut conn)
            .await
            .unwrap();
        drop(conn);
        let skipped = crate::auth::group_key_successor::record_for_group(
            &a.user_id,
            &other,
            &a.group_id,
            &key_hex,
            &ALICE_DEK,
            &ALICE_DEK,
            1,
            2,
        )
        .await
        .unwrap();
        assert!(!skipped);
    }

    #[tokio::test]
    async fn a_persona_that_is_not_the_admin_cannot_invite() {
        let _env = setup().await;
        let pool = &_env.pool;
        let a = alice_creates_a_group(pool).await;
        let (_bob_user, bob, bob_private) = make_user_with_persona(pool, "Bob", 0xB2).await;
        let (_carol_user, carol, _) = make_user_with_persona(pool, "Carol", 0xC3).await;
        let inv = send_invitation(pool, &alice(&a), &bob, &a.group_id, "F", "A", &a.group_key)
            .await
            .unwrap();
        accept_invitation(
            pool,
            &inv,
            &bob,
            &bob_private,
            &GroupKeyRegistry::default(),
            &crate::auth::registry::key_hex_plain(&BOB_DEK),
        )
        .await
        .unwrap();

        // Bob is a member with the group key and his own group.db, but not the admin.
        let as_bob = Inviter {
            persona_id: &bob,
            dek: &BOB_DEK,
            key_epoch: 1,
        };
        let refused =
            send_invitation(pool, &as_bob, &carol, &a.group_id, "F", "Bob", &a.group_key).await;
        assert!(matches!(
            refused,
            Err(GroupInvitationError::NotGroupAdmin(_))
        ));

        // A Persona with no group.db at all is refused and no file is made.
        let (_d_user, dave, _) = make_user_with_persona(pool, "Dave", 0xD4).await;
        let as_dave = Inviter {
            persona_id: &dave,
            dek: &[0xD4u8; 32],
            key_epoch: 1,
        };
        let refused = send_invitation(
            pool,
            &as_dave,
            &carol,
            &a.group_id,
            "F",
            "Dave",
            &a.group_key,
        )
        .await;
        assert!(matches!(
            refused,
            Err(GroupInvitationError::NotGroupAdmin(_))
        ));
        assert!(!group_store::get_group_db_path(&dave, &a.group_id)
            .unwrap()
            .exists());

        // Nothing was written for Carol.
        let rows: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM pending_group_invitations WHERE recipient_persona_id = ?",
        )
        .bind(&carol)
        .fetch_one(pool)
        .await
        .unwrap();
        assert_eq!(rows, 0);
    }

    #[tokio::test]
    async fn the_admin_with_the_wrong_data_key_or_a_changed_epoch_cannot_invite() {
        let _env = setup().await;
        let pool = &_env.pool;
        let a = alice_creates_a_group(pool).await;
        let (_bob_user, bob, _) = make_user_with_persona(pool, "Bob", 0xB2).await;

        let wrong_dek = Inviter {
            persona_id: &a.persona_id,
            dek: &[0x01u8; 32],
            key_epoch: 1,
        };
        assert!(matches!(
            send_invitation(pool, &wrong_dek, &bob, &a.group_id, "F", "A", &a.group_key).await,
            Err(GroupInvitationError::Signing(
                SigningError::AdminNotInRoster
            ))
        ));
        let new_epoch = Inviter {
            persona_id: &a.persona_id,
            dek: &ALICE_DEK,
            key_epoch: 2,
        };
        assert!(matches!(
            send_invitation(pool, &new_epoch, &bob, &a.group_id, "F", "A", &a.group_key).await,
            Err(GroupInvitationError::AdminKeyEpochChanged {
                pinned: 1,
                current: 2
            })
        ));
        // Neither wrote an invited row.
        assert_eq!(
            members_of(&a.persona_id, &a.group_id, &a.group_key)
                .await
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn inviting_the_same_persona_twice_or_an_active_member_is_refused() {
        let _env = setup().await;
        let pool = &_env.pool;
        let a = alice_creates_a_group(pool).await;
        let (_bob_user, bob, _) = make_user_with_persona(pool, "Bob", 0xB2).await;
        send_invitation(pool, &alice(&a), &bob, &a.group_id, "F", "A", &a.group_key)
            .await
            .unwrap();
        let again =
            send_invitation(pool, &alice(&a), &bob, &a.group_id, "F", "A", &a.group_key).await;
        assert!(matches!(
            again,
            Err(GroupInvitationError::Members(
                MemberStoreError::AlreadyMember(_)
            ))
        ));
        let rows: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM pending_group_invitations WHERE recipient_persona_id = ?",
        )
        .bind(&bob)
        .fetch_one(pool)
        .await
        .unwrap();
        assert_eq!(rows, 1, "the refused second invitation wrote no row");
    }

    /// Put an invitation row for `recipient` holding `payload`, as a hostile or
    /// broken sender could.
    async fn plant_raw(
        pool: &sqlx::SqlitePool,
        recipient: &str,
        recipient_user_fill: u8,
        group_id: &str,
        payload: &[u8],
    ) -> String {
        let _ = recipient_user_fill;
        let mut conn = pool.acquire().await.unwrap();
        let owner = resolve_persona_owner(recipient, &mut conn).await.unwrap();
        let public = sharing_keypair::get_public_key(pool, &owner)
            .await
            .unwrap()
            .unwrap();
        let envelope = sharing_keypair::encrypt_to_public_key(&public, payload).unwrap();
        let id = uuid::Uuid::new_v4().to_string();
        sqlx::query(
            "INSERT INTO pending_group_invitations
             (id, recipient_persona_id, group_id, encrypted_group_key, status, created_at)
             VALUES (?, ?, ?, ?, 'pending', ?)",
        )
        .bind(&id)
        .bind(recipient)
        .bind(group_id)
        .bind(hex_encode(&envelope))
        .bind(crate::providers::utils::now())
        .execute(&mut *conn)
        .await
        .unwrap();
        id
    }

    /// An invitation row whose payload carries `snapshot` and whose wrapper is
    /// the roster admin's own (so the checks of the roster itself are what is
    /// tested), with `tweak` free to damage the wrapper's header first.
    async fn plant_signed(
        pool: &sqlx::SqlitePool,
        recipient: &str,
        row_group: &str,
        snapshot: &RosterSnapshot,
        outer_key: &ed25519_dalek::SigningKey,
        tweak: impl Fn(&mut envelope_signing::Header),
    ) -> String {
        let mut conn = pool.acquire().await.unwrap();
        let owner = resolve_persona_owner(recipient, &mut conn).await.unwrap();
        let public = sharing_keypair::get_public_key(pool, &owner)
            .await
            .unwrap()
            .unwrap();
        let roster = snapshot.to_roster(row_group);
        let mut header = envelope_signing::Header {
            kind: envelope_signing::Kind::Invitation,
            reason: envelope_signing::Reason::None,
            group_id: row_group.to_owned(),
            sender_member_id: snapshot.admin_member_id.clone(),
            sender_epoch: snapshot.admin_epoch,
            generation: 1,
            recipient_tag: envelope_signing::recipient_tag(row_group, recipient),
            roster_hash: envelope_signing::roster_hash(&roster).unwrap(),
            departing_member_id: None,
        };
        tweak(&mut header);
        let payload = payload_with(snapshot.clone());
        let envelope = envelope_signing::seal(&header, &public, &payload, outer_key).unwrap();
        let id = uuid::Uuid::new_v4().to_string();
        sqlx::query(
            "INSERT INTO pending_group_invitations
             (id, recipient_persona_id, group_id, encrypted_group_key, status, created_at)
             VALUES (?, ?, ?, ?, 'pending', ?)",
        )
        .bind(&id)
        .bind(recipient)
        .bind(row_group)
        .bind(hex_encode(&envelope))
        .bind(crate::providers::utils::now())
        .execute(&mut *conn)
        .await
        .unwrap();
        id
    }

    fn snapshot_signed_by(
        group_id: &str,
        admin_persona: &str,
        admin_key: &ed25519_dalek::SigningKey,
        signer: &ed25519_dalek::SigningKey,
        generation: u64,
    ) -> RosterSnapshot {
        use ed25519_dalek::Signer;
        let roster = group_signing::Roster {
            group_id: group_id.to_owned(),
            generation,
            admin_member_id: admin_persona.to_owned(),
            admin_epoch: 1,
            entries: vec![group_signing::RosterEntry {
                member_id: admin_persona.to_owned(),
                key_epoch: 1,
                status: group_signing::RosterStatus::Active,
                is_admin: true,
                public_key: admin_key.verifying_key().to_bytes(),
            }],
        };
        let sig = signer.sign(&roster.canonical_bytes().unwrap()).to_bytes();
        RosterSnapshot::from_roster(&roster, sig)
    }

    fn payload_with(roster: RosterSnapshot) -> Vec<u8> {
        encode_invitation(&InvitationPayload {
            group_key: [0x77u8; 32],
            group_display_name: "G".into(),
            sender_label: "L".into(),
            roster,
        })
        .unwrap()
        .to_vec()
    }

    #[tokio::test]
    async fn an_invitation_whose_roster_does_not_verify_is_refused_and_writes_nothing() {
        let _env = setup().await;
        let pool = &_env.pool;
        let (_bob_user, bob, bob_private) = make_user_with_persona(pool, "Bob", 0xB2).await;
        let gid = "group-hostile";
        const MALLORY: &str = "dddddddddddddddddddddddddddddddd";
        let admin = group_signing::signing_key(&[1u8; 32], gid, "mallory", "mu", 1).unwrap();
        let other = group_signing::signing_key(&[2u8; 32], gid, "eve", "eu", 1).unwrap();

        let cases: Vec<(&str, RosterSnapshot, &str)> = vec![
            (
                "signed by a key that is not the admin entry's",
                snapshot_signed_by(gid, MALLORY, &admin, &other, 1),
                gid,
            ),
            (
                "a roster made for another group",
                snapshot_signed_by("another-group", MALLORY, &admin, &admin, 1),
                gid,
            ),
            (
                "a roster that names its admin by a Persona id, not a member id",
                snapshot_signed_by(gid, "mallory", &admin, &admin, 1),
                gid,
            ),
            (
                "a valid roster but the row names another group",
                snapshot_signed_by(gid, MALLORY, &admin, &admin, 1),
                "group-elsewhere",
            ),
        ];
        for (what, snapshot, row_group) in cases {
            let id = plant_signed(pool, &bob, row_group, &snapshot, &admin, |_| {}).await;
            let registry = GroupKeyRegistry::default();
            let result = accept_invitation(
                pool,
                &id,
                &bob,
                &bob_private,
                &registry,
                &crate::auth::registry::key_hex_plain(&BOB_DEK),
            )
            .await;
            assert!(
                matches!(result, Err(GroupInvitationError::RosterRejected(_, _))),
                "{what}: {result:?}"
            );
            let status: String =
                sqlx::query_scalar("SELECT status FROM pending_group_invitations WHERE id = ?")
                    .bind(&id)
                    .fetch_one(pool)
                    .await
                    .unwrap();
            assert_eq!(status, "pending", "{what}: the invitation stays pending");
            assert!(
                registry.resident_keys().await.is_empty(),
                "{what}: no group key became resident"
            );
            assert!(
                !group_store::get_group_db_path(&bob, row_group)
                    .unwrap()
                    .exists(),
                "{what}: no group.db was made"
            );
        }
    }

    #[tokio::test]
    async fn a_version_1_invitation_is_refused_and_stays_pending() {
        let _env = setup().await;
        let pool = &_env.pool;
        let (_bob_user, bob, bob_private) = make_user_with_persona(pool, "Bob", 0xB2).await;
        // The old payload: version 1, kind 1, key, name, label.
        let mut old = vec![1u8, 1u8];
        old.extend_from_slice(&[7u8; 32]);
        for text in ["Family", "Alice"] {
            old.extend_from_slice(&(text.len() as u16).to_be_bytes());
            old.extend_from_slice(text.as_bytes());
        }
        let id = plant_raw(pool, &bob, 0xB2, "group-old", &old).await;
        let result = accept_invitation(
            pool,
            &id,
            &bob,
            &bob_private,
            &GroupKeyRegistry::default(),
            &crate::auth::registry::key_hex_plain(&BOB_DEK),
        )
        .await;
        // The old unsigned form never gets as far as its payload.
        assert!(
            matches!(result, Err(GroupInvitationError::Envelope(_))),
            "{result:?}"
        );
    }

    #[tokio::test]
    async fn accepting_again_after_a_stop_finds_the_same_roster_and_goes_on() {
        let _env = setup().await;
        let pool = &_env.pool;
        let a = alice_creates_a_group(pool).await;
        let (_bob_user, bob, bob_private) = make_user_with_persona(pool, "Bob", 0xB2).await;
        let inv = send_invitation(pool, &alice(&a), &bob, &a.group_id, "F", "A", &a.group_key)
            .await
            .unwrap();
        let hex = crate::auth::registry::key_hex_plain(&BOB_DEK);
        accept_invitation(
            pool,
            &inv,
            &bob,
            &bob_private,
            &GroupKeyRegistry::default(),
            &hex,
        )
        .await
        .unwrap();
        // The process stopped before the status write: the row reads pending again.
        sqlx::query("UPDATE pending_group_invitations SET status = 'pending' WHERE id = ?")
            .bind(&inv)
            .execute(pool)
            .await
            .unwrap();
        accept_invitation(
            pool,
            &inv,
            &bob,
            &bob_private,
            &GroupKeyRegistry::default(),
            &hex,
        )
        .await
        .expect("a retry goes on");
        assert_eq!(
            members_of(&bob, &a.group_id, &a.group_key).await.len(),
            2,
            "nothing was added twice"
        );
    }

    // -- items.id=659 step 7: who may end a membership ----------------------------

    #[tokio::test]
    async fn only_the_admin_removes_and_only_oneself_leaves() {
        use crate::auth::group_membership::{authorize_departure, DepartureReason::*};
        let _env = setup().await;
        let pool = &_env.pool;
        let a = alice_creates_a_group(pool).await;
        let (_bob_user, bob, bob_private) = make_user_with_persona(pool, "Bob", 0xB2).await;
        let inv = send_invitation(pool, &alice(&a), &bob, &a.group_id, "F", "A", &a.group_key)
            .await
            .unwrap();
        accept_invitation(
            pool,
            &inv,
            &bob,
            &bob_private,
            &GroupKeyRegistry::default(),
            &crate::auth::registry::key_hex_plain(&BOB_DEK),
        )
        .await
        .unwrap();
        let (g, k) = (a.group_id.as_str(), &a.group_key);
        let (alice_id, carol) = (a.persona_id.as_str(), "carol-not-here");

        // The admin removes a member, and the admin may leave.
        assert!(authorize_departure(alice_id, &bob, Removed, g, k)
            .await
            .is_ok());
        assert!(authorize_departure(alice_id, alice_id, Left, g, k)
            .await
            .is_ok());
        // A member leaves; a member cannot remove the admin or anyone else.
        assert!(authorize_departure(&bob, &bob, Left, g, k).await.is_ok());
        for (acting, departing) in [(&bob[..], alice_id), (&bob[..], carol)] {
            assert!(
                matches!(
                    authorize_departure(acting, departing, Removed, g, k).await,
                    Err(crate::auth::group_membership::GroupMembershipError::NotAuthorized(_, _))
                ),
                "{acting} removing {departing}"
            );
        }
        // Nobody records another Persona's departure as leaving, and nobody
        // is "removed" by themselves.
        assert!(authorize_departure(alice_id, &bob, Left, g, k)
            .await
            .is_err());
        assert!(authorize_departure(&bob, alice_id, Left, g, k)
            .await
            .is_err());
        assert!(authorize_departure(alice_id, alice_id, Removed, g, k)
            .await
            .is_err());
        // A Persona with no group.db is refused, and no file is made for it.
        assert!(authorize_departure(carol, &bob, Removed, g, k)
            .await
            .is_err());
        assert!(!group_store::get_group_db_path(carol, g).unwrap().exists());
    }

    #[tokio::test]
    async fn an_invitation_whose_signed_wrapper_is_wrong_is_refused_and_stays_pending() {
        let _env = setup().await;
        let pool = &_env.pool;
        let (_bob_user, bob, bob_private) = make_user_with_persona(pool, "Bob", 0xB2).await;
        let gid = "group-wrapper";
        const MALLORY: &str = "dddddddddddddddddddddddddddddddd";
        let admin = group_signing::signing_key(&[1u8; 32], gid, "mallory", "mu", 1).unwrap();
        let other = group_signing::signing_key(&[2u8; 32], gid, "eve", "eu", 1).unwrap();
        let snapshot = snapshot_signed_by(gid, MALLORY, &admin, &admin, 1);

        type Tweak = Box<dyn Fn(&mut envelope_signing::Header)>;
        let cases: Vec<(&str, &ed25519_dalek::SigningKey, Tweak)> = vec![
            (
                "signed by a key that is not the admin's",
                &other,
                Box::new(|_| {}),
            ),
            (
                "another recipient",
                &admin,
                Box::new(|h| h.recipient_tag = [9u8; 16]),
            ),
            (
                "a different roster than the one inside",
                &admin,
                Box::new(|h| h.roster_hash = [9u8; 32]),
            ),
            ("no key generation", &admin, Box::new(|h| h.generation = 0)),
            (
                "sent by a member that is not the roster's admin",
                &admin,
                Box::new(|h| h.sender_member_id = "e".repeat(32)),
            ),
            (
                "sent for another admin epoch",
                &admin,
                Box::new(|h| h.sender_epoch = 7),
            ),
            (
                "made for another group",
                &admin,
                Box::new(|h| h.group_id = "elsewhere".into()),
            ),
        ];
        for (what, key, tweak) in cases {
            let id = plant_signed(pool, &bob, gid, &snapshot, key, |h| tweak(h)).await;
            let registry = GroupKeyRegistry::default();
            let result = accept_invitation(
                pool,
                &id,
                &bob,
                &bob_private,
                &registry,
                &crate::auth::registry::key_hex_plain(&BOB_DEK),
            )
            .await;
            // A header the AEAD binds fails to decrypt, a header the signature
            // covers fails to verify: either way it is refused.
            assert!(
                matches!(
                    result,
                    Err(GroupInvitationError::EnvelopeRejected(_, _))
                        | Err(GroupInvitationError::Envelope(_))
                ),
                "{what}: {result:?}"
            );
            let status: String =
                sqlx::query_scalar("SELECT status FROM pending_group_invitations WHERE id = ?")
                    .bind(&id)
                    .fetch_one(pool)
                    .await
                    .unwrap();
            assert_eq!(status, "pending", "{what}");
            assert!(registry.resident_keys().await.is_empty(), "{what}");
            assert!(
                !group_store::get_group_db_path(&bob, gid).unwrap().exists(),
                "{what}: no group.db was made"
            );
        }
        // Control: the same invitation with nothing damaged is accepted.
        let ok = plant_signed(pool, &bob, gid, &snapshot, &admin, |_| {}).await;
        accept_invitation(
            pool,
            &ok,
            &bob,
            &bob_private,
            &GroupKeyRegistry::default(),
            &crate::auth::registry::key_hex_plain(&BOB_DEK),
        )
        .await
        .expect("the untouched invitation is accepted");
        let mut conn =
            group_store::open_group_db(&bob, gid, &crate::auth::registry::key_hex(&[0x77u8; 32]))
                .await
                .unwrap();
        assert!(group_member_store::roster_state(&mut conn)
            .await
            .unwrap()
            .is_some());
    }
}
