use jelly_keypair::Secp256k1Key;

pub(crate) fn secp256k1_key(hex_secret: &str) -> Secp256k1Key {
    let mut secret = [0u8; 32];
    hex::decode_to_slice(hex_secret, &mut secret).expect("32 bytes of hex");
    Secp256k1Key::from_secret_bytes(&secret).expect("a valid scalar")
}
