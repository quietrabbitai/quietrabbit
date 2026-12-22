// src-tauri/src/auth/group_signing.rs
//
// Group signing keys, the signed roster and the member fingerprint
// (items.id=659 step 1; decisions.id=861, 918, 919, 921). Pure: no database,
// no file, no clock. The members table that stores what this module signs and
// checks is persistence::group_member_store; the invitation that carries a
// signed roster is auth::group_invitations.
//
// WHAT A SIGNATURE HERE CLAIMS. That the holder of one signing key made these
// exact bytes. It does not claim freshness (an older signed roster is still
// validly signed; the generation counter is how a member refuses it), that the
// content is good, or confidentiality from other members: every holder of the
// group key can read everything. The X25519 envelopes stay confidentiality
// only (auth::sharing_keypair header).
//
// KEYS. One Ed25519 key per Persona per group per key epoch. The 32-byte seed
// is HKDF-SHA256 of the DEK (auth::subkeys::derive_signing_seed), so the key is
// derived again each time it is needed and never stored, like the sharing key.
// `SigningKey` wipes itself on drop; the seed is a `Zeroizing` that is wiped
// as soon as the key is built. The dalek 3.0.0 `zeroize` feature does not yet
// wipe the SHA-512 state it hashes the seed with: say so to a reviewer.
//
// THE ROSTER. A canonical byte string (below) signed by the group admin's key.
// Trust is on first use (decisions.id=919): an invitee takes the admin's key
// from the roster it is given, and every later roster must verify against that
// PINNED key. This module only checks a roster against a key it is handed; the
// pin lives in the members table.
//
// CANONICAL ENCODING. Domain tag, then length-prefixed fields: a string is a
// u32 big-endian length and its bytes, a number is fixed width big-endian. The
// entries are sorted by (member_id, key_epoch) before encoding, so the same
// roster always gives the same bytes whatever order it was built in, and a
// duplicate (member_id, key_epoch) is refused rather than encoded twice.
// Every field of every entry is covered, so changing any one changes the bytes.

use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use sha2::{Digest, Sha256};
use thiserror::Error;
use zeroize::Zeroizing;

use crate::auth::kdf;
use crate::auth::subkeys::{self, SubkeyError};

/// The first bytes of every signed roster. Another signed thing (a successor
/// statement, a document) uses another tag, so a signature never carries over.
const ROSTER_DOMAIN: &[u8] = b"QuietRabbit-v1|group-roster|";

/// The first bytes of every signed join statement (items.id=659 step 5).
const JOIN_DOMAIN: &[u8] = b"QuietRabbit-v1|group-join|";

/// The first bytes of every signed key successor statement (items.id=659 step 6).
const SUCCESSOR_DOMAIN: &[u8] = b"QuietRabbit-v1|group-successor|";

/// The fingerprint domain of a group member's signing key.
pub const MEMBER_FINGERPRINT_DOMAIN: &str = "group-member-fingerprint";

/// Roster entries and fields are bounded so a hostile roster cannot ask this
/// module to allocate without limit before its signature is checked.
const MAX_ROSTER_ENTRIES: usize = 4096;
const MAX_FIELD_BYTES: usize = 1024;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum SigningError {
    #[error("signing key derivation failed: {0}")]
    Derivation(#[from] SubkeyError),
    #[error("the roster has two entries for one Persona and key epoch: {0}")]
    DuplicateEntry(String),
    #[error("the roster is too large or has a field that is empty or too long")]
    BadRoster,
    #[error("the public key is not a valid Ed25519 key")]
    BadPublicKey,
    #[error("the signature does not verify")]
    BadSignature,
    #[error("the roster's admin is not one of its own active entries with that key")]
    AdminNotInRoster,
    #[error("no random bytes for a member id: {0}")]
    RandomSource(String),
}

/// A member id: the name a member has INSIDE one group (items.id=660 U1,
/// decisions.id=918 contextual separation, audit L-27). It is 128 random bits
/// as 32 lowercase hex digits, chosen once by the member's own install when it
/// joins (the creator's at creation), and never derived from the Persona id, so
/// nobody who sees the member in two groups can link the two ids.
pub const MEMBER_ID_LEN: usize = 32;

pub fn new_member_id() -> Result<String, SigningError> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|e| SigningError::RandomSource(e.to_string()))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// True for the shape `new_member_id` makes. Anything else (a Persona UUID, a
/// name) is not a member id and is refused where a roster is pinned.
pub fn is_member_id(s: &str) -> bool {
    s.len() == MEMBER_ID_LEN
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// A member's state in a roster. `Invited` is not here: an invited member has
/// no key yet, so it cannot appear in a signed roster.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RosterStatus {
    Active,
    Removed,
}

impl RosterStatus {
    fn code(self) -> u8 {
        match self {
            RosterStatus::Active => 1,
            RosterStatus::Removed => 2,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RosterEntry {
    pub member_id: String,
    pub key_epoch: u64,
    pub status: RosterStatus,
    pub is_admin: bool,
    pub public_key: [u8; 32],
}

/// The roster the admin signs. `admin_member_id` and `admin_epoch` name the
/// entry whose key made (or must verify) the signature.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Roster {
    pub group_id: String,
    pub generation: u64,
    pub admin_member_id: String,
    pub admin_epoch: u64,
    pub entries: Vec<RosterEntry>,
}

/// The signing key of one Persona in one group for one key epoch.
pub fn signing_key(
    dek: &[u8; kdf::MASTER_KEY_LEN],
    group_id: &str,
    persona_id: &str,
    user_id: &str,
    epoch: u64,
) -> Result<SigningKey, SigningError> {
    let seed: Zeroizing<[u8; kdf::MASTER_KEY_LEN]> =
        subkeys::derive_signing_seed(dek, group_id, persona_id, user_id, epoch)?;
    Ok(SigningKey::from_bytes(&seed))
}

/// The public half of `signing_key`, for the members table and a roster.
pub fn public_key(
    dek: &[u8; kdf::MASTER_KEY_LEN],
    group_id: &str,
    persona_id: &str,
    user_id: &str,
    epoch: u64,
) -> Result<[u8; 32], SigningError> {
    Ok(signing_key(dek, group_id, persona_id, user_id, epoch)?
        .verifying_key()
        .to_bytes())
}

fn push_str(out: &mut Vec<u8>, s: &str) -> Result<(), SigningError> {
    if s.is_empty() || s.len() > MAX_FIELD_BYTES {
        return Err(SigningError::BadRoster);
    }
    out.extend_from_slice(&(s.len() as u32).to_be_bytes());
    out.extend_from_slice(s.as_bytes());
    Ok(())
}

impl Roster {
    /// The bytes that are signed. Order-independent in `entries`.
    pub fn canonical_bytes(&self) -> Result<Vec<u8>, SigningError> {
        if self.entries.len() > MAX_ROSTER_ENTRIES {
            return Err(SigningError::BadRoster);
        }
        let mut entries: Vec<&RosterEntry> = self.entries.iter().collect();
        entries.sort_by(|a, b| {
            (a.member_id.as_str(), a.key_epoch).cmp(&(b.member_id.as_str(), b.key_epoch))
        });
        for pair in entries.windows(2) {
            if pair[0].member_id == pair[1].member_id && pair[0].key_epoch == pair[1].key_epoch {
                return Err(SigningError::DuplicateEntry(pair[0].member_id.clone()));
            }
        }
        let mut out = Vec::with_capacity(128 + entries.len() * 96);
        out.extend_from_slice(ROSTER_DOMAIN);
        push_str(&mut out, &self.group_id)?;
        out.extend_from_slice(&self.generation.to_be_bytes());
        push_str(&mut out, &self.admin_member_id)?;
        out.extend_from_slice(&self.admin_epoch.to_be_bytes());
        out.extend_from_slice(&(entries.len() as u32).to_be_bytes());
        for e in entries {
            push_str(&mut out, &e.member_id)?;
            out.extend_from_slice(&e.key_epoch.to_be_bytes());
            out.push(e.status.code());
            out.push(u8::from(e.is_admin));
            out.extend_from_slice(&e.public_key);
        }
        Ok(out)
    }

    /// True for the admin's final roster that closes the group (items.id=1073,
    /// decisions.id=1005 point 4): there is at least one entry and EVERY entry,
    /// the admin's own included, is removed.
    pub fn is_closing(&self) -> bool {
        !self.entries.is_empty()
            && self
                .entries
                .iter()
                .all(|e| e.status == RosterStatus::Removed)
    }

    /// The admin's own entry: the admin-flagged entry this roster names as its
    /// signer. It must be active, except in a closing roster (every entry
    /// removed), where the signer's own entry is removed too. An open roster
    /// with a removed signer entry has none.
    fn admin_entry(&self) -> Option<&RosterEntry> {
        let closing = self.is_closing();
        self.entries.iter().find(|e| {
            e.member_id == self.admin_member_id
                && e.key_epoch == self.admin_epoch
                && e.is_admin
                && (e.status == RosterStatus::Active || closing)
        })
    }
}

/// Sign `roster` with the admin's key. Refuses a roster whose named admin entry
/// does not carry this key, so a roster that could never verify is not made.
pub fn sign_roster(roster: &Roster, admin_key: &SigningKey) -> Result<[u8; 64], SigningError> {
    let entry = roster.admin_entry().ok_or(SigningError::AdminNotInRoster)?;
    if entry.public_key != admin_key.verifying_key().to_bytes() {
        return Err(SigningError::AdminNotInRoster);
    }
    let bytes = roster.canonical_bytes()?;
    Ok(admin_key.sign(&bytes).to_bytes())
}

/// TEST ONLY: a signature over any roster by any key, to build a roster that
/// the real signer would refuse to make.
#[cfg(test)]
pub fn sign_roster_unchecked_for_test(roster: &Roster, key: &SigningKey) -> [u8; 64] {
    key.sign(&roster.canonical_bytes().expect("canonical bytes"))
        .to_bytes()
}

/// Check `roster`'s signature against `pinned_admin_public_key`, the key the
/// reader already holds for the admin. Also requires the roster's own admin
/// entry to carry that same key, so a roster cannot name one admin and be
/// signed by another. Strict verification (no small-order or malleable forms).
pub fn verify_roster(
    roster: &Roster,
    signature: &[u8; 64],
    pinned_admin_public_key: &[u8; 32],
) -> Result<(), SigningError> {
    let entry = roster.admin_entry().ok_or(SigningError::AdminNotInRoster)?;
    if entry.public_key != *pinned_admin_public_key {
        return Err(SigningError::AdminNotInRoster);
    }
    let key = VerifyingKey::from_bytes(pinned_admin_public_key)
        .map_err(|_| SigningError::BadPublicKey)?;
    let bytes = roster.canonical_bytes()?;
    key.verify_strict(&bytes, &Signature::from_bytes(signature))
        .map_err(|_| SigningError::BadSignature)
}

/// What a new member tells the group about itself once it has accepted an
/// invitation (items.id=659 step 5): the member id it chose, its key and epoch,
/// and the invitation it answers. It is signed by that very key, so it proves
/// the sender holds the key it names. It does NOT make anyone a member: only
/// the admin's next signed roster does. The invitation id lets the admin match
/// the statement to the invited row it made, so no Persona id travels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JoinStatement {
    pub group_id: String,
    pub invitation_id: String,
    pub member_id: String,
    pub key_epoch: u64,
    pub public_key: [u8; 32],
}

impl JoinStatement {
    pub fn canonical_bytes(&self) -> Result<Vec<u8>, SigningError> {
        let mut out = JOIN_DOMAIN.to_vec();
        push_str(&mut out, &self.group_id)?;
        push_str(&mut out, &self.invitation_id)?;
        push_str(&mut out, &self.member_id)?;
        out.extend_from_slice(&self.key_epoch.to_be_bytes());
        out.extend_from_slice(&self.public_key);
        Ok(out)
    }
}

pub fn sign_join(stmt: &JoinStatement, key: &SigningKey) -> Result<[u8; 64], SigningError> {
    if stmt.public_key != key.verifying_key().to_bytes() {
        return Err(SigningError::BadPublicKey);
    }
    Ok(key.sign(&stmt.canonical_bytes()?).to_bytes())
}

/// Checked against the key the statement itself carries (it can only show the
/// sender holds that key). Strict verification.
pub fn verify_join(stmt: &JoinStatement, signature: &[u8; 64]) -> Result<(), SigningError> {
    let key = VerifyingKey::from_bytes(&stmt.public_key).map_err(|_| SigningError::BadPublicKey)?;
    key.verify_strict(&stmt.canonical_bytes()?, &Signature::from_bytes(signature))
        .map_err(|_| SigningError::BadSignature)
}

/// A member's statement that its signing key for `old_epoch` is succeeded by
/// `new_public_key` at `new_epoch` (a password change or recovery rotates the
/// data key, so the key derived from it changes, items.id=659 step 6). It is
/// signed by the OLD key, and a reader checks it against the key it already
/// pins for (member, old_epoch), never a key the statement carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SuccessorStatement {
    pub group_id: String,
    pub member_id: String,
    pub old_epoch: u64,
    pub new_epoch: u64,
    pub new_public_key: [u8; 32],
}

impl SuccessorStatement {
    pub fn canonical_bytes(&self) -> Result<Vec<u8>, SigningError> {
        if self.new_epoch <= self.old_epoch {
            return Err(SigningError::BadRoster);
        }
        let mut out = SUCCESSOR_DOMAIN.to_vec();
        push_str(&mut out, &self.group_id)?;
        push_str(&mut out, &self.member_id)?;
        out.extend_from_slice(&self.old_epoch.to_be_bytes());
        out.extend_from_slice(&self.new_epoch.to_be_bytes());
        out.extend_from_slice(&self.new_public_key);
        Ok(out)
    }
}

pub fn sign_successor(
    stmt: &SuccessorStatement,
    old_key: &SigningKey,
) -> Result<[u8; 64], SigningError> {
    Ok(old_key.sign(&stmt.canonical_bytes()?).to_bytes())
}

/// Checked against `pinned_old_public_key`, the key the reader already holds.
pub fn verify_successor(
    stmt: &SuccessorStatement,
    signature: &[u8; 64],
    pinned_old_public_key: &[u8; 32],
) -> Result<(), SigningError> {
    let key =
        VerifyingKey::from_bytes(pinned_old_public_key).map_err(|_| SigningError::BadPublicKey)?;
    VerifyingKey::from_bytes(&stmt.new_public_key).map_err(|_| SigningError::BadPublicKey)?;
    key.verify_strict(&stmt.canonical_bytes()?, &Signature::from_bytes(signature))
        .map_err(|_| SigningError::BadSignature)
}

/// A key's fingerprint: the first 128 bits of SHA-256 over
/// `QuietRabbit-v1|<domain>|` and the key, as eight groups of four hex digits
/// (decisions.id=919). The domain keeps a fingerprint of one kind of key from
/// being mistaken for another's. One function for every kind (items.id=1038
/// uses it for a share key).
pub fn fingerprint(domain: &str, key: &[u8; 32]) -> String {
    let mut h = Sha256::new();
    h.update(b"QuietRabbit-v1|");
    h.update(domain.as_bytes());
    h.update(b"|");
    h.update(key);
    let digest = h.finalize();
    let hex = subkeys::encode_hex(&digest[..16]);
    hex.as_bytes()
        .chunks(4)
        .map(|c| std::str::from_utf8(c).expect("hex is ASCII"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// The fingerprint of a group member's signing key, as shown to the user.
pub fn member_fingerprint(key: &[u8; 32]) -> String {
    fingerprint(MEMBER_FINGERPRINT_DOMAIN, key)
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEK: [u8; 32] = [0x42u8; 32];

    fn key(group: &str, persona: &str, epoch: u64) -> SigningKey {
        signing_key(&DEK, group, persona, "user-1", epoch).unwrap()
    }

    fn entry(persona: &str, epoch: u64, admin: bool, group: &str) -> RosterEntry {
        RosterEntry {
            member_id: persona.to_owned(),
            key_epoch: epoch,
            status: RosterStatus::Active,
            is_admin: admin,
            public_key: key(group, persona, epoch).verifying_key().to_bytes(),
        }
    }

    fn roster() -> Roster {
        Roster {
            group_id: "g1".into(),
            generation: 3,
            admin_member_id: "alice".into(),
            admin_epoch: 1,
            entries: vec![
                entry("alice", 1, true, "g1"),
                entry("bob", 1, false, "g1"),
                entry("carol", 2, false, "g1"),
            ],
        }
    }

    fn all_removed(mut r: Roster) -> Roster {
        for e in &mut r.entries {
            e.status = RosterStatus::Removed;
        }
        r
    }

    /// items.id=1073 T1.
    #[test]
    fn a_closing_roster_verifies_and_an_open_roster_with_a_removed_admin_does_not() {
        let admin = key("g1", "alice", 1);
        let pk = admin.verifying_key().to_bytes();

        // Every entry removed, the admin's included: it signs and verifies.
        let closing = all_removed(roster());
        assert!(closing.is_closing());
        let sig = sign_roster(&closing, &admin).unwrap();
        verify_roster(&closing, &sig, &pk).unwrap();

        // Only the admin's entry removed, the others active: not a close.
        let mut open = roster();
        open.entries[0].status = RosterStatus::Removed;
        assert!(!open.is_closing());
        assert_eq!(
            sign_roster(&open, &admin),
            Err(SigningError::AdminNotInRoster)
        );
        let forged = sign_roster_unchecked_for_test(&open, &admin);
        assert_eq!(
            verify_roster(&open, &forged, &pk),
            Err(SigningError::AdminNotInRoster)
        );

        // No entries is not a close either.
        let mut empty = roster();
        empty.entries.clear();
        assert!(!empty.is_closing());

        // A closing roster still binds to the pinned key.
        let other = key("g1", "bob", 1).verifying_key().to_bytes();
        assert!(verify_roster(&closing, &sig, &other).is_err());
    }

    #[test]
    fn a_signing_key_is_derived_per_group_persona_and_epoch() {
        let base = key("g1", "alice", 1).verifying_key().to_bytes();
        assert_eq!(base, key("g1", "alice", 1).verifying_key().to_bytes());
        assert_ne!(
            base,
            key("g1", "alice", 2).verifying_key().to_bytes(),
            "epoch"
        );
        assert_ne!(
            base,
            key("g2", "alice", 1).verifying_key().to_bytes(),
            "group"
        );
        assert_ne!(
            base,
            key("g1", "bob", 1).verifying_key().to_bytes(),
            "persona"
        );
        assert_eq!(
            base,
            public_key(&DEK, "g1", "alice", "user-1", 1).unwrap(),
            "public_key is the verifying key"
        );
    }

    #[test]
    fn the_signing_key_is_not_derived_from_a_bad_component() {
        assert!(signing_key(&DEK, "g|1", "alice", "user-1", 1).is_err());
        assert!(signing_key(&DEK, "g1", "", "user-1", 1).is_err());
    }

    #[test]
    fn a_signed_roster_verifies_against_the_pinned_admin_key() {
        let r = roster();
        let sig = sign_roster(&r, &key("g1", "alice", 1)).unwrap();
        let admin_pub = key("g1", "alice", 1).verifying_key().to_bytes();
        verify_roster(&r, &sig, &admin_pub).unwrap();
    }

    #[test]
    fn the_canonical_bytes_do_not_depend_on_entry_order() {
        let mut shuffled = roster();
        shuffled.entries.reverse();
        assert_eq!(
            roster().canonical_bytes().unwrap(),
            shuffled.canonical_bytes().unwrap()
        );
        let sig = sign_roster(&roster(), &key("g1", "alice", 1)).unwrap();
        let admin_pub = key("g1", "alice", 1).verifying_key().to_bytes();
        verify_roster(&shuffled, &sig, &admin_pub).unwrap();
    }

    #[test]
    fn a_change_to_any_field_fails_verification() {
        let r = roster();
        let sig = sign_roster(&r, &key("g1", "alice", 1)).unwrap();
        let admin_pub = key("g1", "alice", 1).verifying_key().to_bytes();
        let tampered: Vec<(&str, Roster)> = vec![
            (
                "group",
                Roster {
                    group_id: "g2".into(),
                    ..r.clone()
                },
            ),
            (
                "generation",
                Roster {
                    generation: 4,
                    ..r.clone()
                },
            ),
            (
                "admin persona",
                Roster {
                    admin_member_id: "bob".into(),
                    ..r.clone()
                },
            ),
            (
                "admin epoch",
                Roster {
                    admin_epoch: 2,
                    ..r.clone()
                },
            ),
            ("entry persona", {
                let mut t = r.clone();
                t.entries[1].member_id = "bobby".into();
                t
            }),
            ("entry epoch", {
                let mut t = r.clone();
                t.entries[1].key_epoch = 9;
                t
            }),
            ("entry status", {
                let mut t = r.clone();
                t.entries[1].status = RosterStatus::Removed;
                t
            }),
            ("entry admin flag", {
                let mut t = r.clone();
                t.entries[2].is_admin = true;
                t
            }),
            ("entry key", {
                let mut t = r.clone();
                t.entries[2].public_key[0] ^= 1;
                t
            }),
            ("entry added", {
                let mut t = r.clone();
                t.entries.push(entry("dave", 1, false, "g1"));
                t
            }),
            ("entry dropped", {
                let mut t = r.clone();
                t.entries.pop();
                t
            }),
        ];
        for (what, t) in tampered {
            assert!(
                verify_roster(&t, &sig, &admin_pub).is_err(),
                "a changed {what} must not verify"
            );
        }
    }

    #[test]
    fn a_roster_signed_by_a_non_admin_key_is_refused() {
        let r = roster();
        // Bob signs: sign_roster itself refuses (his key is not the admin entry's).
        assert_eq!(
            sign_roster(&r, &key("g1", "bob", 1)),
            Err(SigningError::AdminNotInRoster)
        );
        // A signature made by Bob's key by hand does not verify against the admin's.
        let bytes = r.canonical_bytes().unwrap();
        let forged = key("g1", "bob", 1).sign(&bytes).to_bytes();
        let admin_pub = key("g1", "alice", 1).verifying_key().to_bytes();
        assert_eq!(
            verify_roster(&r, &forged, &admin_pub),
            Err(SigningError::BadSignature)
        );
    }

    #[test]
    fn a_roster_that_names_one_admin_and_is_checked_against_another_is_refused() {
        let r = roster();
        let sig = sign_roster(&r, &key("g1", "alice", 1)).unwrap();
        let bob_pub = key("g1", "bob", 1).verifying_key().to_bytes();
        assert_eq!(
            verify_roster(&r, &sig, &bob_pub),
            Err(SigningError::AdminNotInRoster)
        );
        // An admin entry that is removed or not flagged admin is no admin.
        let mut removed = r.clone();
        removed.entries[0].status = RosterStatus::Removed;
        assert_eq!(
            sign_roster(&removed, &key("g1", "alice", 1)),
            Err(SigningError::AdminNotInRoster)
        );
        let mut unflagged = r;
        unflagged.entries[0].is_admin = false;
        assert_eq!(
            sign_roster(&unflagged, &key("g1", "alice", 1)),
            Err(SigningError::AdminNotInRoster)
        );
    }

    #[test]
    fn a_roster_for_another_group_does_not_verify_here() {
        let mut other = roster();
        other.group_id = "g2".into();
        let sig = sign_roster(&roster(), &key("g1", "alice", 1)).unwrap();
        let admin_pub = key("g1", "alice", 1).verifying_key().to_bytes();
        assert_eq!(
            verify_roster(&other, &sig, &admin_pub),
            Err(SigningError::BadSignature)
        );
    }

    #[test]
    fn a_duplicate_entry_and_an_oversize_roster_are_refused() {
        let mut dup = roster();
        dup.entries.push(entry("bob", 1, false, "g1"));
        assert_eq!(
            dup.canonical_bytes(),
            Err(SigningError::DuplicateEntry("bob".into()))
        );
        let mut big = roster();
        for i in 0..=MAX_ROSTER_ENTRIES {
            big.entries.push(entry(&format!("p{i}"), 1, false, "g1"));
        }
        assert_eq!(big.canonical_bytes(), Err(SigningError::BadRoster));
        let mut empty_group = roster();
        empty_group.group_id = String::new();
        assert_eq!(empty_group.canonical_bytes(), Err(SigningError::BadRoster));
    }

    #[test]
    fn the_same_persona_in_two_epochs_is_two_entries() {
        let mut r = roster();
        r.entries.push(entry("bob", 2, false, "g1"));
        r.canonical_bytes().unwrap();
        let a = roster().canonical_bytes().unwrap();
        assert_ne!(a, r.canonical_bytes().unwrap());
    }

    #[test]
    fn a_signature_of_the_wrong_length_content_or_a_bad_key_is_refused() {
        let r = roster();
        let sig = sign_roster(&r, &key("g1", "alice", 1)).unwrap();
        let admin_pub = key("g1", "alice", 1).verifying_key().to_bytes();
        let mut flipped = sig;
        flipped[10] ^= 0xff;
        assert_eq!(
            verify_roster(&r, &flipped, &admin_pub),
            Err(SigningError::BadSignature)
        );
        // Entry carries a key that is not on the curve: the roster names it as
        // the admin and it cannot be used to verify.
        let mut bad = r;
        let bad_key = [0xffu8; 32];
        bad.entries[0].public_key = bad_key;
        assert!(verify_roster(&bad, &sig, &bad_key).is_err());
    }

    #[test]
    fn the_roster_domain_is_not_the_signature_of_anything_else() {
        let r = roster();
        let bytes = r.canonical_bytes().unwrap();
        assert!(bytes.starts_with(b"QuietRabbit-v1|group-roster|"));
        // A signature over the same bytes without the domain tag does not verify.
        let admin = key("g1", "alice", 1);
        let untagged = admin.sign(&bytes[ROSTER_DOMAIN.len()..]).to_bytes();
        assert_eq!(
            verify_roster(&r, &untagged, &admin.verifying_key().to_bytes()),
            Err(SigningError::BadSignature)
        );
    }

    #[test]
    fn a_fingerprint_is_eight_groups_of_four_hex_digits_and_depends_on_the_domain() {
        let k = key("g1", "alice", 1).verifying_key().to_bytes();
        let f = member_fingerprint(&k);
        let groups: Vec<&str> = f.split(' ').collect();
        assert_eq!(groups.len(), 8);
        assert!(groups.iter().all(|g| g.len() == 4
            && g.chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_uppercase())));
        assert_eq!(f, member_fingerprint(&k), "deterministic");
        assert_ne!(f, fingerprint("persona-share-key", &k), "domain");
        let other = key("g1", "bob", 1).verifying_key().to_bytes();
        assert_ne!(f, member_fingerprint(&other), "key");
    }

    #[test]
    fn the_fingerprint_matches_a_hand_computation() {
        let k = [7u8; 32];
        let mut h = Sha256::new();
        h.update(b"QuietRabbit-v1|group-member-fingerprint|");
        h.update(k);
        let d = h.finalize();
        let hex: String = d[..16].iter().map(|b| format!("{b:02x}")).collect();
        let want = hex
            .as_bytes()
            .chunks(4)
            .map(|c| std::str::from_utf8(c).unwrap())
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(member_fingerprint(&k), want);
    }

    #[test]
    fn a_member_id_is_random_hex_and_never_a_persona_id() {
        let a = new_member_id().unwrap();
        let b = new_member_id().unwrap();
        assert_ne!(a, b, "128 random bits");
        assert!(is_member_id(&a) && is_member_id(&b));
        assert_eq!(a.len(), MEMBER_ID_LEN);
        for not in [
            "",
            "alice",
            "0b2c8d3e-4f5a-4b6c-8d7e-9f0a1b2c3d4e",
            "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "gggggggggggggggggggggggggggggggg",
        ] {
            assert!(!is_member_id(not), "{not:?}");
        }
    }

    #[test]
    fn a_join_statement_verifies_only_as_signed() {
        let key = signing_key(&[7u8; 32], "g", "p", "u", 1).unwrap();
        let stmt = JoinStatement {
            group_id: "g".into(),
            invitation_id: "inv".into(),
            member_id: new_member_id().unwrap(),
            key_epoch: 1,
            public_key: key.verifying_key().to_bytes(),
        };
        let sig = sign_join(&stmt, &key).unwrap();
        assert!(verify_join(&stmt, &sig).is_ok());
        let mut other = stmt.clone();
        other.group_id = "h".into();
        assert!(verify_join(&other, &sig).is_err());
        let mut other = stmt.clone();
        other.invitation_id = "inv2".into();
        assert!(verify_join(&other, &sig).is_err());
        let mut other = stmt.clone();
        other.member_id = new_member_id().unwrap();
        assert!(verify_join(&other, &sig).is_err());
        let mut other = stmt.clone();
        other.key_epoch = 2;
        assert!(verify_join(&other, &sig).is_err());
        // Signed by a key other than the one it names: not made.
        let wrong = signing_key(&[8u8; 32], "g", "p", "u", 1).unwrap();
        assert!(sign_join(&stmt, &wrong).is_err());
        // A roster signature is not a join signature.
        assert!(!stmt.canonical_bytes().unwrap().starts_with(ROSTER_DOMAIN));
    }

    #[test]
    fn a_successor_statement_verifies_only_against_the_old_key_as_signed() {
        let old = signing_key(&[1u8; 32], "g", "p", "u", 1).unwrap();
        let new = signing_key(&[2u8; 32], "g", "p", "u", 2).unwrap();
        let stmt = SuccessorStatement {
            group_id: "g".into(),
            member_id: new_member_id().unwrap(),
            old_epoch: 1,
            new_epoch: 2,
            new_public_key: new.verifying_key().to_bytes(),
        };
        let sig = sign_successor(&stmt, &old).unwrap();
        let old_pub = old.verifying_key().to_bytes();
        assert!(verify_successor(&stmt, &sig, &old_pub).is_ok());
        // Signed by the NEW key: not a successor (it proves nothing about the old one).
        let by_new = sign_successor(&stmt, &new).unwrap();
        assert!(verify_successor(&stmt, &by_new, &old_pub).is_err());
        for edit in [
            |s: &mut SuccessorStatement| s.group_id = "h".into(),
            |s: &mut SuccessorStatement| s.member_id = "a".repeat(32),
            |s: &mut SuccessorStatement| s.old_epoch = 0,
            |s: &mut SuccessorStatement| s.new_epoch = 3,
            |s: &mut SuccessorStatement| s.new_public_key = [5u8; 32],
        ] {
            let mut other = stmt.clone();
            edit(&mut other);
            assert!(verify_successor(&other, &sig, &old_pub).is_err());
        }
        // The epoch must go up.
        let mut back = stmt.clone();
        back.new_epoch = 1;
        assert!(sign_successor(&back, &old).is_err());
        // Not a roster or join signature.
        assert!(!stmt.canonical_bytes().unwrap().starts_with(ROSTER_DOMAIN));
        assert!(!stmt.canonical_bytes().unwrap().starts_with(JOIN_DOMAIN));
    }
}
