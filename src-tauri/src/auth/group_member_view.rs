// src-tauri/src/auth/group_member_view.rs
//
// WHAT A PERSON SEES OF A GROUP'S MEMBERS, AND THE FINGERPRINT CHECK
// (items.id=659 step 8; decisions.id=919 points 2 and 4, 921 point 5).
//
// `list` turns a group.db's member rows into one entry per member: its current
// key as a fingerprint, whether this person has checked it, whether it changed
// and whether a rival statement holds it in dispute. `set_verified` records that
// a person compared a member's fingerprint with the key this install pins.
//
// WHAT LEAVES THIS MODULE. Public-key fingerprints, member ids of joined
// members, status and flags. Never a Persona id (a local Persona is shown by its
// name, when this install has one), never an invitation id (an invited row has
// no member id yet, its placeholder id carries the invitation id), never key
// material. Errors are fixed texts that name no member.
//
// WHAT `verified` DOES. Display only: no apply, invitation or sync path reads it
// (decisions: a gate would break every group at first contact, since nobody
// starts verified). It is LOCAL: group_member_store::set_verified writes one
// column of this install's group.db, and nothing signed or synced carries it.
// The new key of a member whose key changed is a new row, unverified: the old
// row keeps its flag as history, so a verified member whose key changed shows
// unverified until the person checks the new fingerprint. `key_changed` stays
// true after that, for as long as the member has more than one trusted epoch,
// and `previous_fingerprint` is always the key immediately before the current.
//
// A DISPUTED MEMBER (two statements for one old key, step 6) cannot be verified:
// neither new key is pinned, so there is nothing to compare, and the hold is
// lifted only by removing the member and inviting them again. The list shows
// both candidate fingerprints so a person can see what is disputed.

use std::collections::HashMap;

use sqlx::SqliteConnection;
use thiserror::Error;

use crate::auth::group_signing::member_fingerprint;
use crate::persistence::group_member_store::{
    self as store, Member, MemberStatus, StoredSuccessor,
};
use crate::persistence::group_store;

const INVITED_PREFIX: &str = "invited:";

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, specta::Type)]
#[serde(rename_all = "snake_case")]
pub enum MemberStatusView {
    Invited,
    Active,
    Removed,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, specta::Type)]
pub struct GroupMemberInfo {
    /// The wire id. None while invited (the invitee picks it when it joins).
    pub member_id: Option<String>,
    /// The Persona's name when the row is a Persona on this install. No name is
    /// stored for any other member.
    pub label: Option<String>,
    pub is_self: bool,
    pub is_admin: bool,
    pub status: MemberStatusView,
    /// The current key's fingerprint (None while invited).
    pub fingerprint: Option<String>,
    pub key_epoch: u32,
    /// This person checked the current key's fingerprint.
    pub verified: bool,
    /// The member has more than one trusted key epoch.
    pub key_changed: bool,
    /// The key immediately before the current one, when there is one.
    pub previous_fingerprint: Option<String>,
    /// Two statements name different new keys for the current key.
    pub conflicted: bool,
    /// The fingerprints of the disputed new keys (empty unless conflicted).
    pub conflicting_fingerprints: Vec<String>,
}

#[derive(Debug, Error)]
pub enum MemberViewError {
    #[error("That group is not available to this Persona.")]
    GroupUnavailable,
    #[error("This group has no member list.")]
    NoMemberList,
    #[error("No such member in this group.")]
    NoSuchMember,
    #[error("Your own key does not need to be checked.")]
    OwnKey,
    #[error("This member is not active.")]
    NotActive,
    #[error("This member's key is in dispute. Remove them and invite them again.")]
    Disputed,
    #[error("That fingerprint does not match this member's key.")]
    DoesNotMatch,
    #[error("The member list could not be read.")]
    Unreadable,
}

fn unreadable<E: std::fmt::Display>(e: E) -> MemberViewError {
    log::warn!("group_member_view: {e}");
    MemberViewError::Unreadable
}

/// Open this Persona's own group.db without creating one: a group the Persona
/// does not have is the same refusal as one that does not exist.
pub async fn open(
    acting_persona_id: &str,
    group_id: &str,
    group_key_hex: &str,
) -> Result<SqliteConnection, MemberViewError> {
    let path = group_store::get_group_db_path(acting_persona_id, group_id)
        .map_err(|_| MemberViewError::GroupUnavailable)?;
    if !path.exists() {
        return Err(MemberViewError::GroupUnavailable);
    }
    let mut conn = group_store::open_group_db(acting_persona_id, group_id, group_key_hex)
        .await
        .map_err(|_| MemberViewError::GroupUnavailable)?;
    if let Some((_, persona)) = store::self_member(&mut conn).await.map_err(unreadable)? {
        if persona != acting_persona_id {
            return Err(MemberViewError::GroupUnavailable);
        }
    }
    Ok(conn)
}

/// One member as the trust rules see it.
struct Standing<'a> {
    /// The newest trusted row.
    current: &'a Member,
    /// The trusted row before it.
    previous: Option<&'a Member>,
    trusted_epochs: usize,
    /// The disputed new keys of the current key, if any.
    disputed_keys: Vec<[u8; 32]>,
}

fn is_disputed_row(successors: &[StoredSuccessor], m: &Member) -> bool {
    successors.iter().any(|s| {
        s.conflict
            && s.statement.member_id == m.member_id
            && s.statement.new_epoch == m.key_epoch
            && Some(s.statement.new_public_key) == m.signing_public_key
    })
}

fn standing<'a>(rows: &'a [&'a Member], successors: &[StoredSuccessor]) -> Option<Standing<'a>> {
    let trusted: Vec<&Member> = rows
        .iter()
        .copied()
        .filter(|m| m.signing_public_key.is_some() && !is_disputed_row(successors, m))
        .collect();
    let current = *trusted.last()?;
    let previous = trusted.len().checked_sub(2).map(|i| trusted[i]);
    let mut disputed_keys: Vec<[u8; 32]> = Vec::new();
    for s in successors {
        if s.conflict
            && s.statement.member_id == current.member_id
            && s.statement.old_epoch == current.key_epoch
            && !disputed_keys.contains(&s.statement.new_public_key)
        {
            disputed_keys.push(s.statement.new_public_key);
        }
    }
    Some(Standing {
        current,
        previous,
        trusted_epochs: trusted.len(),
        disputed_keys,
    })
}

fn status_view(s: MemberStatus) -> MemberStatusView {
    match s {
        MemberStatus::Invited => MemberStatusView::Invited,
        MemberStatus::Active => MemberStatusView::Active,
        MemberStatus::Removed => MemberStatusView::Removed,
    }
}

fn epoch_u32(e: u64) -> u32 {
    u32::try_from(e).unwrap_or(u32::MAX)
}

/// The members of the group, the admin first. `labels` maps a local Persona id
/// to its name. A group made before signed rosters has no rows and gives an
/// empty list.
pub async fn list(
    conn: &mut SqliteConnection,
    group_id: &str,
    labels: &HashMap<String, String>,
) -> Result<Vec<GroupMemberInfo>, MemberViewError> {
    let rows = store::list_all_rows(conn).await.map_err(unreadable)?;
    let successors = store::list_successors(conn, group_id)
        .await
        .map_err(unreadable)?;
    let own = store::self_member(conn)
        .await
        .map_err(unreadable)?
        .map(|(id, _)| id);
    let label_of = |m: &Member| {
        m.local_persona_id
            .as_ref()
            .and_then(|p| labels.get(p))
            .cloned()
    };

    let mut out: Vec<(String, GroupMemberInfo)> = Vec::new();
    let mut by_member: Vec<(String, Vec<&Member>)> = Vec::new();
    for m in &rows {
        if m.member_id.starts_with(INVITED_PREFIX) {
            out.push((
                m.first_seen_at.clone(),
                GroupMemberInfo {
                    member_id: None,
                    label: label_of(m),
                    is_self: false,
                    is_admin: false,
                    status: MemberStatusView::Invited,
                    fingerprint: None,
                    key_epoch: 0,
                    verified: false,
                    key_changed: false,
                    previous_fingerprint: None,
                    conflicted: false,
                    conflicting_fingerprints: Vec::new(),
                },
            ));
        } else if let Some((_, v)) = by_member.iter_mut().find(|(id, _)| *id == m.member_id) {
            v.push(m);
        } else {
            by_member.push((m.member_id.clone(), vec![m]));
        }
    }
    for (member_id, member_rows) in &by_member {
        let Some(st) = standing(member_rows, &successors) else {
            continue;
        };
        let key = st
            .current
            .signing_public_key
            .expect("a trusted row has a key");
        out.push((
            st.current.first_seen_at.clone(),
            GroupMemberInfo {
                member_id: Some(member_id.clone()),
                label: label_of(st.current),
                is_self: own.as_deref() == Some(member_id.as_str()),
                is_admin: st.current.is_admin,
                status: status_view(st.current.status),
                fingerprint: Some(member_fingerprint(&key)),
                key_epoch: epoch_u32(st.current.key_epoch),
                verified: st.current.verified,
                key_changed: st.trusted_epochs > 1,
                previous_fingerprint: st
                    .previous
                    .and_then(|p| p.signing_public_key)
                    .map(|k| member_fingerprint(&k)),
                conflicted: !st.disputed_keys.is_empty(),
                conflicting_fingerprints: st.disputed_keys.iter().map(member_fingerprint).collect(),
            },
        ));
    }
    // The admin first, then in the order this install learned the members.
    out.sort_by(|(at_a, a), (at_b, b)| {
        b.is_admin
            .cmp(&a.is_admin)
            .then_with(|| at_a.cmp(at_b))
            .then_with(|| a.member_id.cmp(&b.member_id))
    });
    Ok(out.into_iter().map(|(_, m)| m).collect())
}

/// Hex digits only, lower case: spaces and case in what a person typed do not
/// matter.
fn normalize(fingerprint: &str) -> String {
    fingerprint
        .chars()
        .filter(char::is_ascii_hexdigit)
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

/// Record that this person compared `fingerprint` with `member_id`'s current key.
/// Only the current epoch's key of an active member is checked, against the key
/// this install pins. A wrong fingerprint writes nothing.
pub async fn set_verified(
    conn: &mut SqliteConnection,
    group_id: &str,
    acting_persona_id: &str,
    member_id: &str,
    fingerprint: &str,
) -> Result<(), MemberViewError> {
    let Some((own, persona)) = store::self_member(conn).await.map_err(unreadable)? else {
        return Err(MemberViewError::NoMemberList);
    };
    if persona != acting_persona_id {
        return Err(MemberViewError::GroupUnavailable);
    }
    let rows = store::list_all_rows(conn).await.map_err(unreadable)?;
    let successors = store::list_successors(conn, group_id)
        .await
        .map_err(unreadable)?;
    let member_rows: Vec<&Member> = rows
        .iter()
        .filter(|m| m.member_id == member_id && !m.member_id.starts_with(INVITED_PREFIX))
        .collect();
    let Some(st) = standing(&member_rows, &successors) else {
        return Err(MemberViewError::NoSuchMember);
    };
    if member_id == own {
        return Err(MemberViewError::OwnKey);
    }
    if !st.disputed_keys.is_empty() {
        return Err(MemberViewError::Disputed);
    }
    if st.current.status != MemberStatus::Active {
        return Err(MemberViewError::NotActive);
    }
    let key = st
        .current
        .signing_public_key
        .expect("a trusted row has a key");
    let wanted = normalize(&member_fingerprint(&key));
    if normalize(fingerprint) != wanted {
        return Err(MemberViewError::DoesNotMatch);
    }
    let epoch = st.current.key_epoch;
    // The row was just read as active, so a change of zero rows means it was
    // removed in between.
    if !store::set_verified(conn, member_id, epoch)
        .await
        .map_err(unreadable)?
    {
        return Err(MemberViewError::NotActive);
    }
    Ok(())
}

#[cfg(test)]
#[path = "group_member_view_tests.rs"]
mod tests;
