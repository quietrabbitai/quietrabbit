// src-tauri/tests/crypto_known_answers.rs
//
// items.id=1005 (handoff 25 task 173): known answers for the account keys and
// the X25519 and Ed25519 formats the app stores or exchanges, so that a change
// of x25519-dalek, curve25519-dalek, ed25519-dalek, hkdf, sha2 or
// chacha20poly1305, or of QR's own derivation strings, fails here at once
// instead of locking users out of shared data or their recovery seal.
//
// Every value below was computed once, from synthetic inputs, by an independent
// implementation (pyca/cryptography 50.0.1, from the formats as written in
// auth/sharing_keypair.rs, auth/data_key.rs and auth/subkeys.rs; the script is
// in the handoff's return). None of them may be regenerated from this code: a
// test that fails here means a stored or exchanged value would change.
//
// The age format (QRMEMORY 1, moving_day::container) has one known file here too,
// made by stock age from synthetic inputs (fixtures/crypto_kat/); the older
// fixed files are in src/moving_day/container_tests.rs, and
// tests/moving_day_age_interop.rs runs stock age itself.

use ed25519_dalek::{Signature, Signer, Verifier, VerifyingKey};
use quietrabbit_lib::auth::{data_key, group_signing, sharing_keypair, subkeys};

/// The synthetic DEK: bytes 00 to 1f.
fn dek() -> [u8; 32] {
    core::array::from_fn(|i| i as u8)
}

/// The synthetic recovery entropy: bytes 20 to 3f.
fn entropy() -> [u8; 32] {
    core::array::from_fn(|i| 0x20 + i as u8)
}

const USER: &str = "kat-user-0001";
const GROUP: &str = "kat-group-0001";
const PERSONA: &str = "kat-persona-0001";

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("hex"))
        .collect()
}

#[test]
fn the_sharing_keypair_is_the_known_one_for_each_epoch() {
    let (secret, public) = sharing_keypair::derive_sharing_keypair(&dek(), USER, 1);
    assert_eq!(
        hex(&secret.to_bytes()),
        "95d86fd7e744796a3c5d0105dd6cf7aaffce4048837573fe337ec3460f487560"
    );
    assert_eq!(
        hex(public.as_bytes()),
        "4e302bcef322cc59743cf61e9a1f6540d0a2597f056a22f2e24125e6a47e033d"
    );
    let (secret, public) = sharing_keypair::derive_sharing_keypair(&dek(), USER, 2);
    assert_eq!(
        hex(&secret.to_bytes()),
        "5d8ae22a4b91ec1d06fc0333b061fc051a888ad684177ec49181095229cb5652"
    );
    assert_eq!(
        hex(public.as_bytes()),
        "f0a465cf905f189d6c33c97cde06c90cc316b49ce81de0959aa04f301a747a72"
    );
}

/// Version 1: persona sharing, persona and view sync, group invitations.
const ENVELOPE_V1: &str = concat!(
    "01132c442be010fbd57e72603328aa76e71fccc1503aae219327d14d9c9993f4",
    "72101112131415161718191a1bdb4ee18acd9cb817312c3b7d8e95d77fd80606",
    "59ac68a0a500e846fe8d23832695abc4bcdc031483e94b49ce9b325ba692fccc",
    "7b9ac13245",
);

/// Version 2, the AAD-bound envelope, with an invented AAD.
const ENVELOPE_V2: &str = concat!(
    "02132c442be010fbd57e72603328aa76e71fccc1503aae219327d14d9c9993f4",
    "72101112131415161718191a1bdb4ee18acd9cb817312c3b7d8e95d77fd80606",
    "59ac68a0a500e846fe8d23832695abc4bcdc031483881a07c3c38bc7293793ff",
    "42a73bdebb",
);
const ENVELOPE_V2_AAD: &[u8] = b"kat-aad|user:kat-user-0001|epoch:1|format:1";
const PLAINTEXT: &[u8] = b"known-answer plaintext for items.id=1005";

#[test]
fn a_known_version_1_envelope_opens_to_its_plaintext() {
    let (secret, _) = sharing_keypair::derive_sharing_keypair(&dek(), USER, 1);
    let opened = sharing_keypair::decrypt_own_envelope(&secret, &unhex(ENVELOPE_V1)).unwrap();
    assert_eq!(opened, PLAINTEXT);
}

#[test]
fn a_known_version_2_envelope_opens_only_with_its_aad() {
    let (secret, _) = sharing_keypair::derive_sharing_keypair(&dek(), USER, 1);
    let envelope = unhex(ENVELOPE_V2);
    let opened =
        sharing_keypair::decrypt_own_envelope_with_aad(&secret, &envelope, ENVELOPE_V2_AAD)
            .unwrap();
    assert_eq!(opened, PLAINTEXT);
    assert!(sharing_keypair::decrypt_own_envelope_with_aad(&secret, &envelope, b"other").is_err());
}

#[test]
fn the_recovery_keypair_and_its_mac_are_the_known_ones() {
    let (secret, public) = data_key::derive_recovery_keypair(&entropy(), USER);
    assert_eq!(
        hex(&secret.to_bytes()),
        "f1fa20b5614213c921be7db300c607c0692d0b82f1bd824eaeee74926c56db98"
    );
    assert_eq!(
        hex(public.as_bytes()),
        "c6b3b553c21a433f299d7b32068aa405210ad202cae8c83997632ce2e648cf56"
    );
    let mac = data_key::recovery_key_mac(&dek(), USER, 1, 2, public.as_bytes());
    assert_eq!(
        hex(&mac),
        "5df7cfab13d74df7513db8eefe8dc5af73853247552872e84aeb04f6b51a5046"
    );
}

/// The DEK sealed to the recovery key for epoch 1, wrap format 2, as
/// data_key::seal_dek_to_recovery_key writes it into shared.db.
const RECOVERY_SEAL: &str = concat!(
    "0204bcd2e0d00f2cce5fe8f1c6c2fbec5c07fa56e3aa5c88a5689975d88b3fce",
    "05303132333435363738393a3bf4bb4e80456a494acfc6a6930eb0d1f45331fa",
    "da966949ce9741aab1e2b508b453949c552a83d1b97a7e05c1397fecc8",
);

#[test]
fn a_known_recovery_seal_opens_to_the_dek() {
    assert_eq!(
        data_key::WRAP_FORMAT_VERSION,
        2,
        "the seal below is for format 2"
    );
    let (secret, _) = data_key::derive_recovery_keypair(&entropy(), USER);
    let opened =
        data_key::unseal_dek_with_recovery_key(&secret, &unhex(RECOVERY_SEAL), USER, 1, 2).unwrap();
    assert_eq!(*opened, dek());
}

const SIGNATURE: &str = concat!(
    "68b5dc701b6ea2288e4f35c8ff17594d43916c1848d077177abd3a83e1892a13",
    "8fbd288ae36d332731d70f3b3d3753d12e31d697d790de73522ae20557bd4f04",
);
const SIGNED: &[u8] = b"known-answer message for items.id=1005";

#[test]
fn the_group_signing_key_and_a_signature_are_the_known_ones() {
    let seed = subkeys::derive_signing_seed(&dek(), GROUP, PERSONA, USER, 1).unwrap();
    assert_eq!(
        hex(seed.as_ref()),
        "dd40be6f2123e85d82947ed8c1368c392b8889be475b3512bfcae96c1d807bcc"
    );
    let public = group_signing::public_key(&dek(), GROUP, PERSONA, USER, 1).unwrap();
    assert_eq!(
        hex(&public),
        "e1118d66174abd21b4deab7a530599044b7ec443ed586c678f21606f2f6dcca7"
    );
    let key = group_signing::signing_key(&dek(), GROUP, PERSONA, USER, 1).unwrap();
    assert_eq!(hex(&key.sign(SIGNED).to_bytes()), SIGNATURE);
    let signature = Signature::from_bytes(&unhex(SIGNATURE).try_into().unwrap());
    VerifyingKey::from_bytes(&public)
        .unwrap()
        .verify(SIGNED, &signature)
        .unwrap();
}

// The one age format the app stores and exchanges: the Moving Day file, QRMEMORY 1
// (moving_day/container.rs): the preamble line, then age v1 with one scrypt
// stanza. This file was made by the stock age tool (1.1.1, work factor 18) from
// the synthetic plaintext beside it and the passphrase below, with the preamble
// line put in front (handoff 25 task 173), so an independent implementation
// computed the answer this code must reach.
const AGE_KAT: &[u8] = include_bytes!("fixtures/crypto_kat/age_qrmemory_v1.bin");
const AGE_KAT_PLAIN: &[u8] = include_bytes!("fixtures/crypto_kat/age_qrmemory_v1.plain.txt");
const AGE_KAT_PASSPHRASE: &str = "kat passphrase 0001";

#[test]
fn a_known_moving_day_file_opens_to_its_plaintext_and_only_with_its_passphrase() {
    use quietrabbit_lib::moving_day::container;
    let opened = container::open(AGE_KAT, AGE_KAT_PASSPHRASE).expect("the known file opens");
    assert_eq!(&opened[..], AGE_KAT_PLAIN);
    assert!(container::open(AGE_KAT, "kat passphrase 0002").is_err());
    // One byte of the payload changed: age's authentication refuses it.
    let mut bad = AGE_KAT.to_vec();
    let last = bad.len() - 1;
    bad[last] ^= 1;
    assert!(container::open(&bad, AGE_KAT_PASSPHRASE).is_err());
}
