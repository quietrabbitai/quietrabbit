// src-tauri/src/group_sync/roster_sync.rs
//
// JOIN STATEMENTS AND ROSTER SYNC (items.id=659 step 5; decisions.id=861, 919,
// 921). Two kinds of file travel in the shared sync folder beside the
// documents, each a SQLCipher file under the group key like every sync file:
//
//   groups/<group>/members/roster.qrsync       the admin's latest signed roster
//   groups/<group>/members/join-<member>.qrsync  one new member's join statement
//
// A JOIN STATEMENT is written by a member that has accepted an invitation. It
// names the member id the member chose, its key and epoch and the invitation it
// answers, and is signed by that key (auth::group_signing::JoinStatement). It
// makes nobody a member. Only the admin applies it: the invited row the admin
// made for that invitation becomes the member's row and the admin signs the
// next roster generation.
//
// THE ROSTER FILE is the admin's last signed roster. A member applies it only
// if it names the pinned admin, verifies against the PINNED admin key, has a
// higher generation, and agrees with every key already pinned
// (persistence::group_member_store::apply_roster). That is how a non-admin
// member's key reaches every other install, so their documents and manifests
// stop being held as "unknown signer".
//
// NOT CLAIMED. The roster file is one file: two admin installs of one Persona
// (not a supported shape) or a stale writer could overwrite a newer roster with
// an older one, which members then skip as not newer. A joined member is only
// known to others after the admin's install has run a sweep, so there is a gap
// between accepting and being usable. A statement whose invitation id the admin
// never issued stays in the folder and is logged once.

use sqlx::Row;

use crate::auth::group_signing::{
    self, JoinStatement, Roster, RosterEntry, RosterStatus, SuccessorStatement,
};
use crate::group_sync::engine::{
    finish_staging_file, load_signer, open_pulled_file, open_staging_file, warn_once,
    GroupSyncError,
};
use crate::group_sync::settings_store::{self, GroupSyncCtx};
use crate::persistence::group_member_store::{self, JoinOutcome, RosterOutcome, SuccessorOutcome};
use crate::persistence::group_store;

fn members_dir(folder_path: &str, group_id: &str) -> std::path::PathBuf {
    std::path::Path::new(folder_path)
        .join("quietrabbit")
        .join("groups")
        .join(group_id)
        .join("members")
}

fn roster_path(folder_path: &str, group_id: &str) -> std::path::PathBuf {
    members_dir(folder_path, group_id).join("roster.qrsync")
}

fn join_path(folder_path: &str, group_id: &str, member_id: &str) -> std::path::PathBuf {
    members_dir(folder_path, group_id).join(format!("join-{member_id}.qrsync"))
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct MembersSummary {
    /// A newer roster from the admin was applied.
    pub roster_applied: bool,
    /// Join statements the admin turned into members this sweep.
    pub joins_applied: usize,
    /// The admin wrote a roster file this sweep.
    pub roster_published: bool,
    /// This member wrote its own join statement this sweep.
    pub join_published: bool,
    /// Successor statements applied this sweep (a member's new key pinned).
    pub successors_applied: usize,
    /// Successor statements this install wrote this sweep (its own).
    pub successors_published: usize,
    /// Statements that conflict with another for the same old key.
    pub conflicts: usize,
}

// --- files -------------------------------------------------------------------

pub(super) async fn write_roster_file(
    path: &std::path::Path,
    key_hex: &str,
    roster: &Roster,
    signature: &[u8; 64],
) -> Result<(), GroupSyncError> {
    let (tmp, mut conn) = open_staging_file(path, key_hex).await?;
    let filled = fill_roster_file(&mut conn, roster, signature).await;
    finish_staging_file(&tmp, path, conn, filled).await
}

async fn fill_roster_file(
    conn: &mut sqlx::SqliteConnection,
    roster: &Roster,
    signature: &[u8; 64],
) -> Result<(), GroupSyncError> {
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS synced_roster (
            group_id        TEXT NOT NULL,
            generation      INTEGER NOT NULL,
            admin_member_id TEXT NOT NULL,
            admin_epoch     INTEGER NOT NULL,
            signature       BLOB NOT NULL
        )",
    )
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS synced_roster_entries (
            member_id   TEXT NOT NULL,
            key_epoch   INTEGER NOT NULL,
            status      INTEGER NOT NULL,
            is_admin    INTEGER NOT NULL,
            public_key  BLOB NOT NULL
        )",
    )
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "INSERT INTO synced_roster (group_id, generation, admin_member_id, admin_epoch, signature)
         VALUES (?, ?, ?, ?, ?)",
    )
    .bind(&roster.group_id)
    .bind(i64::try_from(roster.generation).unwrap_or(i64::MAX))
    .bind(&roster.admin_member_id)
    .bind(i64::try_from(roster.admin_epoch).unwrap_or(i64::MAX))
    .bind(signature.to_vec())
    .execute(&mut *conn)
    .await?;
    for e in &roster.entries {
        sqlx::query(
            "INSERT INTO synced_roster_entries (member_id, key_epoch, status, is_admin, public_key)
             VALUES (?, ?, ?, ?, ?)",
        )
        .bind(&e.member_id)
        .bind(i64::try_from(e.key_epoch).unwrap_or(i64::MAX))
        .bind(match e.status {
            RosterStatus::Active => 1i64,
            RosterStatus::Removed => 2i64,
        })
        .bind(i64::from(e.is_admin))
        .bind(e.public_key.to_vec())
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

fn to_u64(v: i64, what: &'static str) -> Result<u64, GroupSyncError> {
    u64::try_from(v).map_err(|_| GroupSyncError::Refused(what))
}

fn array<const N: usize>(bytes: Vec<u8>, what: &'static str) -> Result<[u8; N], GroupSyncError> {
    <[u8; N]>::try_from(bytes.as_slice()).map_err(|_| GroupSyncError::Refused(what))
}

pub(super) async fn read_roster_file(
    path: &std::path::Path,
    key_hex: &str,
) -> Result<(Roster, [u8; 64]), GroupSyncError> {
    let mut conn = open_pulled_file(path, key_hex).await?;
    let head = sqlx::query(
        "SELECT group_id, generation, admin_member_id, admin_epoch, signature
         FROM synced_roster LIMIT 1",
    )
    .fetch_one(&mut conn)
    .await?;
    let rows = sqlx::query(
        "SELECT member_id, key_epoch, status, is_admin, public_key
         FROM synced_roster_entries LIMIT 4097",
    )
    .fetch_all(&mut conn)
    .await?;
    if rows.len() > 4096 {
        return Err(GroupSyncError::Refused("a roster with too many entries"));
    }
    let mut entries = Vec::with_capacity(rows.len());
    for r in rows {
        entries.push(RosterEntry {
            member_id: r.try_get("member_id")?,
            key_epoch: to_u64(r.try_get("key_epoch")?, "bad key epoch")?,
            status: match r.try_get::<i64, _>("status")? {
                1 => RosterStatus::Active,
                2 => RosterStatus::Removed,
                _ => return Err(GroupSyncError::Refused("bad roster status")),
            },
            is_admin: r.try_get::<i64, _>("is_admin")? == 1,
            public_key: array(r.try_get("public_key")?, "bad roster key")?,
        });
    }
    let roster = Roster {
        group_id: head.try_get("group_id")?,
        generation: to_u64(head.try_get("generation")?, "bad generation")?,
        admin_member_id: head.try_get("admin_member_id")?,
        admin_epoch: to_u64(head.try_get("admin_epoch")?, "bad admin epoch")?,
        entries,
    };
    Ok((
        roster,
        array(head.try_get("signature")?, "bad roster signature")?,
    ))
}

async fn write_join_file(
    path: &std::path::Path,
    key_hex: &str,
    stmt: &JoinStatement,
    signature: &[u8; 64],
) -> Result<(), GroupSyncError> {
    let (tmp, mut conn) = open_staging_file(path, key_hex).await?;
    let filled = async {
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS synced_join (
                group_id       TEXT NOT NULL,
                invitation_id  TEXT NOT NULL,
                member_id      TEXT NOT NULL,
                key_epoch      INTEGER NOT NULL,
                public_key     BLOB NOT NULL,
                signature      BLOB NOT NULL
            )",
        )
        .execute(&mut conn)
        .await?;
        sqlx::query(
            "INSERT INTO synced_join
             (group_id, invitation_id, member_id, key_epoch, public_key, signature)
             VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(&stmt.group_id)
        .bind(&stmt.invitation_id)
        .bind(&stmt.member_id)
        .bind(i64::try_from(stmt.key_epoch).unwrap_or(i64::MAX))
        .bind(stmt.public_key.to_vec())
        .bind(signature.to_vec())
        .execute(&mut conn)
        .await?;
        Ok::<(), GroupSyncError>(())
    }
    .await;
    finish_staging_file(&tmp, path, conn, filled).await
}

async fn read_join_file(
    path: &std::path::Path,
    key_hex: &str,
) -> Result<(JoinStatement, [u8; 64]), GroupSyncError> {
    let mut conn = open_pulled_file(path, key_hex).await?;
    let r = sqlx::query(
        "SELECT group_id, invitation_id, member_id, key_epoch, public_key, signature
         FROM synced_join LIMIT 1",
    )
    .fetch_one(&mut conn)
    .await?;
    Ok((
        JoinStatement {
            group_id: r.try_get("group_id")?,
            invitation_id: r.try_get("invitation_id")?,
            member_id: r.try_get("member_id")?,
            key_epoch: to_u64(r.try_get("key_epoch")?, "bad key epoch")?,
            public_key: array(r.try_get("public_key")?, "bad join key")?,
        },
        array(r.try_get("signature")?, "bad join signature")?,
    ))
}

fn successor_path(folder_path: &str, group_id: &str, s: &SuccessorStatement) -> std::path::PathBuf {
    let tag: String = s.new_public_key[..4]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    members_dir(folder_path, group_id).join(format!(
        "successor-{}-{}-{}-{tag}.qrsync",
        s.member_id, s.old_epoch, s.new_epoch
    ))
}

async fn write_successor_file(
    path: &std::path::Path,
    key_hex: &str,
    stmt: &SuccessorStatement,
    signature: &[u8; 64],
) -> Result<(), GroupSyncError> {
    let (tmp, mut conn) = open_staging_file(path, key_hex).await?;
    let filled = async {
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS synced_successor (
                group_id        TEXT NOT NULL,
                member_id       TEXT NOT NULL,
                old_epoch       INTEGER NOT NULL,
                new_epoch       INTEGER NOT NULL,
                new_public_key  BLOB NOT NULL,
                signature       BLOB NOT NULL
            )",
        )
        .execute(&mut conn)
        .await?;
        sqlx::query(
            "INSERT INTO synced_successor
             (group_id, member_id, old_epoch, new_epoch, new_public_key, signature)
             VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(&stmt.group_id)
        .bind(&stmt.member_id)
        .bind(i64::try_from(stmt.old_epoch).unwrap_or(i64::MAX))
        .bind(i64::try_from(stmt.new_epoch).unwrap_or(i64::MAX))
        .bind(stmt.new_public_key.to_vec())
        .bind(signature.to_vec())
        .execute(&mut conn)
        .await?;
        Ok::<(), GroupSyncError>(())
    }
    .await;
    finish_staging_file(&tmp, path, conn, filled).await
}

async fn read_successor_file(
    path: &std::path::Path,
    key_hex: &str,
) -> Result<(SuccessorStatement, [u8; 64]), GroupSyncError> {
    let mut conn = open_pulled_file(path, key_hex).await?;
    let r = sqlx::query(
        "SELECT group_id, member_id, old_epoch, new_epoch, new_public_key, signature
         FROM synced_successor LIMIT 1",
    )
    .fetch_one(&mut conn)
    .await?;
    Ok((
        SuccessorStatement {
            group_id: r.try_get("group_id")?,
            member_id: r.try_get("member_id")?,
            old_epoch: to_u64(r.try_get("old_epoch")?, "bad old epoch")?,
            new_epoch: to_u64(r.try_get("new_epoch")?, "bad new epoch")?,
            new_public_key: array(r.try_get("new_public_key")?, "bad successor key")?,
        },
        array(r.try_get("signature")?, "bad successor signature")?,
    ))
}

/// Apply every successor statement in the folder, and write this member's own
/// that are not there yet. Returns whether a key of someone else's was pinned.
async fn sync_successors(
    conn: &mut sqlx::SqliteConnection,
    folder: &str,
    group_id: &str,
    key_hex: &str,
    own_member: &str,
    summary: &mut MembersSummary,
) -> Result<bool, GroupSyncError> {
    let mut pinned_other = false;
    let mut dir = match tokio::fs::read_dir(members_dir(folder, group_id)).await {
        Ok(d) => Some(d),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e.into()),
    };
    while let Some(d) = dir.as_mut() {
        let Some(entry) = d.next_entry().await? else {
            break;
        };
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if !(name.starts_with("successor-") && name.ends_with(".qrsync")) {
            continue;
        }
        let once = |what: &str| format!("successor/{what}/{}", path.display());
        let (stmt, sig) = match read_successor_file(&path, key_hex).await {
            Ok(v) => v,
            Err(e) => {
                warn_once(
                    once("read"),
                    &format!("group_sync: {} not read: {e}", path.display()),
                );
                continue;
            }
        };
        if path != successor_path(folder, group_id, &stmt) {
            warn_once(
                once("name"),
                &format!(
                    "group_sync: {} is not named for what it holds",
                    path.display()
                ),
            );
            continue;
        }
        match group_member_store::apply_successor(
            conn,
            group_id,
            &stmt,
            &sig,
            &crate::providers::utils::now(),
        )
        .await
        {
            Ok(SuccessorOutcome::Pinned) => {
                summary.successors_applied += 1;
                pinned_other |= stmt.member_id != own_member;
            }
            Ok(SuccessorOutcome::AlreadyKnown) => {}
            Ok(SuccessorOutcome::Conflict) => {
                summary.conflicts += 1;
                warn_once(
                    once("conflict"),
                    &format!(
                        "group_sync: member {} has two different successor statements for key \
                         epoch {}: neither new key is trusted until a person removes and \
                         invites them again",
                        stmt.member_id, stmt.old_epoch
                    ),
                );
            }
            Err(e) => {
                warn_once(
                    once("refused"),
                    &format!("group_sync: {} refused: {e}", path.display()),
                );
            }
        }
    }
    // This member's own statements (made when its key changed) go out too.
    for stored in group_member_store::list_successors(conn, group_id).await? {
        if stored.statement.member_id != own_member || stored.conflict {
            continue;
        }
        let path = successor_path(folder, group_id, &stored.statement);
        if tokio::fs::symlink_metadata(&path).await.is_err() {
            write_successor_file(&path, key_hex, &stored.statement, &stored.signature).await?;
            summary.successors_published += 1;
        }
    }
    Ok(pinned_other)
}

// --- a closed group (items.id=1073) ---------------------------------------------

/// The sweep of a closed group. A member does nothing. The admin's install
/// writes the closing roster to the folder again when the folder's copy is
/// missing or is not the one it holds (someone with write access to the folder
/// may have removed or replaced it), and only then, never on every sweep. It
/// needs no signer: the roster and signature are already signed. It writes only
/// what verifies against the pinned admin key.
async fn closed_sweep(
    conn: &mut sqlx::SqliteConnection,
    group_id: &str,
    key_hex: &str,
    roster_file: &std::path::Path,
    mut summary: MembersSummary,
) -> Result<MembersSummary, GroupSyncError> {
    if !group_member_store::is_admin_self(conn).await? {
        return Ok(summary);
    }
    let held = group_member_store::current_roster(conn, group_id)
        .await?
        .ok_or(GroupSyncError::NoIdentity)?;
    let state = group_member_store::roster_state(conn)
        .await?
        .ok_or(GroupSyncError::NoIdentity)?;
    let in_folder = matches!(
        read_roster_file(roster_file, key_hex).await,
        Ok((r, sig)) if r.generation == held.generation && sig == state.signature
    );
    if in_folder {
        return Ok(summary);
    }
    // A roster whose rows no longer rebuild the signed bytes is not written.
    let Some(admin_key) =
        group_member_store::pinned_key(conn, &state.admin_member_id, state.admin_epoch).await?
    else {
        return Ok(summary);
    };
    if group_signing::verify_roster(&held, &state.signature, &admin_key).is_err() {
        return Ok(summary);
    }
    write_roster_file(roster_file, key_hex, &held, &state.signature).await?;
    summary.roster_published = true;
    Ok(summary)
}

/// The admin's install catches up with the folder: read the folder's roster
/// and, when it is newer than the one held, apply it through `apply_roster`,
/// which takes it only if it names this admin and verifies against the key
/// this install pins for the roster's admin epoch, its own key (items.id=659,
/// task 155 M1). An install restored from a backup is then no longer behind its
/// members, so the next roster it signs, a close included, is newer than theirs.
/// Every roster, not only a closing one: a closing roster is the case this was
/// first written for (the admin closed on another copy). True when the group is
/// closed afterwards.
///
/// Every members sweep runs this before anything is signed; `close_group`
/// (items.id=407, not built) must run it before `close_roster` too.
async fn learn_close(
    conn: &mut sqlx::SqliteConnection,
    group_id: &str,
    key_hex: &str,
    roster_file: &std::path::Path,
    summary: &mut MembersSummary,
) -> Result<bool, GroupSyncError> {
    let Ok((roster, sig)) = read_roster_file(roster_file, key_hex).await else {
        return Ok(false);
    };
    match group_member_store::apply_roster(
        conn,
        group_id,
        &roster,
        &sig,
        &crate::providers::utils::now(),
    )
    .await
    {
        Ok(RosterOutcome::Applied) => summary.roster_applied = true,
        Ok(RosterOutcome::NotNewer) => {}
        Err(e) => {
            warn_once(
                format!("roster/{}/{}", roster_file.display(), roster.generation),
                &format!("group_sync: roster {} refused: {e}", roster_file.display()),
            );
        }
    }
    Ok(group_member_store::is_closed(conn).await?)
}

// --- the sweep -----------------------------------------------------------------

/// One members sweep for one Persona and group: apply the admin's roster (a
/// member), apply join statements and publish the roster (the admin), and
/// publish this member's own join statement while the admin's roster does not
/// yet list it. Best-effort like every sync step: a file that is refused is
/// logged once per file per process and left where it is.
pub async fn sync_members(
    ctx: &GroupSyncCtx<'_>,
    persona_id: &str,
    group_id: &str,
    key_hex: &str,
) -> Result<MembersSummary, GroupSyncError> {
    let mut summary = MembersSummary::default();
    let Some(settings) = settings_store::get_group_sync_settings(ctx, persona_id, group_id).await?
    else {
        return Ok(summary);
    };
    let folder = settings.folder_path;
    let mut conn = group_store::open_group_db(persona_id, group_id, key_hex).await?;
    let Some((own_member, own_persona)) = group_member_store::self_member(&mut conn).await? else {
        // A group made before signed rosters: no identity, nothing to sync.
        return Err(GroupSyncError::NoIdentity);
    };
    if own_persona != persona_id || group_member_store::roster_state(&mut conn).await?.is_none() {
        return Err(GroupSyncError::NoIdentity);
    }
    let roster_file = roster_path(&folder, group_id);
    let is_admin = group_member_store::is_admin_self(&mut conn).await?;

    // items.id=1073: a closed group syncs nothing and needs no signer. This
    // comes before the successors, the signer and the join statement.
    if group_member_store::is_closed(&mut conn).await? {
        return closed_sweep(&mut conn, group_id, key_hex, &roster_file, summary).await;
    }

    // items.id=1073, items.id=659 task 155 M1: an admin install whose own
    // roster is behind the folder's (a restored backup) takes the newer roster
    // it signed itself before it signs anything, and learns a close that way.
    if is_admin && learn_close(&mut conn, group_id, key_hex, &roster_file, &mut summary).await? {
        return closed_sweep(&mut conn, group_id, key_hex, &roster_file, summary).await;
    }

    // Key successors first, for everyone: a roster signed at a new admin epoch
    // only verifies once that epoch's key is pinned from its statement.
    let pinned_other = sync_successors(
        &mut conn,
        &folder,
        group_id,
        key_hex,
        &own_member,
        &mut summary,
    )
    .await?;

    // items.id=1070: what this member signed with a key it has since replaced is
    // signed again, after the statement above is in the folder. A failure does
    // not stop the sweep, and the next one tries again.
    if let Err(e) =
        super::engine::resign_replaced_epoch_files(ctx, persona_id, group_id, key_hex).await
    {
        warn_once(
            format!("resign/{persona_id}/{group_id}/{e}"),
            &format!(
                "group_sync: files signed with a replaced key were not signed again for \
                 persona={persona_id} group={group_id}: {e}"
            ),
        );
    }

    if is_admin {
        let signer = load_signer(ctx, persona_id, group_id, key_hex).await?;
        if pinned_other {
            // A member's new key is in this install's roster now: sign it.
            group_member_store::re_sign_roster(&mut conn, group_id, &signer.key).await?;
        }
        let mut dir = match tokio::fs::read_dir(members_dir(&folder, group_id)).await {
            Ok(d) => Some(d),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        let mut changed = pinned_other;
        while let Some(d) = dir.as_mut() {
            let Some(entry) = d.next_entry().await? else {
                break;
            };
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if !(name.starts_with("join-") && name.ends_with(".qrsync")) {
                continue;
            }
            let (stmt, sig) = match read_join_file(&path, key_hex).await {
                Ok(v) => v,
                Err(e) => {
                    warn_once(
                        format!("join/{}", path.display()),
                        &format!("group_sync: join file {} not read: {e}", path.display()),
                    );
                    continue;
                }
            };
            // The file name carries the member id: a statement under another
            // member's name is not applied.
            if name != format!("join-{}.qrsync", stmt.member_id) {
                warn_once(
                    format!("join/{}", path.display()),
                    &format!(
                        "group_sync: join file {} names another member",
                        path.display()
                    ),
                );
                continue;
            }
            match group_member_store::apply_join(&mut conn, group_id, &stmt, &sig, &signer.key)
                .await
            {
                Ok(JoinOutcome::Joined { .. }) => {
                    summary.joins_applied += 1;
                    changed = true;
                }
                Ok(JoinOutcome::AlreadyJoined) => {}
                Ok(JoinOutcome::NoSuchInvitation) => {
                    warn_once(
                        format!("join/{}", path.display()),
                        &format!(
                        "group_sync: join file {} answers an invitation this install did not make",
                        path.display()
                    ),
                    );
                }
                Err(e) => {
                    warn_once(
                        format!("join/{}", path.display()),
                        &format!("group_sync: join file {} refused: {e}", path.display()),
                    );
                }
            }
        }
        // Publish when something changed, or when the file on disk is behind
        // what this install holds (a removal marked while the folder was away).
        let held = group_member_store::current_roster(&mut conn, group_id)
            .await?
            .ok_or(GroupSyncError::NoIdentity)?;
        let published = match read_roster_file(&roster_file, key_hex).await {
            Ok((r, _)) => r.generation,
            Err(_) => 0,
        };
        if changed || published < held.generation {
            let state = group_member_store::roster_state(&mut conn)
                .await?
                .ok_or(GroupSyncError::NoIdentity)?;
            write_roster_file(&roster_file, key_hex, &held, &state.signature).await?;
            summary.roster_published = true;
        }
        return Ok(summary);
    }

    // A member: take the admin's roster if there is a newer one.
    let mut listed = false;
    match read_roster_file(&roster_file, key_hex).await {
        Ok((roster, sig)) => {
            listed = roster.entries.iter().any(|e| e.member_id == own_member);
            match group_member_store::apply_roster(
                &mut conn,
                group_id,
                &roster,
                &sig,
                &crate::providers::utils::now(),
            )
            .await
            {
                Ok(RosterOutcome::Applied) => summary.roster_applied = true,
                Ok(RosterOutcome::NotNewer) => {}
                // A close that was applied by an earlier step of this sweep.
                Err(crate::persistence::group_member_store::MemberStoreError::Closed) => {}
                Err(e) => {
                    warn_once(
                        format!("roster/{}/{}", roster_file.display(), roster.generation),
                        &format!("group_sync: roster {} refused: {e}", roster_file.display()),
                    );
                }
            }
        }
        Err(GroupSyncError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            warn_once(
                format!("roster/{}", roster_file.display()),
                &format!("group_sync: roster {} not read: {e}", roster_file.display()),
            );
        }
    }

    // items.id=1073: the roster just applied closed the group: no join statement.
    if group_member_store::is_closed(&mut conn).await? {
        return Ok(summary);
    }

    // Tell the admin who this member is, until the roster lists it.
    if !listed {
        let own_row = group_member_store::list_members(&mut conn)
            .await?
            .into_iter()
            .filter(|m| m.member_id == own_member && m.invitation_id.is_some())
            .max_by_key(|m| m.key_epoch);
        let path = join_path(&folder, group_id, &own_member);
        if let Some(row) = own_row {
            if tokio::fs::symlink_metadata(&path).await.is_err() {
                let signer = load_signer(ctx, persona_id, group_id, key_hex).await?;
                let stmt = JoinStatement {
                    group_id: group_id.to_owned(),
                    invitation_id: row.invitation_id.unwrap_or_default(),
                    member_id: own_member.clone(),
                    key_epoch: signer.epoch,
                    public_key: signer.key.verifying_key().to_bytes(),
                };
                let sig = group_signing::sign_join(&stmt, &signer.key)?;
                write_join_file(&path, key_hex, &stmt, &sig).await?;
                summary.join_published = true;
            }
        }
    }
    Ok(summary)
}

#[cfg(test)]
#[path = "roster_sync_tests.rs"]
mod tests;
