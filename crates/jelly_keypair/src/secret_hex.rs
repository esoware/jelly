use zeroize::Zeroizing;

pub const HEX_KEY_FORMAT: &str = "32-byte hex key";

pub fn is_secret_hex(input: &str) -> bool {
    let body = hex_body(input);
    body.len() == 64 && body.bytes().all(|byte| byte.is_ascii_hexdigit())
}

pub fn decode_secret_hex(input: &str) -> Option<Zeroizing<[u8; 32]>> {
    let mut bytes = Zeroizing::new([0u8; 32]);
    hex::decode_to_slice(hex_body(input), bytes.as_mut_slice()).ok()?;
    Some(bytes)
}

/// A secret and its public key side by side.
pub fn decode_keypair_hex(input: &str) -> Option<Zeroizing<[u8; 64]>> {
    let mut bytes = Zeroizing::new([0u8; 64]);
    hex::decode_to_slice(hex_body(input), bytes.as_mut_slice()).ok()?;
    Some(bytes)
}

pub fn encode_secret_hex(bytes: &[u8; 32]) -> Zeroizing<String> {
    Zeroizing::new(hex::encode(bytes))
}

pub(crate) fn hex_body(text: &str) -> &str {
    let trimmed = text.trim();
    trimmed.strip_prefix("0x").or_else(|| trimmed.strip_prefix("0X")).unwrap_or(trimmed)
}
