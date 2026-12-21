// src-tauri/src/auth/group_key_successor.rs
//
// A MEMBER'S KEY CHANGES (items.id=659 step 6; decisions.id=861, 919, 921). A
// password change, a restore or a new recovery phrase rotates the data key
// (auth::key_rotation), and the per-group signing key is derived from it with
// the key epoch (auth::group_signing::signing_key), so every group key of the
// account changes with it.
//
// The OLD key can only be derived while the old data key is still in memory,
// which is during the rotation itself. `after_epoch_change` runs after
// promotion and before the rotation is finished (key_rotation, on a fresh
// rotation and on a resumed one), while the old data key is still staged on
// disk for a resume, and for every Persona of the account and every group it
// is in, signs a
// successor statement with the old key naming the new key and epoch, and
// records it in that group's group.db. The group sync sweep then publishes it
// (group_sync::roster_sync). For the group's admin the roster is also moved to
// the new admin epoch and re-signed with the new key, which is what lets the
// admin invite again (auth::group_invitations checks the pinned admin epoch).
//
// BEST EFFORT, AND SAID. A group whose own row does not pin the key the old
// data key derives (a group.db that does not match), or that cannot be opened,
// is skipped and logged: the account's rotation never fails because of a group.
// A skipped group leaves this member with no successor, so others hold its
// files as from an unknown epoch until it is removed and invited again.

use crate::auth::group_signing;
use crate::auth::key_rotation_io;
use crate::auth::registry;
use crate::auth::subkeys;
use crate::persistence::path_segment::persona_dir;
use crate::persistence::{group_member_store, group_store, persona_store};

/// What `after_epoch_change` did, for the log and for tests.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct EpochChangeSummary {
    pub recorded: usize,
    pub skipped: usize,
}

pub async fn after_epoch_change(
    pool: &sqlx::SqlitePool,
    user_id: &str,
    old_dek: &[u8; 32],
    new_dek: &[u8; 32],
    from_epoch: u64,
    to_epoch: u64,
) -> EpochChangeSummary {
    let mut summary = EpochChangeSummary::default();
    let personas = match persona_store::list_persona_ids_for_user(pool, user_id).await {
        Ok(p) => p,
        Err(e) => {
            log::warn!("group_key_successor: no persona list for user={user_id}: {e}");
            return summary;
        }
    };
    let new_dek_hex = registry::key_hex(new_dek);
    for persona_id in personas {
        // personal.db is re-keyed to the new data key by now. The store openers
        // refuse the account while it rotates, so it is read directly.
        let rows = match persona_dir(user_id, &persona_id)
            .map(|d| d.join("personal.db"))
            .map_err(|e| e.to_string())
        {
            Ok(path) => match subkeys::derive_db_key_hex(
                &new_dek_hex,
                subkeys::DbPurpose::Personal,
                &persona_id,
                user_id,
                to_epoch,
            ) {
                Ok(db_key) => key_rotation_io::read_group_keys(&path, &db_key)
                    .await
                    .map_err(|e| e.to_string()),
                Err(e) => Err(e.to_string()),
            },
            Err(e) => Err(e),
        };
        let rows = match rows {
            Ok(r) => r,
            Err(e) => {
                log::warn!("group_key_successor: groups of persona={persona_id} not read: {e}");
                summary.skipped += 1;
                continue;
            }
        };
        for (group_id, group_key_hex) in rows {
            match record_for_group(
                user_id,
                &persona_id,
                &group_id,
                &group_key_hex,
                old_dek,
                new_dek,
                from_epoch,
                to_epoch,
            )
            .await
            {
                Ok(true) => summary.recorded += 1,
                Ok(false) => summary.skipped += 1,
                Err(e) => {
                    summary.skipped += 1;
                    log::warn!(
                        "group_key_successor: no successor for persona={persona_id} \
                         group={group_id}: {e}"
                    );
                }
            }
        }
    }
    summary
}

/// Ok(true) when a statement was made, Ok(false) when the group has no member
/// identity here (made before signed rosters) and there is nothing to change.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn record_for_group(
    user_id: &str,
    persona_id: &str,
    group_id: &str,
    group_key_hex: &str,
    old_dek: &[u8; 32],
    new_dek: &[u8; 32],
    from_epoch: u64,
    to_epoch: u64,
) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
    let mut conn = group_store::open_group_db(persona_id, group_id, group_key_hex).await?;
    let Some((member_id, own_persona)) = group_member_store::self_member(&mut conn).await? else {
        return Ok(false);
    };
    if own_persona != persona_id {
        return Ok(false);
    }
    let old_key = group_signing::signing_key(old_dek, group_id, persona_id, user_id, from_epoch)?;
    let pinned = group_member_store::pinned_key(&mut conn, &member_id, from_epoch).await?;
    if pinned != Some(old_key.verifying_key().to_bytes()) {
        return Err(
            "the key the old data key derives is not the one pinned for this member".into(),
        );
    }
    let new_key = group_signing::signing_key(new_dek, group_id, persona_id, user_id, to_epoch)?;
    group_member_store::record_own_successor(
        &mut conn,
        group_id,
        &member_id,
        from_epoch,
        &old_key,
        to_epoch,
        &new_key,
        &crate::providers::utils::now(),
    )
    .await?;
    Ok(true)
}
