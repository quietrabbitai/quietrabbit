//! items.id=1038 (decisions.id=1015): who an account is when it shares.
//!
//! Each account has one random Ed25519 key, kept in its encrypted
//! integration_keys.db and carried unchanged by every key change. Its code is
//! the fingerprint of the public half. It signs the binding of the account's
//! current sharing key, and each grant, update and revoke of a share.
//!
//! A person types another account's code once. Until then a received share is
//! held and nothing is sent. The key shared.db shows for that account is
//! compared with what was pinned every time: a different one stops everything
//! with that person until the new code is typed.
//!
//! LIMITS. A signature says that the holder of a key signed those bytes, not
//! who else read them. Nothing revokes a stolen identity. If
//! integration_keys.db is set aside as damaged the identity, the checked codes
//! and the share keys are lost together: a new identity is made and every
//! share is made again.

use ed25519_dalek::{Signature, Signer as _, SigningKey, VerifyingKey};
use zeroize::Zeroizing;

use crate::auth::group_signing;
use crate::persistence::identity_store::{self, Contact, IdentityStoreError, PublishedKeys};

const FINGERPRINT_DOMAIN: &str = "identity-fingerprint";
const BINDING_DOMAIN: &str = "identity-sharing-key";

/// Each sentence is shown to the person as it is.
#[derive(Debug, thiserror::Error)]
pub enum IdentityError {
    #[error("Enter {0}'s code before sharing with them.")]
    EnterCodeFirst(String),
    #[error("Waiting for {0}'s code. You can accept this share after you enter it.")]
    WaitingForCode(String),
    #[error(
        "{0}'s code has changed. Nothing is sent or applied until you check the new code \
         with them."
    )]
    CodeChanged(String),
    #[error(
        "That code doesn't match {0}'s key. Check the code with {0}. If it still doesn't \
         match, don't share with them."
    )]
    CodeMismatch(String),
    #[error("That isn't a complete code. A code is 8 groups of 4 letters and numbers.")]
    IncompleteCode,
    #[error("{0} hasn't set up sharing yet. Ask them to sign in once.")]
    NotSetUp(String),
    #[error(
        "The sharing key this computer has for {0} isn't signed by them, so nothing was \
         sent. Ask {0} to sign in again."
    )]
    KeyNotSigned(String),
    #[error("This share wasn't signed by {0}, so it wasn't accepted.")]
    GrantNotSigned(String),
    #[error(
        "This share was made by an older version and can't be used. Ask {0} to share it again."
    )]
    OldVersion(String),
    #[error("This share was made for your earlier code. Ask {0} to share it again.")]
    ForEarlierCode(String),
    #[error("An update for this share wasn't signed by {0}, so it wasn't applied.")]
    UpdateNotSigned(String),
    #[error("An older update was found for this share, so it wasn't applied.")]
    OlderUpdate,
    #[error(
        "This computer has no record of making this share, so nothing was sent. Share it again."
    )]
    NoRecordToSend,
    #[error(
        "This computer has no record of accepting this share, so nothing was applied. Ask for it \
         to be shared again."
    )]
    NoRecordToApply,
    #[error("This share doesn't match this computer's record of it, so nothing was sent.")]
    RecordDiffers,
    #[error("This share has already been accepted.")]
    AlreadyAccepted,
    #[error("The update couldn't be sealed.")]
    CouldNotSeal,
    #[error("You can't enter your own code.")]
    OwnCode,
    #[error("The sharing keys couldn't be read: {0}")]
    Store(#[from] IdentityStoreError),
    #[error("A random number couldn't be made: {0}")]
    Random(String),
}

/// What a signature covers: the domain, then each part with its length.
pub(crate) fn canonical(domain: &str, parts: &[&[u8]]) -> Vec<u8> {
    let mut out = format!("QuietRabbit-v1|{domain}|").into_bytes();
    for part in parts {
        out.extend_from_slice(&(part.len() as u64).to_be_bytes());
        out.extend_from_slice(part);
    }
    out
}

pub(crate) fn verify(public_key: &[u8; 32], message: &[u8], signature: &[u8; 64]) -> bool {
    VerifyingKey::from_bytes(public_key).is_ok_and(|key| {
        key.verify_strict(message, &Signature::from_bytes(signature))
            .is_ok()
    })
}

pub fn code_of(public_key: &[u8; 32]) -> String {
    group_signing::fingerprint(FINGERPRINT_DOMAIN, public_key)
}

/// The code as `code_of` writes it, from what a person typed: spaces, dashes
/// and capital letters do not matter.
pub fn parse_code(typed: &str) -> Option<String> {
    let hex: String = typed
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if hex.len() != 32 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let groups: Vec<&str> = (0..8).map(|i| &hex[i * 4..i * 4 + 4]).collect();
    Some(groups.join(" "))
}

/// This account's identity.
pub struct Identity {
    key: SigningKey,
    pub replaced_previous: bool,
}

impl Identity {
    #[cfg(test)]
    pub(crate) fn for_test(fill: u8) -> Identity {
        Identity {
            key: SigningKey::from_bytes(&[fill; 32]),
            replaced_previous: false,
        }
    }

    pub fn public_key(&self) -> [u8; 32] {
        self.key.verifying_key().to_bytes()
    }

    pub fn code(&self) -> String {
        code_of(&self.public_key())
    }

    pub(crate) fn sign(&self, message: &[u8]) -> [u8; 64] {
        self.key.sign(message).to_bytes()
    }
}

/// The account's identity, made the first time it is asked for.
pub async fn ensure_identity(
    pool: &sqlx::SqlitePool,
    user_id: &str,
    key_hex: &str,
) -> Result<Identity, IdentityError> {
    let mut conn = identity_store::open(user_id, key_hex).await?;
    if identity_store::identity_conn(&mut conn).await?.is_none() {
        let mut seed = Zeroizing::new([0u8; 32]);
        getrandom::fill(seed.as_mut()).map_err(|e| IdentityError::Random(e.to_string()))?;
        // A published key with none on file means the one it came from is gone.
        let replaced = identity_store::published(pool, user_id)
            .await
            .map_or(true, |row| row.is_some());
        identity_store::insert_identity_conn(&mut conn, &seed, replaced).await?;
    }
    let stored = identity_store::identity_conn(&mut conn)
        .await?
        .ok_or(IdentityStoreError::Corrupt)?;
    Ok(Identity {
        key: SigningKey::from_bytes(&stored.seed),
        replaced_previous: stored.replaced_previous,
    })
}

fn binding_bytes(identity: &[u8; 32], sharing: &[u8; 32], epoch: u64) -> Vec<u8> {
    canonical(BINDING_DOMAIN, &[identity, sharing, &epoch.to_be_bytes()])
}

/// Writes this account's identity and current sharing key, signed, where the
/// other accounts on this computer can read them.
pub async fn publish(
    pool: &sqlx::SqlitePool,
    user_id: &str,
    key_hex: &str,
    sharing_public_key: &[u8; 32],
    epoch: u64,
) -> Result<Identity, IdentityError> {
    let identity = ensure_identity(pool, user_id, key_hex).await?;
    let public = identity.public_key();
    let keys = PublishedKeys {
        identity: public,
        sharing: *sharing_public_key,
        epoch,
        signature: identity.sign(&binding_bytes(&public, sharing_public_key, epoch)),
    };
    // A row that can't be read is written over, like any other wrong row.
    if identity_store::published(pool, user_id)
        .await
        .ok()
        .flatten()
        != Some(keys.clone())
    {
        identity_store::put_published(pool, user_id, &keys).await?;
    }
    Ok(identity)
}

/// What one account may do with another.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContactState {
    /// No code was typed.
    Unchecked,
    /// A code was typed and the other account has published no key yet.
    Waiting,
    Trusted {
        identity: [u8; 32],
        sharing_key: [u8; 32],
    },
    /// The typed code is not the code of the key that account shows.
    Mismatch,
    /// The key is not the one that was checked.
    Changed,
    /// The identity is the checked one; the sharing key beside it is not signed
    /// by it, or is older than one already seen.
    KeyNotSigned,
}

/// Reads what is on file for `peer_user_id` against what shared.db shows now,
/// pinning the key when a code typed earlier first finds its match.
pub async fn contact_state(
    pool: &sqlx::SqlitePool,
    user_id: &str,
    key_hex: &str,
    peer_user_id: &str,
) -> Result<ContactState, IdentityError> {
    let mut conn = identity_store::open(user_id, key_hex).await?;
    let Some(contact) = identity_store::contact_conn(&mut conn, peer_user_id).await? else {
        return Ok(ContactState::Unchecked);
    };
    let Some(shown) = identity_store::published(pool, peer_user_id).await? else {
        return Ok(ContactState::Waiting);
    };
    match contact.public_key {
        Some(pinned) if pinned != shown.identity => return Ok(ContactState::Changed),
        None if code_of(&shown.identity) != contact.code => return Ok(ContactState::Mismatch),
        _ => {}
    }
    let bytes = binding_bytes(&shown.identity, &shown.sharing, shown.epoch);
    if shown.epoch < contact.sharing_epoch || !verify(&shown.identity, &bytes, &shown.signature) {
        return Ok(ContactState::KeyNotSigned);
    }
    if contact.public_key.is_none() || shown.epoch > contact.sharing_epoch {
        let seen = Contact {
            code: contact.code,
            public_key: Some(shown.identity),
            sharing_epoch: shown.epoch,
        };
        identity_store::put_contact_conn(&mut conn, peer_user_id, &seen).await?;
    }
    Ok(ContactState::Trusted {
        identity: shown.identity,
        sharing_key: shown.sharing,
    })
}

/// Files the code a person typed for `peer_user_id`. A code that does not match
/// the key that account shows is not filed, so an earlier check stands.
pub async fn enter_code(
    pool: &sqlx::SqlitePool,
    user_id: &str,
    key_hex: &str,
    peer_user_id: &str,
    typed: &str,
) -> Result<ContactState, IdentityError> {
    if peer_user_id == user_id {
        return Err(IdentityError::OwnCode);
    }
    let code = parse_code(typed).ok_or(IdentityError::IncompleteCode)?;
    let shown = identity_store::published(pool, peer_user_id).await?;
    if shown.as_ref().is_some_and(|k| code_of(&k.identity) != code) {
        let name = identity_store::account_name(pool, peer_user_id).await;
        return Err(IdentityError::CodeMismatch(name));
    }
    let contact = Contact {
        code,
        public_key: shown.map(|k| k.identity),
        // A new check starts again: the epoch is learnt from the row.
        sharing_epoch: 0,
    };
    let mut conn = identity_store::open(user_id, key_hex).await?;
    identity_store::put_contact_conn(&mut conn, peer_user_id, &contact).await?;
    drop(conn);
    contact_state(pool, user_id, key_hex, peer_user_id).await
}

/// Both accounts sign in and each types the other's code.
#[cfg(test)]
pub(crate) async fn check_each_other_for_test(
    pool: &sqlx::SqlitePool,
    a_id: &str,
    a_key: &str,
    b_id: &str,
    b_key: &str,
) {
    for (user, key) in [(a_id, a_key), (b_id, b_key)] {
        let public = crate::auth::sharing_keypair::get_public_key(pool, user)
            .await
            .expect("sharing key")
            .expect("account");
        publish(pool, user, key, &public, 1).await.expect("publish");
    }
    for (user, key, peer, peer_key) in [(a_id, a_key, b_id, b_key), (b_id, b_key, a_id, a_key)] {
        let theirs = ensure_identity(pool, peer, peer_key)
            .await
            .expect("identity");
        let state = enter_code(pool, user, key, peer, &theirs.code())
            .await
            .expect("enter_code");
        assert!(matches!(state, ContactState::Trusted { .. }), "{state:?}");
    }
}

/// Why nothing may be sent to a person in this state; None when it may.
pub fn refusal(state: &ContactState, name: String) -> Option<IdentityError> {
    match state {
        ContactState::Trusted { .. } => None,
        ContactState::Unchecked => Some(IdentityError::EnterCodeFirst(name)),
        ContactState::Waiting => Some(IdentityError::NotSetUp(name)),
        ContactState::Mismatch => Some(IdentityError::CodeMismatch(name)),
        ContactState::Changed => Some(IdentityError::CodeChanged(name)),
        ContactState::KeyNotSigned => Some(IdentityError::KeyNotSigned(name)),
    }
}

/// The other account's identity and sharing key, or why nothing may be sent.
pub async fn require_trusted(
    pool: &sqlx::SqlitePool,
    user_id: &str,
    key_hex: &str,
    peer_user_id: &str,
) -> Result<([u8; 32], [u8; 32]), IdentityError> {
    let state = contact_state(pool, user_id, key_hex, peer_user_id).await?;
    if let ContactState::Trusted {
        identity,
        sharing_key,
    } = state
    {
        return Ok((identity, sharing_key));
    }
    let name = identity_store::account_name(pool, peer_user_id).await;
    Err(refusal(&state, name).unwrap_or(IdentityError::IncompleteCode))
}

#[cfg(test)]
#[path = "persona_identity_tests.rs"]
mod tests;
