// src-tauri/src/auth/envelope_payload.rs
//
// The plaintext inside a group invitation or key-rotation envelope
// (items.id=661, decisions.id=862).
//
// WHY A STRUCT, NOT THE BARE KEY: both envelopes used to hold only the group's
// 32-byte symmetric key, and the group's display name and the sender's label
// sat next to the ciphertext in plaintext columns of the unencrypted shared.db.
// Those are user-authored text (a group called "Oncology support" is the
// domain information contextual separation protects), so they travel INSIDE
// the encrypted payload now and the plaintext row keeps only ids, status and
// timestamps. A recipient who is not logged in cannot read them; that is the
// intended consequence.
//
// FORMAT (binary, length-prefixed, so the key never sits in a heap String and
// items.id=660's canonical signed form can extend it). The version is per kind
// (decisions.id=918, items.id=659 D4): an invitation is version 2, a rotation
// stays version 1 until items.id=660 signs it.
//
//   byte 0       format version (INVITATION_FORMAT_VERSION = 2,
//                ROTATION_FORMAT_VERSION = 1)
//   byte 1       kind: 1 = invitation, 2 = rotation
//   bytes 2..34  the group's 32-byte symmetric key
//   invitation:  u16 BE length + UTF-8 group_display_name,
//                u16 BE length + UTF-8 sender_label,
//                the admin-signed roster snapshot (RosterSnapshot below):
//                  u64 BE generation,
//                  u16 BE length + UTF-8 admin_persona_id, u64 BE admin_epoch,
//                  u16 BE entry count, then per entry
//                    u16 BE length + UTF-8 persona_id, u64 BE key_epoch,
//                    u8 status (1 active, 2 removed), u8 is_admin (0 or 1),
//                    32-byte Ed25519 public key,
//                  64-byte Ed25519 signature
//   rotation:    u16 BE length + UTF-8 sender_label
//
// STRICT PARSE, fail closed: the version and kind must match, every length
// must fit, text must be valid UTF-8 within MAX_TEXT_BYTES, a status or flag
// byte outside its values is refused, and no byte may be left over. A version 1
// invitation (no roster) or a bare 32-byte key (the oldest format) can never
// parse as an invitation. There is no compatibility path, there are no shipped
// users (decisions.id=857). The snapshot's signature is NOT checked here: this
// module only reads bytes. The invitation's receiver checks it against the
// admin key the snapshot carries (persistence::group_member_store::pin_snapshot).
//
// EXTENSION POINT for items.id=660: the rotation envelope gains its signer,
// group id, generation counter and signature as a new FORMAT_VERSION of the
// rotation kind.

use thiserror::Error;
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

use crate::auth::group_signing::{Roster, RosterEntry, RosterStatus};
use crate::auth::kdf::MASTER_KEY_LEN;

pub const INVITATION_FORMAT_VERSION: u8 = 2;
pub const ROTATION_FORMAT_VERSION: u8 = 1;
const KIND_INVITATION: u8 = 1;
const KIND_ROTATION: u8 = 2;

/// Longest group name or sender label accepted, in UTF-8 bytes.
pub const MAX_TEXT_BYTES: usize = 1024;

/// Most entries a roster snapshot may carry.
pub const MAX_SNAPSHOT_ENTRIES: usize = 4096;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum EnvelopePayloadError {
    #[error("envelope payload is truncated")]
    Truncated,
    #[error("envelope payload has unsupported format version {0}")]
    UnsupportedVersion(u8),
    #[error("envelope payload is the wrong kind")]
    WrongKind,
    #[error("envelope payload has trailing bytes")]
    TrailingBytes,
    #[error("envelope payload text is not valid UTF-8")]
    InvalidUtf8,
    #[error("envelope payload text is longer than {MAX_TEXT_BYTES} bytes")]
    TextTooLong,
    #[error("envelope payload roster snapshot is malformed")]
    BadSnapshot,
}

/// What a group invitation carries. The key is wiped on drop, as
/// UnlockedGroupKey's is; the text is not secret key material, so it is skipped.
/// A type with a Drop cannot be partially moved out of, so callers clone the
/// name and label they keep.
#[derive(Clone, PartialEq, Eq, Zeroize, ZeroizeOnDrop)]
pub struct InvitationPayload {
    pub group_key: [u8; MASTER_KEY_LEN],
    #[zeroize(skip)]
    pub group_display_name: String,
    #[zeroize(skip)]
    pub sender_label: String,
    /// The admin-signed roster the invitee pins (trust on first use).
    #[zeroize(skip)]
    pub roster: RosterSnapshot,
}

/// A roster as it travels inside an invitation: the fields of
/// auth::group_signing::Roster except the group id (the invitation row carries
/// it, and the signature covers it), plus the admin's signature.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RosterSnapshot {
    pub generation: u64,
    pub admin_persona_id: String,
    pub admin_epoch: u64,
    pub entries: Vec<RosterEntry>,
    pub signature: [u8; 64],
}

impl RosterSnapshot {
    pub fn from_roster(roster: &Roster, signature: [u8; 64]) -> Self {
        RosterSnapshot {
            generation: roster.generation,
            admin_persona_id: roster.admin_persona_id.clone(),
            admin_epoch: roster.admin_epoch,
            entries: roster.entries.clone(),
            signature,
        }
    }

    /// The roster for `group_id`, the group the invitation names.
    pub fn to_roster(&self, group_id: &str) -> Roster {
        Roster {
            group_id: group_id.to_owned(),
            generation: self.generation,
            admin_persona_id: self.admin_persona_id.clone(),
            admin_epoch: self.admin_epoch,
            entries: self.entries.clone(),
        }
    }
}

/// What a key rotation carries. Wiped on drop like InvitationPayload.
#[derive(Clone, PartialEq, Eq, Zeroize, ZeroizeOnDrop)]
pub struct RotationPayload {
    pub group_key: [u8; MASTER_KEY_LEN],
    #[zeroize(skip)]
    pub sender_label: String,
}

// A derived Debug would print the key, so these print it as redacted.
impl std::fmt::Debug for InvitationPayload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InvitationPayload")
            .field("group_key", &"<redacted>")
            .field("group_display_name", &self.group_display_name)
            .field("sender_label", &self.sender_label)
            .finish()
    }
}

impl std::fmt::Debug for RotationPayload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RotationPayload")
            .field("group_key", &"<redacted>")
            .field("sender_label", &self.sender_label)
            .finish()
    }
}

fn push_text(out: &mut Vec<u8>, text: &str) -> Result<(), EnvelopePayloadError> {
    if text.len() > MAX_TEXT_BYTES {
        return Err(EnvelopePayloadError::TextTooLong);
    }
    out.extend_from_slice(&(text.len() as u16).to_be_bytes());
    out.extend_from_slice(text.as_bytes());
    Ok(())
}

fn push_snapshot(out: &mut Vec<u8>, snap: &RosterSnapshot) -> Result<(), EnvelopePayloadError> {
    if snap.entries.len() > MAX_SNAPSHOT_ENTRIES {
        return Err(EnvelopePayloadError::BadSnapshot);
    }
    out.extend_from_slice(&snap.generation.to_be_bytes());
    push_text(out, &snap.admin_persona_id)?;
    out.extend_from_slice(&snap.admin_epoch.to_be_bytes());
    out.extend_from_slice(&(snap.entries.len() as u16).to_be_bytes());
    for e in &snap.entries {
        push_text(out, &e.persona_id)?;
        out.extend_from_slice(&e.key_epoch.to_be_bytes());
        out.push(match e.status {
            RosterStatus::Active => 1,
            RosterStatus::Removed => 2,
        });
        out.push(u8::from(e.is_admin));
        out.extend_from_slice(&e.public_key);
    }
    out.extend_from_slice(&snap.signature);
    Ok(())
}

/// Encode an invitation. The result holds the group key, so it is zeroized on
/// drop.
pub fn encode_invitation(
    payload: &InvitationPayload,
) -> Result<Zeroizing<Vec<u8>>, EnvelopePayloadError> {
    let mut out = Zeroizing::new(Vec::with_capacity(
        2 + MASTER_KEY_LEN
            + 4
            + payload.group_display_name.len()
            + payload.sender_label.len()
            + 96
            + payload.roster.entries.len() * 80,
    ));
    out.push(INVITATION_FORMAT_VERSION);
    out.push(KIND_INVITATION);
    out.extend_from_slice(&payload.group_key);
    push_text(&mut out, &payload.group_display_name)?;
    push_text(&mut out, &payload.sender_label)?;
    push_snapshot(&mut out, &payload.roster)?;
    Ok(out)
}

pub fn encode_rotation(
    payload: &RotationPayload,
) -> Result<Zeroizing<Vec<u8>>, EnvelopePayloadError> {
    let mut out = Zeroizing::new(Vec::with_capacity(
        2 + MASTER_KEY_LEN + 2 + payload.sender_label.len(),
    ));
    out.push(ROTATION_FORMAT_VERSION);
    out.push(KIND_ROTATION);
    out.extend_from_slice(&payload.group_key);
    push_text(&mut out, &payload.sender_label)?;
    Ok(out)
}

struct Reader<'a> {
    bytes: &'a [u8],
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], EnvelopePayloadError> {
        if self.bytes.len() < n {
            return Err(EnvelopePayloadError::Truncated);
        }
        let (head, tail) = self.bytes.split_at(n);
        self.bytes = tail;
        Ok(head)
    }

    fn text(&mut self) -> Result<String, EnvelopePayloadError> {
        let len_bytes = self.take(2)?;
        let len = u16::from_be_bytes([len_bytes[0], len_bytes[1]]) as usize;
        if len > MAX_TEXT_BYTES {
            return Err(EnvelopePayloadError::TextTooLong);
        }
        let raw = self.take(len)?;
        std::str::from_utf8(raw)
            .map(str::to_owned)
            .map_err(|_| EnvelopePayloadError::InvalidUtf8)
    }

    fn u64(&mut self) -> Result<u64, EnvelopePayloadError> {
        let b = self.take(8)?;
        Ok(u64::from_be_bytes(b.try_into().expect("8 bytes")))
    }

    fn u8(&mut self) -> Result<u8, EnvelopePayloadError> {
        Ok(self.take(1)?[0])
    }

    fn snapshot(&mut self) -> Result<RosterSnapshot, EnvelopePayloadError> {
        let generation = self.u64()?;
        let admin_persona_id = self.text()?;
        let admin_epoch = self.u64()?;
        let count_bytes = self.take(2)?;
        let count = u16::from_be_bytes([count_bytes[0], count_bytes[1]]) as usize;
        if count > MAX_SNAPSHOT_ENTRIES {
            return Err(EnvelopePayloadError::BadSnapshot);
        }
        let mut entries = Vec::with_capacity(count.min(64));
        for _ in 0..count {
            let persona_id = self.text()?;
            let key_epoch = self.u64()?;
            let status = match self.u8()? {
                1 => RosterStatus::Active,
                2 => RosterStatus::Removed,
                _ => return Err(EnvelopePayloadError::BadSnapshot),
            };
            let is_admin = match self.u8()? {
                0 => false,
                1 => true,
                _ => return Err(EnvelopePayloadError::BadSnapshot),
            };
            let mut public_key = [0u8; 32];
            public_key.copy_from_slice(self.take(32)?);
            entries.push(RosterEntry {
                persona_id,
                key_epoch,
                status,
                is_admin,
                public_key,
            });
        }
        let mut signature = [0u8; 64];
        signature.copy_from_slice(self.take(64)?);
        Ok(RosterSnapshot {
            generation,
            admin_persona_id,
            admin_epoch,
            entries,
            signature,
        })
    }

    fn finish(self) -> Result<(), EnvelopePayloadError> {
        if self.bytes.is_empty() {
            Ok(())
        } else {
            Err(EnvelopePayloadError::TrailingBytes)
        }
    }
}

fn header_and_key<'a>(
    bytes: &'a [u8],
    expected_version: u8,
    expected_kind: u8,
) -> Result<([u8; MASTER_KEY_LEN], Reader<'a>), EnvelopePayloadError> {
    let mut r = Reader { bytes };
    let head = r.take(2)?;
    if head[0] != expected_version {
        return Err(EnvelopePayloadError::UnsupportedVersion(head[0]));
    }
    if head[1] != expected_kind {
        return Err(EnvelopePayloadError::WrongKind);
    }
    let mut key = [0u8; MASTER_KEY_LEN];
    key.copy_from_slice(r.take(MASTER_KEY_LEN)?);
    Ok((key, r))
}

pub fn decode_invitation(bytes: &[u8]) -> Result<InvitationPayload, EnvelopePayloadError> {
    let (group_key, mut r) = header_and_key(bytes, INVITATION_FORMAT_VERSION, KIND_INVITATION)?;
    let group_display_name = r.text()?;
    let sender_label = r.text()?;
    let roster = r.snapshot()?;
    r.finish()?;
    Ok(InvitationPayload {
        group_key,
        group_display_name,
        sender_label,
        roster,
    })
}

pub fn decode_rotation(bytes: &[u8]) -> Result<RotationPayload, EnvelopePayloadError> {
    let (group_key, mut r) = header_and_key(bytes, ROTATION_FORMAT_VERSION, KIND_ROTATION)?;
    let sender_label = r.text()?;
    r.finish()?;
    Ok(RotationPayload {
        group_key,
        sender_label,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot() -> RosterSnapshot {
        let entry =
            |persona: &str, epoch: u64, admin: bool, status: RosterStatus, fill: u8| RosterEntry {
                persona_id: persona.to_owned(),
                key_epoch: epoch,
                status,
                is_admin: admin,
                public_key: [fill; 32],
            };
        RosterSnapshot {
            generation: 5,
            admin_persona_id: "alice".to_owned(),
            admin_epoch: 2,
            entries: vec![
                entry("alice", 2, true, RosterStatus::Active, 1),
                entry("bob \u{1F430}", 1, false, RosterStatus::Active, 2),
                entry("carol", 3, false, RosterStatus::Removed, 3),
            ],
            signature: [0xabu8; 64],
        }
    }

    fn invitation() -> InvitationPayload {
        InvitationPayload {
            group_key: [7u8; MASTER_KEY_LEN],
            group_display_name: "Family Documents \u{1F4C1}".to_owned(),
            sender_label: "Alice".to_owned(),
            roster: snapshot(),
        }
    }

    #[test]
    fn invitation_round_trips_including_non_ascii_text() {
        let bytes = encode_invitation(&invitation()).unwrap();
        assert_eq!(decode_invitation(&bytes).unwrap(), invitation());
    }

    #[test]
    fn rotation_round_trips_and_empty_text_is_allowed() {
        let p = RotationPayload {
            group_key: [9u8; MASTER_KEY_LEN],
            sender_label: String::new(),
        };
        let bytes = encode_rotation(&p).unwrap();
        assert_eq!(decode_rotation(&bytes).unwrap(), p);
    }

    #[test]
    fn a_bare_32_byte_key_never_parses_as_either_kind() {
        for key in [[0u8; 32], [1u8; 32], [2u8; 32], [0xffu8; 32]] {
            assert!(decode_invitation(&key).is_err());
            assert!(decode_rotation(&key).is_err());
        }
    }

    #[test]
    fn kinds_are_not_interchangeable() {
        let inv = encode_invitation(&invitation()).unwrap();
        // Different versions per kind, so each refuses the other at the version.
        assert_eq!(
            decode_rotation(&inv),
            Err(EnvelopePayloadError::UnsupportedVersion(2))
        );
        // Same version, other kind: the kind byte refuses it.
        let mut relabelled = inv.to_vec();
        relabelled[0] = ROTATION_FORMAT_VERSION;
        assert_eq!(
            decode_rotation(&relabelled),
            Err(EnvelopePayloadError::WrongKind)
        );
        let rot = encode_rotation(&RotationPayload {
            group_key: [1u8; MASTER_KEY_LEN],
            sender_label: "x".to_owned(),
        })
        .unwrap();
        assert_eq!(
            decode_invitation(&rot),
            Err(EnvelopePayloadError::UnsupportedVersion(1))
        );
    }

    #[test]
    fn every_truncation_is_rejected() {
        let bytes = encode_invitation(&invitation()).unwrap();
        for cut in 0..bytes.len() {
            assert!(
                decode_invitation(&bytes[..cut]).is_err(),
                "a payload cut to {cut} bytes must not parse"
            );
        }
    }

    #[test]
    fn trailing_bytes_are_rejected() {
        let mut bytes = encode_invitation(&invitation()).unwrap().to_vec();
        bytes.push(0);
        assert_eq!(
            decode_invitation(&bytes),
            Err(EnvelopePayloadError::TrailingBytes)
        );
    }

    #[test]
    fn an_unsupported_version_is_rejected() {
        let mut bytes = encode_invitation(&invitation()).unwrap().to_vec();
        bytes[0] = 3;
        assert_eq!(
            decode_invitation(&bytes),
            Err(EnvelopePayloadError::UnsupportedVersion(3))
        );
        // A rotation is still version 1: version 2 is refused for it.
        let mut rot = encode_rotation(&RotationPayload {
            group_key: [1u8; MASTER_KEY_LEN],
            sender_label: "x".to_owned(),
        })
        .unwrap()
        .to_vec();
        rot[0] = 2;
        assert_eq!(
            decode_rotation(&rot),
            Err(EnvelopePayloadError::UnsupportedVersion(2))
        );
    }

    #[test]
    fn a_version_1_invitation_without_a_roster_is_refused() {
        // The old invitation: version 1, kind 1, key, name, label, nothing more.
        let mut old = vec![1u8, KIND_INVITATION];
        old.extend_from_slice(&[7u8; MASTER_KEY_LEN]);
        for text in ["Family", "Alice"] {
            old.extend_from_slice(&(text.len() as u16).to_be_bytes());
            old.extend_from_slice(text.as_bytes());
        }
        assert_eq!(
            decode_invitation(&old),
            Err(EnvelopePayloadError::UnsupportedVersion(1))
        );
        // The same bytes labelled version 2 are cut short, not accepted.
        old[0] = 2;
        assert_eq!(
            decode_invitation(&old),
            Err(EnvelopePayloadError::Truncated)
        );
    }

    #[test]
    fn the_roster_snapshot_round_trips_and_converts_to_a_roster() {
        let bytes = encode_invitation(&invitation()).unwrap();
        let back = decode_invitation(&bytes).unwrap();
        assert_eq!(back.roster, snapshot());
        let roster = back.roster.to_roster("g1");
        assert_eq!(roster.group_id, "g1");
        assert_eq!(roster.generation, 5);
        assert_eq!(roster.entries.len(), 3);
        assert_eq!(RosterSnapshot::from_roster(&roster, [0xab; 64]), snapshot());
    }

    #[test]
    fn a_malformed_snapshot_is_refused() {
        // The first entry's status byte: find it by re-encoding with one entry.
        let mut inv = invitation();
        inv.roster.entries.truncate(1);
        let one = encode_invitation(&inv).unwrap().to_vec();
        // From the end: the 64-byte signature, the 32-byte key, the flag, the status.
        let status_at = one.len() - 64 - 32 - 2;
        let flag_at = status_at + 1;
        assert_eq!(one[status_at], 1);
        assert_eq!(one[flag_at], 1);
        for (at, bad) in [(status_at, 0u8), (status_at, 3), (flag_at, 2)] {
            let mut b = one.clone();
            b[at] = bad;
            assert_eq!(
                decode_invitation(&b),
                Err(EnvelopePayloadError::BadSnapshot),
                "byte {at} = {bad}"
            );
        }
        // An entry count above the limit.
        let mut huge = invitation();
        huge.roster.entries = Vec::new();
        let mut b = encode_invitation(&huge).unwrap().to_vec();
        let count_at = b.len() - 64 - 2;
        b[count_at..count_at + 2]
            .copy_from_slice(&((MAX_SNAPSHOT_ENTRIES + 1) as u16).to_be_bytes());
        assert_eq!(
            decode_invitation(&b),
            Err(EnvelopePayloadError::BadSnapshot)
        );
        // Too many entries at encode.
        let mut many = invitation();
        many.roster.entries = (0..=MAX_SNAPSHOT_ENTRIES)
            .map(|i| RosterEntry {
                persona_id: format!("p{i}"),
                key_epoch: 1,
                status: RosterStatus::Active,
                is_admin: false,
                public_key: [0u8; 32],
            })
            .collect();
        assert_eq!(
            encode_invitation(&many).map(|_| ()),
            Err(EnvelopePayloadError::BadSnapshot)
        );
    }

    #[test]
    fn invalid_utf8_is_rejected() {
        let mut bytes = encode_rotation(&RotationPayload {
            group_key: [1u8; MASTER_KEY_LEN],
            sender_label: "ab".to_owned(),
        })
        .unwrap()
        .to_vec();
        let n = bytes.len();
        bytes[n - 1] = 0xff;
        assert_eq!(
            decode_rotation(&bytes),
            Err(EnvelopePayloadError::InvalidUtf8)
        );
    }

    #[test]
    fn over_long_text_is_refused_at_encode_and_at_decode() {
        let long = "x".repeat(MAX_TEXT_BYTES + 1);
        let mut p = invitation();
        p.group_display_name = long.clone();
        assert_eq!(
            encode_invitation(&p).map(|_| ()),
            Err(EnvelopePayloadError::TextTooLong)
        );

        // A hand-built payload that claims a too-long length.
        let mut raw = vec![ROTATION_FORMAT_VERSION, KIND_ROTATION];
        raw.extend_from_slice(&[3u8; MASTER_KEY_LEN]);
        raw.extend_from_slice(&((MAX_TEXT_BYTES + 1) as u16).to_be_bytes());
        raw.extend_from_slice(long.as_bytes());
        assert_eq!(
            decode_rotation(&raw),
            Err(EnvelopePayloadError::TextTooLong)
        );
    }

    #[test]
    fn the_debug_output_never_shows_the_key() {
        let shown = format!("{:?}", invitation());
        assert!(shown.contains("redacted"));
        assert!(!shown.contains("[7, 7"));
    }

    #[test]
    fn zeroizing_a_payload_wipes_the_key_and_keeps_the_text() {
        let mut p = invitation();
        p.zeroize();
        assert_eq!(p.group_key, [0u8; MASTER_KEY_LEN]);
        assert_eq!(p.sender_label, "Alice", "text is skipped, not secret");

        let mut r = RotationPayload {
            group_key: [9u8; MASTER_KEY_LEN],
            sender_label: "x".to_owned(),
        };
        r.zeroize();
        assert_eq!(r.group_key, [0u8; MASTER_KEY_LEN]);
    }
}
