//! items.id=1038 (decisions.id=1015): the updates and revokes of a share, in
//! its folder.
//!
//! The file is `[3][kind][sequence, 8 bytes][nonce][ciphertext][signature]`,
//! sealed under the share's key K and signed by the sender's identity over the
//! share id, kind, recipient identity, sequence, nonce and ciphertext. The
//! sequence only rises: a lower one than the last applied is refused.
//!
//! What a share may do comes from the account's own encrypted record of it,
//! never from shared.db alone: with whom, which Persona, under which key, and
//! whether it was revoked.

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use crate::auth::persona_identity::{self, canonical, ContactState, Identity, IdentityError};
use crate::auth::persona_sharing::ShareType;
use crate::persistence::identity_store::{self, ShareRecord};

const FORMAT: u8 = 3;
const HEADER_LEN: usize = 1 + 1 + 8;
const NONCE_LEN: usize = 12;
const SIGNATURE_LEN: usize = 64;
const DOMAIN: &str = "persona-share-update";
const AAD_DOMAIN: &str = "persona-share-update-aad";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UpdateKind {
    Content = 1,
    Revoke = 2,
}

/// What the owner needs to write one update.
pub(crate) struct Outgoing {
    identity: Identity,
    recipient_identity: [u8; 32],
    share_key: Zeroizing<[u8; 32]>,
    pub revoked: bool,
}

/// What the recipient needs to read one.
pub(crate) struct Incoming {
    sender_name: String,
    sender_identity: [u8; 32],
    my_identity: [u8; 32],
    share_key: Zeroizing<[u8; 32]>,
    pub last_sequence: u64,
}

async fn record_of(
    user_id: &str,
    key_hex: &str,
    share_id: &str,
) -> Result<Option<ShareRecord>, IdentityError> {
    let mut conn = identity_store::open(user_id, key_hex).await?;
    Ok(identity_store::share_conn(&mut conn, share_id).await?)
}

/// The owner's side: the record must agree with what shared.db says of the
/// share, and the recipient's code must still be the checked one.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn outgoing(
    pool: &sqlx::SqlitePool,
    owner_user_id: &str,
    owner_key_hex: &str,
    share_id: &str,
    share_type: ShareType,
    persona_id: &str,
    recipient_user_id: &str,
) -> Result<Outgoing, IdentityError> {
    let record = record_of(owner_user_id, owner_key_hex, share_id)
        .await?
        .ok_or(IdentityError::NoRecordToSend)?;
    if !record.owner
        || record.share_type != share_type.as_str()
        || record.persona_id.as_deref() != Some(persona_id)
        || record.peer_user_id != recipient_user_id
    {
        return Err(IdentityError::RecordDiffers);
    }
    let (recipient_identity, _) =
        persona_identity::require_trusted(pool, owner_user_id, owner_key_hex, &record.peer_user_id)
            .await?;
    Ok(Outgoing {
        identity: persona_identity::ensure_identity(pool, owner_user_id, owner_key_hex).await?,
        recipient_identity,
        share_key: record.share_key,
        revoked: record.revoked_at.is_some(),
    })
}

/// The recipient's side. `persona_id` is the Persona shared.db says the share
/// feeds (none for view only).
pub(crate) async fn incoming(
    pool: &sqlx::SqlitePool,
    user_id: &str,
    key_hex: &str,
    share_id: &str,
    share_type: ShareType,
    persona_id: Option<&str>,
) -> Result<Incoming, IdentityError> {
    let record = record_of(user_id, key_hex, share_id)
        .await?
        .ok_or(IdentityError::NoRecordToApply)?;
    if record.owner
        || record.share_type != share_type.as_str()
        || record.persona_id.as_deref() != persona_id
    {
        return Err(IdentityError::NoRecordToApply);
    }
    let state =
        persona_identity::contact_state(pool, user_id, key_hex, &record.peer_user_id).await?;
    let sender_name = identity_store::account_name(pool, &record.peer_user_id).await;
    let sender_identity = match state {
        // Their sharing key plays no part in reading an update.
        ContactState::Trusted { identity, .. } => identity,
        ContactState::Unchecked => return Err(IdentityError::WaitingForCode(sender_name)),
        other => {
            return Err(persona_identity::refusal(&other, sender_name.clone())
                .unwrap_or(IdentityError::CodeChanged(sender_name)))
        }
    };
    Ok(Incoming {
        sender_name,
        sender_identity,
        my_identity: persona_identity::ensure_identity(pool, user_id, key_hex)
            .await?
            .public_key(),
        share_key: record.share_key,
        last_sequence: record.last_sequence,
    })
}

/// The next sequence number, filed before anything is written with it: the
/// time, or one more than the last if the clock has not passed it.
pub(crate) async fn reserve_sequence(
    user_id: &str,
    key_hex: &str,
    share_id: &str,
) -> Result<u64, IdentityError> {
    let now = chrono::Utc::now().timestamp_millis().max(0) as u64;
    let mut conn = identity_store::open(user_id, key_hex).await?;
    Ok(identity_store::reserve_sequence_conn(&mut conn, share_id, now).await?)
}

/// Files the highest sequence number applied.
pub(crate) async fn applied(
    user_id: &str,
    key_hex: &str,
    share_id: &str,
    sequence: u64,
) -> Result<(), IdentityError> {
    let mut conn = identity_store::open(user_id, key_hex).await?;
    identity_store::reserve_sequence_conn(&mut conn, share_id, sequence).await?;
    Ok(())
}

fn aad(share_id: &str, kind: UpdateKind, sequence: u64) -> Vec<u8> {
    canonical(
        AAD_DOMAIN,
        &[share_id.as_bytes(), &[kind as u8], &sequence.to_be_bytes()],
    )
}

fn signed_bytes(
    share_id: &str,
    kind: UpdateKind,
    recipient_identity: &[u8; 32],
    sequence: u64,
    sealed: &[u8],
) -> Vec<u8> {
    canonical(
        DOMAIN,
        &[
            share_id.as_bytes(),
            &[kind as u8],
            recipient_identity,
            &sequence.to_be_bytes(),
            &Sha256::digest(sealed),
        ],
    )
}

impl Outgoing {
    pub(crate) fn seal(
        &self,
        share_id: &str,
        kind: UpdateKind,
        sequence: u64,
        plaintext: &[u8],
    ) -> Result<Vec<u8>, IdentityError> {
        let mut nonce = [0u8; NONCE_LEN];
        getrandom::fill(&mut nonce).map_err(|e| IdentityError::Random(e.to_string()))?;
        let cipher = ChaCha20Poly1305::new(&Key::from(*self.share_key));
        let ciphertext = cipher
            .encrypt(
                &Nonce::from(nonce),
                Payload {
                    msg: plaintext,
                    aad: &aad(share_id, kind, sequence),
                },
            )
            .map_err(|_| IdentityError::CouldNotSeal)?;
        // What is signed is the nonce and the ciphertext together.
        let mut sealed = nonce.to_vec();
        sealed.extend_from_slice(&ciphertext);
        let signature = self.identity.sign(&signed_bytes(
            share_id,
            kind,
            &self.recipient_identity,
            sequence,
            &sealed,
        ));
        let mut file = vec![FORMAT, kind as u8];
        file.extend_from_slice(&sequence.to_be_bytes());
        file.extend_from_slice(&sealed);
        file.extend_from_slice(&signature);
        Ok(file)
    }
}

impl Incoming {
    /// Checks the signature, then decrypts. The caller compares the sequence.
    pub(crate) fn open(
        &self,
        share_id: &str,
        file: &[u8],
    ) -> Result<(UpdateKind, u64, Zeroizing<Vec<u8>>), IdentityError> {
        let unsigned = || IdentityError::UpdateNotSigned(self.sender_name.clone());
        if file.first() != Some(&FORMAT) {
            return Err(IdentityError::OldVersion(self.sender_name.clone()));
        }
        if file.len() < HEADER_LEN + NONCE_LEN + SIGNATURE_LEN {
            return Err(unsigned());
        }
        let kind = match file[1] {
            1 => UpdateKind::Content,
            2 => UpdateKind::Revoke,
            _ => return Err(unsigned()),
        };
        let sequence = u64::from_be_bytes(file[2..HEADER_LEN].try_into().map_err(|_| unsigned())?);
        let (sealed, signature) =
            file[HEADER_LEN..].split_at(file.len() - HEADER_LEN - SIGNATURE_LEN);
        let signature: &[u8; SIGNATURE_LEN] = signature.try_into().map_err(|_| unsigned())?;
        let message = signed_bytes(share_id, kind, &self.my_identity, sequence, sealed);
        if !persona_identity::verify(&self.sender_identity, &message, signature) {
            return Err(unsigned());
        }
        let nonce: [u8; NONCE_LEN] = sealed[..NONCE_LEN].try_into().map_err(|_| unsigned())?;
        let plaintext = ChaCha20Poly1305::new(&Key::from(*self.share_key))
            .decrypt(
                &Nonce::from(nonce),
                Payload {
                    msg: &sealed[NONCE_LEN..],
                    aad: &aad(share_id, kind, sequence),
                },
            )
            .map_err(|_| unsigned())?;
        Ok((kind, sequence, Zeroizing::new(plaintext)))
    }

    /// Whether this number is new. The same one is the file already applied;
    /// a lower one is an old file put back.
    pub(crate) fn is_new(&self, sequence: u64) -> Result<bool, IdentityError> {
        if sequence < self.last_sequence {
            return Err(IdentityError::OlderUpdate);
        }
        Ok(sequence > self.last_sequence)
    }
}

#[cfg(test)]
#[path = "persona_update_tests.rs"]
mod tests;
