use jelly_keypair::Secp256k1Key;

use crate::address::pubkey_address;

pub(crate) const OWNER: &str = "t1Wg9uPPAfwhBWeRjtDPa5ZHNzyBx9rJVKY";
pub(crate) const RECIPIENT: &str = "t1VmmGiyjVNeCjxDZzg7vZmd99WyzVby9yC";
pub(crate) const SCRIPT_HASH: &str = "t3RD6RFKhWSotNbPEY4Vw7Ku9QCfKkzrbBL";

pub(crate) fn key(seed: u8) -> Secp256k1Key {
    Secp256k1Key::from_secret_bytes(&[seed; 32]).unwrap()
}

pub(crate) fn key_address(seed: u8) -> String {
    pubkey_address(&key(seed).public_compressed()).unwrap()
}
