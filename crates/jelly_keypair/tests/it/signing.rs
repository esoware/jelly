use jelly_keypair::{Secp256k1Key, keccak256, verification_context};
use secp256k1::{Message, XOnlyPublicKey, ecdsa, schnorr};

/// The RLP signing data of EIP-155's worked example. Hashing it here, not pinning the
/// digest, also tests [`keccak256`].
const SIGNING_DATA: &str =
    "ec098504a817c800825208943535353535353535353535353535353535353535880de0b6b3a764000080018080";
const SIGNING_HASH: &str = "daf5a779ae972f972197303d7b574746c7ef83eadac0f2791ad23db92e4c8e53";
const SECRET: &str = "4646464646464646464646464646464646464646464646464646464646464646";
const SIGNATURE_R: &str = "28ef61340bd939bc2195fe537567866003e1a15d3c71ff63e1590620aa636276";
const SIGNATURE_S: &str = "67cbe9d8997f761aecb703304b3800ccf555c9f3dc64214b297fb1966a3b6d83";
/// EIP-155 prints `v = 37`, and `v = chain_id * 2 + 35 + recovery_id` with chain id 1
/// leaves zero.
const RECOVERY_ID: u8 = 0;

/// Half the group order. BIP-146 standardness, EIP-2 consensus, and TRON all require `s`
/// at or below it.
const HALF_ORDER: &str = "7fffffffffffffffffffffffffffffff5d576e7357a4501ddfe92f46681b20a0";

fn secp256k1_key(hex_secret: &str) -> Secp256k1Key {
    let mut secret = [0u8; 32];
    hex::decode_to_slice(hex_secret, &mut secret).expect("32 bytes of hex");
    Secp256k1Key::from_secret_bytes(&secret).expect("a valid scalar")
}

fn s_half_hex(signature: &[u8; 65]) -> String {
    hex::encode(&signature[32..64])
}

#[test]
fn the_eip155_example_signature_is_reproduced() {
    let hash = keccak256(&hex::decode(SIGNING_DATA).expect("the signing data is hex"));
    assert_eq!(hex::encode(hash), SIGNING_HASH, "the signing hash the specification prints");

    let key = secp256k1_key(SECRET);

    let recoverable = key.sign_prehash_recoverable(&hash);
    assert_eq!(hex::encode(&recoverable[..32]), SIGNATURE_R);
    assert_eq!(s_half_hex(&recoverable), SIGNATURE_S);
    assert_eq!(recoverable[64], RECOVERY_ID);
}

#[test]
fn every_signature_is_low_s() {
    for key_byte in 0u8..16 {
        let key = secp256k1_key(&hex::encode([key_byte + 1; 32]));
        for message in 0u8..16 {
            let signature = key.sign_prehash_recoverable(&keccak256(&[key_byte, message]));
            assert!(
                s_half_hex(&signature).as_str() <= HALF_ORDER,
                "({key_byte}, {message}) is high-s"
            );
        }
    }
}

#[test]
fn a_low_r_signature_is_at_most_70_bytes_and_stays_the_same() {
    let key = secp256k1_key(SECRET);
    let public = secp256k1::PublicKey::from_slice(&key.public_compressed()).expect("a public key");
    let mut ground = 0;
    for message in 0u8..64 {
        let digest = keccak256(&[message]);
        let signature = key.sign_prehash_low_r_der(&digest);
        assert!(signature.len() <= 70, "{message}: {}", signature.len());
        assert_eq!(signature, key.sign_prehash_low_r_der(&digest), "{message}");
        let once = key.sign_prehash_der(&digest);
        if once.len() <= 70 {
            assert_eq!(signature, once, "{message}: nothing to grind");
        } else {
            ground += 1;
        }
        let signature = ecdsa::Signature::from_der(&signature).expect("a signature");
        verification_context()
            .verify_ecdsa(&Message::from_digest(digest), &signature, &public)
            .expect("the key signed it");
    }
    assert!(ground > 16, "about half of all signatures have a high r: {ground}");
}

/// The first key path spend of BIP-341's wallet test vectors. The output it spends has no script
/// tree.
#[test]
fn a_taproot_signature_spends_the_output_of_an_internal_key() {
    let key = secp256k1_key("6b973d88838f27366ed61c9ad6367663045cb456e28335c109e30717ae0c6baa");
    let output_key: XOnlyPublicKey =
        "53a1f6e454df1aa2776a2814a721372d6258050de330b3c6d10ee8f4e0dda343"
            .parse()
            .expect("a public key");
    let digest = keccak256(b"any digest");
    let mut signatures = [[0; 64]; 2];
    for signature in &mut signatures {
        *signature = key.sign_taproot_key_spend(&digest).expect("random bytes");
        let signature = schnorr::Signature::from_slice(signature).expect("a signature");
        verification_context()
            .verify_schnorr(&signature, &Message::from_digest(digest), &output_key)
            .expect("the tweaked key signed it");
    }
    assert_ne!(signatures[0], signatures[1], "the nonce is not the digest's alone");
}

#[test]
fn the_recovery_id_is_the_raw_one() {
    let key = secp256k1_key(SECRET);
    let mut seen = [false; 4];
    for message in 0u8..64 {
        let signature = key.sign_prehash_recoverable(&keccak256(&[message]));
        let recovery_id = signature[64];
        assert!(recovery_id < 4, "{recovery_id} is not a recovery id");
        seen[usize::from(recovery_id)] = true;
    }
    // Ids two and three need `r >= n`, which has probability about 2^-128.
    assert_eq!(seen[..2], [true, true], "both parities occur");
}
