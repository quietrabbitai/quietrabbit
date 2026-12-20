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

use crate::auth::group_signing::{self, Roster, RosterEntry, RosterStatus, SigningError};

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
    #[error("This group has no admin yet")]
    NoAdmin,
    #[error("A stored value is out of range: {0}")]
    OutOfRange(&'static str),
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
    pub persona_id: String,
    pub key_epoch: u64,
    pub signing_public_key: Option<[u8; 32]>,
    pub status: MemberStatus,
    pub added_by_persona_id: String,
    pub is_admin: bool,
    pub first_seen_at: String,
    pub removed_at_generation: Option<u64>,
    pub verified: bool,
    pub invitation_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RosterState {
    pub generation: u64,
    pub admin_persona_id: String,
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
        persona_id: row.try_get("persona_id")?,
        key_epoch: to_u64(row.try_get("key_epoch")?, "key_epoch")?,
        signing_public_key: key32(row.try_get("signing_public_key")?)?,
        status: MemberStatus::parse(&status).ok_or(MemberStoreError::OutOfRange("status"))?,
        added_by_persona_id: row.try_get("added_by_persona_id")?,
        is_admin: row.try_get::<i64, _>("is_admin")? == 1,
        first_seen_at: row.try_get("first_seen_at")?,
        removed_at_generation: row
            .try_get::<Option<i64>, _>("removed_at_generation")?
            .map(|g| to_u64(g, "removed_at_generation"))
            .transpose()?,
        verified: row.try_get::<i64, _>("verified")? == 1,
        invitation_id: row.try_get("invitation_id")?,
    })
}

const MEMBER_COLUMNS: &str = "persona_id, key_epoch, signing_public_key, status, \
     added_by_persona_id, is_admin, first_seen_at, removed_at_generation, verified, invitation_id";

/// Every row, ordered by Persona then epoch.
pub async fn list_members(conn: &mut SqliteConnection) -> Result<Vec<Member>, MemberStoreError> {
    let rows = sqlx::query(&format!(
        "SELECT {MEMBER_COLUMNS} FROM group_members ORDER BY persona_id, key_epoch"
    ))
    .fetch_all(&mut *conn)
    .await?;
    rows.iter().map(member_from_row).collect()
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

/// True when `persona_id` is this group's admin as this install has pinned it.
pub async fn is_admin_persona(
    conn: &mut SqliteConnection,
    persona_id: &str,
) -> Result<bool, MemberStoreError> {
    Ok(admin_member(conn)
        .await?
        .is_some_and(|a| a.persona_id == persona_id))
}

/// The pinned key of one Persona for one epoch, if this install has it.
pub async fn pinned_key(
    conn: &mut SqliteConnection,
    persona_id: &str,
    key_epoch: u64,
) -> Result<Option<[u8; 32]>, MemberStoreError> {
    let blob: Option<Option<Vec<u8>>> = sqlx::query_scalar(
        "SELECT signing_public_key FROM group_members WHERE persona_id = ? AND key_epoch = ?",
    )
    .bind(persona_id)
    .bind(to_i64(key_epoch, "key_epoch")?)
    .fetch_optional(&mut *conn)
    .await?;
    key32(blob.flatten())
}

/// The roster state, if a roster has been seeded or pinned.
pub async fn roster_state(
    conn: &mut SqliteConnection,
) -> Result<Option<RosterState>, MemberStoreError> {
    let row = sqlx::query(
        "SELECT generation, admin_persona_id, admin_epoch, signature
         FROM group_roster_state WHERE id = 1",
    )
    .fetch_optional(&mut *conn)
    .await?;
    let Some(row) = row else { return Ok(None) };
    let sig: Vec<u8> = row.try_get("signature")?;
    Ok(Some(RosterState {
        generation: to_u64(row.try_get("generation")?, "generation")?,
        admin_persona_id: row.try_get("admin_persona_id")?,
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
        admin_persona_id: state.admin_persona_id,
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
            persona_id: m.persona_id,
            key_epoch: m.key_epoch,
            status,
            is_admin: m.is_admin,
            public_key,
        });
    }
    Ok(entries)
}

/// Seed a new group: the creator is the admin (decisions.id=921), pinned with
/// its own key for `epoch`, and the roster of generation 1 is signed by it.
/// Refuses a group that already has a roster, so it runs once.
pub async fn seed_creator(
    conn: &mut SqliteConnection,
    group_id: &str,
    creator_persona_id: &str,
    epoch: u64,
    creator_key: &SigningKey,
    now: &str,
) -> Result<(), MemberStoreError> {
    if roster_state(conn).await?.is_some() {
        return Err(MemberStoreError::RosterAlreadyPinned);
    }
    let public_key = creator_key.verifying_key().to_bytes();
    let roster = Roster {
        group_id: group_id.to_owned(),
        generation: 1,
        admin_persona_id: creator_persona_id.to_owned(),
        admin_epoch: epoch,
        entries: vec![RosterEntry {
            persona_id: creator_persona_id.to_owned(),
            key_epoch: epoch,
            status: RosterStatus::Active,
            is_admin: true,
            public_key,
        }],
    };
    let signature = group_signing::sign_roster(&roster, creator_key)?;
    let epoch_i = to_i64(epoch, "key_epoch")?;
    let mut tx = conn.begin().await?;
    sqlx::query(
        "INSERT INTO group_members
         (persona_id, key_epoch, signing_public_key, status, added_by_persona_id,
          is_admin, first_seen_at)
         VALUES (?, ?, ?, 'active', ?, 1, ?)",
    )
    .bind(creator_persona_id)
    .bind(epoch_i)
    .bind(public_key.to_vec())
    .bind(creator_persona_id)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO group_roster_state (id, generation, admin_persona_id, admin_epoch, signature)
         VALUES (1, 1, ?, ?, ?)",
    )
    .bind(creator_persona_id)
    .bind(epoch_i)
    .bind(signature.to_vec())
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Record that the admin invited `persona_id`: an 'invited' row with no key.
/// Refuses a Persona that is already active or invited. A removed Persona may
/// be invited again.
pub async fn mark_invited(
    conn: &mut SqliteConnection,
    persona_id: &str,
    added_by_persona_id: &str,
    invitation_id: &str,
    now: &str,
) -> Result<(), MemberStoreError> {
    let open: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM group_members WHERE persona_id = ? AND status IN ('invited', 'active')",
    )
    .bind(persona_id)
    .fetch_one(&mut *conn)
    .await?;
    if open > 0 {
        return Err(MemberStoreError::AlreadyMember(persona_id.to_owned()));
    }
    sqlx::query(
        "INSERT INTO group_members
         (persona_id, key_epoch, signing_public_key, status, added_by_persona_id,
          is_admin, first_seen_at, invitation_id)
         VALUES (?, 0, NULL, 'invited', ?, 0, ?, ?)",
    )
    .bind(persona_id)
    .bind(added_by_persona_id)
    .bind(now)
    .bind(invitation_id)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Check a snapshot without storing anything: it is for `group_id`, it names an
/// admin entry, and its signature verifies against the admin key the snapshot
/// itself carries (trust on first use: there is no earlier key to hold it to).
pub fn verify_snapshot(
    group_id: &str,
    roster: &Roster,
    signature: &[u8; 64],
) -> Result<(), MemberStoreError> {
    if roster.group_id != group_id {
        return Err(MemberStoreError::WrongGroup);
    }
    let admin_key = roster
        .entries
        .iter()
        .find(|e| {
            e.persona_id == roster.admin_persona_id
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
/// written. Only an invited row with this invitation id is touched.
pub async fn forget_invited(
    conn: &mut SqliteConnection,
    persona_id: &str,
    invitation_id: &str,
) -> Result<(), MemberStoreError> {
    sqlx::query(
        "DELETE FROM group_members
         WHERE persona_id = ? AND status = 'invited' AND invitation_id = ?",
    )
    .bind(persona_id)
    .bind(invitation_id)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Pin an admin-signed roster snapshot into a group.db that has no roster yet
/// (trust on first use, decisions.id=919) and add the invitee's own row as
/// active. The snapshot's signature is checked against the admin key the
/// snapshot carries, and its group id must be `group_id`. Every pinned entry
/// starts unverified. Runs on the invitee's own new group.db.
#[allow(clippy::too_many_arguments)]
pub async fn pin_snapshot(
    conn: &mut SqliteConnection,
    group_id: &str,
    roster: &Roster,
    signature: &[u8; 64],
    own_persona_id: &str,
    own_epoch: u64,
    own_public_key: &[u8; 32],
    invitation_id: &str,
    now: &str,
) -> Result<(), MemberStoreError> {
    if roster_state(conn).await?.is_some() {
        return Err(MemberStoreError::RosterAlreadyPinned);
    }
    verify_snapshot(group_id, roster, signature)?;

    let mut tx = conn.begin().await?;
    for e in &roster.entries {
        let removed_at = (e.status == RosterStatus::Removed).then_some(roster.generation);
        sqlx::query(
            "INSERT INTO group_members
             (persona_id, key_epoch, signing_public_key, status, added_by_persona_id,
              is_admin, first_seen_at, removed_at_generation, verified)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, 0)",
        )
        .bind(&e.persona_id)
        .bind(to_i64(e.key_epoch, "key_epoch")?)
        .bind(e.public_key.to_vec())
        .bind(match e.status {
            RosterStatus::Active => "active",
            RosterStatus::Removed => "removed",
        })
        .bind(&roster.admin_persona_id)
        .bind(i64::from(e.is_admin))
        .bind(now)
        .bind(removed_at.map(|g| to_i64(g, "generation")).transpose()?)
        .execute(&mut *tx)
        .await?;
    }
    sqlx::query(
        "INSERT INTO group_members
         (persona_id, key_epoch, signing_public_key, status, added_by_persona_id,
          is_admin, first_seen_at, invitation_id)
         VALUES (?, ?, ?, 'active', ?, 0, ?, ?)",
    )
    .bind(own_persona_id)
    .bind(to_i64(own_epoch, "key_epoch")?)
    .bind(own_public_key.to_vec())
    .bind(&roster.admin_persona_id)
    .bind(now)
    .bind(invitation_id)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO group_roster_state (id, generation, admin_persona_id, admin_epoch, signature)
         VALUES (1, ?, ?, ?, ?)",
    )
    .bind(to_i64(roster.generation, "generation")?)
    .bind(&roster.admin_persona_id)
    .bind(to_i64(roster.admin_epoch, "admin_epoch")?)
    .bind(signature.to_vec())
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::persistence::migrations::run_migrations;
    use sqlx::Connection;

    const DEK: [u8; 32] = [0x42u8; 32];
    const NOW: &str = "2026-12-20T00:00:00Z";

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
        seed_creator(&mut c, "g1", "alice", 1, &key("alice", 1), NOW)
            .await
            .unwrap();
        let members = list_members(&mut c).await.unwrap();
        assert_eq!(members.len(), 1);
        let a = &members[0];
        assert!(a.is_admin && a.status == MemberStatus::Active && !a.verified);
        assert_eq!(a.added_by_persona_id, "alice");
        assert_eq!(
            a.signing_public_key,
            Some(key("alice", 1).verifying_key().to_bytes())
        );
        assert!(is_admin_persona(&mut c, "alice").await.unwrap());
        assert!(!is_admin_persona(&mut c, "bob").await.unwrap());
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
            seed_creator(&mut c, "g1", "alice", 1, &key("alice", 1), NOW).await,
            Err(MemberStoreError::RosterAlreadyPinned)
        ));
    }

    #[tokio::test]
    async fn a_second_admin_is_refused_and_the_admin_flag_cannot_change() {
        let mut c = conn().await;
        seed_creator(&mut c, "g1", "alice", 1, &key("alice", 1), NOW)
            .await
            .unwrap();
        let second = sqlx::query(
            "INSERT INTO group_members
             (persona_id, key_epoch, signing_public_key, status, added_by_persona_id,
              is_admin, first_seen_at)
             VALUES ('bob', 1, x'00', 'active', 'alice', 1, 't')",
        )
        .execute(&mut c)
        .await;
        assert!(second.is_err(), "a second admin Persona");
        // The admin's own later epoch is the same Persona, so it is allowed.
        sqlx::query(
            "INSERT INTO group_members
             (persona_id, key_epoch, signing_public_key, status, added_by_persona_id,
              is_admin, first_seen_at)
             VALUES ('alice', 2, ?, 'active', 'alice', 1, 't')",
        )
        .bind(key("alice", 2).verifying_key().to_bytes().to_vec())
        .execute(&mut c)
        .await
        .unwrap();
        // The flag cannot be cleared or set.
        assert!(
            sqlx::query("UPDATE group_members SET is_admin = 0 WHERE persona_id = 'alice'")
                .execute(&mut c)
                .await
                .is_err()
        );
        mark_invited(&mut c, "bob", "alice", "inv-1", NOW)
            .await
            .unwrap();
        assert!(
            sqlx::query("UPDATE group_members SET is_admin = 1 WHERE persona_id = 'bob'")
                .execute(&mut c)
                .await
                .is_err()
        );
        // The admin row cannot be deleted or handed to another Persona.
        assert!(sqlx::query(
            "DELETE FROM group_members WHERE persona_id = 'alice' AND key_epoch = 1"
        )
        .execute(&mut c)
        .await
        .is_err());
        assert!(
            sqlx::query("UPDATE group_members SET persona_id = 'bob2' WHERE persona_id = 'alice' AND key_epoch = 1")
                .execute(&mut c)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn an_invited_member_has_no_key_and_a_keyed_one_is_not_invited() {
        let mut c = conn().await;
        seed_creator(&mut c, "g1", "alice", 1, &key("alice", 1), NOW)
            .await
            .unwrap();
        mark_invited(&mut c, "bob", "alice", "inv-1", NOW)
            .await
            .unwrap();
        let bob = list_members(&mut c)
            .await
            .unwrap()
            .into_iter()
            .find(|m| m.persona_id == "bob")
            .unwrap();
        assert_eq!(bob.status, MemberStatus::Invited);
        assert_eq!(bob.signing_public_key, None);
        assert_eq!(bob.key_epoch, UNKNOWN_EPOCH);
        assert_eq!(bob.invitation_id.as_deref(), Some("inv-1"));
        // Not in the roster: it has no key to put there.
        let roster = current_roster(&mut c, "g1").await.unwrap().unwrap();
        assert!(roster.entries.iter().all(|e| e.persona_id != "bob"));
        // Invited twice, or invited while active, is refused.
        assert!(matches!(
            mark_invited(&mut c, "bob", "alice", "inv-2", NOW).await,
            Err(MemberStoreError::AlreadyMember(_))
        ));
        assert!(matches!(
            mark_invited(&mut c, "alice", "alice", "inv-3", NOW).await,
            Err(MemberStoreError::AlreadyMember(_))
        ));
        // The table's own checks.
        for bad in [
            "INSERT INTO group_members (persona_id, key_epoch, signing_public_key, status,
               added_by_persona_id, first_seen_at) VALUES ('x', 1, NULL, 'active', 'a', 't')",
            "INSERT INTO group_members (persona_id, key_epoch, signing_public_key, status,
               added_by_persona_id, first_seen_at) VALUES ('x', 0, x'0102', 'invited', 'a', 't')",
            "INSERT INTO group_members (persona_id, key_epoch, signing_public_key, status,
               added_by_persona_id, first_seen_at) VALUES ('x', 2, NULL, 'invited', 'a', 't')",
        ] {
            assert!(sqlx::query(bad).execute(&mut c).await.is_err(), "{bad}");
        }
    }

    async fn admin_snapshot() -> (Roster, [u8; 64]) {
        let mut a = conn().await;
        seed_creator(&mut a, "g1", "alice", 1, &key("alice", 1), NOW)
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
            &mut b, "g1", &roster, &sig, "bob", 1, &bob_pub, "inv-1", NOW,
        )
        .await
        .unwrap();
        let members = list_members(&mut b).await.unwrap();
        assert_eq!(members.len(), 2);
        let alice = members.iter().find(|m| m.persona_id == "alice").unwrap();
        assert!(alice.is_admin && !alice.verified);
        assert_eq!(
            alice.signing_public_key,
            Some(key("alice", 1).verifying_key().to_bytes())
        );
        let me = members.iter().find(|m| m.persona_id == "bob").unwrap();
        assert!(!me.is_admin && me.status == MemberStatus::Active);
        assert_eq!(me.added_by_persona_id, "alice");
        assert_eq!(me.signing_public_key, Some(bob_pub));
        assert_eq!(roster_state(&mut b).await.unwrap().unwrap().generation, 1);
        assert!(admin_member(&mut b).await.unwrap().unwrap().persona_id == "alice");
        assert_eq!(
            pinned_key(&mut b, "alice", 1).await.unwrap(),
            Some(key("alice", 1).verifying_key().to_bytes())
        );
        assert_eq!(pinned_key(&mut b, "alice", 2).await.unwrap(), None);
        // Trust on first use happens once.
        assert!(matches!(
            pin_snapshot(&mut b, "g1", &roster, &sig, "bob", 1, &bob_pub, "inv-1", NOW).await,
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
            pin_snapshot(&mut c, "g2", &roster, &sig, "bob", 1, &bob_pub, "i", NOW).await,
            Err(MemberStoreError::WrongGroup)
        ));
        // Signed by a non-admin key.
        let forged = group_signing_forge(&roster, &key("bob", 1));
        assert!(matches!(
            pin_snapshot(&mut c, "g1", &roster, &forged, "bob", 1, &bob_pub, "i", NOW).await,
            Err(MemberStoreError::Signing(SigningError::BadSignature))
        ));
        // A tampered roster.
        let mut tampered = roster.clone();
        tampered.generation = 9;
        assert!(
            pin_snapshot(&mut c, "g1", &tampered, &sig, "bob", 1, &bob_pub, "i", NOW)
                .await
                .is_err()
        );
        // A snapshot with no admin entry.
        let mut no_admin = roster.clone();
        no_admin.entries[0].is_admin = false;
        assert!(matches!(
            pin_snapshot(&mut c, "g1", &no_admin, &sig, "bob", 1, &bob_pub, "i", NOW).await,
            Err(MemberStoreError::NoAdminInSnapshot)
        ));
        // Nothing was written by any of them.
        assert!(list_members(&mut c).await.unwrap().is_empty());
        assert!(roster_state(&mut c).await.unwrap().is_none());
    }

    /// A signature made over the roster's bytes by a key that is not the admin's.
    fn group_signing_forge(roster: &Roster, key: &SigningKey) -> [u8; 64] {
        use ed25519_dalek::Signer;
        key.sign(&roster.canonical_bytes().unwrap()).to_bytes()
    }
}
