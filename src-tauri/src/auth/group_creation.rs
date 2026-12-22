// src-tauri/src/auth/group_creation.rs
//
// items.id=291: the missing first step of household/business group
// sharing. Every other piece of this feature (group_store.rs's document
// CRUD, group_invitations.rs's send/accept, group_membership.rs's
// departure/rotation) presupposes a group's symmetric key and the
// creator's own group.db already exist -- nothing anywhere generated
// either. send_invitation's own doc comment and group_membership.rs's
// module header both flagged this explicitly as a gap; this module closes
// it.
//
// ROSTER RECONCILIATION: group_membership::remaining_members derives a
// group's roster purely from pending_group_invitations rows with
// status='accepted' -- a creator never receives an invitation, so that
// derivation had a documented false negative for creators. Resolved here
// WITHOUT touching remaining_members, remove_member, or the schema: this
// module writes the creator their own pending_group_invitations row,
// already status='accepted', with encrypted_group_key populated by
// encrypting the freshly-generated group key to the creator's OWN sharing
// public key (the same primitives send_invitation already uses on others,
// applied reflexively). Every user already has a registered public key
// from account creation (user_store::create_user's SAVEPOINT populates
// user_sharing_keys), so this needs no new precondition. Every existing
// membership consumer reads through this exact table/status, so this
// single row is sufficient: remaining_members picks the creator up for
// free, and remove_member_inner's rotation-envelope loop will now
// correctly queue the creator a rotation envelope on a later departure --
// previously silently skipped.
//
// A real groups/membership table with an owner/role column was considered
// and rejected: shared_006.sql's own header is explicit that a durable
// membership table is deliberately out of this item's scope, per Jason's
// brief -- a separately-decided, larger piece of work, not a prerequisite
// for creation to behave correctly.
//
// ORDERING (WHY): steps below run in an order chosen so a failure never
// leaves a *publicly visible* membership signal (the shared.db row) without
// the local state to back it up -- same philosophy accept_invitation
// already follows (volatile registry -> durable personal.db write -> only
// then the shared.db signal). No cross-file atomicity is possible here
// (SQLCipher files are independent, same limitation remove_member's own
// doc comment documents for registry-vs-shared.db) -- ordering is the only
// available safety net.
//
// CALLER MUST BE LOGGED IN AS THE CREATOR (hard requirement, not
// best-effort like remove_member's own-departure check): durably persisting
// the group key requires opening personal.db under a resident master key,
// so "not logged in" / "persona not owned by the resident account" are
// real errors here, not silently-skipped branches.
//
// QUERY STYLE: runtime sqlx::query() only -- no query!() macros. shared.db
// is unencrypted -- no PRAGMA key required (same as every sibling module in
// this feature).

use thiserror::Error;

use crate::auth::envelope_payload::{
    encode_invitation, EnvelopePayloadError, InvitationPayload, RosterSnapshot,
};
use crate::auth::envelope_signing::{self, EnvelopeError};
use crate::auth::group_invitations::{self, GroupInvitationError};
use crate::auth::group_signing;
use crate::auth::kdf;
use crate::auth::registry::{key_hex, GroupKeyRegistry, KeyRegistry, UnlockedGroupKey};
use crate::auth::sharing_keypair::{self, SharingKeypairError};
use crate::persistence::group_key_store;
use crate::persistence::group_member_store;
use crate::persistence::group_store::{self, GroupStoreError};
use crate::persistence::personal_store::PersonalStoreError;

#[derive(Debug, Error)]
pub enum GroupCreationError {
    #[error("Database error: {0}")]
    Database(#[from] sqlx::Error),
    #[error("Group store error: {0}")]
    Store(#[from] GroupStoreError),
    #[error("Group invitation error: {0}")]
    Invitation(#[from] GroupInvitationError),
    #[error("Sharing keypair error: {0}")]
    Sharing(#[from] SharingKeypairError),
    #[error("Failed to durably persist group key: {0}")]
    PersonalStore(#[from] PersonalStoreError),
    #[error("Could not build the invitation payload: {0}")]
    Payload(#[from] EnvelopePayloadError),
    #[error("Could not generate random bytes: {0}")]
    RandomSource(String),
    #[error("Group signing error: {0}")]
    Signing(#[from] crate::auth::group_signing::SigningError),
    #[error("Signed envelope error: {0}")]
    Envelope(#[from] EnvelopeError),
    #[error("Group members error: {0}")]
    Members(#[from] crate::persistence::group_member_store::MemberStoreError),
    #[error("No account is currently logged in")]
    NotLoggedIn,
    #[error("Persona '{0}' is not owned by the currently logged-in account")]
    PersonaNotOwnedByCurrentAccount(String),
    #[error("Account '{0}' has no registered sharing public key")]
    CreatorHasNoSharingKey(String),
}

fn hex_encode(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

// ---------------------------------------------------------------------------
// Create
// ---------------------------------------------------------------------------

/// Create a new group: generate its symmetric key and id, materialize the
/// creator's own local group.db, make the key resident and durable, and
/// give the creator a self-accepted pending_group_invitations row (see this
/// module's own header, ROSTER RECONCILIATION). Returns the new group_id.
pub async fn create_group(
    pool: &sqlx::SqlitePool,
    creator_persona_id: &str,
    group_display_name: &str,
    creator_label: &str,
    group_key_registry: &GroupKeyRegistry,
    key_registry: &KeyRegistry,
) -> Result<String, GroupCreationError> {
    // 1. Resolve the caller -- hard requirement, see module header.
    let (current_user_id, personal_key_hex, creator_dek, key_epoch) = key_registry
        .with_key(|k| {
            (
                k.user_id.clone(),
                key_hex(&k.data_key),
                zeroize::Zeroizing::new(k.data_key),
                k.key_epoch,
            )
        })
        .await
        .ok_or(GroupCreationError::NotLoggedIn)?;

    // 2. Verify the creator persona actually belongs to the resident
    // account -- structural precondition for steps 5/6 below, not a new
    // authorization layer (see module header).
    let mut shared_conn = pool.acquire().await?;
    let owner_user_id =
        group_invitations::resolve_persona_owner(creator_persona_id, &mut shared_conn).await?;
    if owner_user_id != current_user_id {
        return Err(GroupCreationError::PersonaNotOwnedByCurrentAccount(
            creator_persona_id.to_owned(),
        ));
    }

    // 3. Generate.
    let group_id = uuid::Uuid::new_v4().to_string();
    let mut group_key = [0u8; kdf::MASTER_KEY_LEN];
    getrandom::fill(&mut group_key).map_err(|e| GroupCreationError::RandomSource(e.to_string()))?;
    let group_key_hex = key_hex(&group_key);

    // 4. Materialize the creator's own local group.db -- open_group_db
    // self-heals (migrates) a file that has never existed. A group's identity
    // is still carried by file path + shared.db, but since items.id=659 the
    // creator is also seeded here as the group's immutable admin
    // (decisions.id=921), with its signing key for the current key epoch and a
    // signed roster of generation 1. The key is derived from the DEK, never
    // stored (auth::group_signing).
    let mut group_conn =
        group_store::open_group_db(creator_persona_id, &group_id, &group_key_hex).await?;
    let creator_signing_key = group_signing::signing_key(
        &creator_dek,
        &group_id,
        creator_persona_id,
        &current_user_id,
        key_epoch,
    )?;
    // The creator's name INSIDE this group: random, its own, never its Persona
    // id (items.id=660 U1, audit L-27).
    let creator_member_id = group_signing::new_member_id()?;
    group_member_store::seed_creator(
        &mut group_conn,
        &group_id,
        creator_persona_id,
        &creator_member_id,
        key_epoch,
        &creator_signing_key,
        &crate::providers::utils::now(),
    )
    .await?;
    let seeded_roster = group_member_store::current_roster(&mut group_conn, &group_id)
        .await?
        .ok_or(GroupCreationError::Members(
            crate::persistence::group_member_store::MemberStoreError::NoAdmin,
        ))?;
    let seeded_signature = group_member_store::roster_state(&mut group_conn)
        .await?
        .ok_or(GroupCreationError::Members(
            crate::persistence::group_member_store::MemberStoreError::NoAdmin,
        ))?
        .signature;
    drop(group_conn);

    // 5. Make the key resident, then durable -- same ordering
    // accept_invitation uses and for the same reason: a failure here must
    // not leave a registry entry with nothing backing it up across restart.
    let unlocked_at = crate::providers::utils::now();
    group_key_registry
        .replace(
            creator_persona_id,
            &group_id,
            UnlockedGroupKey {
                group_id: group_id.clone(),
                group_key,
                unlocked_at: unlocked_at.clone(),
            },
        )
        .await;

    // Generation 1: the key the group was made with (items.id=660 U5).
    group_key_store::save_group_key_at_generation(
        &current_user_id,
        creator_persona_id,
        &personal_key_hex,
        &group_id,
        &group_key_hex,
        &unlocked_at,
        Some(group_display_name),
        1,
    )
    .await?;

    // 6. Self-accepted invitation row -- written last, as the "this
    // membership is now real" signal (see module header, ROSTER
    // RECONCILIATION and ORDERING).
    let creator_public_key = sharing_keypair::get_public_key(pool, &current_user_id)
        .await?
        .ok_or_else(|| GroupCreationError::CreatorHasNoSharingKey(current_user_id.clone()))?;
    // The creator's own row carries the same payload as any invitation, so the
    // group name and label are inside the ciphertext, not in plaintext columns
    // of shared.db (items.id=661). The name is also in the creator's encrypted
    // personal.db (group_keys.group_display_name, saved above).
    let payload = encode_invitation(&InvitationPayload {
        group_key,
        group_display_name: group_display_name.to_owned(),
        sender_label: creator_label.to_owned(),
        roster: RosterSnapshot::from_roster(&seeded_roster, seeded_signature),
    })?;
    // Signed like any invitation, by the creator as the admin.
    let header = envelope_signing::Header {
        kind: envelope_signing::Kind::Invitation,
        reason: envelope_signing::Reason::None,
        group_id: group_id.clone(),
        sender_member_id: creator_member_id.clone(),
        sender_epoch: key_epoch,
        generation: 1,
        recipient_tag: envelope_signing::recipient_tag(&group_id, creator_persona_id),
        roster_hash: envelope_signing::roster_hash(&seeded_roster)?,
        departing_member_id: None,
    };
    let envelope =
        envelope_signing::seal(&header, &creator_public_key, &payload, &creator_signing_key)?;

    let invitation_id = uuid::Uuid::new_v4().to_string();
    let now = crate::providers::utils::now();
    sqlx::query(
        "INSERT INTO pending_group_invitations
         (id, recipient_persona_id, group_id, encrypted_group_key, status,
          created_at, responded_at)
         VALUES (?, ?, ?, ?, 'accepted', ?, ?)",
    )
    .bind(&invitation_id)
    .bind(creator_persona_id)
    .bind(&group_id)
    .bind(hex_encode(&envelope))
    .bind(&now)
    .bind(&now)
    .execute(&mut *shared_conn)
    .await?;

    Ok(group_id)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::registry::UnlockedKey;
    use crate::auth::sharing_keypair;
    use crate::auth::{envelope_signing, group_invitations, kdf};
    use crate::persistence::persona_store;
    use crate::test_support::ENV_MUTEX;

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

    /// Creates a user + one persona owned by that user, and logs that user
    /// in (populates key_registry) -- returns (user_id, persona_id).
    /// Mirrors group_invitations.rs's own make_user_with_persona fixture,
    /// plus the login step create_group requires.
    async fn make_logged_in_user_with_persona(
        pool: &sqlx::SqlitePool,
        display_name: &str,
        master_key_fill: u8,
        key_registry: &KeyRegistry,
    ) -> (String, String) {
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

        key_registry
            .replace(UnlockedKey {
                user_id: user_id.clone(),
                data_key: master_key,
                key_epoch: 1,
                sharing_private_key: sharing_private_key.to_bytes(),
                unlocked_at: crate::providers::utils::now(),
            })
            .await;

        (user_id, persona_id)
    }

    #[tokio::test]
    async fn create_group_materializes_the_creators_local_group_db() {
        let _env = setup().await;
        let pool = &_env.pool;
        let key_registry = KeyRegistry::default();
        let group_key_registry = GroupKeyRegistry::default();
        let (_user_id, persona_id) =
            make_logged_in_user_with_persona(pool, "Alice", 0x11, &key_registry).await;

        let group_id = create_group(
            pool,
            &persona_id,
            "The Household",
            "Alice",
            &group_key_registry,
            &key_registry,
        )
        .await
        .expect("create_group must succeed");

        let group_key_hex = group_key_registry
            .key_hex_for(&persona_id, &group_id)
            .await
            .expect("group key must be resident after creation");

        group_store::open_group_db(&persona_id, &group_id, &group_key_hex)
            .await
            .expect("the creator's own group.db must be openable under the returned key");
    }

    #[tokio::test]
    async fn create_group_durably_persists_the_group_key() {
        let _env = setup().await;
        let pool = &_env.pool;
        let key_registry = KeyRegistry::default();
        let group_key_registry = GroupKeyRegistry::default();
        let (user_id, persona_id) =
            make_logged_in_user_with_persona(pool, "Bob", 0x22, &key_registry).await;

        let personal_key_hex = key_registry
            .personal_key_hex()
            .await
            .expect("key must be resident");

        let group_id = create_group(
            pool,
            &persona_id,
            "The Household",
            "Bob",
            &group_key_registry,
            &key_registry,
        )
        .await
        .expect("create_group must succeed");

        let rows = group_key_store::list_group_keys(&user_id, &persona_id, &personal_key_hex)
            .await
            .expect("list_group_keys must succeed");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].group_id, group_id);
        // items.id=661: the group's name is durable in the creator's
        // encrypted personal.db, its only home besides the sealed envelope.
        assert_eq!(rows[0].group_display_name, "The Household");
    }

    /// items.id=661: the creator's own self-accepted row carries the name and
    /// label inside the ciphertext, with no plaintext column for either.
    #[tokio::test]
    async fn the_creators_row_holds_the_name_and_label_only_inside_the_ciphertext() {
        let _env = setup().await;
        let pool = &_env.pool;
        let key_registry = KeyRegistry::default();
        let group_key_registry = GroupKeyRegistry::default();
        let (user_id, persona_id) =
            make_logged_in_user_with_persona(pool, "Frank", 0x66, &key_registry).await;

        let group_id = create_group(
            pool,
            &persona_id,
            "SENTINEL-GROUP-NAME",
            "SENTINEL-CREATOR-LABEL",
            &group_key_registry,
            &key_registry,
        )
        .await
        .expect("create_group must succeed");

        let columns: Vec<(i64, String, String, i64, Option<String>, i64)> =
            sqlx::query_as("PRAGMA table_info(pending_group_invitations)")
                .fetch_all(pool)
                .await
                .unwrap();
        assert!(!columns
            .iter()
            .any(|c| c.1 == "group_display_name" || c.1 == "sender_label"));

        let (stored,): (String,) = sqlx::query_as(
            "SELECT encrypted_group_key FROM pending_group_invitations WHERE group_id = ?",
        )
        .bind(&group_id)
        .fetch_one(pool)
        .await
        .unwrap();
        assert!(!stored.contains(&hex_encode(b"SENTINEL")));

        let master_key = [0x66u8; kdf::MASTER_KEY_LEN];
        let (private_key, _) = sharing_keypair::derive_sharing_keypair(&master_key, &user_id, 1);
        let envelope: Vec<u8> = (0..stored.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&stored[i..i + 2], 16).unwrap())
            .collect();
        let plaintext = envelope_signing::parse(&envelope)
            .unwrap()
            .open(&private_key)
            .unwrap();
        let payload = crate::auth::envelope_payload::decode_invitation(&plaintext).unwrap();
        assert_eq!(payload.group_display_name, "SENTINEL-GROUP-NAME");
        assert_eq!(payload.sender_label, "SENTINEL-CREATOR-LABEL");
    }

    #[tokio::test]
    async fn create_group_makes_the_creator_visible_to_remaining_members() {
        let _env = setup().await;
        let pool = &_env.pool;
        let key_registry = KeyRegistry::default();
        let group_key_registry = GroupKeyRegistry::default();
        let (_user_id, persona_id) =
            make_logged_in_user_with_persona(pool, "Carol", 0x33, &key_registry).await;

        let group_id = create_group(
            pool,
            &persona_id,
            "The Household",
            "Carol",
            &group_key_registry,
            &key_registry,
        )
        .await
        .expect("create_group must succeed");

        let mut conn = pool.acquire().await.expect("open shared.db");
        let remaining = crate::auth::group_membership::remaining_members(
            &group_id,
            "not-anyones-persona-id",
            &mut conn,
        )
        .await
        .expect("remaining_members must succeed");

        assert!(
            remaining.contains(&persona_id),
            "the creator's own self-accepted invitation row must make them visible to \
             remaining_members -- this is the roster-reconciliation fix this module exists for"
        );
    }

    /// items.id=659 step 3: the creator is the group's one immutable admin,
    /// pinned with its own signing key for the current epoch, and the roster
    /// of generation 1 is signed by that key (decisions.id=921).
    #[tokio::test]
    async fn create_group_seeds_the_creator_as_the_immutable_admin() {
        let _env = setup().await;
        let pool = &_env.pool;
        let key_registry = KeyRegistry::default();
        let group_key_registry = GroupKeyRegistry::default();
        let (user_id, persona_id) =
            make_logged_in_user_with_persona(pool, "Erin", 0x77, &key_registry).await;

        let group_id = create_group(
            pool,
            &persona_id,
            "The Household",
            "Erin",
            &group_key_registry,
            &key_registry,
        )
        .await
        .expect("create_group must succeed");

        let group_key_hex = group_key_registry
            .with_key(&persona_id, &group_id, |k| key_hex(&k.group_key))
            .await
            .expect("the group key is resident");
        let mut conn = group_store::open_group_db(&persona_id, &group_id, &group_key_hex)
            .await
            .unwrap();
        let members = group_member_store::list_members(&mut conn).await.unwrap();
        assert_eq!(members.len(), 1, "only the creator");
        let me = &members[0];
        // Named inside the group by a random member id, never by its Persona
        // id, which stays local (items.id=660 U1).
        assert!(group_signing::is_member_id(&me.member_id));
        assert_ne!(me.member_id, persona_id);
        assert_eq!(me.local_persona_id.as_deref(), Some(persona_id.as_str()));
        assert_eq!(
            group_member_store::self_member(&mut conn).await.unwrap(),
            Some((me.member_id.clone(), persona_id.clone()))
        );
        assert!(group_member_store::is_admin_self(&mut conn).await.unwrap());
        assert!(me.is_admin && !me.verified);
        assert_eq!(
            me.status,
            crate::persistence::group_member_store::MemberStatus::Active
        );
        assert_eq!(me.key_epoch, 1);
        let dek = [0x77u8; kdf::MASTER_KEY_LEN];
        let want = group_signing::public_key(&dek, &group_id, &persona_id, &user_id, 1).unwrap();
        assert_eq!(me.signing_public_key, Some(want));

        // The roster of generation 1 verifies against that key.
        let roster = group_member_store::current_roster(&mut conn, &group_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(roster.generation, 1);
        let state = group_member_store::roster_state(&mut conn)
            .await
            .unwrap()
            .unwrap();
        group_signing::verify_roster(&roster, &state.signature, &want).unwrap();

        // Immutable: the flag cannot be cleared and no second admin can be added.
        assert!(sqlx::query("UPDATE group_members SET is_admin = 0")
            .execute(&mut conn)
            .await
            .is_err());
        assert!(sqlx::query(
            "INSERT INTO group_members (member_id, key_epoch, signing_public_key, status,
             added_by_member_id, is_admin, first_seen_at)
             VALUES ('other', 1, x'00', 'active', 'x', 1, 't')"
        )
        .execute(&mut conn)
        .await
        .is_err());
    }

    #[tokio::test]
    async fn the_same_persona_gets_unrelated_member_ids_in_two_groups() {
        let _env = setup().await;
        let pool = &_env.pool;
        let key_registry = KeyRegistry::default();
        let group_key_registry = GroupKeyRegistry::default();
        let (_user_id, persona_id) =
            make_logged_in_user_with_persona(pool, "Alice", 0x77, &key_registry).await;
        let mut seen = Vec::new();
        for name in ["one", "two"] {
            let group_id = create_group(
                pool,
                &persona_id,
                name,
                "L",
                &group_key_registry,
                &key_registry,
            )
            .await
            .unwrap();
            let hex = group_key_registry
                .key_hex_for(&persona_id, &group_id)
                .await
                .unwrap();
            let mut conn = group_store::open_group_db(&persona_id, &group_id, &hex)
                .await
                .unwrap();
            let (member_id, _) = group_member_store::self_member(&mut conn)
                .await
                .unwrap()
                .unwrap();
            // The roster and its signed bytes name no Persona id.
            let roster = group_member_store::current_roster(&mut conn, &group_id)
                .await
                .unwrap()
                .unwrap();
            let bytes = roster.canonical_bytes().unwrap();
            assert!(!bytes
                .windows(persona_id.len())
                .any(|w| w == persona_id.as_bytes()));
            seen.push(member_id);
        }
        assert_ne!(seen[0], seen[1], "one Persona, two groups, two ids");
    }

    #[tokio::test]
    async fn create_group_fails_when_not_logged_in() {
        let _env = setup().await;
        let pool = &_env.pool;
        let key_registry = KeyRegistry::default();
        let group_key_registry = GroupKeyRegistry::default();

        let result = create_group(
            pool,
            "some-persona-id",
            "The Household",
            "Nobody",
            &group_key_registry,
            &key_registry,
        )
        .await;

        assert!(matches!(result, Err(GroupCreationError::NotLoggedIn)));
    }

    #[tokio::test]
    async fn create_group_fails_for_a_persona_not_owned_by_the_resident_account() {
        let _env = setup().await;
        let pool = &_env.pool;
        let key_registry = KeyRegistry::default();
        let group_key_registry = GroupKeyRegistry::default();

        // Logged in as Dave...
        let (_dave_user_id, _dave_persona_id) =
            make_logged_in_user_with_persona(pool, "Dave", 0x44, &key_registry).await;
        // ...but Erin's persona belongs to a different, not-currently-resident account.
        let erin_key_registry = KeyRegistry::default();
        let (_erin_user_id, erin_persona_id) =
            make_logged_in_user_with_persona(pool, "Erin", 0x55, &erin_key_registry).await;

        let result = create_group(
            pool,
            &erin_persona_id,
            "The Household",
            "Dave",
            &group_key_registry,
            &key_registry,
        )
        .await;

        assert!(matches!(
            result,
            Err(GroupCreationError::PersonaNotOwnedByCurrentAccount(_))
        ));
    }

    /// Regression test for the bug create_group's self-accepted invitation
    /// row fixes (see this module's own header, ROSTER RECONCILIATION):
    /// before this item, a departing SECOND member's rotation would never
    /// reach the creator, since remaining_members couldn't see them. Prove
    /// it now does, end to end through remove_member's own real rotation
    /// path -- not just remaining_members in isolation.
    #[tokio::test]
    async fn a_second_members_departure_queues_the_creator_a_rotation_envelope() {
        let _env = setup().await;
        let pool = &_env.pool;
        let creator_key_registry = KeyRegistry::default();
        let group_key_registry = GroupKeyRegistry::default();
        let (_creator_user_id, creator_persona_id) =
            make_logged_in_user_with_persona(pool, "Frank", 0x66, &creator_key_registry).await;

        let group_id = create_group(
            pool,
            &creator_persona_id,
            "The Household",
            "Frank",
            &group_key_registry,
            &creator_key_registry,
        )
        .await
        .expect("create_group must succeed");

        // A second member, Grace, is invited and accepts -- reusing the
        // real group key resident in the creator's own registry.
        let group_key: [u8; kdf::MASTER_KEY_LEN] = group_key_registry
            .with_key(&creator_persona_id, &group_id, |k| k.group_key)
            .await
            .expect("group key must be resident after creation");

        let grace_key_registry = KeyRegistry::default();
        let (_grace_user_id, grace_persona_id) =
            make_logged_in_user_with_persona(pool, "Grace", 0x77, &grace_key_registry).await;
        let grace_master_key = [0x77u8; kdf::MASTER_KEY_LEN];
        let (grace_sharing_private_key, _) =
            sharing_keypair::derive_sharing_keypair(&grace_master_key, &_grace_user_id, 1);

        let invitation_id = group_invitations::send_invitation_for_test(
            pool,
            &grace_persona_id,
            &group_id,
            "The Household",
            "Frank",
            &group_key,
        )
        .await
        .expect("send_invitation must succeed");
        group_invitations::accept_invitation(
            pool,
            &invitation_id,
            &grace_persona_id,
            &grace_sharing_private_key,
            &group_key_registry,
            &grace_key_registry.personal_key_hex().await.unwrap(),
        )
        .await
        .expect("accept_invitation must succeed");

        // Grace departs -- remove_member should now queue a rotation
        // envelope for the creator too, not just any other invited member.
        crate::auth::group_membership::remove_member_signed(
            pool,
            &group_id,
            &grace_persona_id,
            crate::auth::group_membership::DepartureReason::Left,
            "Frank",
            &group_key_registry,
            &KeyRegistry::default(),
            &crate::auth::group_membership::RotationSigner::for_test(
                &group_id,
                2,
                crate::auth::group_membership::DepartureReason::Left,
            ),
        )
        .await
        .expect("remove_member must succeed");

        let mut conn = pool.acquire().await.unwrap();
        let rows: Vec<(String,)> = sqlx::query_as(
            "SELECT recipient_persona_id FROM pending_group_key_rotations WHERE group_id = ?",
        )
        .bind(&group_id)
        .fetch_all(&mut *conn)
        .await
        .unwrap();

        assert!(
            rows.iter().any(|(id,)| id == &creator_persona_id),
            "the creator must be queued a rotation envelope when a fellow member departs -- \
             previously impossible, since remaining_members couldn't see the creator at all"
        );
    }

    /// items.id=660 U5, end to end with the REAL signer: the admin creates a
    /// group, really invites Grace, really removes her, and the rotation it
    /// queues for the admin's own install verifies and applies. A non-admin
    /// cannot sign a removal at all.
    #[tokio::test]
    async fn the_admin_removes_a_member_with_a_real_signed_rotation() {
        let _env = setup().await;
        let pool = &_env.pool;
        let frank_keys = KeyRegistry::default();
        let frank_groups = GroupKeyRegistry::default();
        let (frank_user, frank) =
            make_logged_in_user_with_persona(pool, "Frank", 0x66, &frank_keys).await;
        let group_id = create_group(
            pool,
            &frank,
            "The Household",
            "Frank",
            &frank_groups,
            &frank_keys,
        )
        .await
        .unwrap();
        let group_key: [u8; kdf::MASTER_KEY_LEN] = frank_groups
            .with_key(&frank, &group_id, |k| k.group_key)
            .await
            .unwrap();

        let grace_keys = KeyRegistry::default();
        let grace_groups = GroupKeyRegistry::default();
        let (grace_user, grace) =
            make_logged_in_user_with_persona(pool, "Grace", 0x77, &grace_keys).await;
        let (grace_private, _) =
            sharing_keypair::derive_sharing_keypair(&[0x77u8; kdf::MASTER_KEY_LEN], &grace_user, 1);
        let invitation = group_invitations::send_invitation(
            pool,
            &group_invitations::Inviter {
                persona_id: &frank,
                dek: &[0x66u8; kdf::MASTER_KEY_LEN],
                key_epoch: 1,
            },
            &grace,
            &group_id,
            "The Household",
            "Frank",
            &group_key,
        )
        .await
        .expect("the admin invites");
        group_invitations::accept_invitation(
            pool,
            &invitation,
            &grace,
            &grace_private,
            &grace_groups,
            &grace_keys.personal_key_hex().await.unwrap(),
        )
        .await
        .expect("Grace accepts a real signed invitation");

        // Grace is not the admin: she cannot sign a removal of Frank.
        let refused = crate::auth::group_membership::remove_member(
            pool,
            &group_id,
            &grace,
            &frank,
            crate::auth::group_membership::DepartureReason::Removed,
            "Grace",
            &grace_groups,
            &grace_keys,
        )
        .await;
        assert!(
            matches!(
                refused,
                Err(crate::auth::group_membership::GroupMembershipError::NotAuthorized(_, _))
            ),
            "{refused:?}"
        );

        // Nobody may record another member's departure as theirs: a "left"
        // rotation is signed by the one who left.
        let refused = crate::auth::group_membership::remove_member(
            pool,
            &group_id,
            &frank,
            &grace,
            crate::auth::group_membership::DepartureReason::Left,
            "Frank",
            &frank_groups,
            &frank_keys,
        )
        .await;
        assert!(
            matches!(
                refused,
                Err(crate::auth::group_membership::GroupMembershipError::NotAuthorized(_, _))
            ),
            "{refused:?}"
        );

        // The admin removes Grace.
        crate::auth::group_membership::remove_member(
            pool,
            &group_id,
            &frank,
            &grace,
            crate::auth::group_membership::DepartureReason::Removed,
            "Frank",
            &frank_groups,
            &frank_keys,
        )
        .await
        .expect("the admin may remove");

        let (frank_private, _) =
            sharing_keypair::derive_sharing_keypair(&[0x66u8; kdf::MASTER_KEY_LEN], &frank_user, 1);
        let old = frank_groups.key_hex_for(&frank, &group_id).await.unwrap();
        crate::auth::group_membership::apply_pending_rotations(
            pool,
            &frank,
            &frank_groups,
            &frank_private,
            &frank_keys.personal_key_hex().await.unwrap(),
        )
        .await
        .expect("the real signed rotation verifies and applies");
        let new = frank_groups.key_hex_for(&frank, &group_id).await.unwrap();
        assert_ne!(*old, *new, "the group key changed");
        let row = crate::persistence::group_key_store::get_group_key(
            &frank_user,
            &frank,
            &frank_keys.personal_key_hex().await.unwrap(),
            &group_id,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(row.key_generation, 2, "creation was 1, the rotation 2");

        // The rotation names no departing member: until step 5's join statement
        // the admin's roster has only a pseudo id for an invited member, so it
        // cannot yet name Grace. A "left" one names its own signer.
        let rows: Vec<(String,)> = sqlx::query_as(
            "SELECT encrypted_group_key FROM pending_group_key_rotations WHERE group_id = ?",
        )
        .bind(&group_id)
        .fetch_all(pool)
        .await
        .unwrap();
        let raw: Vec<u8> = (0..rows[0].0.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&rows[0].0[i..i + 2], 16).unwrap())
            .collect();
        let parsed = envelope_signing::parse(&raw).unwrap();
        assert_eq!(parsed.header.reason, envelope_signing::Reason::Removed);
        assert_eq!(parsed.header.departing_member_id, None);
    }

    // --- items.id=1071: group signing hardening 2 ---------------------------

    struct Member {
        persona: String,
        user: String,
        keys: KeyRegistry,
        groups: GroupKeyRegistry,
        fill: u8,
    }

    /// Frank creates a group and really invites each of `others`, who accept.
    async fn i1071_group(pool: &sqlx::SqlitePool, others: &[(&str, u8)]) -> (String, Vec<Member>) {
        let mut members = Vec::new();
        for (name, fill) in [("Frank", 0x66u8)].iter().chain(others) {
            let keys = KeyRegistry::default();
            let (user, persona) = make_logged_in_user_with_persona(pool, name, *fill, &keys).await;
            members.push(Member {
                persona,
                user,
                keys,
                groups: GroupKeyRegistry::default(),
                fill: *fill,
            });
        }
        let frank = &members[0];
        let group_id = create_group(
            pool,
            &frank.persona,
            "The Household",
            "Frank",
            &frank.groups,
            &frank.keys,
        )
        .await
        .unwrap();
        for m in &members[1..] {
            let (private, _) =
                sharing_keypair::derive_sharing_keypair(&[m.fill; kdf::MASTER_KEY_LEN], &m.user, 1);
            let invitation = group_invitations::send_invitation(
                pool,
                &group_invitations::Inviter {
                    persona_id: &frank.persona,
                    dek: &[frank.fill; kdf::MASTER_KEY_LEN],
                    key_epoch: 1,
                },
                &m.persona,
                &group_id,
                "The Household",
                "Frank",
                &frank
                    .groups
                    .with_key(&frank.persona, &group_id, |k| k.group_key)
                    .await
                    .unwrap(),
            )
            .await
            .unwrap();
            group_invitations::accept_invitation(
                pool,
                &invitation,
                &m.persona,
                &private,
                &m.groups,
                &m.keys.personal_key_hex().await.unwrap(),
            )
            .await
            .unwrap();
        }
        (group_id, members)
    }

    async fn i1071_remove(
        pool: &sqlx::SqlitePool,
        group_id: &str,
        by: &Member,
        departing: &Member,
        reason: crate::auth::group_membership::DepartureReason,
    ) -> Result<(), crate::auth::group_membership::GroupMembershipError> {
        crate::auth::group_membership::remove_member(
            pool,
            group_id,
            &by.persona,
            &departing.persona,
            reason,
            "Sender",
            &by.groups,
            &by.keys,
        )
        .await
    }

    /// The header generations queued for `recipient`, in queued order.
    async fn i1071_queued(pool: &sqlx::SqlitePool, recipient: &Member) -> Vec<u64> {
        let rows: Vec<(String,)> = sqlx::query_as(
            "SELECT encrypted_group_key FROM pending_group_key_rotations
             WHERE recipient_persona_id = ? ORDER BY rowid",
        )
        .bind(&recipient.persona)
        .fetch_all(pool)
        .await
        .unwrap();
        rows.iter()
            .map(|(hex,)| {
                let raw: Vec<u8> = (0..hex.len())
                    .step_by(2)
                    .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
                    .collect();
                envelope_signing::parse(&raw).unwrap().header.generation
            })
            .collect()
    }

    /// A planted row far ahead does not move the admin's next generation.
    #[tokio::test]
    async fn a_planted_row_does_not_move_the_admins_next_generation() {
        let _env = setup().await;
        let pool = &_env.pool;
        let (group_id, m) = i1071_group(pool, &[("Grace", 0x77), ("Heidi", 0x78)]).await;
        let outsider =
            crate::auth::group_signing::signing_key(&[7u8; 32], &group_id, "x", "y", 1).unwrap();
        let header = envelope_signing::Header {
            kind: envelope_signing::Kind::Rotation,
            reason: envelope_signing::Reason::Removed,
            group_id: group_id.clone(),
            sender_member_id: "f".repeat(32),
            sender_epoch: 1,
            generation: i64::MAX as u64 - 5,
            recipient_tag: envelope_signing::recipient_tag(&group_id, &m[2].persona),
            roster_hash: [0u8; 32],
            departing_member_id: None,
        };
        let public = sharing_keypair::get_public_key(pool, &m[2].user)
            .await
            .unwrap()
            .unwrap();
        let planted = envelope_signing::seal(&header, &public, b"x", &outsider).unwrap();
        sqlx::query(
            "INSERT INTO pending_group_key_rotations
             (id, recipient_persona_id, group_id, encrypted_group_key, status, created_at)
             VALUES ('planted', ?, ?, ?, 'pending', 't')",
        )
        .bind(&m[2].persona)
        .bind(&group_id)
        .bind(
            planted
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>(),
        )
        .execute(pool)
        .await
        .unwrap();

        i1071_remove(
            pool,
            &group_id,
            &m[0],
            &m[1],
            crate::auth::group_membership::DepartureReason::Removed,
        )
        .await
        .unwrap();
        assert_eq!(i1071_queued(pool, &m[0]).await, vec![2]);
    }

    async fn i1071_apply(pool: &sqlx::SqlitePool, member: &Member) -> Result<(), String> {
        let (private, _) = sharing_keypair::derive_sharing_keypair(
            &[member.fill; kdf::MASTER_KEY_LEN],
            &member.user,
            1,
        );
        crate::auth::group_membership::apply_pending_rotations(
            pool,
            &member.persona,
            &member.groups,
            &private,
            &member.keys.personal_key_hex().await.unwrap(),
        )
        .await
        .map_err(|e| e.to_string())
    }

    async fn i1071_key(member: &Member, group_id: &str) -> String {
        member
            .groups
            .key_hex_for(&member.persona, group_id)
            .await
            .unwrap()
            .to_string()
    }

    /// The wedge: Grace misses a key change and nobody is left to remove who
    /// would bring her up. The admin's re-key does, and marks nobody removed.
    #[tokio::test]
    async fn a_re_key_brings_up_a_member_that_missed_a_generation() {
        let _env = setup().await;
        let pool = &_env.pool;
        let (group_id, m) = i1071_group(pool, &[("Grace", 0x77), ("Heidi", 0x78)]).await;
        i1071_remove(
            pool,
            &group_id,
            &m[0],
            &m[2],
            crate::auth::group_membership::DepartureReason::Removed,
        )
        .await
        .unwrap();
        // Grace's envelope is lost.
        sqlx::query("DELETE FROM pending_group_key_rotations WHERE recipient_persona_id = ?")
            .bind(&m[1].persona)
            .execute(pool)
            .await
            .unwrap();
        i1071_apply(pool, &m[0]).await.unwrap();
        let graces_old = i1071_key(&m[1], &group_id).await;
        assert_ne!(graces_old, i1071_key(&m[0], &group_id).await);

        crate::auth::group_membership::rekey_group(
            pool,
            &group_id,
            &m[0].persona,
            "Frank",
            &m[0].groups,
            &m[0].keys,
        )
        .await
        .unwrap();
        assert_eq!(i1071_queued(pool, &m[0]).await, vec![2, 3]);
        assert_eq!(i1071_queued(pool, &m[1]).await, vec![3]);
        assert_eq!(i1071_queued(pool, &m[2]).await, Vec::<u64>::new());
        i1071_apply(pool, &m[0]).await.unwrap();
        i1071_apply(pool, &m[1]).await.unwrap();

        let current = i1071_key(&m[0], &group_id).await;
        assert_eq!(i1071_key(&m[1], &group_id).await, current);
        assert_ne!(current, graces_old);
        let mut conn =
            crate::persistence::group_store::open_group_db(&m[1].persona, &group_id, &current)
                .await
                .expect("Grace's group.db is under the new key");
        let removed: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM group_members WHERE status = 'removed'")
                .fetch_one(&mut conn)
                .await
                .unwrap();
        assert_eq!(removed, 0, "the re-key names nobody");
    }

    #[tokio::test]
    async fn a_member_who_is_not_the_admin_cannot_re_key() {
        let _env = setup().await;
        let pool = &_env.pool;
        let (group_id, m) = i1071_group(pool, &[("Grace", 0x77)]).await;
        let refused = crate::auth::group_membership::rekey_group(
            pool,
            &group_id,
            &m[1].persona,
            "Grace",
            &m[1].groups,
            &m[1].keys,
        )
        .await;
        assert!(
            matches!(
                refused,
                Err(crate::auth::group_membership::GroupMembershipError::NotAuthorized(_, _))
            ),
            "{refused:?}"
        );
        assert_eq!(i1071_queued(pool, &m[0]).await, Vec::<u64>::new());
    }

    async fn i1071_departures(pool: &sqlx::SqlitePool, group_id: &str) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM group_departures WHERE group_id = ?")
            .bind(group_id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn i1071_has_key_row(member: &Member, group_id: &str) -> bool {
        crate::persistence::group_key_store::get_group_key(
            &member.user,
            &member.persona,
            &member.keys.personal_key_hex().await.unwrap(),
            group_id,
        )
        .await
        .unwrap()
        .is_some()
    }

    #[tokio::test]
    async fn the_admin_cannot_leave_while_others_remain_and_nothing_is_queued() {
        let _env = setup().await;
        let pool = &_env.pool;
        let (group_id, m) = i1071_group(pool, &[("Grace", 0x77)]).await;
        let refused = i1071_remove(
            pool,
            &group_id,
            &m[0],
            &m[0],
            crate::auth::group_membership::DepartureReason::Left,
        )
        .await;
        assert!(
            matches!(
                refused,
                Err(crate::auth::group_membership::GroupMembershipError::AdminCannotLeave)
            ),
            "{refused:?}"
        );
        assert_eq!(i1071_queued(pool, &m[1]).await, Vec::<u64>::new());
        assert_eq!(i1071_departures(pool, &group_id).await, 0);
        assert!(i1071_has_key_row(&m[0], &group_id).await);
        assert!(m[0]
            .groups
            .key_hex_for(&m[0].persona, &group_id)
            .await
            .is_some());
    }

    #[tokio::test]
    async fn an_admin_who_is_alone_may_leave() {
        let _env = setup().await;
        let pool = &_env.pool;
        let (group_id, m) = i1071_group(pool, &[("Grace", 0x77)]).await;
        i1071_remove(
            pool,
            &group_id,
            &m[0],
            &m[1],
            crate::auth::group_membership::DepartureReason::Removed,
        )
        .await
        .unwrap();
        i1071_remove(
            pool,
            &group_id,
            &m[0],
            &m[0],
            crate::auth::group_membership::DepartureReason::Left,
        )
        .await
        .expect("nobody else is left");
        assert_eq!(i1071_departures(pool, &group_id).await, 2);
        assert!(!i1071_has_key_row(&m[0], &group_id).await);
    }

    // --- items.id=1073: closing the group ------------------------------------

    /// Frank (the admin, m[0]) closes the group on his own install: the final
    /// roster, signed with his key. Returns it with its signature.
    async fn i1073_close(m: &Member, group_id: &str) -> (group_signing::Roster, [u8; 64]) {
        let key_hex = i1071_key(m, group_id).await;
        let mut conn = group_store::open_group_db(&m.persona, group_id, &key_hex)
            .await
            .unwrap();
        let key = group_signing::signing_key(
            &[m.fill; kdf::MASTER_KEY_LEN],
            group_id,
            &m.persona,
            &m.user,
            1,
        )
        .unwrap();
        group_member_store::close_roster(&mut conn, group_id, &key, "2026-12-21T00:00:00+00:00")
            .await
            .unwrap()
    }

    async fn i1073_status(pool: &sqlx::SqlitePool, invitation: &str) -> (String, Option<String>) {
        sqlx::query_as("SELECT status, responded_at FROM pending_group_invitations WHERE id = ?")
            .bind(invitation)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn i1073_invite(
        pool: &sqlx::SqlitePool,
        admin: &Member,
        group_id: &str,
        to: &Member,
    ) -> String {
        group_invitations::send_invitation(
            pool,
            &group_invitations::Inviter {
                persona_id: &admin.persona,
                dek: &[admin.fill; kdf::MASTER_KEY_LEN],
                key_epoch: 1,
            },
            &to.persona,
            group_id,
            "The Household",
            "Frank",
            &admin
                .groups
                .with_key(&admin.persona, group_id, |k| k.group_key)
                .await
                .unwrap(),
        )
        .await
        .unwrap()
    }

    async fn i1073_outsider(pool: &sqlx::SqlitePool) -> Member {
        let keys = KeyRegistry::default();
        let (user, persona) = make_logged_in_user_with_persona(pool, "Ivan", 0x79, &keys).await;
        Member {
            persona,
            user,
            keys,
            groups: GroupKeyRegistry::default(),
            fill: 0x79,
        }
    }

    /// T9 (membership side). A closed group takes no re-key, removal, leave or
    /// invitation, and queues nothing.
    #[tokio::test]
    async fn a_closed_group_takes_no_re_key_removal_leave_or_invitation() {
        let _env = setup().await;
        let pool = &_env.pool;
        let (group_id, m) = i1071_group(pool, &[("Grace", 0x77)]).await;
        let ivan = i1073_outsider(pool).await;
        i1073_close(&m[0], &group_id).await;

        let closed = |r: Result<(), crate::auth::group_membership::GroupMembershipError>| {
            assert!(
                matches!(
                    r,
                    Err(crate::auth::group_membership::GroupMembershipError::GroupClosed)
                ),
                "{r:?}"
            );
        };
        closed(
            crate::auth::group_membership::rekey_group(
                pool,
                &group_id,
                &m[0].persona,
                "Frank",
                &m[0].groups,
                &m[0].keys,
            )
            .await,
        );
        closed(
            i1071_remove(
                pool,
                &group_id,
                &m[0],
                &m[1],
                crate::auth::group_membership::DepartureReason::Removed,
            )
            .await,
        );
        closed(
            i1071_remove(
                pool,
                &group_id,
                &m[0],
                &m[0],
                crate::auth::group_membership::DepartureReason::Left,
            )
            .await,
        );
        let invite = group_invitations::send_invitation(
            pool,
            &group_invitations::Inviter {
                persona_id: &m[0].persona,
                dek: &[m[0].fill; kdf::MASTER_KEY_LEN],
                key_epoch: 1,
            },
            &ivan.persona,
            &group_id,
            "The Household",
            "Frank",
            &m[0]
                .groups
                .with_key(&m[0].persona, &group_id, |k| k.group_key)
                .await
                .unwrap(),
        )
        .await;
        assert!(
            matches!(invite, Err(GroupInvitationError::GroupClosed)),
            "{invite:?}"
        );

        assert_eq!(i1071_queued(pool, &m[1]).await, Vec::<u64>::new());
        assert_eq!(i1071_departures(pool, &group_id).await, 0);
        assert!(
            i1071_has_key_row(&m[0], &group_id).await,
            "the local copy stays readable"
        );
    }

    /// T19. A rotation queued before the close is not applied after it, is no
    /// failure, and leaves the key alone.
    #[tokio::test]
    async fn a_queued_rotation_for_a_closed_group_is_skipped() {
        let _env = setup().await;
        let pool = &_env.pool;
        let (group_id, m) = i1071_group(pool, &[("Grace", 0x77), ("Heidi", 0x78)]).await;
        i1071_remove(
            pool,
            &group_id,
            &m[0],
            &m[2],
            crate::auth::group_membership::DepartureReason::Removed,
        )
        .await
        .unwrap();
        assert_eq!(i1071_queued(pool, &m[1]).await, vec![2]);
        // Grace learns the close before she applies the rotation.
        let (roster, sig) = i1073_close(&m[0], &group_id).await;
        let grace_key = i1071_key(&m[1], &group_id).await;
        let mut conn = group_store::open_group_db(&m[1].persona, &group_id, &grace_key)
            .await
            .unwrap();
        group_member_store::apply_roster(
            &mut conn,
            &group_id,
            &roster,
            &sig,
            "2026-12-21T00:00:00+00:00",
        )
        .await
        .unwrap();
        drop(conn);

        i1071_apply(pool, &m[1])
            .await
            .expect("a skipped row is no failure");
        i1071_apply(pool, &m[1]).await.expect("and again");
        assert_eq!(i1071_key(&m[1], &group_id).await, grace_key);
        let pending: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM pending_group_key_rotations
             WHERE recipient_persona_id = ? AND status = 'pending'",
        )
        .bind(&m[1].persona)
        .fetch_one(pool)
        .await
        .unwrap();
        assert_eq!(pending, 1, "the row stays as it is");
    }

    /// D6. An admin who is alone withdraws the invitations nobody answered when
    /// she leaves, and a withdrawn invitation cannot be accepted.
    #[tokio::test]
    async fn an_admin_who_is_alone_withdraws_open_invitations_when_leaving() {
        let _env = setup().await;
        let pool = &_env.pool;
        let (group_id, m) = i1071_group(pool, &[]).await;
        let ivan = i1073_outsider(pool).await;
        let key_hex = i1071_key(&m[0], &group_id).await;
        let invitation = i1073_invite(pool, &m[0], &group_id, &ivan).await;
        assert_eq!(i1073_status(pool, &invitation).await.0, "pending");

        i1071_remove(
            pool,
            &group_id,
            &m[0],
            &m[0],
            crate::auth::group_membership::DepartureReason::Left,
        )
        .await
        .expect("nobody else is left");

        assert_eq!(
            i1073_status(pool, &invitation).await,
            ("declined".to_owned(), None)
        );
        let (private, _) = sharing_keypair::derive_sharing_keypair(
            &[ivan.fill; kdf::MASTER_KEY_LEN],
            &ivan.user,
            1,
        );
        let accepted = group_invitations::accept_invitation(
            pool,
            &invitation,
            &ivan.persona,
            &private,
            &ivan.groups,
            &ivan.keys.personal_key_hex().await.unwrap(),
        )
        .await;
        assert!(
            matches!(accepted, Err(GroupInvitationError::NotPending(_, _))),
            "{accepted:?}"
        );
        let mut conn = group_store::open_group_db(&m[0].persona, &group_id, &key_hex)
            .await
            .unwrap();
        assert!(group_member_store::list_all_rows(&mut conn)
            .await
            .unwrap()
            .iter()
            .all(|r| r.invitation_id.as_deref() != Some(invitation.as_str())));
    }

    /// D6. An admin who cannot leave withdraws nothing.
    #[tokio::test]
    async fn an_admin_who_cannot_leave_withdraws_nothing() {
        let _env = setup().await;
        let pool = &_env.pool;
        let (group_id, m) = i1071_group(pool, &[("Grace", 0x77)]).await;
        let ivan = i1073_outsider(pool).await;
        let invitation = i1073_invite(pool, &m[0], &group_id, &ivan).await;
        let refused = i1071_remove(
            pool,
            &group_id,
            &m[0],
            &m[0],
            crate::auth::group_membership::DepartureReason::Left,
        )
        .await;
        assert!(
            matches!(
                refused,
                Err(crate::auth::group_membership::GroupMembershipError::AdminCannotLeave)
            ),
            "{refused:?}"
        );
        assert_eq!(i1073_status(pool, &invitation).await.0, "pending");
    }

    /// D6. Withdrawing answers only the unanswered: an accepted invitation stays.
    #[tokio::test]
    async fn withdrawing_open_invitations_leaves_an_accepted_one() {
        let _env = setup().await;
        let pool = &_env.pool;
        let (group_id, m) = i1071_group(pool, &[("Grace", 0x77)]).await;
        let ivan = i1073_outsider(pool).await;
        let open = i1073_invite(pool, &m[0], &group_id, &ivan).await;
        let key_hex = i1071_key(&m[0], &group_id).await;
        let n =
            group_invitations::withdraw_open_invitations(pool, &m[0].persona, &group_id, &key_hex)
                .await
                .unwrap();
        assert_eq!(n, 1);
        assert_eq!(
            i1073_status(pool, &open).await,
            ("declined".to_owned(), None)
        );
        let accepted: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM pending_group_invitations
             WHERE group_id = ? AND recipient_persona_id = ? AND status = 'accepted'",
        )
        .bind(&group_id)
        .bind(&m[1].persona)
        .fetch_one(pool)
        .await
        .unwrap();
        assert_eq!(accepted, 1);
        // Again: nothing left to withdraw.
        assert_eq!(
            group_invitations::withdraw_open_invitations(pool, &m[0].persona, &group_id, &key_hex)
                .await
                .unwrap(),
            0
        );
    }

    /// T12. The admin closed before Ivan answered (on another install the
    /// withdrawal cannot reach his invitation). He accepts the open snapshot,
    /// then reads the closing roster and sees the group closed, his own row
    /// included.
    #[tokio::test]
    async fn an_invitee_who_accepts_after_the_close_sees_it_closed() {
        let _env = setup().await;
        let pool = &_env.pool;
        let (group_id, m) = i1071_group(pool, &[]).await;
        let ivan = i1073_outsider(pool).await;
        let invitation = i1073_invite(pool, &m[0], &group_id, &ivan).await;
        let (roster, sig) = i1073_close(&m[0], &group_id).await;

        let (private, _) = sharing_keypair::derive_sharing_keypair(
            &[ivan.fill; kdf::MASTER_KEY_LEN],
            &ivan.user,
            1,
        );
        group_invitations::accept_invitation(
            pool,
            &invitation,
            &ivan.persona,
            &private,
            &ivan.groups,
            &ivan.keys.personal_key_hex().await.unwrap(),
        )
        .await
        .expect("the invitation carried an open roster");
        let key = i1071_key(&ivan, &group_id).await;
        let mut conn = group_store::open_group_db(&ivan.persona, &group_id, &key)
            .await
            .unwrap();
        // Before any roster: pinned from the snapshot, open.
        assert!(group_member_store::roster_state(&mut conn)
            .await
            .unwrap()
            .is_some());
        assert!(!group_member_store::is_closed(&mut conn).await.unwrap());

        group_member_store::apply_roster(
            &mut conn,
            &group_id,
            &roster,
            &sig,
            "2026-12-21T00:00:00+00:00",
        )
        .await
        .unwrap();
        assert!(group_member_store::is_closed(&mut conn).await.unwrap());
        assert!(group_member_store::list_members(&mut conn)
            .await
            .unwrap()
            .iter()
            .all(|r| r.status == group_member_store::MemberStatus::Removed));
    }
}
