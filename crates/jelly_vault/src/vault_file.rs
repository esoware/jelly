//! `header_tag` covers the parsed values, not the JSON text, so reformatting doesn't break
//! it. Covering the KDF parameters blocks a downgrade.
//!
//! Algorithm names are checked though only one value is ever written, so a later version can
//! add another.

use hmac::{Hmac, KeyInit as _, Mac as _};
use jelly_core::random_bytes;
use secrecy::ExposeSecret as _;
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use zeroize::Zeroizing;

use crate::error::VaultError;
use crate::kdf::{ARGON2_VERSION, Argon2Params, KDF_SALT_LEN};
use crate::keys::{
    COMMITMENT_LEN, Derivation, HKDF_SALT_LEN, KEY_LEN, NONCE_LEN, SessionCipher, SessionKeys,
    TAG_LEN, length_prefix,
};

const FORMAT_VERSION: u32 = 3;

const MAC_LEN: usize = 32;

const MAGIC: &str = "jelly-vault";

const KDF_ALGORITHM: &str = "argon2id";
const AEAD_ALGORITHM: &str = "xchacha20poly1305";
const HKDF_HASH: &str = "sha256";

// Disk format. Changing one bricks every existing vault.
const AAD_DOMAIN: &[u8] = b"jelly-vault/v3/aad";
const MAC_DOMAIN: &[u8] = b"jelly-vault/v3/header";

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct KdfBlock {
    algorithm: String,
    version: u32,
    m_cost_kib: u32,
    t_cost: u32,
    p_cost: u32,
    #[serde(with = "hex")]
    salt: [u8; KDF_SALT_LEN],
}

impl KdfBlock {
    const fn params(&self) -> Argon2Params {
        Argon2Params { m_cost_kib: self.m_cost_kib, t_cost: self.t_cost, p_cost: self.p_cost }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct HkdfBlock {
    hash: String,
    #[serde(with = "hex")]
    salt: [u8; HKDF_SALT_LEN],
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct AeadBlock {
    algorithm: String,
    #[serde(with = "hex")]
    nonce: [u8; NONCE_LEN],
}

/// Holds no secrets, so `Debug` is safe.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct VaultFile {
    magic: String,
    format_version: u32,
    pub(crate) wallet_id: String,
    kdf: KdfBlock,
    hkdf: HkdfBlock,
    aead: AeadBlock,
    #[serde(with = "hex")]
    pub(crate) commitment: [u8; COMMITMENT_LEN],
    #[serde(with = "hex")]
    ciphertext: Vec<u8>,
    #[serde(with = "hex")]
    header_tag: [u8; MAC_LEN],
}

impl VaultFile {
    pub(crate) fn seal(
        wallet_id: &str,
        keys: &SessionKeys,
        plaintext: Zeroizing<Vec<u8>>,
    ) -> Result<Self, VaultError> {
        let nonce = *random_bytes::<NONCE_LEN>()?;
        let ciphertext = keys.cipher.seal(&nonce, &associated_data(wallet_id), plaintext);
        Ok(Self::build(
            wallet_id,
            &keys.derivation,
            nonce,
            keys.commitment,
            ciphertext,
            keys.mac_key.expose_secret(),
        ))
    }

    fn build(
        wallet_id: &str,
        derivation: &Derivation,
        nonce: [u8; NONCE_LEN],
        commitment: [u8; COMMITMENT_LEN],
        ciphertext: Vec<u8>,
        mac_key: &[u8; KEY_LEN],
    ) -> Self {
        let Derivation { kdf_params, kdf_salt, hkdf_salt } = *derivation;
        let mut file = Self {
            magic: MAGIC.to_owned(),
            format_version: FORMAT_VERSION,
            wallet_id: wallet_id.to_owned(),
            kdf: KdfBlock {
                algorithm: KDF_ALGORITHM.to_owned(),
                version: u32::from(ARGON2_VERSION),
                m_cost_kib: kdf_params.m_cost_kib,
                t_cost: kdf_params.t_cost,
                p_cost: kdf_params.p_cost,
                salt: kdf_salt,
            },
            hkdf: HkdfBlock { hash: HKDF_HASH.to_owned(), salt: hkdf_salt },
            aead: AeadBlock { algorithm: AEAD_ALGORITHM.to_owned(), nonce },
            commitment,
            ciphertext,
            header_tag: [0u8; MAC_LEN],
        };
        file.stamp(mac_key);
        file
    }

    pub(crate) const fn derivation(&self) -> Derivation {
        Derivation {
            kdf_params: self.kdf.params(),
            kdf_salt: self.kdf.salt,
            hkdf_salt: self.hkdf.salt,
        }
    }

    /// Call only after the commitment check, so a failure means corruption.
    pub(crate) fn open(&self, cipher: &SessionCipher) -> Result<Zeroizing<Vec<u8>>, VaultError> {
        cipher
            .open(&self.aead.nonce, &associated_data(&self.wallet_id), &self.ciphertext)
            .ok_or_else(|| VaultError::corrupt("the ciphertext doesn't open under a proven key"))
    }

    pub(crate) fn stamp(&mut self, mac_key: &[u8; KEY_LEN]) {
        self.header_tag = self.mac(mac_key).finalize().into_bytes().into();
    }

    /// `verify_slice` compares in constant time.
    pub(crate) fn verify_integrity(&self, mac_key: &[u8; KEY_LEN]) -> Result<(), VaultError> {
        self.mac(mac_key)
            .verify_slice(&self.header_tag)
            .map_err(|_| VaultError::corrupt("the header integrity tag doesn't verify"))
    }

    fn mac(&self, mac_key: &[u8; KEY_LEN]) -> Hmac<Sha256> {
        let mut mac =
            Hmac::<Sha256>::new_from_slice(mac_key).expect("HMAC takes a key of any length");
        mac.update(MAC_DOMAIN);
        update_field(&mut mac, self.magic.as_bytes());
        mac.update(&self.format_version.to_le_bytes());
        update_field(&mut mac, self.wallet_id.as_bytes());
        update_field(&mut mac, self.kdf.algorithm.as_bytes());
        mac.update(&self.kdf.version.to_le_bytes());
        mac.update(&self.kdf.m_cost_kib.to_le_bytes());
        mac.update(&self.kdf.t_cost.to_le_bytes());
        mac.update(&self.kdf.p_cost.to_le_bytes());
        update_field(&mut mac, &self.kdf.salt);
        update_field(&mut mac, self.hkdf.hash.as_bytes());
        update_field(&mut mac, &self.hkdf.salt);
        update_field(&mut mac, self.aead.algorithm.as_bytes());
        update_field(&mut mac, &self.aead.nonce);
        update_field(&mut mac, &self.commitment);
        update_field(&mut mac, &self.ciphertext);
        mac
    }

    pub(crate) fn parse(bytes: &[u8]) -> Result<Self, VaultError> {
        let file: Self = serde_json::from_slice(bytes)?;

        if file.magic != MAGIC {
            return Err(VaultError::corrupt("the file magic is wrong"));
        }
        if file.format_version != FORMAT_VERSION {
            return Err(VaultError::UnsupportedVersion {
                found: file.format_version,
                supported: FORMAT_VERSION,
            });
        }
        if file.kdf.algorithm != KDF_ALGORITHM || file.kdf.version != u32::from(ARGON2_VERSION) {
            return Err(VaultError::corrupt("the kdf isn't argon2id v1.3"));
        }
        if file.hkdf.hash != HKDF_HASH {
            return Err(VaultError::corrupt("the hkdf hash isn't sha256"));
        }
        if file.aead.algorithm != AEAD_ALGORITHM {
            return Err(VaultError::corrupt("the aead isn't xchacha20poly1305"));
        }
        if file.ciphertext.len() < TAG_LEN {
            return Err(VaultError::corrupt("the ciphertext is shorter than its tag"));
        }
        file.kdf.params().check_minimum()?;
        Ok(file)
    }

    /// Pretty-printed for forensics on a backup.
    pub(crate) fn to_bytes(&self) -> Vec<u8> {
        serde_json::to_vec_pretty(self).expect("a vault file always serializes")
    }
}

fn update_field(mac: &mut Hmac<Sha256>, bytes: &[u8]) {
    mac.update(&length_prefix(bytes.len()));
    mac.update(bytes);
}

fn associated_data(wallet_id: &str) -> Vec<u8> {
    <[&[u8]]>::concat(&[
        AAD_DOMAIN,
        &FORMAT_VERSION.to_le_bytes(),
        &length_prefix(wallet_id.len()),
        wallet_id.as_bytes(),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAC_KEY: [u8; KEY_LEN] = [0x8a; KEY_LEN];
    const WALLET_ID: &str = "wallet-1";

    type Mutation = (&'static str, fn(&mut VaultFile));

    fn sample() -> VaultFile {
        let derivation = Derivation {
            kdf_params: Argon2Params::MINIMUM,
            kdf_salt: [7u8; KDF_SALT_LEN],
            hkdf_salt: [9u8; HKDF_SALT_LEN],
        };
        VaultFile::build(
            WALLET_ID,
            &derivation,
            [3u8; NONCE_LEN],
            [4u8; COMMITMENT_LEN],
            vec![0x5e; 64],
            &MAC_KEY,
        )
    }

    #[test]
    fn a_file_round_trips_through_json_and_verifies() {
        let file = sample();
        let parsed = VaultFile::parse(&file.to_bytes()).unwrap();
        parsed.verify_integrity(&MAC_KEY).unwrap();
        assert_eq!(parsed.magic, MAGIC);
        assert_eq!(parsed.format_version, FORMAT_VERSION);
        assert_eq!(parsed.wallet_id, WALLET_ID);
        assert_eq!(parsed.kdf.params(), Argon2Params::MINIMUM);
        assert_eq!(parsed.kdf.salt, [7u8; KDF_SALT_LEN]);
        assert_eq!(parsed.hkdf.salt, [9u8; HKDF_SALT_LEN]);
        assert_eq!(parsed.aead.nonce, [3u8; NONCE_LEN]);
        assert_eq!(parsed.commitment, [4u8; COMMITMENT_LEN]);
    }

    #[test]
    fn the_tag_ignores_json_formatting() {
        let file = sample();
        let compact = serde_json::to_vec(&file).unwrap();
        assert_ne!(compact, file.to_bytes());
        VaultFile::parse(&compact).unwrap().verify_integrity(&MAC_KEY).unwrap();
    }

    /// Re-stamping is the positive control, showing the tag caused each failure.
    #[test]
    fn every_field_is_covered_by_the_tag() {
        let cases: [Mutation; 15] = [
            ("magic", |file| file.magic.push('x')),
            ("format_version", |file| file.format_version = 4),
            ("wallet_id", |file| file.wallet_id.push('x')),
            ("kdf.algorithm", |file| file.kdf.algorithm.push('x')),
            ("kdf.version", |file| file.kdf.version = 0x10),
            ("kdf.m_cost_kib", |file| file.kdf.m_cost_kib += 1),
            ("kdf.t_cost", |file| file.kdf.t_cost += 1),
            ("kdf.p_cost", |file| file.kdf.p_cost += 1),
            ("kdf.salt", |file| file.kdf.salt[0] ^= 0xff),
            ("hkdf.hash", |file| file.hkdf.hash.push('x')),
            ("hkdf.salt", |file| file.hkdf.salt[0] ^= 0xff),
            ("aead.algorithm", |file| file.aead.algorithm.push('x')),
            ("aead.nonce", |file| file.aead.nonce[0] ^= 0xff),
            ("commitment", |file| file.commitment[0] ^= 0xff),
            ("ciphertext", |file| file.ciphertext[0] ^= 0x01),
        ];
        for (name, mutate) in cases {
            let mut file = sample();
            mutate(&mut file);
            assert!(
                matches!(file.verify_integrity(&MAC_KEY), Err(VaultError::Corrupt { .. })),
                "mutating {name} must fail the integrity check"
            );
            file.stamp(&MAC_KEY);
            file.verify_integrity(&MAC_KEY).unwrap();
        }
    }

    #[test]
    fn flipping_any_ciphertext_bit_is_caught() {
        let mut file = sample();
        for index in 0..file.ciphertext.len() {
            for bit in [0x01u8, 0x02, 0x04, 0x08, 0x10, 0x20, 0x40, 0x80] {
                file.ciphertext[index] ^= bit;
                assert!(
                    matches!(file.verify_integrity(&MAC_KEY), Err(VaultError::Corrupt { .. })),
                    "ciphertext byte {index} bit {bit:#04x} was not caught"
                );
                file.ciphertext[index] ^= bit;
            }
        }
        file.verify_integrity(&MAC_KEY).unwrap();
    }

    #[test]
    fn a_different_mac_key_never_verifies() {
        assert!(matches!(
            sample().verify_integrity(&[0x8b; KEY_LEN]),
            Err(VaultError::Corrupt { .. })
        ));
    }

    #[test]
    fn a_tagged_field_is_its_u64_le_length_then_its_bytes() {
        let mut framed = Hmac::<Sha256>::new_from_slice(&MAC_KEY).unwrap();
        update_field(&mut framed, b"field");
        let mut reference = Hmac::<Sha256>::new_from_slice(&MAC_KEY).unwrap();
        reference.update(&5u64.to_le_bytes());
        reference.update(b"field");
        assert_eq!(framed.finalize().into_bytes(), reference.finalize().into_bytes());
    }

    #[test]
    fn adjacent_tagged_fields_cannot_be_confused() {
        let render = |left: &[u8], right: &[u8]| {
            let mut mac = Hmac::<Sha256>::new_from_slice(&MAC_KEY).unwrap();
            update_field(&mut mac, left);
            update_field(&mut mac, right);
            mac.finalize().into_bytes()
        };
        assert_ne!(render(b"ab", b"c"), render(b"a", b"bc"));
    }

    #[test]
    fn parse_rejects_structural_defects() {
        assert!(matches!(VaultFile::parse(b"not json"), Err(VaultError::Malformed(_))));

        let cases: [Mutation; 5] = [
            ("magic", |file| file.magic = String::from("something-else")),
            ("kdf algorithm", |file| file.kdf.algorithm = String::from("pbkdf2")),
            ("kdf version", |file| file.kdf.version = 0x10),
            ("hkdf hash", |file| file.hkdf.hash = String::from("sha512")),
            ("aead algorithm", |file| file.aead.algorithm = String::from("aes")),
        ];
        for (name, mutate) in cases {
            let mut file = sample();
            mutate(&mut file);
            assert!(
                matches!(VaultFile::parse(&file.to_bytes()), Err(VaultError::Corrupt { .. })),
                "{name} must be rejected"
            );
        }

        let mut file = sample();
        file.ciphertext.truncate(4);
        assert!(matches!(VaultFile::parse(&file.to_bytes()), Err(VaultError::Corrupt { .. })));

        let mut file = sample();
        file.format_version = 99;
        assert!(matches!(
            VaultFile::parse(&file.to_bytes()),
            Err(VaultError::UnsupportedVersion { found: 99, supported: FORMAT_VERSION })
        ));
    }

    #[test]
    fn parse_rejects_hex_fields_of_the_wrong_width() {
        let bytes = sample().to_bytes();
        for (pointer, length) in [
            ("/kdf/salt", KDF_SALT_LEN),
            ("/hkdf/salt", HKDF_SALT_LEN),
            ("/aead/nonce", NONCE_LEN),
            ("/commitment", COMMITMENT_LEN),
            ("/header_tag", MAC_LEN),
        ] {
            let mut json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            *json.pointer_mut(pointer).unwrap() = serde_json::Value::from("aa".repeat(length - 1));
            assert!(
                matches!(
                    VaultFile::parse(&serde_json::to_vec(&json).unwrap()),
                    Err(VaultError::Malformed(_))
                ),
                "a short {pointer} must be refused"
            );
        }
    }

    #[test]
    fn parse_rejects_unknown_fields() {
        let mut json: serde_json::Value = serde_json::from_slice(&sample().to_bytes()).unwrap();
        json.as_object_mut().unwrap().insert(String::from("extra"), serde_json::Value::Null);
        assert!(matches!(
            VaultFile::parse(&serde_json::to_vec(&json).unwrap()),
            Err(VaultError::Malformed(_))
        ));
    }

    #[test]
    fn parse_rejects_kdf_parameters_below_the_floor() {
        for (field, params) in [
            ("m_cost_kib", Argon2Params::new(1_024, 3, 4)),
            ("t_cost", Argon2Params::new(262_144, 1, 4)),
            ("p_cost", Argon2Params::new(262_144, 3, 0)),
        ] {
            let mut file = sample();
            file.kdf.m_cost_kib = params.m_cost_kib();
            file.kdf.t_cost = params.t_cost();
            file.kdf.p_cost = params.p_cost();
            match VaultFile::parse(&file.to_bytes()) {
                Err(VaultError::WeakKdfParams { field: got }) => assert_eq!(got, field),
                other => panic!("expected weak parameters for {field}, got {other:?}"),
            }
        }
    }

    #[test]
    fn the_aad_opens_with_its_domain_and_binds_the_wallet_id() {
        assert_ne!(associated_data("ab"), associated_data("ba"));
        assert_ne!(associated_data("abc"), associated_data("ab"));
        assert!(associated_data("").starts_with(AAD_DOMAIN));
    }

    #[test]
    fn on_disk_constants_are_pinned() {
        assert_eq!(MAGIC, "jelly-vault");
        assert_eq!(FORMAT_VERSION, 3);
        assert_eq!(KDF_ALGORITHM, "argon2id");
        assert_eq!(AEAD_ALGORITHM, "xchacha20poly1305");
        assert_eq!(HKDF_HASH, "sha256");
        assert_eq!(AAD_DOMAIN, b"jelly-vault/v3/aad");
        assert_eq!(MAC_DOMAIN, b"jelly-vault/v3/header");
        assert_eq!(u32::from(ARGON2_VERSION), 19);
        assert_eq!((KDF_SALT_LEN, HKDF_SALT_LEN, NONCE_LEN), (16, 32, 24));
        assert_eq!((MAC_LEN, COMMITMENT_LEN, TAG_LEN), (32, 32, 16));
    }
}
