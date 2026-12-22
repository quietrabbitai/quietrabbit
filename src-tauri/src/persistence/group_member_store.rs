// src-tauri/src/persistence/group_member_store.rs
//
// The members table of a group.db (schema/group_003.sql, items.id=659 step 2;
// decisions.id=861, 918, 919, 921). It holds what a Persona's install has
// PINNED about a group: each member's signing public key per key epoch, who
// added them, who the admin is, and the generation of the last admin-signed
// roster it applied. The pure signing code is auth::group_signing.
//
// Functions take an open connection (persistence::group_store::open_group_db)
// so a caller can do several steps on one connection and a test can use an
// in-memory one. Runtime sqlx::query() only, no query!() macros.
//
// MEMBER IDS (items.id=660 U1). Inside a group a member is named by a random
// member id its own install chose, never by a Persona id. The only Persona ids
// kept here are LOCAL: local_persona_id on a row and group_self. See
// schema/group_003.sql. WHO CHOOSES: the member itself, at join (the creator at
// creation), so the admin cannot hand two groups the same id to link a person
// across them, and the admin learns an invitee's id only from its join
// statement (step 5), when it also already knows which Persona it invited.
//
// WHAT THIS STORE DECIDES, so no caller has to remember it:
//   - the creator is the admin, seeded once with a signed roster of generation 1
//     (seed_creator), and the admin flag never changes (triggers, group_003.sql);
//   - a snapshot is pinned only into a group.db that has no roster yet
//     (pin_snapshot): trust on first use happens once, at the invitation, and
//     every later roster must be checked against the pinned admin key;
//   - the snapshot's signature is verified here against the admin key the
//     snapshot itself carries, and its group id must be this group's.
//
// NOT HERE (later steps of items.id=659): applying a newer roster, successor
// statements, the conflict stop, and the join statement a new member writes.

use ed25519_dalek::SigningKey;
use sqlx::{Connection, Row, SqliteConnection};
use thiserror::Error;

use crate::auth::group_signing::{
    self, is_member_id, Roster, RosterEntry, RosterStatus, SigningError,
};

/// The key epoch a row has while its member is only invited (not yet known).
pub const UNKNOWN_EPOCH: u64 = 0;

#[derive(Debug, Error)]
pub enum MemberStoreError {
    #[error("Database error: {0}")]
    Database(#[from] sqlx::Error),
    #[error("Signing error: {0}")]
    Signing(#[from] SigningError),
    #[error("This group already has a roster: a snapshot is pinned once, at the invitation")]
    RosterAlreadyPinned,
    #[error("The snapshot belongs to another group")]
    WrongGroup,
    #[error("The snapshot has no admin entry")]
    NoAdminInSnapshot,
    #[error("Persona '{0}' is already a member or already invited")]
    AlreadyMember(String),
    #[error("A roster entry is not named by a member id")]
    NotAMemberId,
    #[error("The member id is already used in the snapshot")]
    MemberIdTaken,
    #[error("This group.db has no self row")]
    NoSelf,
    #[error("This group has no admin yet")]
    NoAdmin,
    #[error("A stored value is out of range: {0}")]
    OutOfRange(&'static str),
    #[error("Not applied: {0}")]
    Refused(&'static str),
    /// items.id=1073: the admin closed the group. PROVISIONAL text (S4), to be
    /// confirmed by Chat-BRAND.
    #[error("This group is closed, so it can't be changed.")]
    Closed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemberStatus {
    Invited,
    Active,
    Removed,
}

impl MemberStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            MemberStatus::Invited => "invited",
            MemberStatus::Active => "active",
            MemberStatus::Removed => "removed",
        }
    }

    fn parse(s: &str) -> Option<Self> {
        match s {
            "invited" => Some(MemberStatus::Invited),
            "active" => Some(MemberStatus::Active),
            "removed" => Some(MemberStatus::Removed),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Member {
    pub member_id: String,
    /// LOCAL ONLY: the Persona on this install this row stands for.
    pub local_persona_id: Option<String>,
    pub key_epoch: u64,
    pub signing_public_key: Option<[u8; 32]>,
    pub status: MemberStatus,
    pub added_by_member_id: String,
    pub is_admin: bool,
    pub first_seen_at: String,
    pub removed_at_generation: Option<u64>,
    /// When this install first learned of the removal (group_004).
    pub removed_at: Option<String>,
    pub verified: bool,
    pub invitation_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RosterState {
    pub generation: u64,
    pub admin_member_id: String,
    pub admin_epoch: u64,
    pub signature: [u8; 64],
}

fn to_u64(v: i64, what: &'static str) -> Result<u64, MemberStoreError> {
    u64::try_from(v).map_err(|_| MemberStoreError::OutOfRange(what))
}

fn to_i64(v: u64, what: &'static str) -> Result<i64, MemberStoreError> {
    i64::try_from(v).map_err(|_| MemberStoreError::OutOfRange(what))
}

fn key32(blob: Option<Vec<u8>>) -> Result<Option<[u8; 32]>, MemberStoreError> {
    match blob {
        None => Ok(None),
        Some(b) => <[u8; 32]>::try_from(b.as_slice())
            .map(Some)
            .map_err(|_| MemberStoreError::OutOfRange("signing key length")),
    }
}

fn member_from_row(row: &sqlx::sqlite::SqliteRow) -> Result<Member, MemberStoreError> {
    let status: String = row.try_get("status")?;
    Ok(Member {
        member_id: row.try_get("member_id")?,
        local_persona_id: row.try_get("local_persona_id")?,
        key_epoch: to_u64(row.try_get("key_epoch")?, "key_epoch")?,
        signing_public_key: key32(row.try_get("signing_public_key")?)?,
        status: MemberStatus::parse(&status).ok_or(MemberStoreError::OutOfRange("status"))?,
        added_by_member_id: row.try_get("added_by_member_id")?,
        is_admin: row.try_get::<i64, _>("is_admin")? == 1,
        first_seen_at: row.try_get("first_seen_at")?,
        removed_at_generation: row
            .try_get::<Option<i64>, _>("removed_at_generation")?
            .map(|g| to_u64(g, "removed_at_generation"))
            .transpose()?,
        removed_at: row.try_get("removed_at")?,
        verified: row.try_get::<i64, _>("verified")? == 1,
        invitation_id: row.try_get("invitation_id")?,
    })
}

const MEMBER_COLUMNS: &str = "member_id, local_persona_id, key_epoch, signing_public_key, \
     status, added_by_member_id, is_admin, first_seen_at, removed_at_generation, removed_at, verified, \
     invitation_id";

/// A row whose key is named by two conflicting successor statements (items.id=659
/// step 6) is not trusted: it is left out of every read below, so its files are
/// held as from an unknown signer, it is not in a roster this install signs, and
/// it is never chosen as this install's own signing key.
const NOT_CONFLICTED: &str = "NOT EXISTS (SELECT 1 FROM group_key_successors s
     WHERE s.conflict = 1 AND s.member_id = group_members.member_id
       AND s.new_epoch = group_members.key_epoch
       AND s.new_public_key = group_members.signing_public_key)";

/// Every trusted row, ordered by member id then epoch.
pub async fn list_members(conn: &mut SqliteConnection) -> Result<Vec<Member>, MemberStoreError> {
    let rows = sqlx::query(&format!(
        "SELECT {MEMBER_COLUMNS} FROM group_members WHERE {NOT_CONFLICTED}
         ORDER BY member_id, key_epoch"
    ))
    .fetch_all(&mut *conn)
    .await?;
    rows.iter().map(member_from_row).collect()
}

/// Every row, conflicted ones included, ordered by member id then epoch. ONLY
/// for showing a person the state of a member (items.id=659 step 8): nothing
/// that decides trust reads it, because a conflicted key must not be trusted.
pub async fn list_all_rows(conn: &mut SqliteConnection) -> Result<Vec<Member>, MemberStoreError> {
    let rows = sqlx::query(&format!(
        "SELECT {MEMBER_COLUMNS} FROM group_members ORDER BY member_id, key_epoch"
    ))
    .fetch_all(&mut *conn)
    .await?;
    rows.iter().map(member_from_row).collect()
}

/// Mark one active row's key as checked by a person (items.id=659 step 8).
/// LOCAL ONLY: nothing that is signed, published or synced carries the flag, so
/// each person's check is their own. Returns whether a row changed.
pub async fn set_verified(
    conn: &mut SqliteConnection,
    member_id: &str,
    key_epoch: u64,
) -> Result<bool, MemberStoreError> {
    let changed = sqlx::query(
        "UPDATE group_members SET verified = 1
         WHERE member_id = ? AND key_epoch = ? AND status = 'active'",
    )
    .bind(member_id)
    .bind(to_i64(key_epoch, "key_epoch")?)
    .execute(&mut *conn)
    .await?
    .rows_affected();
    Ok(changed > 0)
}

/// The admin's newest row, or None while the group has none.
pub async fn admin_member(conn: &mut SqliteConnection) -> Result<Option<Member>, MemberStoreError> {
    let row = sqlx::query(&format!(
        "SELECT {MEMBER_COLUMNS} FROM group_members WHERE is_admin = 1
         ORDER BY key_epoch DESC LIMIT 1"
    ))
    .fetch_optional(&mut *conn)
    .await?;
    row.as_ref().map(member_from_row).transpose()
}

/// This install's own member id and Persona for this group, if it has joined.
pub async fn self_member(
    conn: &mut SqliteConnection,
) -> Result<Option<(String, String)>, MemberStoreError> {
    let row = sqlx::query("SELECT member_id, persona_id FROM group_self WHERE id = 1")
        .fetch_optional(&mut *conn)
        .await?;
    row.map(|r| Ok((r.try_get("member_id")?, r.try_get("persona_id")?)))
        .transpose()
}

/// True when this group.db's own member is the group's admin as pinned here.
pub async fn is_admin_self(conn: &mut SqliteConnection) -> Result<bool, MemberStoreError> {
    let Some((own, _)) = self_member(conn).await? else {
        return Ok(false);
    };
    Ok(admin_member(conn)
        .await?
        .is_some_and(|a| a.member_id == own))
}

/// The pinned key of one member for one epoch, if this install has it.
pub async fn pinned_key(
    conn: &mut SqliteConnection,
    member_id: &str,
    key_epoch: u64,
) -> Result<Option<[u8; 32]>, MemberStoreError> {
    let blob: Option<Option<Vec<u8>>> = sqlx::query_scalar(&format!(
        "SELECT signing_public_key FROM group_members
         WHERE member_id = ? AND key_epoch = ? AND {NOT_CONFLICTED}"
    ))
    .bind(member_id)
    .bind(to_i64(key_epoch, "key_epoch")?)
    .fetch_optional(&mut *conn)
    .await?;
    key32(blob.flatten())
}

/// The id a group.db's own identity travels under on the wire: a member id.
/// `local_id` is whatever this install's group tables hold for a person: this
/// install's own Persona id, or a member id. A Persona id is never sent.
/// Returns None for an id that is neither (the caller refuses to sign it).
pub async fn wire_id(
    conn: &mut SqliteConnection,
    local_id: &str,
) -> Result<Option<String>, MemberStoreError> {
    if is_member_id(local_id) {
        return Ok(Some(local_id.to_owned()));
    }
    if let Some((member, persona)) = self_member(conn).await? {
        if persona == local_id {
            return Ok(Some(member));
        }
    }
    let row: Option<String> = sqlx::query_scalar(
        "SELECT member_id FROM group_members WHERE local_persona_id = ? AND member_id NOT LIKE 'invited:%' LIMIT 1",
    )
    .bind(local_id)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(row)
}

/// The id a pulled file's member id is stored under here: this install's own
/// Persona id when the member id is our own (so the existing local checks
/// still see "this Persona"), otherwise the member id itself.
pub async fn local_id(
    conn: &mut SqliteConnection,
    wire_id: &str,
) -> Result<String, MemberStoreError> {
    if let Some((member, persona)) = self_member(conn).await? {
        if member == wire_id {
            return Ok(persona);
        }
    }
    Ok(wire_id.to_owned())
}

/// A signer as this install has it pinned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinnedSigner {
    pub key: [u8; 32],
    pub status: MemberStatus,
    pub is_admin: bool,
    pub removed_at: Option<String>,
    /// The member has replaced this key: nothing new signed with it is
    /// accepted (see `is_superseded`).
    pub superseded: bool,
}

/// True when the member has replaced the key of this epoch (items.id=1070 H1,
/// decisions.id=1005 point 1). Derived, never stored, from either of:
///   - a successor statement naming (member, epoch) as its old key, conflicted
///     ones included, so in a conflict the old key is refused too;
///   - a trusted row for the member at a higher epoch, which is what a newcomer
///     has when its snapshot pins both keys and it has read no statement yet.
///
/// Applied where something NEW is checked (documents, manifests, rotations,
/// rosters). Not a filter on `list_members` or `pinned_key`: a successor
/// statement is verified against the old key, which is how a rival one still
/// reaches the conflict rule. What was already applied stays.
pub async fn is_superseded(
    conn: &mut SqliteConnection,
    member_id: &str,
    key_epoch: u64,
) -> Result<bool, MemberStoreError> {
    let epoch = to_i64(key_epoch, "key_epoch")?;
    let superseded: bool = sqlx::query_scalar(&format!(
        "SELECT EXISTS (SELECT 1 FROM group_key_successors
                         WHERE member_id = ?1 AND old_epoch = ?2)
             OR EXISTS (SELECT 1 FROM group_members
                         WHERE member_id = ?1 AND key_epoch > ?2
                           AND signing_public_key IS NOT NULL AND {NOT_CONFLICTED})"
    ))
    .bind(member_id)
    .bind(epoch)
    .fetch_one(&mut *conn)
    .await?;
    Ok(superseded)
}

/// The pinned key, status and admin flag of one member at one epoch, or None
/// for a member or epoch this install has no key for.
pub async fn pinned_signer(
    conn: &mut SqliteConnection,
    member_id: &str,
    key_epoch: u64,
) -> Result<Option<PinnedSigner>, MemberStoreError> {
    let Some(member) = list_members(conn)
        .await?
        .into_iter()
        .find(|m| m.member_id == member_id && m.key_epoch == key_epoch)
    else {
        return Ok(None);
    };
    let Some(key) = member.signing_public_key else {
        return Ok(None);
    };
    Ok(Some(PinnedSigner {
        key,
        status: member.status,
        is_admin: member.is_admin,
        removed_at: member.removed_at,
        superseded: is_superseded(conn, member_id, key_epoch).await?,
    }))
}

/// True when this install has a Removed row for the member (any epoch).
pub async fn is_removed(
    conn: &mut SqliteConnection,
    member_id: &str,
) -> Result<bool, MemberStoreError> {
    let n: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM group_members WHERE member_id = ? AND status = 'removed'",
    )
    .bind(member_id)
    .fetch_one(&mut *conn)
    .await?;
    Ok(n > 0)
}

/// True when the member has an Active row (any epoch).
pub async fn is_active(
    conn: &mut SqliteConnection,
    member_id: &str,
) -> Result<bool, MemberStoreError> {
    let n: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM group_members WHERE member_id = ? AND status = 'active'",
    )
    .bind(member_id)
    .fetch_one(&mut *conn)
    .await?;
    Ok(n > 0)
}

/// True when the admin closed this group (items.id=1073, decisions.id=1005
/// point 4). DERIVED, never stored: the admin's own row at the STORED admin
/// epoch is removed. Nothing else sets that row. mark_departed refuses the
/// admin, record_departure never marks it, and a roster that is not closing
/// cannot name its signer removed (group_signing::admin_entry). A removed row at
/// an OLDER admin epoch, which an ordinary roster may mark, does not count. A
/// group with no roster (made before items.id=659) is open.
///
/// GATE-CRITICAL: this is the one test every writer and receiver asks. The
/// result is for the Rust side only. The app does not infer "closed" from a
/// removed admin entry in `list_group_members`.
pub(crate) async fn is_closed(conn: &mut SqliteConnection) -> Result<bool, MemberStoreError> {
    let closed: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM group_members m
                          JOIN group_roster_state s
                            ON m.member_id = s.admin_member_id AND m.key_epoch = s.admin_epoch
                         WHERE m.is_admin = 1 AND m.status = 'removed')",
    )
    .fetch_one(&mut *conn)
    .await?;
    Ok(closed)
}

/// Refuse with `Closed` when the group is closed.
pub(crate) async fn ensure_open(conn: &mut SqliteConnection) -> Result<(), MemberStoreError> {
    if is_closed(conn).await? {
        Err(MemberStoreError::Closed)
    } else {
        Ok(())
    }
}

/// The roster state, if a roster has been seeded or pinned.
pub async fn roster_state(
    conn: &mut SqliteConnection,
) -> Result<Option<RosterState>, MemberStoreError> {
    let row = sqlx::query(
        "SELECT generation, admin_member_id, admin_epoch, signature
         FROM group_roster_state WHERE id = 1",
    )
    .fetch_optional(&mut *conn)
    .await?;
    let Some(row) = row else { return Ok(None) };
    let sig: Vec<u8> = row.try_get("signature")?;
    Ok(Some(RosterState {
        generation: to_u64(row.try_get("generation")?, "generation")?,
        admin_member_id: row.try_get("admin_member_id")?,
        admin_epoch: to_u64(row.try_get("admin_epoch")?, "admin_epoch")?,
        signature: <[u8; 64]>::try_from(sig.as_slice())
            .map_err(|_| MemberStoreError::OutOfRange("signature length"))?,
    }))
}

/// The roster this install currently holds: its state plus every row that has a
/// key and is active or removed (an invited member has no key and is not in a
/// roster). None while there is no roster.
pub async fn current_roster(
    conn: &mut SqliteConnection,
    group_id: &str,
) -> Result<Option<Roster>, MemberStoreError> {
    let Some(state) = roster_state(conn).await? else {
        return Ok(None);
    };
    Ok(Some(Roster {
        group_id: group_id.to_owned(),
        generation: state.generation,
        admin_member_id: state.admin_member_id,
        admin_epoch: state.admin_epoch,
        entries: roster_entries(conn).await?,
    }))
}

async fn roster_entries(conn: &mut SqliteConnection) -> Result<Vec<RosterEntry>, MemberStoreError> {
    let mut entries = Vec::new();
    for m in list_members(conn).await? {
        let (Some(public_key), status) = (m.signing_public_key, m.status) else {
            continue;
        };
        let status = match status {
            MemberStatus::Active => RosterStatus::Active,
            MemberStatus::Removed => RosterStatus::Removed,
            MemberStatus::Invited => continue,
        };
        entries.push(RosterEntry {
            member_id: m.member_id,
            key_epoch: m.key_epoch,
            status,
            is_admin: m.is_admin,
            public_key,
        });
    }
    Ok(entries)
}

/// Seed a new group: the creator is the admin (decisions.id=921), named by
/// `creator_member_id` (its own random id), pinned with its own key for
/// `epoch`, and the roster of generation 1 is signed by it. Also writes the
/// self row. Refuses a group that already has a roster, so it runs once.
pub async fn seed_creator(
    conn: &mut SqliteConnection,
    group_id: &str,
    creator_persona_id: &str,
    creator_member_id: &str,
    epoch: u64,
    creator_key: &SigningKey,
    now: &str,
) -> Result<(), MemberStoreError> {
    if roster_state(conn).await?.is_some() {
        return Err(MemberStoreError::RosterAlreadyPinned);
    }
    if !is_member_id(creator_member_id) {
        return Err(MemberStoreError::NotAMemberId);
    }
    let public_key = creator_key.verifying_key().to_bytes();
    let roster = Roster {
        group_id: group_id.to_owned(),
        generation: 1,
        admin_member_id: creator_member_id.to_owned(),
        admin_epoch: epoch,
        entries: vec![RosterEntry {
            member_id: creator_member_id.to_owned(),
            key_epoch: epoch,
            status: RosterStatus::Active,
            is_admin: true,
            public_key,
        }],
    };
    let signature = group_signing::sign_roster(&roster, creator_key)?;
    let epoch_i = to_i64(epoch, "key_epoch")?;
    let mut tx = conn.begin().await?;
    sqlx::query("INSERT INTO group_self (id, persona_id, member_id) VALUES (1, ?, ?)")
        .bind(creator_persona_id)
        .bind(creator_member_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "INSERT INTO group_members
         (member_id, local_persona_id, key_epoch, signing_public_key, status,
          added_by_member_id, is_admin, first_seen_at)
         VALUES (?, ?, ?, ?, 'active', ?, 1, ?)",
    )
    .bind(creator_member_id)
    .bind(creator_persona_id)
    .bind(epoch_i)
    .bind(public_key.to_vec())
    .bind(creator_member_id)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO group_roster_state (id, generation, admin_member_id, admin_epoch, signature)
         VALUES (1, 1, ?, ?, ?)",
    )
    .bind(creator_member_id)
    .bind(epoch_i)
    .bind(signature.to_vec())
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Record that the admin invited `recipient_persona_id`: an 'invited' row with
/// no key and no member id yet (the invitee picks its own when it joins), keyed
/// 'invited:' plus the invitation id. Refuses a Persona that is already active
/// or invited. A removed Persona may be invited again.
pub async fn mark_invited(
    conn: &mut SqliteConnection,
    recipient_persona_id: &str,
    added_by_member_id: &str,
    invitation_id: &str,
    now: &str,
) -> Result<(), MemberStoreError> {
    ensure_open(conn).await?;
    let open: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM group_members
         WHERE local_persona_id = ? AND status IN ('invited', 'active')",
    )
    .bind(recipient_persona_id)
    .fetch_one(&mut *conn)
    .await?;
    if open > 0 {
        return Err(MemberStoreError::AlreadyMember(
            recipient_persona_id.to_owned(),
        ));
    }
    sqlx::query(
        "INSERT INTO group_members
         (member_id, local_persona_id, key_epoch, signing_public_key, status,
          added_by_member_id, is_admin, first_seen_at, invitation_id)
         VALUES (?, ?, 0, NULL, 'invited', ?, 0, ?, ?)",
    )
    .bind(format!("invited:{invitation_id}"))
    .bind(recipient_persona_id)
    .bind(added_by_member_id)
    .bind(now)
    .bind(invitation_id)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Check a snapshot without storing anything: it is for `group_id`, every
/// entry is named by a member id (a Persona id or a name is refused), it names
/// an admin entry, and its signature verifies against the admin key the snapshot
/// itself carries (trust on first use: there is no earlier key to hold it to).
pub fn verify_snapshot(
    group_id: &str,
    roster: &Roster,
    signature: &[u8; 64],
) -> Result<(), MemberStoreError> {
    if roster.group_id != group_id {
        return Err(MemberStoreError::WrongGroup);
    }
    if !roster.entries.iter().all(|e| is_member_id(&e.member_id)) {
        return Err(MemberStoreError::NotAMemberId);
    }
    let admin_key = roster
        .entries
        .iter()
        .find(|e| {
            e.member_id == roster.admin_member_id
                && e.key_epoch == roster.admin_epoch
                && e.is_admin
                && e.status == RosterStatus::Active
        })
        .map(|e| e.public_key)
        .ok_or(MemberStoreError::NoAdminInSnapshot)?;
    group_signing::verify_roster(roster, signature, &admin_key)?;
    Ok(())
}

/// Take back an 'invited' row, when the invitation it stands for could not be
/// written. Only the invited row with this invitation id is touched.
pub async fn forget_invited(
    conn: &mut SqliteConnection,
    invitation_id: &str,
) -> Result<(), MemberStoreError> {
    sqlx::query("DELETE FROM group_members WHERE status = 'invited' AND invitation_id = ?")
        .bind(invitation_id)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// Pin an admin-signed roster snapshot into a group.db that has no roster yet
/// (trust on first use, decisions.id=919), add the invitee's own row as active
/// under `own_member_id` (chosen by the invitee, never one the snapshot uses),
/// and write the self row. The snapshot's signature is checked against the admin key the
/// snapshot carries, and its group id must be `group_id`. Every pinned entry
/// starts unverified. Runs on the invitee's own new group.db.
#[allow(clippy::too_many_arguments)]
pub async fn pin_snapshot(
    conn: &mut SqliteConnection,
    group_id: &str,
    roster: &Roster,
    signature: &[u8; 64],
    own_persona_id: &str,
    own_member_id: &str,
    own_epoch: u64,
    own_public_key: &[u8; 32],
    invitation_id: &str,
    now: &str,
) -> Result<(), MemberStoreError> {
    if roster_state(conn).await?.is_some() {
        return Err(MemberStoreError::RosterAlreadyPinned);
    }
    verify_snapshot(group_id, roster, signature)?;
    if !is_member_id(own_member_id) {
        return Err(MemberStoreError::NotAMemberId);
    }
    if roster.entries.iter().any(|e| e.member_id == own_member_id) {
        return Err(MemberStoreError::MemberIdTaken);
    }

    let mut tx = conn.begin().await?;
    sqlx::query("INSERT INTO group_self (id, persona_id, member_id) VALUES (1, ?, ?)")
        .bind(own_persona_id)
        .bind(own_member_id)
        .execute(&mut *tx)
        .await?;
    for e in &roster.entries {
        let removed_at = (e.status == RosterStatus::Removed).then_some(roster.generation);
        sqlx::query(
            "INSERT INTO group_members
             (member_id, key_epoch, signing_public_key, status, added_by_member_id,
              is_admin, first_seen_at, removed_at_generation, removed_at, verified)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, 0)",
        )
        .bind(&e.member_id)
        .bind(to_i64(e.key_epoch, "key_epoch")?)
        .bind(e.public_key.to_vec())
        .bind(match e.status {
            RosterStatus::Active => "active",
            RosterStatus::Removed => "removed",
        })
        .bind(&roster.admin_member_id)
        .bind(i64::from(e.is_admin))
        .bind(now)
        .bind(removed_at.map(|g| to_i64(g, "generation")).transpose()?)
        .bind((e.status == RosterStatus::Removed).then_some(now))
        .execute(&mut *tx)
        .await?;
    }
    sqlx::query(
        "INSERT INTO group_members
         (member_id, local_persona_id, key_epoch, signing_public_key, status,
          added_by_member_id, is_admin, first_seen_at, invitation_id)
         VALUES (?, ?, ?, ?, 'active', ?, 0, ?, ?)",
    )
    .bind(own_member_id)
    .bind(own_persona_id)
    .bind(to_i64(own_epoch, "key_epoch")?)
    .bind(own_public_key.to_vec())
    .bind(&roster.admin_member_id)
    .bind(now)
    .bind(invitation_id)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO group_roster_state (id, generation, admin_member_id, admin_epoch, signature)
         VALUES (1, ?, ?, ?, ?)",
    )
    .bind(to_i64(roster.generation, "generation")?)
    .bind(&roster.admin_member_id)
    .bind(to_i64(roster.admin_epoch, "admin_epoch")?)
    .bind(signature.to_vec())
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Joining and roster changes (items.id=659 step 5)
// ---------------------------------------------------------------------------

/// The admin signs the roster it holds again at the next generation (after it
/// pinned a member's new key, items.id=659 step 6). Admin only: `admin_key`
/// must be the pinned admin key for the roster's admin epoch.
pub async fn re_sign_roster(
    conn: &mut SqliteConnection,
    group_id: &str,
    admin_key: &SigningKey,
) -> Result<(), MemberStoreError> {
    if !is_admin_self(conn).await? {
        return Err(MemberStoreError::Refused(
            "only the group admin signs the roster",
        ));
    }
    ensure_open(conn).await?;
    let mut tx = conn.begin().await?;
    resign_roster(&mut tx, group_id, admin_key).await?;
    tx.commit().await?;
    Ok(())
}

/// Close the group (items.id=1073): the admin signs one final roster at the
/// next generation in which every entry, its own included, is removed. That
/// roster is the closed flag. Nothing is deleted: the group key and the
/// documents stay, so the local copy stays readable. Rows with no key (an
/// invited member) stay as they are: a removed row needs a key (the CHECK in
/// group_003.sql), and the caller withdraws the invitations first. Admin only,
/// once. Returns the roster and its signature, for the caller to publish.
pub async fn close_roster(
    conn: &mut SqliteConnection,
    group_id: &str,
    admin_key: &SigningKey,
    now: &str,
) -> Result<(Roster, [u8; 64]), MemberStoreError> {
    if !is_admin_self(conn).await? {
        return Err(MemberStoreError::Refused(
            "only the group admin closes the group",
        ));
    }
    ensure_open(conn).await?;
    let state = roster_state(conn).await?.ok_or(MemberStoreError::NoAdmin)?;
    let mut tx = conn.begin().await?;
    mark_all_removed(&mut tx, state.generation + 1, now).await?;
    let signed = resign_roster(&mut tx, group_id, admin_key).await?;
    tx.commit().await?;
    Ok(signed)
}

/// Mark every active row removed, `removed_at` and the generation set only the
/// first time. Used by a closing roster, on the admin's own install and on a
/// receiver's: the roster may not list a member that receiver holds (an
/// invitee the admin never listed).
async fn mark_all_removed(
    tx: &mut SqliteConnection,
    generation: u64,
    now: &str,
) -> Result<(), MemberStoreError> {
    sqlx::query(
        "UPDATE group_members
         SET status = 'removed', removed_at = COALESCE(removed_at, ?),
             removed_at_generation = COALESCE(removed_at_generation, ?)
         WHERE status = 'active'",
    )
    .bind(now)
    .bind(to_i64(generation, "generation")?)
    .execute(&mut *tx)
    .await?;
    Ok(())
}

/// What `apply_join` did with a statement.
#[derive(Debug, PartialEq, Eq)]
pub enum JoinOutcome {
    /// The invited row became an active member and the roster was re-signed.
    Joined { roster: Roster, signature: [u8; 64] },
    /// This member is already pinned with that key: nothing to do.
    AlreadyJoined,
    /// No invited row has this invitation id (never invited here, or taken).
    NoSuchInvitation,
}

/// Re-sign the roster this install holds at the next generation, inside `tx`.
/// Admin only: the key must be the pinned admin key (sign_roster refuses any
/// other).
async fn resign_roster(
    tx: &mut SqliteConnection,
    group_id: &str,
    admin_key: &SigningKey,
) -> Result<(Roster, [u8; 64]), MemberStoreError> {
    let mut roster = current_roster(tx, group_id)
        .await?
        .ok_or(MemberStoreError::NoAdmin)?;
    roster.generation += 1;
    let signature = group_signing::sign_roster(&roster, admin_key)?;
    sqlx::query("UPDATE group_roster_state SET generation = ?, signature = ? WHERE id = 1")
        .bind(to_i64(roster.generation, "generation")?)
        .bind(signature.to_vec())
        .execute(&mut *tx)
        .await?;
    Ok((roster, signature))
}

/// The admin applies a member's join statement: the invited row for its
/// invitation id becomes the member's own row (its member id, key and epoch,
/// active) and the roster is re-signed at the next generation. Refused unless
/// this install is the group's admin, the statement is for this group, names a
/// member id by shape, carries a key it proves it holds, and the member id is
/// not already used. Idempotent: a statement already applied is AlreadyJoined.
pub async fn apply_join(
    conn: &mut SqliteConnection,
    group_id: &str,
    stmt: &group_signing::JoinStatement,
    signature: &[u8; 64],
    admin_key: &SigningKey,
) -> Result<JoinOutcome, MemberStoreError> {
    if !is_admin_self(conn).await? {
        return Err(MemberStoreError::Refused(
            "only the group admin applies a join",
        ));
    }
    ensure_open(conn).await?;
    if stmt.group_id != group_id {
        return Err(MemberStoreError::WrongGroup);
    }
    if !is_member_id(&stmt.member_id) {
        return Err(MemberStoreError::NotAMemberId);
    }
    if stmt.key_epoch < 1 {
        return Err(MemberStoreError::Refused(
            "a join names a key epoch of 1 or more",
        ));
    }
    group_signing::verify_join(stmt, signature)?;

    let existing = pinned_key(conn, &stmt.member_id, stmt.key_epoch).await?;
    if let Some(key) = existing {
        return if key == stmt.public_key {
            Ok(JoinOutcome::AlreadyJoined)
        } else {
            Err(MemberStoreError::MemberIdTaken)
        };
    }
    let taken: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM group_members WHERE member_id = ?")
        .bind(&stmt.member_id)
        .fetch_one(&mut *conn)
        .await?;
    if taken > 0 {
        return Err(MemberStoreError::MemberIdTaken);
    }

    let mut tx = conn.begin().await?;
    let changed = sqlx::query(
        "UPDATE group_members
         SET member_id = ?, key_epoch = ?, signing_public_key = ?, status = 'active'
         WHERE status = 'invited' AND invitation_id = ?",
    )
    .bind(&stmt.member_id)
    .bind(to_i64(stmt.key_epoch, "key_epoch")?)
    .bind(stmt.public_key.to_vec())
    .bind(&stmt.invitation_id)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if changed == 0 {
        return Ok(JoinOutcome::NoSuchInvitation);
    }
    let (roster, signature) = resign_roster(&mut tx, group_id, admin_key).await?;
    tx.commit().await?;
    Ok(JoinOutcome::Joined { roster, signature })
}

/// Mark a member departed (left or removed): status removed, `removed_at` set
/// to `now` the first time (the moment this install learned of it, which is
/// what decides which of their files still count, decisions.id=920). The admin
/// row is never marked. When `admin_key` is given (this install is the admin)
/// the roster is re-signed at the next generation too, and returned so it can
/// be published. Returns None when the member is not an active member here.
pub async fn mark_departed(
    conn: &mut SqliteConnection,
    group_id: &str,
    member_id: &str,
    now: &str,
    admin_key: Option<&SigningKey>,
) -> Result<Option<(Roster, [u8; 64])>, MemberStoreError> {
    let state = roster_state(conn).await?.ok_or(MemberStoreError::NoAdmin)?;
    if member_id == state.admin_member_id {
        return Err(MemberStoreError::Refused("the admin is not removed"));
    }
    ensure_open(conn).await?;
    let mut tx = conn.begin().await?;
    let at_generation = state.generation + u64::from(admin_key.is_some());
    let changed = sqlx::query(
        "UPDATE group_members
         SET status = 'removed', removed_at = COALESCE(removed_at, ?),
             removed_at_generation = COALESCE(removed_at_generation, ?)
         WHERE member_id = ? AND status = 'active'",
    )
    .bind(now)
    .bind(to_i64(at_generation, "generation")?)
    .bind(member_id)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if changed == 0 {
        return Ok(None);
    }
    let signed = match admin_key {
        Some(key) => Some(resign_roster(&mut tx, group_id, key).await?),
        None => None,
    };
    tx.commit().await?;
    Ok(signed)
}

/// What `apply_roster` did.
#[derive(Debug, PartialEq, Eq)]
pub enum RosterOutcome {
    Applied,
    /// The generation is not higher than the pinned one (a replay or a rollback).
    NotNewer,
}

/// Apply a roster the admin published. It must be for this group, name the
/// PINNED admin, verify against the PINNED admin key (never a key it carries),
/// have a strictly higher generation, and agree with every key already pinned:
/// a roster never changes a key (a key change is a successor statement), never
/// makes a removed member active again, and never names a second admin.
///
/// KEY ADDITIONS (items.id=1070 M1, decisions.id=1005 point 2). A roster adds a
/// key only under a member id this install has no row for. A new epoch for a
/// member it already has is pinned by that member's successor statement, never
/// by a roster: such an entry is skipped, said once, and the rest applies (once
/// the statement is here the key is already a row and agrees). New entries are
/// added active, removed ones are marked removed (removed_at is `now` the first
/// time).
pub async fn apply_roster(
    conn: &mut SqliteConnection,
    group_id: &str,
    roster: &Roster,
    signature: &[u8; 64],
    now: &str,
) -> Result<RosterOutcome, MemberStoreError> {
    let state = roster_state(conn).await?.ok_or(MemberStoreError::NoAdmin)?;
    if roster.group_id != group_id {
        return Err(MemberStoreError::WrongGroup);
    }
    // items.id=1073: a closed group applies nothing, a "newer" roster included,
    // so nothing reopens it. THIS CHECK COMES BEFORE THE GENERATION TEST and
    // before every exception items.id=659 step 10 adds below.
    if is_closed(conn).await? {
        return Err(MemberStoreError::Closed);
    }
    if roster.generation <= state.generation {
        return Ok(RosterOutcome::NotNewer);
    }
    if roster.admin_member_id != state.admin_member_id {
        return Err(MemberStoreError::Refused(
            "it names another admin than the pinned one",
        ));
    }
    // items.id=1070 H1: a key the admin has replaced signs no new roster. The
    // floor is against the stored admin epoch, the second check against what
    // this install knows of the admin's keys.
    const REPLACED: &str = "it is signed with an admin key that has been replaced";
    if roster.admin_epoch < state.admin_epoch {
        return Err(MemberStoreError::Refused(REPLACED));
    }
    let admin_key = pinned_key(conn, &state.admin_member_id, roster.admin_epoch)
        .await?
        .ok_or(MemberStoreError::Refused(
            "it names an admin key epoch this install does not pin",
        ))?;
    if is_superseded(conn, &state.admin_member_id, roster.admin_epoch).await? {
        return Err(MemberStoreError::Refused(REPLACED));
    }
    group_signing::verify_roster(roster, signature, &admin_key)?;
    if !roster.entries.iter().all(|e| is_member_id(&e.member_id)) {
        return Err(MemberStoreError::NotAMemberId);
    }
    if roster
        .entries
        .iter()
        .any(|e| e.is_admin && e.member_id != state.admin_member_id)
    {
        return Err(MemberStoreError::Refused("it names a second admin"));
    }

    let mut tx = conn.begin().await?;
    // The member ids pinned BEFORE this roster, so a member it introduces may
    // come with more than one epoch.
    let pinned_members: std::collections::HashSet<String> =
        sqlx::query_scalar("SELECT DISTINCT member_id FROM group_members")
            .fetch_all(&mut *tx)
            .await?
            .into_iter()
            .collect();
    for e in &roster.entries {
        let known = sqlx::query(
            "SELECT signing_public_key, status FROM group_members
             WHERE member_id = ? AND key_epoch = ?",
        )
        .bind(&e.member_id)
        .bind(to_i64(e.key_epoch, "key_epoch")?)
        .fetch_optional(&mut *tx)
        .await?;
        match known {
            Some(row) => {
                let key: Option<Vec<u8>> = row.try_get("signing_public_key")?;
                // items.id=659 step 10 ATTACH POINT 2: a recovered key may
                // share its epoch with a losing candidate already pinned
                // here. Its exception goes on this refusal, and
                // NOT_CONFLICTED needs one for the recovered key too.
                if key.as_deref() != Some(e.public_key.as_slice()) {
                    return Err(MemberStoreError::Refused("it changes a key already pinned"));
                }
                let status: String = row.try_get("status")?;
                match (status.as_str(), e.status) {
                    ("active", RosterStatus::Removed) => {
                        sqlx::query(
                            "UPDATE group_members
                             SET status = 'removed', removed_at = COALESCE(removed_at, ?),
                                 removed_at_generation = ?
                             WHERE member_id = ? AND key_epoch = ?",
                        )
                        .bind(now)
                        .bind(to_i64(roster.generation, "generation")?)
                        .bind(&e.member_id)
                        .bind(to_i64(e.key_epoch, "key_epoch")?)
                        .execute(&mut *tx)
                        .await?;
                    }
                    ("removed", RosterStatus::Active) => {
                        return Err(MemberStoreError::Refused(
                            "it makes a removed member active again",
                        ));
                    }
                    _ => {}
                }
            }
            None => {
                // items.id=1070 M1. Removed entries too: a removed key still
                // signs files dated before the removal.
                // items.id=659 step 10 ATTACH POINT 1: a recovered entry is
                // the one case that is not skipped.
                if pinned_members.contains(&e.member_id) {
                    crate::group_sync::engine::warn_once(
                        format!("roster-key/{group_id}/{}/{}", e.member_id, e.key_epoch),
                        &format!(
                            "group_sync: group={group_id} roster names key epoch {} for \
                             member {}, whom this install already knows: a roster cannot add \
                             a key for an existing member, so the entry is skipped until the \
                             member's own key change arrives",
                            e.key_epoch, e.member_id
                        ),
                    );
                    continue;
                }
                let removed = e.status == RosterStatus::Removed;
                sqlx::query(
                    "INSERT INTO group_members
                     (member_id, key_epoch, signing_public_key, status, added_by_member_id,
                      is_admin, first_seen_at, removed_at_generation, removed_at, verified)
                     VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, 0)",
                )
                .bind(&e.member_id)
                .bind(to_i64(e.key_epoch, "key_epoch")?)
                .bind(e.public_key.to_vec())
                .bind(if removed { "removed" } else { "active" })
                .bind(&roster.admin_member_id)
                .bind(i64::from(e.is_admin))
                .bind(now)
                .bind(
                    removed
                        .then(|| to_i64(roster.generation, "generation"))
                        .transpose()?,
                )
                .bind(removed.then_some(now))
                .execute(&mut *tx)
                .await?;
            }
        }
    }
    // items.id=1073: a closing roster ends every membership this install holds,
    // listed or not (an invitee the admin never listed has an active row here).
    if roster.is_closing() {
        mark_all_removed(&mut tx, roster.generation, now).await?;
    }
    sqlx::query(
        "UPDATE group_roster_state SET generation = ?, admin_epoch = ?, signature = ? WHERE id = 1",
    )
    .bind(to_i64(roster.generation, "generation")?)
    .bind(to_i64(roster.admin_epoch, "admin_epoch")?)
    .bind(signature.to_vec())
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(RosterOutcome::Applied)
}

// ---------------------------------------------------------------------------
// Key successors (items.id=659 step 6)
// ---------------------------------------------------------------------------

/// What `apply_successor` did.
#[derive(Debug, PartialEq, Eq)]
pub enum SuccessorOutcome {
    /// The new key is pinned for the member at the new epoch.
    Pinned,
    /// This exact statement was already applied.
    AlreadyKnown,
    /// Two different statements name one old key (or the new epoch already
    /// holds another key): neither new key is trusted. Not resolved here.
    Conflict,
}

/// Apply a member's successor statement: it must be for this group, signed by
/// the key this install pins for (member, old epoch) (never a key it carries),
/// and the member must still be active. Then the new key is pinned for the new
/// epoch (an active row that copies the old row's standing: admin flag, local
/// Persona, who added them).
///
/// CONFLICT. If a different statement already names that old key, or the new
/// epoch is already pinned to another key, every statement for that old key is
/// marked `conflict` and the new keys are not trusted (NOT_CONFLICTED). A
/// stolen old key can always sign a competing statement, so this install does
/// not pick a side: the member is out until a person removes them and
/// invites them again under a new member id.
pub async fn apply_successor(
    conn: &mut SqliteConnection,
    group_id: &str,
    stmt: &group_signing::SuccessorStatement,
    signature: &[u8; 64],
    now: &str,
) -> Result<SuccessorOutcome, MemberStoreError> {
    if stmt.group_id != group_id {
        return Err(MemberStoreError::WrongGroup);
    }
    ensure_open(conn).await?;
    if !is_member_id(&stmt.member_id) {
        return Err(MemberStoreError::NotAMemberId);
    }
    let old = list_members(conn)
        .await?
        .into_iter()
        .find(|m| m.member_id == stmt.member_id && m.key_epoch == stmt.old_epoch)
        .ok_or(MemberStoreError::Refused(
            "it succeeds a key this install does not pin",
        ))?;
    let old_key = old
        .signing_public_key
        .ok_or(MemberStoreError::Refused("the old key is not pinned"))?;
    if old.status != MemberStatus::Active {
        // The statement that moved a retired admin epoch on (task 155 M2) is
        // read again from the folder on every sweep: it is already applied, not
        // refused. Any other statement for a removed row is refused, a rival
        // made with a replaced admin key included.
        if successor_is_stored(conn, stmt, signature).await? {
            return Ok(SuccessorOutcome::AlreadyKnown);
        }
        return Err(MemberStoreError::Refused(
            "a removed member has no successor",
        ));
    }
    group_signing::verify_successor(stmt, signature, &old_key)?;

    let new_epoch = to_i64(stmt.new_epoch, "new_epoch")?;
    let old_epoch = to_i64(stmt.old_epoch, "old_epoch")?;
    let same: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM group_key_successors
         WHERE member_id = ? AND old_epoch = ? AND new_epoch = ? AND new_public_key = ?",
    )
    .bind(&stmt.member_id)
    .bind(old_epoch)
    .bind(new_epoch)
    .bind(stmt.new_public_key.to_vec())
    .fetch_one(&mut *conn)
    .await?;
    let rival: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM group_key_successors
         WHERE member_id = ? AND old_epoch = ?
           AND NOT (new_epoch = ? AND new_public_key = ?)",
    )
    .bind(&stmt.member_id)
    .bind(old_epoch)
    .bind(new_epoch)
    .bind(stmt.new_public_key.to_vec())
    .fetch_one(&mut *conn)
    .await?;
    // The new epoch may already hold a key (a roster pinned it): another key
    // there is a rival too.
    let held: Option<Option<Vec<u8>>> = sqlx::query_scalar(
        "SELECT signing_public_key FROM group_members WHERE member_id = ? AND key_epoch = ?",
    )
    .bind(&stmt.member_id)
    .bind(new_epoch)
    .fetch_optional(&mut *conn)
    .await?;
    let held_other = held
        .as_ref()
        .is_some_and(|k| k.as_deref() != Some(stmt.new_public_key.as_slice()));

    if same > 0 && rival == 0 && !held_other {
        return Ok(SuccessorOutcome::AlreadyKnown);
    }
    let mut tx = conn.begin().await?;
    if same == 0 {
        sqlx::query(
            "INSERT INTO group_key_successors
             (member_id, old_epoch, new_epoch, new_public_key, signature, received_at, conflict)
             VALUES (?, ?, ?, ?, ?, ?, 0)",
        )
        .bind(&stmt.member_id)
        .bind(old_epoch)
        .bind(new_epoch)
        .bind(stmt.new_public_key.to_vec())
        .bind(signature.to_vec())
        .bind(now)
        .execute(&mut *tx)
        .await?;
    }
    if rival > 0 || held_other {
        sqlx::query(
            "UPDATE group_key_successors SET conflict = 1 WHERE member_id = ? AND old_epoch = ?",
        )
        .bind(&stmt.member_id)
        .bind(old_epoch)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        return Ok(SuccessorOutcome::Conflict);
    }
    if held.is_none() {
        sqlx::query(
            "INSERT INTO group_members
             (member_id, local_persona_id, key_epoch, signing_public_key, status,
              added_by_member_id, is_admin, first_seen_at, verified)
             VALUES (?, ?, ?, ?, 'active', ?, ?, ?, 0)",
        )
        .bind(&stmt.member_id)
        .bind(&old.local_persona_id)
        .bind(new_epoch)
        .bind(stmt.new_public_key.to_vec())
        .bind(&old.added_by_member_id)
        .bind(i64::from(old.is_admin))
        .bind(now)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(SuccessorOutcome::Pinned)
}

/// True when this exact statement, signature included, is already stored. It
/// was verified when it was stored.
async fn successor_is_stored(
    conn: &mut SqliteConnection,
    stmt: &group_signing::SuccessorStatement,
    signature: &[u8; 64],
) -> Result<bool, MemberStoreError> {
    let n: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM group_key_successors
         WHERE member_id = ? AND old_epoch = ? AND new_epoch = ? AND new_public_key = ?
           AND signature = ?",
    )
    .bind(&stmt.member_id)
    .bind(to_i64(stmt.old_epoch, "old_epoch")?)
    .bind(to_i64(stmt.new_epoch, "new_epoch")?)
    .bind(stmt.new_public_key.to_vec())
    .bind(signature.to_vec())
    .fetch_one(&mut *conn)
    .await?;
    Ok(n > 0)
}

/// Every statement this install holds, with its conflict flag, for a person to
/// see (step 8) and for publishing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredSuccessor {
    pub statement: group_signing::SuccessorStatement,
    pub signature: [u8; 64],
    pub conflict: bool,
}

pub async fn list_successors(
    conn: &mut SqliteConnection,
    group_id: &str,
) -> Result<Vec<StoredSuccessor>, MemberStoreError> {
    let rows = sqlx::query(
        "SELECT member_id, old_epoch, new_epoch, new_public_key, signature, conflict
         FROM group_key_successors ORDER BY member_id, old_epoch, new_epoch",
    )
    .fetch_all(&mut *conn)
    .await?;
    let mut out = Vec::with_capacity(rows.len());
    for r in rows {
        let key: Vec<u8> = r.try_get("new_public_key")?;
        let sig: Vec<u8> = r.try_get("signature")?;
        out.push(StoredSuccessor {
            statement: group_signing::SuccessorStatement {
                group_id: group_id.to_owned(),
                member_id: r.try_get("member_id")?,
                old_epoch: to_u64(r.try_get("old_epoch")?, "old_epoch")?,
                new_epoch: to_u64(r.try_get("new_epoch")?, "new_epoch")?,
                new_public_key: <[u8; 32]>::try_from(key.as_slice())
                    .map_err(|_| MemberStoreError::OutOfRange("successor key length"))?,
            },
            signature: <[u8; 64]>::try_from(sig.as_slice())
                .map_err(|_| MemberStoreError::OutOfRange("successor signature length"))?,
            conflict: r.try_get::<i64, _>("conflict")? == 1,
        });
    }
    Ok(out)
}

/// This install's own key changed: sign the statement with the OLD key, apply
/// it, and, if this install is the group's admin, move the roster's admin epoch
/// to the new one and re-sign the roster at the next generation with the NEW
/// key (so the admin can invite again and members take the new admin key from
/// the roster once they hold the statement). The old key must be the pinned one.
///
/// items.id=659 (task 155 M2): the admin's re-signed roster also marks every
/// REPLACED admin epoch removed (`retire_replaced_admin_epochs`), so an install
/// that applies it refuses a rival successor statement made with a replaced
/// admin key ("a removed member has no successor"). That is not a close: only
/// the row at the stored admin epoch counts (`is_closed`).
#[allow(clippy::too_many_arguments)]
pub async fn record_own_successor(
    conn: &mut SqliteConnection,
    group_id: &str,
    member_id: &str,
    old_epoch: u64,
    old_key: &SigningKey,
    new_epoch: u64,
    new_key: &SigningKey,
    now: &str,
) -> Result<SuccessorOutcome, MemberStoreError> {
    let stmt = group_signing::SuccessorStatement {
        group_id: group_id.to_owned(),
        member_id: member_id.to_owned(),
        old_epoch,
        new_epoch,
        new_public_key: new_key.verifying_key().to_bytes(),
    };
    let signature = group_signing::sign_successor(&stmt, old_key)?;
    let mut tx = conn.begin().await?;
    let outcome = apply_successor(&mut tx, group_id, &stmt, &signature, now).await?;
    if outcome == SuccessorOutcome::Pinned {
        let state = roster_state(&mut tx).await?;
        if let Some(state) = state.filter(|s| s.admin_member_id == member_id) {
            if state.admin_epoch == old_epoch {
                sqlx::query("UPDATE group_roster_state SET admin_epoch = ? WHERE id = 1")
                    .bind(to_i64(new_epoch, "admin_epoch")?)
                    .execute(&mut *tx)
                    .await?;
                retire_replaced_admin_epochs(
                    &mut tx,
                    member_id,
                    new_epoch,
                    state.generation + 1,
                    now,
                )
                .await?;
                resign_roster(&mut tx, group_id, new_key).await?;
            }
        }
    }
    tx.commit().await?;
    Ok(outcome)
}

/// Mark the admin's rows below `new_epoch` removed, as of the roster
/// `generation` about to be signed at the new epoch (task 155 M2, option a).
/// Every replaced epoch, not only the one just left, so an admin that moved
/// before this rule existed is covered by its next key change. `removed_at` is
/// set the first time only. Files signed at a replaced epoch are refused as
/// superseded before their signer's status is looked at, so this changes
/// nothing for files.
async fn retire_replaced_admin_epochs(
    tx: &mut SqliteConnection,
    admin_member_id: &str,
    new_epoch: u64,
    generation: u64,
    now: &str,
) -> Result<(), MemberStoreError> {
    sqlx::query(
        "UPDATE group_members
         SET status = 'removed', removed_at = COALESCE(removed_at, ?),
             removed_at_generation = COALESCE(removed_at_generation, ?)
         WHERE member_id = ? AND is_admin = 1 AND key_epoch < ? AND status = 'active'",
    )
    .bind(now)
    .bind(to_i64(generation, "generation")?)
    .bind(admin_member_id)
    .bind(to_i64(new_epoch, "key_epoch")?)
    .execute(&mut *tx)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::persistence::migrations::run_migrations;
    use sqlx::Connection;

    const DEK: [u8; 32] = [0x42u8; 32];
    const NOW: &str = "2026-12-20T00:00:00Z";
    const ALICE: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const BOB: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    async fn conn() -> SqliteConnection {
        let mut c = SqliteConnection::connect("sqlite::memory:").await.unwrap();
        run_migrations(&mut c, "group", None).await.unwrap();
        c
    }

    fn key(persona: &str, epoch: u64) -> SigningKey {
        group_signing::signing_key(&DEK, "g1", persona, "user-1", epoch).unwrap()
    }

    #[tokio::test]
    async fn the_creator_is_seeded_as_the_one_admin_with_a_signed_roster() {
        let mut c = conn().await;
        seed_creator(&mut c, "g1", "alice", ALICE, 1, &key("alice", 1), NOW)
            .await
            .unwrap();
        let members = list_members(&mut c).await.unwrap();
        assert_eq!(members.len(), 1);
        let a = &members[0];
        assert!(a.is_admin && a.status == MemberStatus::Active && !a.verified);
        assert_eq!(a.added_by_member_id, ALICE);
        assert_eq!(a.local_persona_id.as_deref(), Some("alice"));
        assert_eq!(
            a.signing_public_key,
            Some(key("alice", 1).verifying_key().to_bytes())
        );
        assert!(is_admin_self(&mut c).await.unwrap());
        assert_eq!(
            self_member(&mut c).await.unwrap(),
            Some((ALICE.to_owned(), "alice".to_owned()))
        );
        let roster = current_roster(&mut c, "g1").await.unwrap().unwrap();
        assert_eq!(roster.generation, 1);
        let state = roster_state(&mut c).await.unwrap().unwrap();
        group_signing::verify_roster(
            &roster,
            &state.signature,
            &key("alice", 1).verifying_key().to_bytes(),
        )
        .unwrap();
        // It runs once.
        assert!(matches!(
            seed_creator(&mut c, "g1", "alice", ALICE, 1, &key("alice", 1), NOW).await,
            Err(MemberStoreError::RosterAlreadyPinned)
        ));
    }

    #[tokio::test]
    async fn a_second_admin_is_refused_and_the_admin_flag_cannot_change() {
        let mut c = conn().await;
        seed_creator(&mut c, "g1", "alice", ALICE, 1, &key("alice", 1), NOW)
            .await
            .unwrap();
        let second = sqlx::query(
            "INSERT INTO group_members
             (member_id, key_epoch, signing_public_key, status, added_by_member_id,
              is_admin, first_seen_at)
             VALUES ('bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb', 1, x'00', 'active', 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', 1, 't')",
        )
        .execute(&mut c)
        .await;
        assert!(second.is_err(), "a second admin Persona");
        // The admin's own later epoch is the same Persona, so it is allowed.
        sqlx::query(
            "INSERT INTO group_members
             (member_id, key_epoch, signing_public_key, status, added_by_member_id,
              is_admin, first_seen_at)
             VALUES ('aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', 2, ?, 'active', 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', 1, 't')",
        )
        .bind(key("alice", 2).verifying_key().to_bytes().to_vec())
        .execute(&mut c)
        .await
        .unwrap();
        // The flag cannot be cleared or set.
        assert!(
            sqlx::query("UPDATE group_members SET is_admin = 0 WHERE member_id = 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'")
                .execute(&mut c)
                .await
                .is_err()
        );
        mark_invited(&mut c, "bob", ALICE, "inv-1", NOW)
            .await
            .unwrap();
        assert!(sqlx::query(
            "UPDATE group_members SET is_admin = 1 WHERE member_id = 'invited:inv-1'"
        )
        .execute(&mut c)
        .await
        .is_err());
        // The admin row cannot be deleted or handed to another Persona.
        assert!(sqlx::query(
            "DELETE FROM group_members WHERE member_id = 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa' AND key_epoch = 1"
        )
        .execute(&mut c)
        .await
        .is_err());
        assert!(
            sqlx::query("UPDATE group_members SET member_id = 'ccccccccccccccccccccccccccccccc2' WHERE member_id = 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa' AND key_epoch = 1")
                .execute(&mut c)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn an_invited_member_has_no_key_and_a_keyed_one_is_not_invited() {
        let mut c = conn().await;
        seed_creator(&mut c, "g1", "alice", ALICE, 1, &key("alice", 1), NOW)
            .await
            .unwrap();
        mark_invited(&mut c, "bob", ALICE, "inv-1", NOW)
            .await
            .unwrap();
        let bob = list_members(&mut c)
            .await
            .unwrap()
            .into_iter()
            .find(|m| m.local_persona_id.as_deref() == Some("bob"))
            .unwrap();
        assert_eq!(bob.member_id, "invited:inv-1");
        assert_eq!(bob.status, MemberStatus::Invited);
        assert_eq!(bob.signing_public_key, None);
        assert_eq!(bob.key_epoch, UNKNOWN_EPOCH);
        assert_eq!(bob.invitation_id.as_deref(), Some("inv-1"));
        // Not in the roster: it has no key to put there.
        let roster = current_roster(&mut c, "g1").await.unwrap().unwrap();
        assert!(roster
            .entries
            .iter()
            .all(|e| e.member_id != "invited:inv-1"));
        // Invited twice, or invited while active, is refused.
        assert!(matches!(
            mark_invited(&mut c, "bob", ALICE, "inv-2", NOW).await,
            Err(MemberStoreError::AlreadyMember(_))
        ));
        assert!(matches!(
            mark_invited(&mut c, "alice", ALICE, "inv-3", NOW).await,
            Err(MemberStoreError::AlreadyMember(_))
        ));
        // The table's own checks.
        for bad in [
            "INSERT INTO group_members (member_id, key_epoch, signing_public_key, status,
               added_by_member_id, first_seen_at) VALUES ('x', 1, NULL, 'active', 'a', 't')",
            "INSERT INTO group_members (member_id, key_epoch, signing_public_key, status,
               added_by_member_id, first_seen_at) VALUES ('x', 0, x'0102', 'invited', 'a', 't')",
            "INSERT INTO group_members (member_id, key_epoch, signing_public_key, status,
               added_by_member_id, first_seen_at) VALUES ('x', 2, NULL, 'invited', 'a', 't')",
        ] {
            assert!(sqlx::query(bad).execute(&mut c).await.is_err(), "{bad}");
        }
    }

    async fn admin_snapshot() -> (Roster, [u8; 64]) {
        let mut a = conn().await;
        seed_creator(&mut a, "g1", "alice", ALICE, 1, &key("alice", 1), NOW)
            .await
            .unwrap();
        let roster = current_roster(&mut a, "g1").await.unwrap().unwrap();
        let sig = group_signing::sign_roster(&roster, &key("alice", 1)).unwrap();
        (roster, sig)
    }

    #[tokio::test]
    async fn a_snapshot_is_pinned_once_with_the_invitees_own_row() {
        let (roster, sig) = admin_snapshot().await;
        let mut b = conn().await;
        let bob_pub = key("bob", 1).verifying_key().to_bytes();
        pin_snapshot(
            &mut b, "g1", &roster, &sig, "bob", BOB, 1, &bob_pub, "inv-1", NOW,
        )
        .await
        .unwrap();
        let members = list_members(&mut b).await.unwrap();
        assert_eq!(members.len(), 2);
        let alice = members.iter().find(|m| m.member_id == ALICE).unwrap();
        assert!(alice.is_admin && !alice.verified);
        assert_eq!(
            alice.signing_public_key,
            Some(key("alice", 1).verifying_key().to_bytes())
        );
        let me = members.iter().find(|m| m.member_id == BOB).unwrap();
        assert!(!me.is_admin && me.status == MemberStatus::Active);
        assert_eq!(me.added_by_member_id, ALICE);
        assert_eq!(me.local_persona_id.as_deref(), Some("bob"));
        assert_eq!(me.signing_public_key, Some(bob_pub));
        assert_eq!(
            self_member(&mut b).await.unwrap(),
            Some((BOB.to_owned(), "bob".to_owned()))
        );
        assert!(!is_admin_self(&mut b).await.unwrap());
        assert_eq!(roster_state(&mut b).await.unwrap().unwrap().generation, 1);
        assert!(admin_member(&mut b).await.unwrap().unwrap().member_id == ALICE);
        assert_eq!(
            pinned_key(&mut b, ALICE, 1).await.unwrap(),
            Some(key("alice", 1).verifying_key().to_bytes())
        );
        assert_eq!(pinned_key(&mut b, ALICE, 2).await.unwrap(), None);
        // Trust on first use happens once.
        assert!(matches!(
            pin_snapshot(&mut b, "g1", &roster, &sig, "bob", BOB, 1, &bob_pub, "inv-1", NOW).await,
            Err(MemberStoreError::RosterAlreadyPinned)
        ));
    }

    #[tokio::test]
    async fn a_snapshot_that_does_not_verify_is_refused_and_pins_nothing() {
        let (roster, sig) = admin_snapshot().await;
        let bob_pub = key("bob", 1).verifying_key().to_bytes();

        // Another group.
        let mut c = conn().await;
        assert!(matches!(
            pin_snapshot(&mut c, "g2", &roster, &sig, "bob", BOB, 1, &bob_pub, "i", NOW).await,
            Err(MemberStoreError::WrongGroup)
        ));
        // Signed by a non-admin key.
        let forged = group_signing_forge(&roster, &key("bob", 1));
        assert!(matches!(
            pin_snapshot(&mut c, "g1", &roster, &forged, "bob", BOB, 1, &bob_pub, "i", NOW).await,
            Err(MemberStoreError::Signing(SigningError::BadSignature))
        ));
        // A tampered roster.
        let mut tampered = roster.clone();
        tampered.generation = 9;
        assert!(
            pin_snapshot(&mut c, "g1", &tampered, &sig, "bob", BOB, 1, &bob_pub, "i", NOW)
                .await
                .is_err()
        );
        // A snapshot with no admin entry.
        let mut no_admin = roster.clone();
        no_admin.entries[0].is_admin = false;
        assert!(matches!(
            pin_snapshot(&mut c, "g1", &no_admin, &sig, "bob", BOB, 1, &bob_pub, "i", NOW).await,
            Err(MemberStoreError::NoAdminInSnapshot)
        ));
        // Nothing was written by any of them.
        assert!(list_members(&mut c).await.unwrap().is_empty());
        assert!(roster_state(&mut c).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn only_random_member_ids_are_accepted_and_the_invitee_cannot_reuse_one() {
        let (roster, sig) = admin_snapshot().await;
        let bob_pub = key("bob", 1).verifying_key().to_bytes();
        let mut c = conn().await;
        // The invitee's own id must have the member id shape (not a Persona id).
        for bad in [
            "bob",
            "0b2c8d3e-4f5a-4b6c-8d7e-9f0a1b2c3d4e",
            "BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB",
        ] {
            assert!(matches!(
                pin_snapshot(&mut c, "g1", &roster, &sig, "bob", bad, 1, &bob_pub, "i", NOW).await,
                Err(MemberStoreError::NotAMemberId)
            ));
        }
        // It cannot take the id of a member already in the roster.
        assert!(matches!(
            pin_snapshot(&mut c, "g1", &roster, &sig, "bob", ALICE, 1, &bob_pub, "i", NOW).await,
            Err(MemberStoreError::MemberIdTaken)
        ));
        // A roster that names an entry by a Persona id is refused, even if signed
        // by its own admin.
        let admin = key("mallory", 1);
        let named_by_persona = Roster {
            group_id: "g1".into(),
            generation: 1,
            admin_member_id: "mallory".into(),
            admin_epoch: 1,
            entries: vec![RosterEntry {
                member_id: "mallory".into(),
                key_epoch: 1,
                status: RosterStatus::Active,
                is_admin: true,
                public_key: admin.verifying_key().to_bytes(),
            }],
        };
        let sig = group_signing::sign_roster(&named_by_persona, &admin).unwrap();
        assert!(matches!(
            pin_snapshot(
                &mut c,
                "g1",
                &named_by_persona,
                &sig,
                "bob",
                BOB,
                1,
                &bob_pub,
                "i",
                NOW
            )
            .await,
            Err(MemberStoreError::NotAMemberId)
        ));
        assert!(list_members(&mut c).await.unwrap().is_empty());
        assert!(self_member(&mut c).await.unwrap().is_none());
        // The creator's own id has the same rule.
        assert!(matches!(
            seed_creator(&mut c, "g1", "alice", "alice", 1, &key("alice", 1), NOW).await,
            Err(MemberStoreError::NotAMemberId)
        ));
    }

    /// items.id=1069 T3 (Duet task 131, mutation M09). A roster that the pinned
    /// admin signed correctly, at a higher generation, that flags a second admin:
    /// once as a new member, once as a member already pinned. Only "it names a
    /// second admin" refuses either (for the new member the group.db trigger
    /// would refuse the row too, but as a database error, after the check).
    #[tokio::test]
    async fn t3_a_correctly_signed_roster_that_names_a_second_admin_is_refused() {
        const CAROL: &str = "cccccccccccccccccccccccccccccccc";
        let (snapshot, sig) = admin_snapshot().await;
        let mut b = conn().await;
        let bob_pub = key("bob", 1).verifying_key().to_bytes();
        pin_snapshot(
            &mut b, "g1", &snapshot, &sig, "bob", BOB, 1, &bob_pub, "inv-1", NOW,
        )
        .await
        .unwrap();
        let entry = |member: &str, persona: &str, is_admin: bool| RosterEntry {
            member_id: member.to_owned(),
            key_epoch: 1,
            status: RosterStatus::Active,
            is_admin,
            public_key: key(persona, 1).verifying_key().to_bytes(),
        };
        let roster_with = |entries: Vec<RosterEntry>| Roster {
            generation: 2,
            entries,
            ..snapshot.clone()
        };
        let alice = || entry(ALICE, "alice", true);
        let cases = [
            (
                "a new member",
                vec![
                    alice(),
                    entry(BOB, "bob", false),
                    entry(CAROL, "carol", true),
                ],
            ),
            ("a pinned member", vec![alice(), entry(BOB, "bob", true)]),
        ];
        for (what, entries) in cases {
            let roster = roster_with(entries);
            let signed = group_signing::sign_roster(&roster, &key("alice", 1)).unwrap();
            let out = apply_roster(&mut b, "g1", &roster, &signed, NOW).await;
            assert!(
                matches!(
                    out,
                    Err(MemberStoreError::Refused("it names a second admin"))
                ),
                "{what}: {out:?}"
            );
            assert_eq!(
                roster_state(&mut b).await.unwrap().unwrap().generation,
                1,
                "{what}"
            );
            assert_eq!(pinned_key(&mut b, CAROL, 1).await.unwrap(), None, "{what}");
            assert_eq!(
                admin_member(&mut b).await.unwrap().unwrap().member_id,
                ALICE
            );
        }
        // The same roster with only the one admin applies: the flag alone refused it.
        let roster = roster_with(vec![
            alice(),
            entry(BOB, "bob", false),
            entry(CAROL, "carol", false),
        ]);
        let signed = group_signing::sign_roster(&roster, &key("alice", 1)).unwrap();
        assert_eq!(
            apply_roster(&mut b, "g1", &roster, &signed, NOW)
                .await
                .unwrap(),
            RosterOutcome::Applied
        );
        assert_eq!(roster_state(&mut b).await.unwrap().unwrap().generation, 2);
    }

    /// A signature made over the roster's bytes by a key that is not the admin's.
    fn group_signing_forge(roster: &Roster, key: &SigningKey) -> [u8; 64] {
        use ed25519_dalek::Signer;
        key.sign(&roster.canonical_bytes().unwrap()).to_bytes()
    }

    // --- items.id=1070 H1: a replaced epoch signs nothing new ----------------

    fn successor_of_bob(new_key: &SigningKey) -> group_signing::SuccessorStatement {
        group_signing::SuccessorStatement {
            group_id: "g1".into(),
            member_id: BOB.into(),
            old_epoch: 1,
            new_epoch: 2,
            new_public_key: new_key.verifying_key().to_bytes(),
        }
    }

    /// {alice@1 admin} seeded, and a member's db pinned from it as Bob.
    async fn admin_and_bob() -> (SqliteConnection, SqliteConnection) {
        let mut a = conn().await;
        seed_creator(&mut a, "g1", "alice", ALICE, 1, &key("alice", 1), NOW)
            .await
            .unwrap();
        let roster = current_roster(&mut a, "g1").await.unwrap().unwrap();
        let state = roster_state(&mut a).await.unwrap().unwrap();
        let mut b = conn().await;
        pin_snapshot(
            &mut b,
            "g1",
            &roster,
            &state.signature,
            "bob",
            BOB,
            1,
            &key("bob", 1).verifying_key().to_bytes(),
            "inv-1",
            NOW,
        )
        .await
        .unwrap();
        (a, b)
    }

    /// Probe P3 turned around. The rival statement is applied to a key already
    /// superseded, so it still reaches the conflict rule.
    #[tokio::test]
    async fn p3_in_a_conflict_the_old_key_is_refused_too() {
        let (mut a, _) = admin_and_bob().await;
        let (_, mut b) = admin_and_bob().await;
        // Alice's db learns Bob's key the way a join would give it.
        sqlx::query(
            "INSERT INTO group_members (member_id, key_epoch, signing_public_key, status,
             added_by_member_id, is_admin, first_seen_at) VALUES (?, 1, ?, 'active', ?, 0, ?)",
        )
        .bind(BOB)
        .bind(key("bob", 1).verifying_key().to_bytes().to_vec())
        .bind(ALICE)
        .bind(NOW)
        .execute(&mut a)
        .await
        .unwrap();
        let real = successor_of_bob(&key("bob", 2));
        let rival = successor_of_bob(&key("mallory", 2));
        for c in [&mut a, &mut b] {
            for (stmt, want) in [
                (&real, SuccessorOutcome::Pinned),
                (&rival, SuccessorOutcome::Conflict),
            ] {
                let sig = group_signing::sign_successor(stmt, &key("bob", 1)).unwrap();
                let got = apply_successor(c, "g1", stmt, &sig, NOW).await.unwrap();
                assert_eq!(got, want);
            }
        }
        assert!(pinned_signer(&mut a, BOB, 2).await.unwrap().is_none());
        assert!(
            pinned_signer(&mut a, BOB, 1)
                .await
                .unwrap()
                .unwrap()
                .superseded
        );
    }

    /// A newcomer's snapshot pins both of the admin's keys and it has read no
    /// statement: the lower one is replaced all the same.
    #[tokio::test]
    async fn a_higher_pinned_epoch_replaces_the_lower_without_a_statement() {
        let roster = Roster {
            group_id: "g1".into(),
            generation: 3,
            admin_member_id: ALICE.into(),
            admin_epoch: 2,
            entries: [1, 2]
                .map(|epoch| RosterEntry {
                    member_id: ALICE.into(),
                    key_epoch: epoch,
                    status: RosterStatus::Active,
                    is_admin: true,
                    public_key: key("alice", epoch).verifying_key().to_bytes(),
                })
                .to_vec(),
        };
        let sig = group_signing::sign_roster(&roster, &key("alice", 2)).unwrap();
        let mut c = conn().await;
        pin_snapshot(
            &mut c,
            "g1",
            &roster,
            &sig,
            "bob",
            BOB,
            1,
            &key("bob", 1).verifying_key().to_bytes(),
            "inv-1",
            NOW,
        )
        .await
        .unwrap();
        assert!(list_successors(&mut c, "g1").await.unwrap().is_empty());
        assert!(
            pinned_signer(&mut c, ALICE, 1)
                .await
                .unwrap()
                .unwrap()
                .superseded
        );
        assert!(
            !pinned_signer(&mut c, ALICE, 2)
                .await
                .unwrap()
                .unwrap()
                .superseded
        );
        assert!(
            !pinned_signer(&mut c, BOB, 1)
                .await
                .unwrap()
                .unwrap()
                .superseded
        );
    }

    /// Probe P1 turned around. The member has applied the admin's statement but
    /// no roster since, so its stored admin epoch is still 1 and only the
    /// superseded check can refuse.
    #[tokio::test]
    async fn p1_the_old_admin_key_signs_no_roster_after_its_successor() {
        let (mut a, mut b) = admin_and_bob().await;
        record_own_successor(
            &mut a,
            "g1",
            ALICE,
            1,
            &key("alice", 1),
            2,
            &key("alice", 2),
            NOW,
        )
        .await
        .unwrap();
        for s in list_successors(&mut a, "g1").await.unwrap() {
            apply_successor(&mut b, "g1", &s.statement, &s.signature, NOW)
                .await
                .unwrap();
        }
        assert_eq!(roster_state(&mut b).await.unwrap().unwrap().admin_epoch, 1);
        let mut evil = current_roster(&mut b, "g1").await.unwrap().unwrap();
        evil.generation += 1;
        evil.admin_epoch = 1;
        evil.entries
            .retain(|e| e.member_id == ALICE && e.key_epoch == 1);
        let sig = group_signing::sign_roster(&evil, &key("alice", 1)).unwrap();
        let out = apply_roster(&mut b, "g1", &evil, &sig, NOW).await;
        assert!(matches!(out, Err(MemberStoreError::Refused(_))), "{out:?}");
    }

    /// The floor on its own: the stored admin epoch is 2 while nothing else here
    /// says epoch 1 was replaced (set by hand, so the check above cannot be what
    /// refuses).
    #[tokio::test]
    async fn a_roster_below_the_stored_admin_epoch_is_refused() {
        let (a, mut b) = admin_and_bob().await;
        drop(a);
        sqlx::query("UPDATE group_roster_state SET admin_epoch = 2")
            .execute(&mut b)
            .await
            .unwrap();
        let mut next = current_roster(&mut b, "g1").await.unwrap().unwrap();
        next.generation += 1;
        next.admin_epoch = 1;
        let sig = group_signing::sign_roster(&next, &key("alice", 1)).unwrap();
        let out = apply_roster(&mut b, "g1", &next, &sig, NOW).await;
        assert!(matches!(out, Err(MemberStoreError::Refused(_))), "{out:?}");
        assert_eq!(roster_state(&mut b).await.unwrap().unwrap().admin_epoch, 2);
    }

    // --- items.id=1070 M1: what a roster may add ----------------------------

    fn entry(member: &str, persona: &str, epoch: u64, status: RosterStatus) -> RosterEntry {
        RosterEntry {
            member_id: member.to_owned(),
            key_epoch: epoch,
            status,
            is_admin: false,
            public_key: key(persona, epoch).verifying_key().to_bytes(),
        }
    }

    const CAROL: &str = "cccccccccccccccccccccccccccccccc";

    /// Probe P2 turned around. Carol's db knows Alice and Bob@1. A roster that
    /// adds Bob@2 (and Bob@3 as removed) without his statement pins neither,
    /// and the rest of it applies. The statement then pins Bob@2.
    #[tokio::test]
    async fn p2_a_roster_adds_no_key_for_a_known_member_without_its_successor() {
        let (_, mut c) = admin_and_bob().await;
        let base = current_roster(&mut c, "g1").await.unwrap().unwrap();
        let mut next = base.clone();
        next.generation += 1;
        next.entries.extend([
            entry(BOB, "bob", 2, RosterStatus::Active),
            entry(BOB, "bob", 3, RosterStatus::Removed),
            entry(CAROL, "carol", 1, RosterStatus::Active),
        ]);
        let sig = group_signing::sign_roster(&next, &key("alice", 1)).unwrap();
        // Bob's db has Bob@1 as its own row.
        assert_eq!(
            apply_roster(&mut c, "g1", &next, &sig, NOW).await.unwrap(),
            RosterOutcome::Applied
        );
        assert!(pinned_signer(&mut c, BOB, 2).await.unwrap().is_none());
        assert!(pinned_signer(&mut c, BOB, 3).await.unwrap().is_none());
        assert!(pinned_signer(&mut c, CAROL, 1).await.unwrap().is_some());
        assert!(
            !pinned_signer(&mut c, BOB, 1)
                .await
                .unwrap()
                .unwrap()
                .superseded
        );
        assert_eq!(
            roster_state(&mut c).await.unwrap().unwrap().generation,
            next.generation
        );

        let stmt = successor_of_bob(&key("bob", 2));
        let sig = group_signing::sign_successor(&stmt, &key("bob", 1)).unwrap();
        assert_eq!(
            apply_successor(&mut c, "g1", &stmt, &sig, NOW)
                .await
                .unwrap(),
            SuccessorOutcome::Pinned
        );
        // A later roster carrying it agrees with the pinned row.
        next.generation += 1;
        next.entries
            .retain(|e| !(e.member_id == BOB && e.key_epoch == 3));
        let sig = group_signing::sign_roster(&next, &key("alice", 1)).unwrap();
        assert_eq!(
            apply_roster(&mut c, "g1", &next, &sig, NOW).await.unwrap(),
            RosterOutcome::Applied
        );
        assert!(pinned_signer(&mut c, BOB, 2).await.unwrap().is_some());
    }

    /// A member this install has never seen may arrive with both its epochs.
    #[tokio::test]
    async fn a_roster_adds_a_new_member_with_two_epochs() {
        let (_, mut c) = admin_and_bob().await;
        let mut next = current_roster(&mut c, "g1").await.unwrap().unwrap();
        next.generation += 1;
        next.entries.extend([
            entry(CAROL, "carol", 1, RosterStatus::Active),
            entry(CAROL, "carol", 2, RosterStatus::Active),
        ]);
        let sig = group_signing::sign_roster(&next, &key("alice", 1)).unwrap();
        apply_roster(&mut c, "g1", &next, &sig, NOW).await.unwrap();
        assert!(pinned_signer(&mut c, CAROL, 1).await.unwrap().is_some());
        assert!(pinned_signer(&mut c, CAROL, 2).await.unwrap().is_some());
    }

    // --- items.id=1073: closing the group -----------------------------------

    /// The admin's closing roster at the next generation, built by hand from what
    /// `db` holds, signed with `signer`.
    async fn closing_from(
        db: &mut SqliteConnection,
        admin_epoch: u64,
        signer: &SigningKey,
    ) -> (Roster, [u8; 64]) {
        let mut r = current_roster(db, "g1").await.unwrap().unwrap();
        r.generation += 1;
        r.admin_epoch = admin_epoch;
        for e in &mut r.entries {
            e.status = RosterStatus::Removed;
        }
        let sig = group_signing::sign_roster(&r, signer).unwrap();
        (r, sig)
    }

    /// T2. Bob applies Alice's close: the group is closed there, the admin's row
    /// is removed and the generation moved.
    #[tokio::test]
    async fn a_closing_roster_closes_the_group() {
        let (mut a, mut b) = admin_and_bob().await;
        assert!(!is_closed(&mut a).await.unwrap());
        assert!(!is_closed(&mut b).await.unwrap());
        let (roster, sig) = close_roster(&mut a, "g1", &key("alice", 1), NOW)
            .await
            .unwrap();
        assert!(roster.is_closing() && roster.generation == 2);
        assert!(is_closed(&mut a).await.unwrap(), "the admin's own install");
        assert_eq!(
            apply_roster(&mut b, "g1", &roster, &sig, NOW)
                .await
                .unwrap(),
            RosterOutcome::Applied
        );
        assert!(is_closed(&mut b).await.unwrap());
        assert_eq!(roster_state(&mut b).await.unwrap().unwrap().generation, 2);
        let alice = list_members(&mut b)
            .await
            .unwrap()
            .into_iter()
            .find(|m| m.member_id == ALICE)
            .unwrap();
        assert_eq!(alice.status, MemberStatus::Removed);
        assert!(alice.removed_at.is_some());
    }

    /// T2b. An ordinary roster may mark a REPLACED admin epoch removed. That is
    /// not a close: only the admin's row at the stored epoch counts.
    #[tokio::test]
    async fn an_old_admin_epoch_marked_removed_by_an_open_roster_is_not_a_close() {
        let (mut a, mut b) = admin_and_bob().await;
        record_own_successor(
            &mut a,
            "g1",
            ALICE,
            1,
            &key("alice", 1),
            2,
            &key("alice", 2),
            NOW,
        )
        .await
        .unwrap();
        for st in list_successors(&mut a, "g1").await.unwrap() {
            apply_successor(&mut b, "g1", &st.statement, &st.signature, NOW)
                .await
                .unwrap();
        }
        // Alice's roster at her new epoch, naming her old epoch removed.
        let mut next = current_roster(&mut a, "g1").await.unwrap().unwrap();
        next.generation += 1;
        for e in &mut next.entries {
            if e.member_id == ALICE && e.key_epoch == 1 {
                e.status = RosterStatus::Removed;
            }
        }
        assert!(!next.is_closing());
        let sig = group_signing::sign_roster(&next, &key("alice", 2)).unwrap();
        assert_eq!(
            apply_roster(&mut b, "g1", &next, &sig, NOW).await.unwrap(),
            RosterOutcome::Applied
        );
        let epoch1 = list_members(&mut b)
            .await
            .unwrap()
            .into_iter()
            .find(|m| m.member_id == ALICE && m.key_epoch == 1)
            .unwrap();
        assert_eq!(epoch1.status, MemberStatus::Removed);
        assert!(!is_closed(&mut b).await.unwrap());
    }

    /// T13. Bob holds himself active, and the admin never listed him: the close
    /// still ends his membership here.
    #[tokio::test]
    async fn a_closing_roster_removes_a_member_it_does_not_list() {
        let (mut a, mut b) = admin_and_bob().await;
        let (roster, sig) = close_roster(&mut a, "g1", &key("alice", 1), NOW)
            .await
            .unwrap();
        assert!(!roster.entries.iter().any(|e| e.member_id == BOB));
        apply_roster(&mut b, "g1", &roster, &sig, NOW)
            .await
            .unwrap();
        let bob = list_members(&mut b)
            .await
            .unwrap()
            .into_iter()
            .find(|m| m.member_id == BOB)
            .unwrap();
        assert_eq!(bob.status, MemberStatus::Removed);
        assert!(bob.removed_at.is_some() && bob.removed_at_generation == Some(2));
    }

    /// T3. After the close nothing applies: a newer honest roster, a successor,
    /// a join, an invitation, a departure.
    #[tokio::test]
    async fn nothing_applies_after_the_close() {
        let (mut a, mut b) = admin_and_bob().await;
        let (roster, sig) = close_roster(&mut a, "g1", &key("alice", 1), NOW)
            .await
            .unwrap();
        apply_roster(&mut b, "g1", &roster, &sig, NOW)
            .await
            .unwrap();

        // A newer roster that lists Alice active again, signed by her key.
        for db in [&mut a, &mut b] {
            let mut again = current_roster(db, "g1").await.unwrap().unwrap();
            again.generation += 5;
            for e in &mut again.entries {
                e.status = RosterStatus::Active;
            }
            let sig = group_signing::sign_roster(&again, &key("alice", 1)).unwrap();
            let out = apply_roster(db, "g1", &again, &sig, NOW).await;
            assert!(matches!(out, Err(MemberStoreError::Closed)), "{out:?}");
        }
        // The roster it already holds, again: the closed refusal, not a replay.
        let out = apply_roster(&mut b, "g1", &roster, &sig, NOW).await;
        assert!(matches!(out, Err(MemberStoreError::Closed)), "{out:?}");

        // A successor statement of Bob's.
        let st = successor_of_bob(&key("bob", 2));
        let st_sig = group_signing::sign_successor(&st, &key("bob", 1)).unwrap();
        let out = apply_successor(&mut b, "g1", &st, &st_sig, NOW).await;
        assert!(matches!(out, Err(MemberStoreError::Closed)), "{out:?}");

        // The admin's own: a join, an invitation, a departure, a re-sign, a close.
        let join = group_signing::JoinStatement {
            group_id: "g1".into(),
            invitation_id: "inv-9".into(),
            member_id: CAROL.into(),
            key_epoch: 1,
            public_key: key("carol", 1).verifying_key().to_bytes(),
        };
        let join_sig = group_signing::sign_join(&join, &key("carol", 1)).unwrap();
        let out = apply_join(&mut a, "g1", &join, &join_sig, &key("alice", 1)).await;
        assert!(matches!(out, Err(MemberStoreError::Closed)), "{out:?}");
        let out = mark_invited(&mut a, "carol", ALICE, "inv-9", NOW).await;
        assert!(matches!(out, Err(MemberStoreError::Closed)), "{out:?}");
        let out = mark_departed(&mut a, "g1", BOB, NOW, Some(&key("alice", 1))).await;
        assert!(matches!(out, Err(MemberStoreError::Closed)), "{out:?}");
        let out = re_sign_roster(&mut a, "g1", &key("alice", 1)).await;
        assert!(matches!(out, Err(MemberStoreError::Closed)), "{out:?}");
        let out = close_roster(&mut a, "g1", &key("alice", 1), NOW).await;
        assert!(matches!(out, Err(MemberStoreError::Closed)), "{out:?}");
        let out = record_own_successor(
            &mut a,
            "g1",
            ALICE,
            1,
            &key("alice", 1),
            2,
            &key("alice", 2),
            NOW,
        )
        .await;
        assert!(matches!(out, Err(MemberStoreError::Closed)), "{out:?}");
    }

    /// T4. Before it has seen the close, an install that is sent the roster it
    /// already holds again gets NotNewer, and a lower one too.
    #[tokio::test]
    async fn a_replayed_pre_close_roster_is_not_newer() {
        let (a, mut b) = admin_and_bob().await;
        drop(a);
        let held = current_roster(&mut b, "g1").await.unwrap().unwrap();
        let held_sig = roster_state(&mut b).await.unwrap().unwrap().signature;
        assert_eq!(
            apply_roster(&mut b, "g1", &held, &held_sig, NOW)
                .await
                .unwrap(),
            RosterOutcome::NotNewer
        );
        let mut lower = held.clone();
        lower.generation = 0;
        let sig = group_signing::sign_roster(&lower, &key("alice", 1)).unwrap();
        assert_eq!(
            apply_roster(&mut b, "g1", &lower, &sig, NOW).await.unwrap(),
            RosterOutcome::NotNewer
        );
    }

    /// T5. A close signed by a key Bob does not pin, or by Alice's replaced
    /// epoch, closes nothing.
    #[tokio::test]
    async fn a_forged_close_is_refused() {
        let (mut a, mut b) = admin_and_bob().await;
        // 1. Carries Alice's real key, signed by someone else.
        let (roster, _) = closing_from(&mut b, 1, &key("alice", 1)).await;
        let forged = group_signing_forge(&roster, &key("eve", 1));
        let out = apply_roster(&mut b, "g1", &roster, &forged, NOW).await;
        assert!(
            matches!(
                out,
                Err(MemberStoreError::Signing(SigningError::BadSignature))
            ),
            "{out:?}"
        );
        // 2. Signed by Alice's epoch 1 after her statement for epoch 2 reached Bob.
        record_own_successor(
            &mut a,
            "g1",
            ALICE,
            1,
            &key("alice", 1),
            2,
            &key("alice", 2),
            NOW,
        )
        .await
        .unwrap();
        for st in list_successors(&mut a, "g1").await.unwrap() {
            apply_successor(&mut b, "g1", &st.statement, &st.signature, NOW)
                .await
                .unwrap();
        }
        assert_eq!(roster_state(&mut b).await.unwrap().unwrap().admin_epoch, 1);
        let (roster, sig) = closing_from(&mut b, 1, &key("alice", 1)).await;
        let out = apply_roster(&mut b, "g1", &roster, &sig, NOW).await;
        assert!(matches!(out, Err(MemberStoreError::Refused(_))), "{out:?}");
        assert!(!is_closed(&mut b).await.unwrap());
    }

    /// Only the admin closes, and only once.
    #[tokio::test]
    async fn only_the_admin_closes_the_group_and_only_once() {
        let (mut a, mut b) = admin_and_bob().await;
        let out = close_roster(&mut b, "g1", &key("bob", 1), NOW).await;
        assert!(matches!(out, Err(MemberStoreError::Refused(_))), "{out:?}");
        assert!(!is_closed(&mut b).await.unwrap());
        close_roster(&mut a, "g1", &key("alice", 1), NOW)
            .await
            .unwrap();
        let out = close_roster(&mut a, "g1", &key("alice", 1), NOW).await;
        assert!(matches!(out, Err(MemberStoreError::Closed)), "{out:?}");
        // The admin alone: a group of one closes the same way.
        let mut solo = conn().await;
        seed_creator(&mut solo, "g1", "alice", ALICE, 1, &key("alice", 1), NOW)
            .await
            .unwrap();
        let (roster, sig) = close_roster(&mut solo, "g1", &key("alice", 1), NOW)
            .await
            .unwrap();
        group_signing::verify_roster(&roster, &sig, &key("alice", 1).verifying_key().to_bytes())
            .unwrap();
        assert!(is_closed(&mut solo).await.unwrap());
    }

    /// T17. A group made before items.id=659 has no roster and is open: the
    /// writers' check does not close it.
    #[tokio::test]
    async fn a_group_with_no_roster_is_open() {
        let mut c = conn().await;
        assert!(roster_state(&mut c).await.unwrap().is_none());
        assert!(!is_closed(&mut c).await.unwrap());
        ensure_open(&mut c).await.unwrap();
    }

    /// T18. A closing roster is not a snapshot an invitation can carry.
    #[tokio::test]
    async fn a_closing_roster_is_refused_as_an_invitation_snapshot() {
        let (mut a, _) = admin_and_bob().await;
        let (roster, sig) = close_roster(&mut a, "g1", &key("alice", 1), NOW)
            .await
            .unwrap();
        let out = verify_snapshot("g1", &roster, &sig);
        assert!(
            matches!(out, Err(MemberStoreError::NoAdminInSnapshot)),
            "{out:?}"
        );
        let mut fresh = conn().await;
        let out = pin_snapshot(
            &mut fresh,
            "g1",
            &roster,
            &sig,
            "bob",
            BOB,
            1,
            &key("bob", 1).verifying_key().to_bytes(),
            "inv-1",
            NOW,
        )
        .await;
        assert!(
            matches!(out, Err(MemberStoreError::NoAdminInSnapshot)),
            "{out:?}"
        );
        assert!(roster_state(&mut fresh).await.unwrap().is_none());
    }

    /// items.id=659, task 155 M2 (its X2 as a test). After the admin replaced its
    /// key (epoch 1 -> 2), whoever holds the REPLACED key signs a rival successor
    /// statement for epoch 1. The admin's own install, a member that applied the
    /// admin's roster at epoch 2, and a newcomer that pinned the admin's snapshot
    /// all refuse it, nothing is marked conflicted, and the admin's close still
    /// reaches the member. The admin's genuine statement read again is
    /// AlreadyKnown, not refused.
    #[tokio::test]
    async fn a_rival_successor_made_with_a_replaced_admin_key_is_refused() {
        let (mut a, mut b) = admin_and_bob().await;
        record_own_successor(
            &mut a,
            "g1",
            ALICE,
            1,
            &key("alice", 1),
            2,
            &key("alice", 2),
            NOW,
        )
        .await
        .unwrap();
        let genuine = list_successors(&mut a, "g1").await.unwrap();
        for st in &genuine {
            apply_successor(&mut b, "g1", &st.statement, &st.signature, NOW)
                .await
                .unwrap();
        }
        let r = current_roster(&mut a, "g1").await.unwrap().unwrap();
        let s = roster_state(&mut a).await.unwrap().unwrap();
        assert_eq!(
            apply_roster(&mut b, "g1", &r, &s.signature, NOW)
                .await
                .unwrap(),
            RosterOutcome::Applied
        );
        // A newcomer invited now pins the roster the admin holds.
        let mut c = conn().await;
        pin_snapshot(
            &mut c,
            "g1",
            &r,
            &s.signature,
            "carol",
            "cccccccccccccccccccccccccccccccc",
            1,
            &key("carol", 1).verifying_key().to_bytes(),
            "inv-2",
            NOW,
        )
        .await
        .unwrap();
        for (what, db) in [("admin", &mut a), ("member", &mut b), ("newcomer", &mut c)] {
            let old = list_members(db)
                .await
                .unwrap()
                .into_iter()
                .find(|m| m.member_id == ALICE && m.key_epoch == 1)
                .unwrap();
            assert_eq!(old.status, MemberStatus::Removed, "{what}");
            assert!(!is_closed(db).await.unwrap(), "{what}");
        }

        let thief = SigningKey::from_bytes(&[9u8; 32]);
        let rival = group_signing::SuccessorStatement {
            group_id: "g1".into(),
            member_id: ALICE.into(),
            old_epoch: 1,
            new_epoch: 3,
            new_public_key: thief.verifying_key().to_bytes(),
        };
        let rsig = group_signing::sign_successor(&rival, &key("alice", 1)).unwrap();
        for (what, db) in [("admin", &mut a), ("member", &mut b), ("newcomer", &mut c)] {
            let out = apply_successor(db, "g1", &rival, &rsig, NOW).await;
            assert!(
                matches!(out, Err(MemberStoreError::Refused(_))),
                "{what}: {out:?}"
            );
            assert!(
                list_successors(db, "g1")
                    .await
                    .unwrap()
                    .iter()
                    .all(|s| !s.conflict),
                "{what}"
            );
            assert_eq!(pinned_key(db, ALICE, 3).await.unwrap(), None, "{what}");
        }
        for st in &genuine {
            assert_eq!(
                apply_successor(&mut b, "g1", &st.statement, &st.signature, NOW)
                    .await
                    .unwrap(),
                SuccessorOutcome::AlreadyKnown
            );
        }

        let (closing, csig) = close_roster(&mut a, "g1", &key("alice", 2), NOW)
            .await
            .unwrap();
        assert_eq!(
            apply_roster(&mut b, "g1", &closing, &csig, NOW)
                .await
                .unwrap(),
            RosterOutcome::Applied
        );
        assert!(is_closed(&mut b).await.unwrap());
    }
}
