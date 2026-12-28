//! Magic (8), version (1), nonce (24), then the sealed payload. Binary, because it's written for
//! every block of a chain.

use jelly_core::random_bytes;
use zeroize::Zeroizing;

use crate::error::VaultError;
use crate::keys::{NONCE_LEN, SessionCipher, length_prefix};

const MAGIC: &[u8; 8] = b"JLYSTATE";
const VERSION: u8 = 1;

// Disk format. Changing it loses the state of every existing wallet.
const AAD_DOMAIN: &[u8] = b"jelly-vault/state/v1/aad";

pub(crate) fn seal(
    cipher: &SessionCipher,
    wallet_id: &str,
    plaintext: Zeroizing<Vec<u8>>,
) -> Result<Vec<u8>, VaultError> {
    let nonce = *random_bytes::<NONCE_LEN>()?;
    let ciphertext = cipher.seal(&nonce, &associated_data(wallet_id), plaintext);
    Ok(<[&[u8]]>::concat(&[MAGIC, &[VERSION], &nonce, &ciphertext]))
}

pub(crate) fn open(
    cipher: &SessionCipher,
    wallet_id: &str,
    bytes: &[u8],
) -> Option<Zeroizing<Vec<u8>>> {
    let (&version, rest) = bytes.strip_prefix(MAGIC)?.split_first()?;
    let (nonce, ciphertext) = rest.split_first_chunk::<NONCE_LEN>()?;
    if version != VERSION {
        return None;
    }
    cipher.open(nonce, &associated_data(wallet_id), ciphertext)
}

fn associated_data(wallet_id: &str) -> Vec<u8> {
    <[&[u8]]>::concat(&[AAD_DOMAIN, &length_prefix(wallet_id.len()), wallet_id.as_bytes()])
}
