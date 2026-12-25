//! items.id=1038 (decisions.id=1015): the grant of a persona share.
//!
//! What the recipient is sent is sealed to the sharing key their checked
//! identity signed, and holds the share's key K, the content, and the sender's
//! signature over the share id, the share type, both identities, the
//! recipient's sharing key, K and the content. The id, type and sharing key
//! are not sent with it: the reader supplies what it sees, so a changed row in
//! shared.db fails the signature.
//!
//! A grant from someone whose code was not entered stays pending. Both accept
//! paths come through `open`.
//!
//! An accept writes two files, so it can stop between them. The recipient's
//! content is written first, then its record of the share, then shared.db, and
//! only then is the record marked finished (`complete`). A retry of an
//! unfinished one imports nothing again: it only does what is left. A finished
//! one is refused, whatever shared.db says.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use x25519_dalek::{PublicKey, StaticSecret};
use zeroize::Zeroizing;

use crate::auth::persona_identity::{self, canonical, ContactState, Identity, IdentityError};
use crate::auth::persona_sharing::{PersonaSharingError, ShareType};
use crate::auth::sharing_keypair;
use crate::persistence::identity_store::{self, hex_array, hex_encode, ShareRecord};

/// pending_persona_shares.payload_schema_version of a signed grant. Older ones
/// carry no proof of sender and are refused.
pub const GRANT_VERSION: &str = "2.0";

const DOMAIN: &str = "persona-share-grant";

#[derive(Serialize, Deserialize)]
struct SignedGrant {
    sender_identity: String,
    recipient_identity: String,
    share_key: String,
    content: String,
    signature: String,
}

/// What the signature covers.
struct Terms<'a> {
    share_id: &'a str,
    share_type: ShareType,
    sender_identity: &'a [u8; 32],
    recipient_identity: &'a [u8; 32],
    recipient_sharing_key: &'a [u8; 32],
    share_key: &'a [u8; 32],
    content: &'a str,
}

impl Terms<'_> {
    fn bytes(&self) -> Zeroizing<Vec<u8>> {
        Zeroizing::new(canonical(
            DOMAIN,
            &[
                self.share_id.as_bytes(),
                self.share_type.as_str().as_bytes(),
                self.sender_identity,
                self.recipient_identity,
                self.recipient_sharing_key,
                self.share_key,
                &Sha256::digest(self.content.as_bytes()),
            ],
        ))
    }
}

/// The envelope to store for a new share.
#[allow(clippy::too_many_arguments)]
pub(crate) fn seal(
    sender: &Identity,
    share_id: &str,
    share_type: ShareType,
    recipient_identity: &[u8; 32],
    recipient_sharing_key: &[u8; 32],
    share_key: &[u8; 32],
    content: &str,
) -> Result<Vec<u8>, PersonaSharingError> {
    let sender_identity = sender.public_key();
    let terms = Terms {
        share_id,
        share_type,
        sender_identity: &sender_identity,
        recipient_identity,
        recipient_sharing_key,
        share_key,
        content,
    };
    let grant = SignedGrant {
        sender_identity: hex_encode(&sender_identity),
        recipient_identity: hex_encode(recipient_identity),
        share_key: hex_encode(share_key),
        content: content.to_owned(),
        signature: hex_encode(&sender.sign(&terms.bytes())),
    };
    let plaintext = Zeroizing::new(serde_json::to_vec(&grant)?);
    Ok(sharing_keypair::encrypt_to_public_key(
        recipient_sharing_key,
        &plaintext,
    )?)
}

/// A grant that passed every check.
pub(crate) struct OpenedGrant {
    pub sender_user_id: String,
    pub share_key: Zeroizing<[u8; 32]>,
    pub content: String,
    /// The record an earlier attempt filed before it stopped: the content is
    /// already on disk.
    pub unfinished: Option<ShareRecord>,
}

/// Marks the accept of a share finished. Called after shared.db has it, and by
/// the pull of an accepted share in case that call was never reached.
pub(crate) async fn complete(
    user_id: &str,
    key_hex: &str,
    share_id: &str,
) -> Result<(), IdentityError> {
    let mut conn = identity_store::open(user_id, key_hex).await?;
    Ok(identity_store::complete_accept_conn(&mut conn, share_id).await?)
}

/// The pending row as shared.db has it.
pub(crate) struct GrantRow<'a> {
    pub share_id: &'a str,
    pub share_type: ShareType,
    pub source_persona_id: &'a str,
    pub version: &'a str,
    pub envelope: &'a [u8],
}

pub(crate) async fn open(
    pool: &sqlx::SqlitePool,
    row: GrantRow<'_>,
    recipient_user_id: &str,
    recipient_key_hex: &str,
    sharing_private_key: &StaticSecret,
) -> Result<OpenedGrant, PersonaSharingError> {
    // Who sent it, as shared.db says: the signature has to agree.
    let sender_user_id: String =
        sqlx::query_scalar("SELECT user_id FROM user_personas WHERE persona_id = ?")
            .bind(row.source_persona_id)
            .fetch_optional(pool)
            .await?
            .ok_or_else(|| PersonaSharingError::NotFound(row.share_id.to_owned()))?;
    let name = identity_store::account_name(pool, &sender_user_id).await;
    if row.version != GRANT_VERSION {
        return Err(IdentityError::OldVersion(name).into());
    }
    let state = persona_identity::contact_state(
        pool,
        recipient_user_id,
        recipient_key_hex,
        &sender_user_id,
    )
    .await?;
    let pinned = match state {
        // The sender's sharing key plays no part in reading what they sent.
        ContactState::Trusted { identity, .. } => identity,
        ContactState::Unchecked | ContactState::Waiting => {
            return Err(IdentityError::WaitingForCode(name).into())
        }
        other => {
            return Err(persona_identity::refusal(&other, name.clone())
                .unwrap_or(IdentityError::CodeChanged(name))
                .into())
        }
    };
    let me = persona_identity::ensure_identity(pool, recipient_user_id, recipient_key_hex).await?;
    // shared.db can be set back to pending: a share that was really accepted
    // is not taken again. An applied update also shows that it was.
    let mut shares = identity_store::open(recipient_user_id, recipient_key_hex).await?;
    let unfinished = identity_store::share_conn(&mut shares, row.share_id).await?;
    drop(shares);
    if unfinished
        .as_ref()
        .is_some_and(|r| r.owner || r.accept_completed_at.is_some() || r.last_sequence > 0)
    {
        return Err(IdentityError::AlreadyAccepted.into());
    }

    let plaintext = Zeroizing::new(sharing_keypair::decrypt_own_envelope(
        sharing_private_key,
        row.envelope,
    )?);
    let unsigned = || PersonaSharingError::Identity(IdentityError::GrantNotSigned(name.clone()));
    let grant: SignedGrant = serde_json::from_slice(&plaintext).map_err(|_| unsigned())?;
    let sender_identity: [u8; 32] = hex_array(&grant.sender_identity).map_err(|_| unsigned())?;
    let recipient_identity: [u8; 32] =
        hex_array(&grant.recipient_identity).map_err(|_| unsigned())?;
    let share_key = Zeroizing::new(hex_array(&grant.share_key).map_err(|_| unsigned())?);
    let signature: [u8; 64] = hex_array(&grant.signature).map_err(|_| unsigned())?;
    let my_sharing_key = PublicKey::from(sharing_private_key).to_bytes();
    let terms = Terms {
        share_id: row.share_id,
        share_type: row.share_type,
        sender_identity: &sender_identity,
        recipient_identity: &recipient_identity,
        recipient_sharing_key: &my_sharing_key,
        share_key: &share_key,
        content: &grant.content,
    };
    if sender_identity != pinned || !persona_identity::verify(&pinned, &terms.bytes(), &signature) {
        return Err(unsigned());
    }
    // Signed by them, for an identity this account no longer has.
    if recipient_identity != me.public_key() {
        return Err(IdentityError::ForEarlierCode(name).into());
    }
    if unfinished.as_ref().is_some_and(|r| {
        r.share_type != row.share_type.as_str()
            || r.peer_user_id != sender_user_id
            || r.share_key != share_key
    }) {
        return Err(unsigned());
    }
    Ok(OpenedGrant {
        unfinished,
        sender_user_id,
        share_key,
        content: grant.content,
    })
}

/// The content of an envelope, with none of the checks.
#[cfg(test)]
pub(crate) fn content_for_test(sharing_private_key: &StaticSecret, envelope: &[u8]) -> String {
    let plaintext = sharing_keypair::decrypt_own_envelope(sharing_private_key, envelope).unwrap();
    serde_json::from_slice::<SignedGrant>(&plaintext)
        .unwrap()
        .content
}

#[cfg(test)]
#[path = "persona_grant_tests.rs"]
mod tests;
