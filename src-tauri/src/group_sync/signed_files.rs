// src-tauri/src/group_sync/signed_files.rs
//
// items.id=660 U2 and U3 (decisions.id=920, 1000, audit R42-3, L-25, L-27):
// the canonical bytes a group sync file is signed over, and the signing
// itself. Pure functions, no I/O.
//
// A document file is signed over: group id, document id, version, owner
// member id, title, content, created_at, updated_at and extra_metadata.
// A permission manifest is signed over: group id, document id, its OWN
// version, the owner member id, and every grant sorted by member id. The
// document id sits inside the signed bytes, so a manifest cannot be moved to
// another document's file name (the 1000 rider), and the group id in both
// stops a file being moved to another group.
//
// Every field is length-prefixed (u32 big-endian), so no field can run into
// the next. A signature is Ed25519 by the signer's per-group member key for
// the epoch the file names.

use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};

const DOCUMENT_DOMAIN: &[u8] = b"QuietRabbit-v1|group-document|";
const MANIFEST_DOMAIN: &[u8] = b"QuietRabbit-v1|group-permissions|";

/// What a document file says, apart from its signature.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WireDocument {
    pub id: String,
    pub version: u64,
    pub title: String,
    pub content: String,
    pub owner_member_id: String,
    pub created_at: String,
    pub updated_at: String,
    pub extra_metadata: String,
}

/// One grant as a manifest carries it: a member id, never a Persona id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WireGrant {
    pub member_id: String,
    pub tier: String,
    pub granted_at: String,
}

/// What a manifest says, apart from its signature.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WireManifest {
    pub document_id: String,
    pub version: u64,
    pub owner_member_id: String,
    pub grants: Vec<WireGrant>,
}

/// Who signed a file, and the signature.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileSignature {
    pub signer_member_id: String,
    pub signer_epoch: u64,
    pub signature: Vec<u8>,
}

fn put(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(&u32::try_from(bytes.len()).unwrap_or(u32::MAX).to_be_bytes());
    out.extend_from_slice(bytes);
}

pub fn document_bytes(group_id: &str, d: &WireDocument) -> Vec<u8> {
    let mut out = DOCUMENT_DOMAIN.to_vec();
    put(&mut out, group_id.as_bytes());
    put(&mut out, d.id.as_bytes());
    out.extend_from_slice(&d.version.to_be_bytes());
    put(&mut out, d.owner_member_id.as_bytes());
    put(&mut out, d.title.as_bytes());
    put(&mut out, d.content.as_bytes());
    put(&mut out, d.created_at.as_bytes());
    put(&mut out, d.updated_at.as_bytes());
    put(&mut out, d.extra_metadata.as_bytes());
    out
}

pub fn manifest_bytes(group_id: &str, m: &WireManifest) -> Vec<u8> {
    let mut grants: Vec<&WireGrant> = m.grants.iter().collect();
    grants.sort_by(|a, b| a.member_id.cmp(&b.member_id));
    let mut out = MANIFEST_DOMAIN.to_vec();
    put(&mut out, group_id.as_bytes());
    put(&mut out, m.document_id.as_bytes());
    out.extend_from_slice(&m.version.to_be_bytes());
    put(&mut out, m.owner_member_id.as_bytes());
    out.extend_from_slice(&(grants.len() as u64).to_be_bytes());
    for g in grants {
        put(&mut out, g.member_id.as_bytes());
        put(&mut out, g.tier.as_bytes());
        put(&mut out, g.granted_at.as_bytes());
    }
    out
}

/// A document id made by `new_document_id`: the creator's member id, a dash and
/// a random part. Only the creator can make the first file for such an id.
pub fn id_is_bound_to(document_id: &str, owner_member_id: &str) -> bool {
    document_id
        .strip_prefix(owner_member_id)
        .is_some_and(|rest| rest.len() > 1 && rest.starts_with('-'))
}

pub fn new_document_id(creator_member_id: &str) -> String {
    format!("{creator_member_id}-{}", uuid::Uuid::new_v4())
}

pub fn sign(key: &SigningKey, bytes: &[u8]) -> Vec<u8> {
    key.sign(bytes).to_bytes().to_vec()
}

/// True when `signature` is `public_key`'s signature over `bytes`.
pub fn verify(public_key: &[u8; 32], bytes: &[u8], signature: &[u8]) -> bool {
    let Ok(key) = VerifyingKey::from_bytes(public_key) else {
        return false;
    };
    let Ok(sig) = <[u8; 64]>::try_from(signature) else {
        return false;
    };
    key.verify_strict(bytes, &Signature::from_bytes(&sig))
        .is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc() -> WireDocument {
        WireDocument {
            id: "d1".into(),
            version: 3,
            title: "T".into(),
            content: "C".into(),
            owner_member_id: "a".repeat(32),
            created_at: "2026-12-01T00:00:00+00:00".into(),
            updated_at: "2026-12-02T00:00:00+00:00".into(),
            extra_metadata: "{}".into(),
        }
    }

    fn manifest() -> WireManifest {
        WireManifest {
            document_id: "d1".into(),
            version: 2,
            owner_member_id: "a".repeat(32),
            grants: vec![
                WireGrant {
                    member_id: "c".repeat(32),
                    tier: "write".into(),
                    granted_at: "t".into(),
                },
                WireGrant {
                    member_id: "b".repeat(32),
                    tier: "read_only".into(),
                    granted_at: "t".into(),
                },
            ],
        }
    }

    #[test]
    fn a_document_signature_covers_every_field() {
        let key = SigningKey::from_bytes(&[5u8; 32]);
        let public = key.verifying_key().to_bytes();
        let bytes = document_bytes("g", &doc());
        let sig = sign(&key, &bytes);
        assert!(verify(&public, &bytes, &sig));
        let mut cases: Vec<(&str, WireDocument)> = Vec::new();
        for (what, f) in [
            (
                "id",
                (|d: &mut WireDocument| d.id = "d2".into()) as fn(&mut WireDocument),
            ),
            ("version", |d| d.version = 4),
            ("title", |d| d.title = "U".into()),
            ("content", |d| d.content = "D".into()),
            ("owner", |d| d.owner_member_id = "b".repeat(32)),
            ("created_at", |d| d.created_at = "x".into()),
            ("updated_at", |d| d.updated_at = "x".into()),
            ("extra_metadata", |d| d.extra_metadata = "{\"a\":1}".into()),
        ] {
            let mut d = doc();
            f(&mut d);
            cases.push((what, d));
        }
        for (what, d) in cases {
            assert!(
                !verify(&public, &document_bytes("g", &d), &sig),
                "changing {what} must break the signature"
            );
        }
        assert!(
            !verify(&public, &document_bytes("other-group", &doc()), &sig),
            "the group id is signed"
        );
        let other = SigningKey::from_bytes(&[6u8; 32]);
        assert!(!verify(&other.verifying_key().to_bytes(), &bytes, &sig));
    }

    #[test]
    fn a_manifest_signature_covers_the_document_id_version_owner_and_grants() {
        let key = SigningKey::from_bytes(&[5u8; 32]);
        let public = key.verifying_key().to_bytes();
        let sig = sign(&key, &manifest_bytes("g", &manifest()));
        assert!(verify(&public, &manifest_bytes("g", &manifest()), &sig));
        for (what, f) in [
            (
                "document id",
                (|m: &mut WireManifest| m.document_id = "d2".into()) as fn(&mut WireManifest),
            ),
            ("version", |m| m.version = 3),
            ("owner", |m| m.owner_member_id = "b".repeat(32)),
            ("a tier", |m| m.grants[0].tier = "read_only".into()),
            ("a grantee", |m| m.grants[0].member_id = "d".repeat(32)),
            ("a dropped grant", |m| {
                m.grants.pop();
            }),
        ] {
            let mut m = manifest();
            f(&mut m);
            assert!(
                !verify(&public, &manifest_bytes("g", &m), &sig),
                "changing {what} must break the signature"
            );
        }
        assert!(!verify(&public, &manifest_bytes("g2", &manifest()), &sig));
    }

    #[test]
    fn the_order_of_grants_does_not_change_the_signature() {
        let mut a = manifest();
        let mut b = manifest();
        b.grants.reverse();
        assert_eq!(manifest_bytes("g", &a), manifest_bytes("g", &b));
        a.grants.clear();
        assert_ne!(manifest_bytes("g", &a), manifest_bytes("g", &b));
    }

    #[test]
    fn a_document_and_a_manifest_never_share_signed_bytes() {
        assert_ne!(
            &document_bytes("g", &doc())[..DOCUMENT_DOMAIN.len()],
            &manifest_bytes("g", &manifest())[..MANIFEST_DOMAIN.len().min(DOCUMENT_DOMAIN.len())]
        );
    }

    #[test]
    fn a_short_or_missing_signature_never_verifies() {
        let key = SigningKey::from_bytes(&[5u8; 32]);
        let public = key.verifying_key().to_bytes();
        assert!(!verify(&public, b"x", &[0u8; 10]));
        assert!(!verify(&public, b"x", &[]));
    }
}
