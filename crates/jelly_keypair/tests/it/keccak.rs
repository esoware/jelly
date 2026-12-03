use jelly_keypair::{Secp256k1Key, keccak256};

#[test]
fn the_empty_input_hashes_to_the_published_keccak_digest() {
    assert_eq!(
        hex::encode(keccak256(b"")),
        "c5d2460186f7233c927e7db2dcc703c0e500b653ca82273b7bfad8045d85a470"
    );
}

/// The EIP-155 worked example signs with 32 bytes of 0x46 from this sender.
#[test]
fn the_keccak_address_of_the_eip_155_key_is_its_sender() {
    let key = Secp256k1Key::from_secret_bytes(&[0x46; 32]).expect("a secret key");
    assert_eq!(hex::encode(key.keccak_address()), "9d8a62f656a8d1615c1294fd71e9cfb3e4855a4f");
}
