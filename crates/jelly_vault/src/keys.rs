//! HKDF-SHA-256 with the header's per-file salt.
//!
//! ```text
//! header mac key = HKDF(salt, ikm = master,                   info = HMAC_INFO || lp(wallet_id))
//! aead key       = HKDF(salt, ikm = master || argon2_output,  info = AEAD_INFO || lp(wallet_id))
//! commitment     = HKDF(salt, ikm = master || argon2_output,  info = COMMIT_INFO || lp(wallet_id))
//!
//! lp(x)          = u64le(len(x)) || x
//! ```
//!
//! The header MAC key skips the password, so a tampered file never reads as a wrong password.
//!
//! XChaCha20-Poly1305 isn't key-committing, so the commitment is checked before the AEAD, and
//! an AEAD failure then means corruption. The commitment sits in the header in the clear and
//! tells an attacker nothing trial decryption wouldn't.

use std::fmt;
use std::mem;

use chacha20poly1305::{
    XChaCha20Poly1305, XNonce,
    aead::{AeadInOut as _, KeyInit as _},
};
use hkdf::{Hkdf, HkdfExtract};
use hmac::{Hmac, Mac as _};
use jelly_core::random_bytes;
use secrecy::SecretBox;
use sha2::Sha256;
use subtle::ConstantTimeEq as _;
use zeroize::Zeroizing;

use crate::error::VaultError;
use crate::kdf::{Argon2Params, KDF_SALT_LEN, VaultPassword, hash_password};
use crate::keychain::MasterKey;

pub(crate) const KEY_LEN: usize = 32;
pub(crate) const NONCE_LEN: usize = 24;
pub(crate) const TAG_LEN: usize = 16;
pub(crate) const HKDF_SALT_LEN: usize = 32;
pub(crate) const MAC_LEN: usize = 32;
pub(crate) const COMMITMENT_LEN: usize = 32;

// Disk format, like the domains in `vault_file.rs`. Changing one bricks every existing vault.
const AEAD_INFO: &[u8] = b"jelly-vault/v3/aead";
const HMAC_INFO: &[u8] = b"jelly-vault/v3/hmac";
const COMMIT_INFO: &[u8] = b"jelly-vault/v3/commit";

/// A rekey replaces all three, and every other write keeps them.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Derivation {
    pub(crate) kdf_params: Argon2Params,
    pub(crate) kdf_salt: [u8; KDF_SALT_LEN],
    pub(crate) hkdf_salt: [u8; HKDF_SALT_LEN],
}

impl Derivation {
    pub(crate) fn password_keys(
        &self,
        master: &MasterKey,
        password: &VaultPassword,
        wallet_id: &str,
    ) -> Result<PasswordKeys, VaultError> {
        let hash = hash_password(password, &self.kdf_salt, self.kdf_params)?;
        Ok(combine_factors(master, &hash, &self.hkdf_salt, wallet_id))
    }
}

pub(crate) struct PasswordKeys {
    aead_key: Zeroizing<[u8; KEY_LEN]>,
    commitment: [u8; COMMITMENT_LEN],
}

impl PasswordKeys {
    pub(crate) fn check_commitment(
        &self,
        recorded: &[u8; COMMITMENT_LEN],
    ) -> Result<(), VaultError> {
        if bool::from(self.commitment.ct_eq(recorded)) {
            Ok(())
        } else {
            Err(VaultError::WrongPassword)
        }
    }
}

impl fmt::Debug for PasswordKeys {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PasswordKeys(<redacted>)")
    }
}

/// The cipher and MAC key are boxed because moving an `UnlockedVault` is a memcpy that would
/// leave an unwiped copy of an inline key.
pub(crate) struct SessionKeys {
    pub(crate) cipher: Box<SessionCipher>,
    pub(crate) mac_key: SecretBox<[u8; KEY_LEN]>,
    /// Not secret. The header holds it in the clear.
    pub(crate) commitment: [u8; COMMITMENT_LEN],
    pub(crate) derivation: Derivation,
}

impl SessionKeys {
    pub(crate) fn new(
        password_keys: &PasswordKeys,
        mac_key: SecretBox<[u8; KEY_LEN]>,
        derivation: Derivation,
    ) -> Self {
        Self {
            cipher: Box::new(SessionCipher::new(&password_keys.aead_key)),
            mac_key,
            commitment: password_keys.commitment,
            derivation,
        }
    }

    pub(crate) fn derive(
        master: &MasterKey,
        password: &VaultPassword,
        wallet_id: &str,
        kdf_params: Argon2Params,
    ) -> Result<Self, VaultError> {
        let derivation = Derivation {
            kdf_params,
            kdf_salt: *random_bytes::<KDF_SALT_LEN>()?,
            hkdf_salt: *random_bytes::<HKDF_SALT_LEN>()?,
        };
        let password_keys = derivation.password_keys(master, password, wallet_id)?;
        let mac_key = header_mac_key(master, &derivation.hkdf_salt, wallet_id);
        Ok(Self::new(&password_keys, mac_key, derivation))
    }
}

pub(crate) fn header_mac_key(
    master: &MasterKey,
    hkdf_salt: &[u8; HKDF_SALT_LEN],
    wallet_id: &str,
) -> SecretBox<[u8; KEY_LEN]> {
    let hkdf = master.with_bytes(|bytes| Hkdf::<Sha256>::new(Some(hkdf_salt), bytes));
    let key = expand(&hkdf, HMAC_INFO, wallet_id);
    SecretBox::init_with_mut(|slot: &mut [u8; KEY_LEN]| *slot = *key)
}

fn combine_factors(
    master: &MasterKey,
    password_hash: &[u8; KEY_LEN],
    hkdf_salt: &[u8; HKDF_SALT_LEN],
    wallet_id: &str,
) -> PasswordKeys {
    let mut extract = HkdfExtract::<Sha256>::new(Some(hkdf_salt));
    master.with_bytes(|bytes| extract.input_ikm(bytes));
    extract.input_ikm(password_hash);
    let (_, hkdf) = extract.finalize();
    PasswordKeys {
        aead_key: expand(&hkdf, AEAD_INFO, wallet_id),
        commitment: *expand(&hkdf, COMMIT_INFO, wallet_id),
    }
}

/// Disk format. Every variable-length field in a MAC message, an HKDF `info`, or the AEAD
/// associated data carries it, so two field sets never serialize alike.
pub(crate) const fn length_prefix(length: usize) -> [u8; 8] {
    (length as u64).to_le_bytes()
}

fn expand(hkdf: &Hkdf<Sha256>, info: &'static [u8], wallet_id: &str) -> Zeroizing<[u8; KEY_LEN]> {
    let length = length_prefix(wallet_id.len());
    let mut key = Zeroizing::new([0u8; KEY_LEN]);
    hkdf.expand_multi_info(&[info, &length, wallet_id.as_bytes()], key.as_mut())
        .expect("32 bytes is within HKDF-SHA-256's output limit");
    key
}

pub(crate) struct HeaderMac(Hmac<Sha256>);

impl HeaderMac {
    pub(crate) fn new(key: &[u8; KEY_LEN]) -> Self {
        Self(Hmac::<Sha256>::new_from_slice(key).expect("HMAC takes a key of any length"))
    }

    pub(crate) fn update(&mut self, bytes: &[u8]) {
        self.0.update(bytes);
    }

    pub(crate) fn update_field(&mut self, bytes: &[u8]) {
        self.0.update(&length_prefix(bytes.len()));
        self.0.update(bytes);
    }

    pub(crate) fn finish(self) -> [u8; MAC_LEN] {
        self.0.finalize().into_bytes().into()
    }

    /// Compares in constant time.
    #[must_use]
    pub(crate) fn verify(self, tag: &[u8; MAC_LEN]) -> bool {
        self.0.verify_slice(tag).is_ok()
    }
}

impl fmt::Debug for HeaderMac {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("HeaderMac(<in progress>)")
    }
}

/// The `zeroize` feature of `chacha20poly1305` wipes the key on drop.
pub(crate) struct SessionCipher(XChaCha20Poly1305);

impl SessionCipher {
    fn new(key: &[u8; KEY_LEN]) -> Self {
        Self(XChaCha20Poly1305::new(key.into()))
    }

    /// `plaintext` needs spare capacity for [`TAG_LEN`] bytes, since a reallocation would
    /// strand an unwipeable copy in freed heap.
    pub(crate) fn seal(
        &self,
        nonce: &[u8; NONCE_LEN],
        aad: &[u8],
        mut plaintext: Zeroizing<Vec<u8>>,
    ) -> Vec<u8> {
        assert!(
            plaintext.capacity() - plaintext.len() >= TAG_LEN,
            "the plaintext has no room for the tag"
        );
        self.0
            .encrypt_in_place(&XNonce::from(*nonce), aad, &mut *plaintext)
            .expect("a vault payload is far below the AEAD's 256 GiB limit");
        mem::take(&mut *plaintext)
    }

    pub(crate) fn open(
        &self,
        nonce: &[u8; NONCE_LEN],
        aad: &[u8],
        ciphertext: &[u8],
    ) -> Option<Zeroizing<Vec<u8>>> {
        let mut plaintext = Zeroizing::new(ciphertext.to_vec());
        self.0.decrypt_in_place(&XNonce::from(*nonce), aad, &mut *plaintext).ok()?;
        Some(plaintext)
    }
}

impl fmt::Debug for SessionCipher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SessionCipher(<redacted>)")
    }
}

#[cfg(test)]
mod tests {
    use secrecy::ExposeSecret as _;

    use super::*;
    use crate::keychain::MASTER_KEY_LEN;

    const WALLET_ID: &str = "wallet-1";
    const SALT: [u8; HKDF_SALT_LEN] = [0x33; HKDF_SALT_LEN];

    fn master(byte: u8) -> MasterKey {
        MasterKey::from_bytes([byte; MASTER_KEY_LEN])
    }

    fn buffer(plaintext: &[u8]) -> Zeroizing<Vec<u8>> {
        let mut buffered = Zeroizing::new(Vec::with_capacity(plaintext.len() + TAG_LEN));
        buffered.extend_from_slice(plaintext);
        buffered
    }

    #[test]
    fn the_documented_salt_ikm_and_info_are_what_is_used() {
        let master_bytes = [0x11u8; MASTER_KEY_LEN];
        let password_hash = [0x22u8; KEY_LEN];
        let keys =
            combine_factors(&MasterKey::from_bytes(master_bytes), &password_hash, &SALT, WALLET_ID);
        let mac = header_mac_key(&MasterKey::from_bytes(master_bytes), &SALT, WALLET_ID);

        let length = (WALLET_ID.len() as u64).to_le_bytes();
        let ikm = [master_bytes, password_hash].concat();

        let expect = |hkdf: &Hkdf<Sha256>, info: &[u8]| {
            let mut key = [0u8; KEY_LEN];
            hkdf.expand_multi_info(&[info, &length, WALLET_ID.as_bytes()], &mut key).unwrap();
            key
        };
        let both = Hkdf::<Sha256>::new(Some(&SALT), &ikm);
        let master_only = Hkdf::<Sha256>::new(Some(&SALT), &master_bytes);

        assert_eq!(*keys.aead_key, expect(&both, AEAD_INFO));
        assert_eq!(keys.commitment, expect(&both, COMMIT_INFO));
        assert_eq!(*mac.expose_secret(), expect(&master_only, HMAC_INFO));
    }

    #[test]
    fn the_three_outputs_are_independent() {
        let keys = combine_factors(&master(1), &[2u8; KEY_LEN], &SALT, WALLET_ID);
        let mac = header_mac_key(&master(1), &SALT, WALLET_ID);
        assert_ne!(*keys.aead_key, keys.commitment);
        assert_ne!(*keys.aead_key, *mac.expose_secret());
        assert_ne!(keys.commitment, *mac.expose_secret());
    }

    #[test]
    fn the_aead_key_and_the_commitment_depend_on_the_password() {
        let first = combine_factors(&master(1), &[2u8; KEY_LEN], &SALT, WALLET_ID);
        let second = combine_factors(&master(1), &[3u8; KEY_LEN], &SALT, WALLET_ID);
        assert_ne!(*first.aead_key, *second.aead_key);
        assert_ne!(first.commitment, second.commitment);
    }

    #[test]
    fn the_master_key_the_salt_and_the_wallet_id_all_bind() {
        let base = combine_factors(&master(1), &[2u8; KEY_LEN], &SALT, WALLET_ID);
        let other_master = combine_factors(&master(2), &[2u8; KEY_LEN], &SALT, WALLET_ID);
        let other_salt =
            combine_factors(&master(1), &[2u8; KEY_LEN], &[8u8; HKDF_SALT_LEN], WALLET_ID);
        let other_wallet = combine_factors(&master(1), &[2u8; KEY_LEN], &SALT, "wallet-2");
        for other in [&other_master, &other_salt, &other_wallet] {
            assert_ne!(*base.aead_key, *other.aead_key);
            assert_ne!(base.commitment, other.commitment);
        }
        let base_mac = header_mac_key(&master(1), &SALT, WALLET_ID);
        assert_ne!(
            base_mac.expose_secret(),
            header_mac_key(&master(2), &SALT, WALLET_ID).expose_secret()
        );
        assert_ne!(
            base_mac.expose_secret(),
            header_mac_key(&master(1), &[8u8; HKDF_SALT_LEN], WALLET_ID).expose_secret()
        );
        assert_ne!(
            base_mac.expose_secret(),
            header_mac_key(&master(1), &SALT, "wallet-2").expose_secret()
        );
    }

    #[test]
    fn the_header_tag_is_plain_hmac_sha256() {
        let key = [0x5au8; KEY_LEN];
        let mut mac = HeaderMac::new(&key);
        mac.update(b"domain");
        mac.update_field(b"field");
        let got = mac.finish();

        let mut reference = Hmac::<Sha256>::new_from_slice(&key).unwrap();
        reference.update(b"domain");
        reference.update(&5u64.to_le_bytes());
        reference.update(b"field");
        let want: [u8; MAC_LEN] = reference.finalize().into_bytes().into();
        assert_eq!(got, want);

        let mut mac = HeaderMac::new(&key);
        mac.update(b"domain");
        mac.update_field(b"field");
        assert!(mac.verify(&want));

        let mut mac = HeaderMac::new(&[0x5b; KEY_LEN]);
        mac.update(b"domain");
        mac.update_field(b"field");
        assert!(!mac.verify(&want));
    }

    #[test]
    fn adjacent_fields_cannot_be_confused() {
        let render = |left: &[u8], right: &[u8]| {
            let mut mac = HeaderMac::new(&[0u8; KEY_LEN]);
            mac.update_field(left);
            mac.update_field(right);
            mac.finish()
        };
        assert_ne!(render(b"ab", b"c"), render(b"a", b"bc"));
    }

    #[test]
    fn the_aead_binds_its_key_its_nonce_and_its_aad() {
        let cipher = SessionCipher::new(&[7u8; KEY_LEN]);
        let nonce = [4u8; NONCE_LEN];
        let sealed = cipher.seal(&nonce, b"wallet-a", buffer(b"payload"));
        assert_eq!(sealed.len(), b"payload".len() + TAG_LEN);
        assert_eq!(cipher.open(&nonce, b"wallet-a", &sealed).unwrap().as_slice(), b"payload");
        assert!(cipher.open(&nonce, b"wallet-b", &sealed).is_none());
        assert!(cipher.open(&[5u8; NONCE_LEN], b"wallet-a", &sealed).is_none());
        assert!(SessionCipher::new(&[9u8; KEY_LEN]).open(&nonce, b"wallet-a", &sealed).is_none());
    }

    #[test]
    #[should_panic(expected = "the plaintext has no room for the tag")]
    fn a_plaintext_without_room_for_the_tag_is_refused() {
        let cipher = SessionCipher::new(&[7u8; KEY_LEN]);
        cipher.seal(&[4u8; NONCE_LEN], b"wallet-a", Zeroizing::new(Vec::new()));
    }

    #[test]
    fn a_differing_commitment_is_a_wrong_password() {
        let keys = combine_factors(&master(1), &[2u8; KEY_LEN], &SALT, WALLET_ID);
        keys.check_commitment(&keys.commitment).unwrap();
        let mut other = keys.commitment;
        *other.last_mut().unwrap() ^= 1;
        assert!(matches!(keys.check_commitment(&other), Err(VaultError::WrongPassword)));
    }

    #[test]
    fn the_session_cipher_password_keys_and_header_mac_redact() {
        assert_eq!(
            format!("{:?}", SessionCipher::new(&[1u8; KEY_LEN])),
            "SessionCipher(<redacted>)"
        );
        let keys = combine_factors(&master(1), &[2u8; KEY_LEN], &SALT, WALLET_ID);
        let rendered = format!("{keys:?}");
        assert_eq!(rendered, "PasswordKeys(<redacted>)");
        assert!(!rendered.contains(&hex::encode(*keys.aead_key)));
        assert_eq!(format!("{:?}", HeaderMac::new(&[1u8; KEY_LEN])), "HeaderMac(<in progress>)");
    }

    #[test]
    fn the_hkdf_info_strings_are_pinned() {
        assert_eq!(AEAD_INFO, b"jelly-vault/v3/aead");
        assert_eq!(HMAC_INFO, b"jelly-vault/v3/hmac");
        assert_eq!(COMMIT_INFO, b"jelly-vault/v3/commit");
    }
}
