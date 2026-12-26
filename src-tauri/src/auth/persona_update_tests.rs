use super::*;

const SHARE: &str = "share-1";

fn identity(fill: u8) -> Identity {
    Identity::for_test(fill)
}

/// A sender, and the recipient's view of that sender.
fn pair() -> (Outgoing, Incoming) {
    let sender = identity(1);
    let recipient = identity(2);
    let incoming = Incoming {
        sender_name: "Alice".to_owned(),
        sender_identity: sender.public_key(),
        my_identity: recipient.public_key(),
        share_key: Zeroizing::new([7; 32]),
        last_sequence: 5,
    };
    let outgoing = Outgoing {
        identity: sender,
        recipient_identity: recipient.public_key(),
        share_key: Zeroizing::new([7; 32]),
        revoked: false,
    };
    (outgoing, incoming)
}

#[test]
fn an_update_reads_back_and_every_changed_byte_is_refused() {
    let (out, inc) = pair();
    let file = out.seal(SHARE, UpdateKind::Content, 9, b"content").unwrap();
    let (kind, sequence, plain) = inc.open(SHARE, &file).unwrap();
    assert_eq!((kind, sequence), (UpdateKind::Content, 9));
    assert_eq!(plain.as_slice(), b"content");
    for at in 0..file.len() {
        let mut changed = file.clone();
        changed[at] ^= 1;
        assert!(inc.open(SHARE, &changed).is_err(), "byte {at}");
    }
    for len in [0, 1, HEADER_LEN, HEADER_LEN + NONCE_LEN + SIGNATURE_LEN] {
        assert!(inc.open(SHARE, &file[..len]).is_err(), "length {len}");
    }
}

/// The signature names the share and the recipient, and only the sender can
/// make it, whoever else holds K.
#[test]
fn another_share_recipient_or_signer_is_refused() {
    let (out, inc) = pair();
    let file = out.seal(SHARE, UpdateKind::Revoke, 9, b"x").unwrap();
    let refused = |r: Result<(UpdateKind, u64, Zeroizing<Vec<u8>>), IdentityError>| {
        assert!(
            matches!(r, Err(IdentityError::UpdateNotSigned(_))),
            "{}",
            r.is_ok()
        );
    };
    refused(inc.open("share-2", &file));
    let mut other = pair().1;
    other.my_identity = identity(3).public_key();
    refused(other.open(SHARE, &file));
    let mut forger = pair().0;
    forger.identity = identity(4);
    let forged = forger.seal(SHARE, UpdateKind::Content, 9, b"x").unwrap();
    refused(inc.open(SHARE, &forged));
}

#[test]
fn only_a_higher_sequence_is_new() {
    let (_, inc) = pair();
    assert!(inc.is_new(6).unwrap());
    assert!(!inc.is_new(5).unwrap());
    assert!(matches!(inc.is_new(4), Err(IdentityError::OlderUpdate)));
}

#[test]
fn an_envelope_of_the_older_form_is_refused_as_such() {
    let (_, inc) = pair();
    assert!(matches!(
        inc.open(SHARE, &[1; 200]),
        Err(IdentityError::OldVersion(_))
    ));
}
