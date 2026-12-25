// src-tauri/src/commands/persona_identity.rs
//
// The sharing code (items.id=1038, decisions.id=1015): read this account's
// own, type another account's, and ask where that stands. No screen calls
// these yet. All three act as the unlocked account only.

use serde::Serialize;
use specta::Type;
use tauri::State;

use crate::auth::persona_identity::{self, ContactState};
use crate::auth::registry::{key_hex, KeyRegistry};
use crate::persistence::identity_store;

const SHARING_NOTICE: &str = "People you share with can tell that everything you share with them \
                              comes from the same person.";
const CODE_CHANGED_NOTICE: &str = "Your code has changed. The people you share with need to check \
                                   your new code, and shares made before must be shared again.";

#[derive(Debug, Serialize, Type)]
pub struct MySharingCode {
    pub code: String,
    /// Shown to a person before they share.
    pub sharing_notice: String,
    /// Set when this account had another code before.
    pub code_changed_notice: Option<String>,
}

#[derive(Debug, Serialize, Type)]
pub struct ContactCodeState {
    /// unchecked, waiting, trusted, mismatch, changed or key_not_signed.
    pub state: String,
    /// Why nothing can be shared yet, as it is shown. None when trusted.
    pub message: Option<String>,
}

struct Session {
    user_id: String,
    key_hex: zeroize::Zeroizing<String>,
    sharing_public_key: [u8; 32],
    key_epoch: u64,
}

async fn session(key_registry: &KeyRegistry) -> Result<Session, String> {
    key_registry
        .with_key(|k| {
            let private = zeroize::Zeroizing::new(k.sharing_private_key);
            let secret = x25519_dalek::StaticSecret::from(*private);
            Session {
                user_id: k.user_id.clone(),
                key_hex: key_hex(&k.data_key),
                sharing_public_key: x25519_dalek::PublicKey::from(&secret).to_bytes(),
                key_epoch: k.key_epoch,
            }
        })
        .await
        .ok_or_else(|| "Sign in first.".to_owned())
}

async fn describe(pool: &sqlx::SqlitePool, peer: &str, state: ContactState) -> ContactCodeState {
    let word = match state {
        ContactState::Unchecked => "unchecked",
        ContactState::Waiting => "waiting",
        ContactState::Trusted { .. } => "trusted",
        ContactState::Mismatch => "mismatch",
        ContactState::Changed => "changed",
        ContactState::KeyNotSigned => "key_not_signed",
    };
    let name = identity_store::account_name(pool, peer).await;
    ContactCodeState {
        state: word.to_owned(),
        message: persona_identity::refusal(&state, name).map(|e| e.to_string()),
    }
}

/// This account's code, to give to the people it shares with.
#[tauri::command]
#[specta::specta]
pub async fn get_my_sharing_code(
    key_registry: State<'_, KeyRegistry>,
    pool: State<'_, sqlx::SqlitePool>,
) -> Result<MySharingCode, String> {
    let _lease = crate::auth::writer_gate::command(&key_registry).await?;
    let me = session(&key_registry).await?;
    let identity = persona_identity::publish(
        &pool,
        &me.user_id,
        &me.key_hex,
        &me.sharing_public_key,
        me.key_epoch,
    )
    .await
    .map_err(|e| e.to_string())?;
    Ok(MySharingCode {
        code: identity.code(),
        sharing_notice: SHARING_NOTICE.to_owned(),
        code_changed_notice: identity
            .replaced_previous
            .then(|| CODE_CHANGED_NOTICE.to_owned()),
    })
}

/// Where the check of another account's code stands.
#[tauri::command]
#[specta::specta]
pub async fn get_contact_code_state(
    peer_user_id: String,
    key_registry: State<'_, KeyRegistry>,
    pool: State<'_, sqlx::SqlitePool>,
) -> Result<ContactCodeState, String> {
    // The first match of a code typed earlier pins the key, which writes.
    let _lease = crate::auth::writer_gate::command(&key_registry).await?;
    let me = session(&key_registry).await?;
    let state = persona_identity::contact_state(&pool, &me.user_id, &me.key_hex, &peer_user_id)
        .await
        .map_err(|e| e.to_string())?;
    Ok(describe(&pool, &peer_user_id, state).await)
}

/// Files the code a person typed for another account on this computer.
#[tauri::command]
#[specta::specta]
pub async fn enter_contact_code(
    peer_user_id: String,
    code: String,
    key_registry: State<'_, KeyRegistry>,
    pool: State<'_, sqlx::SqlitePool>,
) -> Result<ContactCodeState, String> {
    let _lease = crate::auth::writer_gate::command(&key_registry).await?;
    let me = session(&key_registry).await?;
    let state = persona_identity::enter_code(&pool, &me.user_id, &me.key_hex, &peer_user_id, &code)
        .await
        .map_err(|e| e.to_string())?;
    Ok(describe(&pool, &peer_user_id, state).await)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{mock_app_with_registry, populate_registry, ENV_MUTEX};
    use tauri::Manager;

    #[tokio::test]
    async fn the_commands_give_the_code_and_file_a_typed_one() {
        let _lock = ENV_MUTEX.lock().await;
        let saved = std::env::var("QR_DATA_ROOT").ok();
        let root = tempfile::tempdir().unwrap();
        std::env::set_var("QR_DATA_ROOT", root.path());
        crate::persistence::migrations::migrate_shared_db()
            .await
            .unwrap();
        let pool =
            sqlx::SqlitePool::connect_with(crate::providers::utils::connect_options_unencrypted(
                &crate::providers::utils::db_path_shared(),
            ))
            .await
            .unwrap();
        for user in ["user-1", "user-2"] {
            crate::test_support::grant_persona(&pool, user, &format!("persona-{user}")).await;
        }
        let other = persona_identity::publish(&pool, "user-2", &"22".repeat(32), &[2u8; 32], 1)
            .await
            .unwrap();
        let app = mock_app_with_registry(pool);
        let registry = app.state::<KeyRegistry>();
        populate_registry(
            &registry,
            "user-1",
            [0x11u8; crate::auth::kdf::MASTER_KEY_LEN],
        )
        .await;

        let mine = get_my_sharing_code(registry.clone(), app.state())
            .await
            .unwrap();
        assert_eq!(mine.code.len(), 39);
        assert_eq!(mine.sharing_notice, SHARING_NOTICE);
        assert_eq!(mine.code_changed_notice, None);

        let before = get_contact_code_state("user-2".to_owned(), registry.clone(), app.state())
            .await
            .unwrap();
        assert_eq!(before.state, "unchecked");
        assert!(before
            .message
            .unwrap()
            .starts_with("Enter fixture user-2's code"));

        let after = enter_contact_code(
            "user-2".to_owned(),
            other.code(),
            registry.clone(),
            app.state(),
        )
        .await
        .unwrap();
        assert_eq!((after.state.as_str(), after.message), ("trusted", None));

        match saved {
            Some(v) => std::env::set_var("QR_DATA_ROOT", v),
            None => std::env::remove_var("QR_DATA_ROOT"),
        }
    }
}
