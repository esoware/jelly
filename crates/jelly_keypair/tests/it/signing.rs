use alloy_primitives::Address;
use jelly_keypair::{Secp256k1Key, keccak256};

/// The RLP signing data of EIP-155's worked example. Hashing it here, not pinning the
/// digest, also tests [`keccak256`].
const SIGNING_DATA: &str =
    "ec098504a817c800825208943535353535353535353535353535353535353535880de0b6b3a764000080018080";
const SIGNING_HASH: &str = "daf5a779ae972f972197303d7b574746c7ef83eadac0f2791ad23db92e4c8e53";
const SECRET: &str = "4646464646464646464646464646464646464646464646464646464646464646";
const SENDER: &str = "0x9d8A62f656a8d1615C1294fd71e9CFb3E4855A4F";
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
    let sender = Address::from_raw_public_key(&key.public_uncompressed()[1..]);
    assert_eq!(
        sender.to_checksum(None),
        SENDER,
        "the key belongs to the sender of that transaction"
    );

    let recoverable = key.sign_prehash_recoverable(&hash);
    assert_eq!(hex::encode(&recoverable[..32]), SIGNATURE_R);
    assert_eq!(s_half_hex(&recoverable), SIGNATURE_S);
    assert_eq!(recoverable[64], RECOVERY_ID);
}

#[test]
fn the_nonce_is_deterministic() {
    let key = secp256k1_key(SECRET);
    let hash = keccak256(b"jelly");
    assert_eq!(key.sign_prehash_recoverable(&hash), key.sign_prehash_recoverable(&hash));
    assert_ne!(
        key.sign_prehash_recoverable(&hash),
        key.sign_prehash_recoverable(&keccak256(b"jellz"))
    );
    assert_ne!(
        key.sign_prehash_recoverable(&hash),
        secp256k1_key(&"11".repeat(32)).sign_prehash_recoverable(&hash)
    );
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
