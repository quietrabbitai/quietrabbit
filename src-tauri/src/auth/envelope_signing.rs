// src-tauri/src/auth/envelope_signing.rs
//
// SIGNED GROUP ENVELOPES (items.id=660 U5; decisions.id=861, 918, 920 point 5,
// 921; audit R42-1). An invitation or a key rotation travels as a sharing
// envelope (auth::sharing_keypair, X25519 + ChaCha20-Poly1305) inside a signed
// wrapper. The encryption is unchanged and still gives confidentiality only;
// the wrapper adds who sent it, which group, to whom, and which key generation.
//
// WIRE FORMAT (all integers big-endian; a string is u16 length + UTF-8):
//   byte 0       FORMAT_VERSION (1)
//   byte 1       kind: 1 invitation, 2 rotation
//   byte 2       reason: 0 for an invitation, 1 left, 2 removed
//   string       group id
//   string       sender member id (auth::group_signing::new_member_id)
//   u64          sender key epoch
//   u64          group-key generation the envelope creates
//   byte + string  departing member id: flag 0 (none) or 1 then the id. A "left"
//                rotation names its own signer, a "removed" one names the member
//                removed, or nothing when the admin cannot yet name them, and an
//                invitation names nobody
//   [16]         recipient tag, see recipient_tag()
//   [32]         roster hash, SHA-256 of the sender's roster bytes
//   u32          length of the sealed sharing envelope, then its bytes
//   [64]         Ed25519 signature
//
// WHAT IS SIGNED: a domain tag, every header field above, and SHA-256 of the
// sealed ciphertext. WHAT IS BOUND INTO THE ENCRYPTION: the same header fields
// as the AEAD's associated data, so a ciphertext cannot be moved under another
// header (another group, recipient, sender or generation) even by someone who
// can write the row and knows the recipient's public key.
//
// ORDER AT THE RECEIVER (a rotation): parse, check the header names this group
// and this recipient, look the sender's key up in the receiver's OWN pinned
// members table, verify the signature, and only then decrypt. A sender the
// receiver has no key for is HELD (the caller leaves the row pending), never
// guessed at. An invitation cannot be verified before it is decrypted, because
// the admin's key is inside it (trust on first use, decisions.id=919): the
// receiver decrypts, then checks the signature against the admin key in the
// roster snapshot it carries, and writes nothing before that check passes.
//
// NOT CLAIMED: the signature proves the sender held that member's key for that
// epoch. It does not prove the sender chose every recipient it should have, or
// that no other rotation of the same generation exists. Both need the roster
// (items.id=659 step 5), so they are limits to state, not features.

use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use sha2::{Digest, Sha256};
use thiserror::Error;
use x25519_dalek::StaticSecret;
use zeroize::Zeroizing;

use crate::auth::group_signing::Roster;
use crate::auth::sharing_keypair::{self, SharingKeypairError};

pub const FORMAT_VERSION: u8 = 1;

const SIGN_DOMAIN: &[u8] = b"QuietRabbit-v1|group-envelope|";
const AAD_DOMAIN: &[u8] = b"QuietRabbit-v1|group-envelope-aad|";
const TAG_DOMAIN: &[u8] = b"QuietRabbit-v1|group-envelope-recipient|";

const MAX_TEXT_BYTES: usize = 256;
/// A sealed sharing envelope here holds a key, a label and a roster snapshot.
const MAX_CIPHERTEXT_BYTES: usize = 1 << 20;

#[derive(Debug, Error)]
pub enum EnvelopeError {
    #[error("the signed envelope is malformed")]
    Malformed,
    #[error("the signed envelope has an unsupported format version {0}")]
    UnsupportedVersion(u8),
    #[error("a field of the signed envelope is too long")]
    TooLong,
    #[error("the envelope's signature does not verify")]
    BadSignature,
    #[error("the sender's public key is not a valid Ed25519 key")]
    BadPublicKey,
    #[error("sharing envelope error: {0}")]
    Sharing(#[from] SharingKeypairError),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Invitation,
    Rotation,
}

impl Kind {
    fn code(self) -> u8 {
        match self {
            Kind::Invitation => 1,
            Kind::Rotation => 2,
        }
    }

    fn parse(b: u8) -> Option<Self> {
        match b {
            1 => Some(Kind::Invitation),
            2 => Some(Kind::Rotation),
            _ => None,
        }
    }
}

/// Why a rotation was made. An invitation has none.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    None,
    Left,
    Removed,
}

impl Reason {
    fn code(self) -> u8 {
        match self {
            Reason::None => 0,
            Reason::Left => 1,
            Reason::Removed => 2,
        }
    }

    fn parse(b: u8) -> Option<Self> {
        match b {
            0 => Some(Reason::None),
            1 => Some(Reason::Left),
            2 => Some(Reason::Removed),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Header {
    pub kind: Kind,
    pub reason: Reason,
    pub group_id: String,
    pub sender_member_id: String,
    pub sender_epoch: u64,
    pub generation: u64,
    /// The member who is leaving or was removed (items.id=660 U6).
    pub departing_member_id: Option<String>,
    pub recipient_tag: [u8; 16],
    pub roster_hash: [u8; 32],
}

fn push_text(out: &mut Vec<u8>, s: &str) -> Result<(), EnvelopeError> {
    if s.is_empty() || s.len() > MAX_TEXT_BYTES {
        return Err(EnvelopeError::TooLong);
    }
    out.extend_from_slice(&(s.len() as u16).to_be_bytes());
    out.extend_from_slice(s.as_bytes());
    Ok(())
}

impl Header {
    /// The combinations of kind, reason and departing member that exist. A
    /// "left" rotation is the leaver's own, so it names its signer: it can
    /// verify only if the signer is that member (items.id=660 U6).
    fn check_shape(&self) -> Result<(), EnvelopeError> {
        let ok = match (self.kind, self.reason, &self.departing_member_id) {
            (Kind::Invitation, Reason::None, None) => true,
            (Kind::Rotation, Reason::Left, Some(id)) => *id == self.sender_member_id,
            (Kind::Rotation, Reason::Removed, Some(id)) => *id != self.sender_member_id,
            (Kind::Rotation, Reason::Removed, None) => true,
            _ => false,
        };
        if ok {
            Ok(())
        } else {
            Err(EnvelopeError::Malformed)
        }
    }

    /// The header fields in wire order, without the version byte.
    fn field_bytes(&self) -> Result<Vec<u8>, EnvelopeError> {
        let mut out = Vec::with_capacity(160);
        out.push(self.kind.code());
        out.push(self.reason.code());
        push_text(&mut out, &self.group_id)?;
        push_text(&mut out, &self.sender_member_id)?;
        out.extend_from_slice(&self.sender_epoch.to_be_bytes());
        out.extend_from_slice(&self.generation.to_be_bytes());
        match &self.departing_member_id {
            Some(id) => {
                out.push(1);
                push_text(&mut out, id)?;
            }
            None => out.push(0),
        }
        out.extend_from_slice(&self.recipient_tag);
        out.extend_from_slice(&self.roster_hash);
        Ok(out)
    }

    fn aad(&self) -> Result<Vec<u8>, EnvelopeError> {
        let mut out = AAD_DOMAIN.to_vec();
        out.extend_from_slice(&self.field_bytes()?);
        Ok(out)
    }

    fn signing_bytes(&self, ciphertext: &[u8]) -> Result<Vec<u8>, EnvelopeError> {
        let mut out = SIGN_DOMAIN.to_vec();
        out.extend_from_slice(&self.field_bytes()?);
        out.extend_from_slice(&Sha256::digest(ciphertext));
        Ok(out)
    }
}

/// The recipient as a signed envelope names it: a group-salted hash of the
/// recipient's Persona id, so the wrapper carries no Persona id and the same
/// Persona has an unrelated tag in every group. Only an install that knows the
/// Persona can recompute it.
pub fn recipient_tag(group_id: &str, recipient_persona_id: &str) -> [u8; 16] {
    let mut h = Sha256::new();
    h.update(TAG_DOMAIN);
    h.update((group_id.len() as u32).to_be_bytes());
    h.update(group_id.as_bytes());
    h.update(recipient_persona_id.as_bytes());
    let d = h.finalize();
    let mut out = [0u8; 16];
    out.copy_from_slice(&d[..16]);
    out
}

/// SHA-256 of a roster's canonical bytes: what an envelope says the sender's
/// roster was.
pub fn roster_hash(roster: &Roster) -> Result<[u8; 32], crate::auth::group_signing::SigningError> {
    Ok(Sha256::digest(roster.canonical_bytes()?).into())
}

/// Encrypt `plaintext` to the header's recipient with the header as AAD, sign
/// header and ciphertext with `signer`, and return the wire bytes.
pub fn seal(
    header: &Header,
    recipient_public_key: &[u8; 32],
    plaintext: &[u8],
    signer: &SigningKey,
) -> Result<Vec<u8>, EnvelopeError> {
    header.check_shape()?;
    let ciphertext = sharing_keypair::encrypt_to_public_key_with_aad(
        recipient_public_key,
        plaintext,
        &header.aad()?,
    )?;
    let signature = signer.sign(&header.signing_bytes(&ciphertext)?).to_bytes();

    let mut out = Vec::with_capacity(256 + ciphertext.len());
    out.push(FORMAT_VERSION);
    out.extend_from_slice(&header.field_bytes()?);
    out.extend_from_slice(&(ciphertext.len() as u32).to_be_bytes());
    out.extend_from_slice(&ciphertext);
    out.extend_from_slice(&signature);
    Ok(out)
}

/// A signed envelope read from bytes. Nothing in it is trusted yet.
#[derive(Debug)]
pub struct Parsed {
    pub header: Header,
    ciphertext: Vec<u8>,
    signature: [u8; 64],
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], EnvelopeError> {
        if self.0.len() < n {
            return Err(EnvelopeError::Malformed);
        }
        let (head, rest) = self.0.split_at(n);
        self.0 = rest;
        Ok(head)
    }

    fn u8(&mut self) -> Result<u8, EnvelopeError> {
        Ok(self.take(1)?[0])
    }

    fn u64(&mut self) -> Result<u64, EnvelopeError> {
        Ok(u64::from_be_bytes(
            self.take(8)?.try_into().expect("8 bytes"),
        ))
    }

    fn text(&mut self) -> Result<String, EnvelopeError> {
        let n = u16::from_be_bytes(self.take(2)?.try_into().expect("2 bytes")) as usize;
        if n == 0 || n > MAX_TEXT_BYTES {
            return Err(EnvelopeError::TooLong);
        }
        String::from_utf8(self.take(n)?.to_vec()).map_err(|_| EnvelopeError::Malformed)
    }
}

/// Strictly parse wire bytes. Refuses a wrong version, an unknown kind or
/// reason, a bad length, and trailing bytes. A bare sharing envelope (the old,
/// unsigned form) never parses.
pub fn parse(bytes: &[u8]) -> Result<Parsed, EnvelopeError> {
    let mut r = Reader(bytes);
    let version = r.u8()?;
    if version != FORMAT_VERSION {
        return Err(EnvelopeError::UnsupportedVersion(version));
    }
    let kind = Kind::parse(r.u8()?).ok_or(EnvelopeError::Malformed)?;
    let reason = Reason::parse(r.u8()?).ok_or(EnvelopeError::Malformed)?;
    if (kind == Kind::Invitation) != (reason == Reason::None) {
        return Err(EnvelopeError::Malformed);
    }
    let group_id = r.text()?;
    let sender_member_id = r.text()?;
    let sender_epoch = r.u64()?;
    let generation = r.u64()?;
    let departing_member_id = match r.u8()? {
        0 => None,
        1 => Some(r.text()?),
        _ => return Err(EnvelopeError::Malformed),
    };
    let mut recipient_tag = [0u8; 16];
    recipient_tag.copy_from_slice(r.take(16)?);
    let mut roster_hash = [0u8; 32];
    roster_hash.copy_from_slice(r.take(32)?);
    let len = u32::from_be_bytes(r.take(4)?.try_into().expect("4 bytes")) as usize;
    if len > MAX_CIPHERTEXT_BYTES {
        return Err(EnvelopeError::TooLong);
    }
    let ciphertext = r.take(len)?.to_vec();
    let mut signature = [0u8; 64];
    signature.copy_from_slice(r.take(64)?);
    if !r.0.is_empty() {
        return Err(EnvelopeError::Malformed);
    }
    Ok(Parsed {
        header: Header {
            kind,
            reason,
            group_id,
            sender_member_id,
            sender_epoch,
            generation,
            departing_member_id,
            recipient_tag,
            roster_hash,
        },
        ciphertext,
        signature,
    })
    .and_then(|p| p.header.check_shape().map(|()| p))
}

impl Parsed {
    /// Check the signature over header and ciphertext against `sender_key`, the
    /// key the receiver already pins for the sender's member id and epoch.
    pub fn verify(&self, sender_key: &[u8; 32]) -> Result<(), EnvelopeError> {
        let key = VerifyingKey::from_bytes(sender_key).map_err(|_| EnvelopeError::BadPublicKey)?;
        let bytes = self.header.signing_bytes(&self.ciphertext)?;
        key.verify_strict(&bytes, &Signature::from_bytes(&self.signature))
            .map_err(|_| EnvelopeError::BadSignature)
    }

    /// Decrypt with the receiver's sharing private key. Fails unless the
    /// header is exactly the one the sender sealed under (the AAD).
    pub fn open(&self, private_key: &StaticSecret) -> Result<Zeroizing<Vec<u8>>, EnvelopeError> {
        Ok(Zeroizing::new(
            sharing_keypair::decrypt_own_envelope_with_aad(
                private_key,
                &self.ciphertext,
                &self.header.aad()?,
            )?,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use x25519_dalek::PublicKey;

    fn keys() -> (StaticSecret, [u8; 32], SigningKey) {
        let private = StaticSecret::from([7u8; 32]);
        let public = PublicKey::from(&private).to_bytes();
        (private, public, SigningKey::from_bytes(&[9u8; 32]))
    }

    fn header(_public: [u8; 32]) -> Header {
        Header {
            kind: Kind::Rotation,
            reason: Reason::Removed,
            group_id: "g1".into(),
            sender_member_id: "a".repeat(32),
            sender_epoch: 3,
            generation: 5,
            recipient_tag: recipient_tag("g1", "persona-bob"),
            roster_hash: [4u8; 32],
            departing_member_id: None,
        }
    }

    #[test]
    fn a_sealed_envelope_verifies_and_opens() {
        let (private, public, signer) = keys();
        let h = header(public);
        let bytes = seal(&h, &public, b"the payload", &signer).unwrap();
        let parsed = parse(&bytes).unwrap();
        assert_eq!(parsed.header, h);
        parsed
            .verify(&signer.verifying_key().to_bytes())
            .expect("the sender's key verifies it");
        assert_eq!(&**parsed.open(&private).unwrap(), b"the payload");
    }

    #[test]
    fn another_key_or_any_changed_field_fails_the_signature() {
        let (_private, public, signer) = keys();
        let bytes = seal(&header(public), &public, b"p", &signer).unwrap();
        let other = SigningKey::from_bytes(&[1u8; 32])
            .verifying_key()
            .to_bytes();
        assert!(matches!(
            parse(&bytes).unwrap().verify(&other),
            Err(EnvelopeError::BadSignature)
        ));
        // Every header byte is covered: flip each one past the version byte.
        let header_len = bytes.len() - 4 - parse_ct_len(&bytes) - 64;
        let key = signer.verifying_key().to_bytes();
        for i in 1..header_len {
            let mut b = bytes.clone();
            b[i] ^= 1;
            let ok = parse(&b).and_then(|p| p.verify(&key)).is_ok();
            assert!(!ok, "a change at header byte {i} was accepted");
        }
    }

    fn parse_ct_len(bytes: &[u8]) -> usize {
        let n = bytes.len();
        // The ciphertext length sits 64 + ct + 4 bytes from the end: find it by
        // trying the one length that makes the tail consistent.
        for ct in 0..n {
            let at = n - 64 - ct - 4;
            if u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap()) as usize == ct {
                return ct;
            }
        }
        panic!("no consistent length");
    }

    #[test]
    fn a_tampered_ciphertext_fails_both_the_signature_and_the_decryption() {
        let (private, public, signer) = keys();
        let mut bytes = seal(&header(public), &public, b"p", &signer).unwrap();
        let at = bytes.len() - 64 - 3;
        bytes[at] ^= 1;
        let p = parse(&bytes).unwrap();
        assert!(p.verify(&signer.verifying_key().to_bytes()).is_err());
        assert!(p.open(&private).is_err());
    }

    #[test]
    fn a_ciphertext_moved_under_another_header_does_not_open() {
        // The AAD binds the header: even with the signature ignored, a different
        // group id on the same ciphertext fails to decrypt.
        let (private, public, signer) = keys();
        let bytes = seal(&header(public), &public, b"p", &signer).unwrap();
        let mut p = parse(&bytes).unwrap();
        p.header.group_id = "g2".into();
        assert!(p.open(&private).is_err());
        let mut p = parse(&bytes).unwrap();
        p.header.generation = 4;
        assert!(p.open(&private).is_err());
        let mut p = parse(&bytes).unwrap();
        p.header.sender_member_id = "b".repeat(32);
        assert!(p.open(&private).is_err());
    }

    #[test]
    fn strict_parse_refuses_old_truncated_and_trailing_forms() {
        let (_private, public, signer) = keys();
        let bytes = seal(&header(public), &public, b"p", &signer).unwrap();
        for cut in 0..bytes.len() {
            assert!(parse(&bytes[..cut]).is_err(), "cut {cut}");
        }
        let mut more = bytes.clone();
        more.push(0);
        assert!(matches!(parse(&more), Err(EnvelopeError::Malformed)));
        let mut v2 = bytes.clone();
        v2[0] = 2;
        assert!(matches!(
            parse(&v2),
            Err(EnvelopeError::UnsupportedVersion(2))
        ));
        // A bare sharing envelope (version byte 1, a 32-byte key after it) is
        // the old unsigned form and never parses.
        let bare = sharing_keypair::encrypt_to_public_key(&public, b"payload").unwrap();
        assert!(parse(&bare).is_err());
        // Kind and reason must agree.
        let mut bad = bytes.clone();
        bad[1] = 1;
        assert!(parse(&bad).is_err());
    }

    #[test]
    fn the_recipient_tag_is_per_group_and_carries_no_persona_id() {
        assert_ne!(recipient_tag("g1", "p"), recipient_tag("g2", "p"));
        assert_ne!(recipient_tag("g1", "p"), recipient_tag("g1", "q"));
        assert_eq!(recipient_tag("g1", "p"), recipient_tag("g1", "p"));
        let (_private, public, signer) = keys();
        let mut h = header(public);
        h.recipient_tag = recipient_tag("g1", "persona-bob-uuid-0123456789");
        let bytes = seal(&h, &public, b"p", &signer).unwrap();
        let needle = b"persona-bob-uuid";
        assert!(!bytes.windows(needle.len()).any(|w| w == needle));
    }

    /// The recipient's account-wide sharing public key is not on the wire, so
    /// two envelopes for one person in two groups cannot be linked by it.
    #[test]
    fn the_recipients_sharing_public_key_is_not_in_the_bytes() {
        let (_private, public, signer) = keys();
        let bytes = seal(&header(public), &public, b"p", &signer).unwrap();
        assert!(
            !bytes.windows(32).any(|w| w == public),
            "the public key must not appear in the envelope"
        );
    }

    fn rotation_header(public: [u8; 32], reason: Reason, departing: Option<&str>) -> Header {
        let mut h = header(public);
        h.kind = Kind::Rotation;
        h.reason = reason;
        h.departing_member_id = departing.map(str::to_owned);
        h
    }

    /// items.id=660 U6: a "left" rotation names its own signer as the one who
    /// left, and cannot be built or parsed any other way.
    #[test]
    fn a_left_rotation_verifies_only_if_the_signer_is_the_departing_member() {
        let (_private, public, signer) = keys();
        let sender = header(public).sender_member_id;
        // The leaver's own: fine.
        let ok = rotation_header(public, Reason::Left, Some(&sender));
        let bytes = seal(&ok, &public, b"p", &signer).unwrap();
        assert_eq!(
            parse(&bytes).unwrap().header.departing_member_id,
            Some(sender)
        );
        // Naming someone else, or nobody: refused at seal and at parse.
        for departing in [Some("b".repeat(32)), None] {
            let bad = rotation_header(public, Reason::Left, departing.as_deref());
            assert!(matches!(
                seal(&bad, &public, b"p", &signer),
                Err(EnvelopeError::Malformed)
            ));
        }
    }

    #[test]
    fn a_removal_names_another_member_or_nobody_and_an_invitation_names_nobody() {
        let (_private, public, signer) = keys();
        let sender = header(public).sender_member_id;
        for departing in [Some("b".repeat(32)), None] {
            let h = rotation_header(public, Reason::Removed, departing.as_deref());
            assert!(seal(&h, &public, b"p", &signer).is_ok());
        }
        // The admin cannot name itself as the member removed.
        let me = rotation_header(public, Reason::Removed, Some(&sender));
        assert!(matches!(
            seal(&me, &public, b"p", &signer),
            Err(EnvelopeError::Malformed)
        ));
        let mut inv = header(public);
        inv.kind = Kind::Invitation;
        inv.reason = Reason::None;
        inv.departing_member_id = Some("b".repeat(32));
        assert!(matches!(
            seal(&inv, &public, b"p", &signer),
            Err(EnvelopeError::Malformed)
        ));
    }

    #[test]
    fn the_departing_member_is_signed_and_bound_into_the_encryption() {
        let (private, public, signer) = keys();
        let h = rotation_header(public, Reason::Removed, Some(&"b".repeat(32)));
        let bytes = seal(&h, &public, b"p", &signer).unwrap();
        let mut other = parse(&bytes).unwrap();
        other.header.departing_member_id = Some("c".repeat(32));
        assert!(other.verify(&signer.verifying_key().to_bytes()).is_err());
        assert!(other.open(&private).is_err());
    }
}
