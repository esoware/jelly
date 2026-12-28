use aes::Aes128;
use ctr::Ctr128BE;
use ctr::cipher::{KeyIvInit as _, StreamCipher as _};
use jelly_core::{KeyError, SecretText};
use serde::Deserialize;
use sha2::Sha256;
use sha3::{Digest as _, Keccak256};
use subtle::ConstantTimeEq as _;
use zeroize::Zeroizing;

use crate::secp256k1::Secp256k1Key;
use crate::secret_hex::hex_body;

/// geth's default needs 256 MiB, so 1 GiB fits any real document.
const MAX_SCRYPT_MEMORY_BYTES: u64 = 1 << 30;

/// The memory cap alone allows `n = 2, r = p = 65536`, hours of work the scrypt crate
/// can't refuse because its `r * p` overflows first.
const MAX_SCRYPT_WORK_BYTES: u64 = 1 << 30;

/// Covers SHA-256's padding and HMAC's outer hash.
const HMAC_OVERHEAD_BYTES: u64 = 128;

const MAX_PBKDF2_ROUNDS: u64 = 10_000_000;

const PBKDF2_BLOCK_BYTES: usize = 32;

const MAX_DERIVED_KEY_BYTES: usize = 1024;

type Aes128Ctr = Ctr128BE<Aes128>;

#[derive(Deserialize)]
struct Document {
    version: u32,
    #[serde(alias = "Crypto")]
    crypto: Crypto,
    address: Option<String>,
}

#[derive(Deserialize)]
struct Crypto {
    cipher: String,
    cipherparams: CipherParams,
    ciphertext: String,
    kdf: String,
    kdfparams: serde_json::Value,
    mac: String,
}

#[derive(Deserialize)]
struct CipherParams {
    iv: String,
}

#[derive(Deserialize)]
struct ScryptParams {
    dklen: usize,
    n: u64,
    r: u32,
    p: u32,
    salt: String,
}

#[derive(Deserialize)]
struct Pbkdf2Params {
    dklen: usize,
    c: u32,
    prf: Option<String>,
    salt: String,
}

pub(crate) fn is_keystore_v3(input: &str) -> bool {
    let trimmed = input.trim_start();
    trimmed.starts_with('{') && (trimmed.contains("\"crypto\"") || trimmed.contains("\"Crypto\""))
}

/// A MAC mismatch is [`KeyError::WrongPassword`] even for a tampered file, since the MAC
/// can't tell the two apart.
pub(crate) fn decrypt_keystore_v3(
    json: &str,
    password: &SecretText,
) -> Result<Secp256k1Key, KeyError> {
    let document: Document = serde_json::from_str(json).map_err(|_| KeyError::KeystoreMalformed)?;
    if document.version != 3 {
        return Err(KeyError::KeystoreVersion { version: document.version });
    }
    let crypto = &document.crypto;
    if !crypto.cipher.eq_ignore_ascii_case("aes-128-ctr") {
        return Err(KeyError::KeystoreUnsupported);
    }

    let iv: [u8; 16] = unhex(&crypto.cipherparams.iv)?
        .as_slice()
        .try_into()
        .map_err(|_| KeyError::KeystoreParams)?;
    let ciphertext = unhex(&crypto.ciphertext)?;
    let mac = unhex(&crypto.mac)?;

    let derived = derive_key(&crypto.kdf, &crypto.kdfparams, password)?;
    let mut hasher = Keccak256::new();
    hasher.update(&derived[16..32]);
    hasher.update(&ciphertext);
    let computed = hasher.finalize();
    if computed.as_slice().ct_eq(mac.as_slice()).unwrap_u8() != 1 {
        return Err(KeyError::WrongPassword);
    }

    let aes_key = derived.first_chunk::<16>().expect("the derived key is at least 32 bytes");
    let mut plain = Zeroizing::new(ciphertext);
    Aes128Ctr::new(aes_key.into(), (&iv).into()).apply_keystream(&mut plain);

    if is_phrase(&plain) {
        return Err(KeyError::SeedPhrase);
    }
    let mut secret = Zeroizing::new([0u8; 32]);
    // Before go-ethereum 7cc6b801e0 (September 2016), geth left out a key's leading zero bytes.
    // A shorter payload may be no key, such as the Ledger path TRON's wallet-cli stores.
    if !(30..=secret.len()).contains(&plain.len()) {
        return Err(KeyError::InvalidKeyLength { got: plain.len() });
    }
    let leading_zeros = secret.len() - plain.len();
    secret[leading_zeros..].copy_from_slice(&plain);
    let key = Secp256k1Key::from_secret_bytes(&secret)?;

    // Optional, but a well-formed one must match the key.
    if let Some(claimed) = document.address.as_deref().map(hex_body)
        && claimed.len() == 40
        && !claimed.eq_ignore_ascii_case(&hex::encode(key.keccak_address()))
    {
        return Err(KeyError::KeystoreAddressMismatch);
    }
    Ok(key)
}

/// Trust Wallet and TRON's wallet-cli store a phrase the way they store a key. Some files end it
/// with a zero byte.
fn is_phrase(payload: &[u8]) -> bool {
    let text = payload.strip_suffix(&[0]).unwrap_or(payload);
    text.contains(&b' ') && text.iter().all(|&byte| byte == b' ' || byte.is_ascii_lowercase())
}

fn derive_key(
    kdf: &str,
    params: &serde_json::Value,
    password: &SecretText,
) -> Result<Zeroizing<Vec<u8>>, KeyError> {
    if kdf.eq_ignore_ascii_case("scrypt") {
        ScryptParams::deserialize(params).map_err(|_| KeyError::KeystoreMalformed)?.derive(password)
    } else if kdf.eq_ignore_ascii_case("pbkdf2") {
        Pbkdf2Params::deserialize(params).map_err(|_| KeyError::KeystoreMalformed)?.derive(password)
    } else {
        Err(KeyError::KeystoreUnsupported)
    }
}

impl ScryptParams {
    fn derive(&self, password: &SecretText) -> Result<Zeroizing<Vec<u8>>, KeyError> {
        check_derived_key_length(self.dklen)?;
        let salt = unhex(&self.salt)?;
        if !self.n.is_power_of_two() || self.n < 2 {
            return Err(KeyError::KeystoreParams);
        }
        if self.r == 0 || self.p == 0 {
            return Err(KeyError::KeystoreParams);
        }
        let memory_bytes = 128u64.saturating_mul(self.n).saturating_mul(u64::from(self.r));
        if memory_bytes > MAX_SCRYPT_MEMORY_BYTES {
            return Err(KeyError::KeystoreParams);
        }
        let mixed_bytes = memory_bytes.saturating_mul(u64::from(self.p));
        if mixed_bytes > MAX_SCRYPT_WORK_BYTES {
            return Err(KeyError::KeystoreParams);
        }
        // RFC 7914 section 6: the first PBKDF2 pass hashes the salt once per 32 bytes of the
        // `128 * r * p` block, and the last hashes the block once per 32 bytes of the key.
        let block_bytes = mixed_bytes / self.n;
        let salt_passes = block_bytes / PBKDF2_BLOCK_BYTES as u64;
        let block_passes = self.dklen.div_ceil(PBKDF2_BLOCK_BYTES) as u64;
        let hashed_bytes = salt_passes
            .saturating_mul(salt.len() as u64 + HMAC_OVERHEAD_BYTES)
            .saturating_add(block_passes * block_bytes);
        if hashed_bytes > MAX_SCRYPT_WORK_BYTES {
            return Err(KeyError::KeystoreParams);
        }
        let log_n =
            u8::try_from(self.n.trailing_zeros()).expect("a u64 has at most 64 trailing zeros");
        let params =
            scrypt::Params::new(log_n, self.r, self.p).map_err(|_| KeyError::KeystoreParams)?;
        let mut derived = Zeroizing::new(vec![0u8; self.dklen]);
        password
            .with_str(|text| scrypt::scrypt(text.as_bytes(), &salt, &params, &mut derived))
            .map_err(|_| KeyError::KeystoreParams)?;
        Ok(derived)
    }
}

impl Pbkdf2Params {
    fn derive(&self, password: &SecretText) -> Result<Zeroizing<Vec<u8>>, KeyError> {
        check_derived_key_length(self.dklen)?;
        let salt = unhex(&self.salt)?;
        match self.prf.as_deref() {
            None => {}
            Some(prf) if prf.eq_ignore_ascii_case("hmac-sha256") => {}
            Some(_) => return Err(KeyError::KeystoreUnsupported),
        }
        let blocks = self.dklen.div_ceil(PBKDF2_BLOCK_BYTES) as u64;
        if self.c == 0 || u64::from(self.c) * blocks > MAX_PBKDF2_ROUNDS {
            return Err(KeyError::KeystoreParams);
        }
        let mut derived = Zeroizing::new(vec![0u8; self.dklen]);
        password.with_str(|text| {
            pbkdf2::pbkdf2_hmac::<Sha256>(text.as_bytes(), &salt, self.c, &mut derived);
        });
        Ok(derived)
    }
}

/// The MAC covers `dk[16..32]`, so a shorter derived key is unusable.
const fn check_derived_key_length(length: usize) -> Result<(), KeyError> {
    if length < 32 || length > MAX_DERIVED_KEY_BYTES {
        return Err(KeyError::KeystoreParams);
    }
    Ok(())
}

fn unhex(text: &str) -> Result<Vec<u8>, KeyError> {
    hex::decode(hex_body(text)).map_err(|_| KeyError::KeystoreMalformed)
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    use jelly_core::test_util::{MARKER, assert_redacted};
    use serde::Deserialize;

    use super::*;

    const VECTORS_JSON: &str = include_str!("../tests/vectors/keystore_v3.json");

    #[derive(Deserialize)]
    struct Vectors {
        password: String,
        secret: String,
        address: String,
        pbkdf2: String,
        scrypt: String,
    }

    fn vectors() -> Vectors {
        serde_json::from_str(VECTORS_JSON).expect("the vector file parses")
    }

    fn secret_text(text: &str) -> SecretText {
        SecretText::new(text.to_owned())
    }

    #[test]
    fn both_published_kdf_vectors_decrypt_to_their_secret() {
        let suite = vectors();
        for document in [&suite.pbkdf2, &suite.scrypt] {
            let key =
                decrypt_keystore_v3(document, &secret_text(&suite.password)).expect("decrypt");
            assert_eq!(key.with_secret_bytes(|secret| hex::encode(secret)), suite.secret);
        }
    }

    #[test]
    fn a_wrong_password_and_tampering_are_the_same_answer() {
        let suite = vectors();
        assert!(matches!(
            decrypt_keystore_v3(&suite.pbkdf2, &secret_text("not the password")),
            Err(KeyError::WrongPassword)
        ));
        assert!(matches!(
            decrypt_keystore_v3(&suite.pbkdf2, &secret_text("")),
            Err(KeyError::WrongPassword)
        ));

        let flipped_ciphertext = suite.pbkdf2.replace(
            "5318b4d5bcd28de64ee5559e671353e16f075ecae9f99c7a79a38af5f869aa46",
            "5318b4d5bcd28de64ee5559e671353e16f075ecae9f99c7a79a38af5f869aa47",
        );
        let flipped_mac = suite.pbkdf2.replace(
            "517ead924a9d0dc3124507e3393d175ce3ff7c1e96529c6c555ce9e51205e9b2",
            "517ead924a9d0dc3124507e3393d175ce3ff7c1e96529c6c555ce9e51205e9b3",
        );
        for document in [&flipped_ciphertext, &flipped_mac] {
            assert_ne!(document, &suite.pbkdf2, "the replacement matched something");
            assert!(matches!(
                decrypt_keystore_v3(document, &secret_text(&suite.password)),
                Err(KeyError::WrongPassword)
            ));
        }
    }

    #[test]
    fn detection_reads_the_shape_alone() {
        let suite = vectors();
        assert!(is_keystore_v3(&suite.pbkdf2));
        assert!(is_keystore_v3(&suite.scrypt));
        assert!(is_keystore_v3(&format!("  \n{}", suite.pbkdf2)));
        assert!(!is_keystore_v3("[1,2,3]"));
        assert!(!is_keystore_v3(r#"{"version":3}"#));
    }

    #[test]
    fn the_address_field_must_match_the_key() {
        let suite = vectors();
        let matching = suite
            .pbkdf2
            .replace(r#""version":3"#, &format!(r#""address":"{}","version":3"#, suite.address));
        decrypt_keystore_v3(&matching, &secret_text(&suite.password)).unwrap();

        let wrong = suite.pbkdf2.replace(
            r#""version":3"#,
            r#""address":"0000000000000000000000000000000000000000","version":3"#,
        );
        assert!(matches!(
            decrypt_keystore_v3(&wrong, &secret_text(&suite.password)),
            Err(KeyError::KeystoreAddressMismatch)
        ));
    }

    #[test]
    fn malformed_documents_are_rejected() {
        let suite = vectors();
        let cases = [
            (
                KeyError::KeystoreVersion { version: 1 },
                vec![suite.pbkdf2.replace(r#""version":3"#, r#""version":1"#)],
            ),
            (
                KeyError::KeystoreUnsupported,
                vec![
                    suite.pbkdf2.replace("aes-128-ctr", "aes-256-cbc"),
                    suite.pbkdf2.replace(r#""kdf":"pbkdf2""#, r#""kdf":"argon2id""#),
                    suite.pbkdf2.replace("hmac-sha256", "hmac-sha512"),
                ],
            ),
            (
                KeyError::KeystoreMalformed,
                vec![
                    suite.pbkdf2.replace("6087dab2f9fdbbfaddc31a909735c1e6", "zzzz"),
                    String::from(r#"{"version":3}"#),
                    String::from("{\"crypto\": "),
                ],
            ),
            (
                KeyError::KeystoreParams,
                vec![
                    suite.pbkdf2.replace(r#""dklen":32"#, r#""dklen":16"#),
                    suite.pbkdf2.replace(r#""c":262144"#, r#""c":4000000000"#),
                    suite.scrypt.replace(r#""n":262144"#, r#""n":1099511627776"#),
                    suite.scrypt.replace(r#""n":262144"#, r#""n":262143"#),
                    // Within the memory cap but about a terabyte of work.
                    suite
                        .scrypt
                        .replace(r#""n":262144"#, r#""n":2"#)
                        .replace(r#""r":1"#, r#""r":65536"#)
                        .replace(r#""p":8"#, r#""p":65536"#),
                    // A long derived key multiplies the rounds.
                    suite
                        .pbkdf2
                        .replace(r#""c":262144"#, r#""c":9000000"#)
                        .replace(r#""dklen":32"#, r#""dklen":1024"#),
                ],
            ),
        ];
        for (expected, documents) in cases {
            for document in documents {
                let error = decrypt_keystore_v3(&document, &secret_text(&suite.password))
                    .expect_err("the case is rejected");
                assert_eq!(error.to_string(), expected.to_string(), "{document}");
            }
        }
    }

    #[test]
    fn a_rejected_keystore_never_leaks_its_password_or_body() {
        let document = format!(
            "{{\"crypto\":{{\"cipher\":\"aes-128-ctr\",\"cipherparams\":{{\"iv\":\"{MARKER}\"}},\"ciphertext\":\"00\",\"kdf\":\"pbkdf2\",\"kdfparams\":{{}},\"mac\":\"00\"}},\"version\":3}}"
        );
        let error = decrypt_keystore_v3(&document, &secret_text(MARKER)).expect_err("rejected");
        assert_redacted("decrypt_keystore_v3", &document, &error);
        assert_redacted("decrypt_keystore_v3", MARKER, &error);
    }

    #[test]
    fn a_capitalized_crypto_key_is_accepted() {
        let suite = vectors();
        let capitalized = suite.pbkdf2.replace(r#""crypto":"#, r#""Crypto":"#);
        assert!(is_keystore_v3(&capitalized));
        let key =
            decrypt_keystore_v3(&capitalized, &secret_text(&suite.password)).expect("decrypt");
        assert_eq!(key.with_secret_bytes(|secret| hex::encode(secret)), suite.secret);
    }

    /// geth's `31_byte_key` vector.
    #[test]
    fn bug_a_geth_key_file_without_the_leading_zero_byte_decrypts() {
        let document = r#"{
            "crypto": {
                "cipher": "aes-128-ctr",
                "cipherparams": {"iv": "e0c41130a323adc1446fc82f724bca2f"},
                "ciphertext": "9517cd5bdbe69076f9bf5057248c6c050141e970efa36ce53692d5d59a3984",
                "kdf": "scrypt",
                "kdfparams": {
                    "dklen": 32,
                    "n": 2,
                    "r": 8,
                    "p": 1,
                    "salt": "711f816911c92d649fb4c84b047915679933555030b3552c1212609b38208c63"
                },
                "mac": "d5e116151c6aa71470e67a7d42c9620c75c4d23229847dcc127794f0732b0db5"
            },
            "id": "fecfc4ce-e956-48fd-953b-30f8b52ed66c",
            "version": 3
        }"#;
        let key = decrypt_keystore_v3(document, &secret_text("foo"))
            .expect("the 31 bytes are the key without its leading zero");
        assert_eq!(
            key.with_secret_bytes(|secret| hex::encode(secret)),
            "00fa7b3db73dc7dfdf8c5fbdb796d741e4488628c41fc4febd9160a866ba0f35"
        );
    }

    /// From wallet-core's `livepeer.json`, at geth's default cost, and `web3j.json`, whose `p` is 6
    /// and whose password isn't ASCII.
    #[test]
    fn key_files_other_wallets_wrote_decrypt() {
        const LIVEPEER: &str = r#"{"address":"21afa19812bbce1372ef0e482ff0b7c9fedd6efa","crypto":{"cipher":"aes-128-ctr","ciphertext":"4913feba8deb14512c761323e649d1b3ce721b54cdafa39afcbf5ded53440a1b","cipherparams":{"iv":"66f1c3c0e4a3165439b12ba6034b2d52"},"kdf":"scrypt","kdfparams":{"dklen":32,"n":262144,"p":1,"r":8,"salt":"98e6d03113d0e09a4d189973fd6e95009922e7d2a19202faf9581500d79154d0"},"mac":"9033a49a684613c808cf9368b9cfb5ad766c8f892b926abf0f1a23a185b1b952"},"id":"70ea3601-ee21-4e94-a7e4-66255a987d22","version":3}"#;
        const WEB3J: &str = r#"{"address":"34bae2218c254ed190c0f5b1dd4323aee8e7da09","id":"86066d8c-8dba-4d81-afd4-934e2a2b72a2","version":3,"crypto":{"cipher":"aes-128-ctr","cipherparams":{"iv":"a4976ad73057007ad788d1f792db851d"},"ciphertext":"5e4458d69964172c492616b751d6589b4ad7da4217dcfccecc3f4e515a934bb8","kdf":"scrypt","kdfparams":{"dklen":32,"n":4096,"p":6,"r":8,"salt":"24c72d92bf88a4f7c7b3f5e3cb3620714d71fceabbb0bc6099f50c6d5d898e7c"},"mac":"c15e3035ddcaca766dfc56648978d33e94d3c57d4a5e13fcf8b5f8dbb0902900"}}"#;
        const WEB3J_PASSWORD_HEX: &str = "2d6eefbfbd4622efbfbdefbfbd516718efbfbdefbfbdefbfbdefbfbd59efbfbd30efbfbdefbfbd3a4348efbfbd2aefbfbdefbfbd49efbfbd27efbfbd0638efbfbdefbfbdefbfbd4cefbfbd6befbfbdefbfbd6defbfbdefbfbd63efbfbd5aefbfbd61262b70efbfbdefbfbdefbfbdefbfbdefbfbdc7aa373163417cefbfbdefbfbdefbfbd44efbfbdefbfbd1d10efbfbdefbfbdefbfbd61dc9e5b124befbfbd11efbfbdefbfbd2fefbfbdefbfbd3d7c574868efbfbdefbfbdefbfbd37043b7b5c1a436471592f02efbfbd18efbfbdefbfbd2befbfbdefbfbd7218efbfbd6a68efbfbdcb8e5f3328773ec48174efbfbd67efbfbdefbfbdefbfbdefbfbdefbfbd2a31efbfbd7f60efbfbdd884efbfbd57efbfbd25efbfbd590459efbfbd37efbfbd2bdca20fefbfbdefbfbdefbfbdefbfbd39450113efbfbdefbfbdefbfbd454671efbfbdefbfbdd49fefbfbd47efbfbdefbfbdefbfbdefbfbd00efbfbdefbfbdefbfbdefbfbd05203f4c17712defbfbd7bd1bbdc967902efbfbdc98a77efbfbd707a36efbfbd12efbfbdefbfbd57c78cefbfbdefbfbdefbfbd10efbfbdefbfbdefbfbde1a1bb08efbfbdefbfbd26efbfbdefbfbd58efbfbdefbfbdc4b1efbfbd295fefbfbd0eefbfbdefbfbdefbfbd0e6eefbfbd";
        let web3j_password = hex::decode(WEB3J_PASSWORD_HEX).expect("the password is hex");
        let web3j_password = String::from_utf8(web3j_password).expect("the password is text");
        for (document, password, secret) in [
            (
                LIVEPEER,
                "Radchenko",
                "09b4379d9a41a71d94ee36357bccb4d77b45e7fd9307e2c0f673dd54c0558c73",
            ),
            (
                WEB3J,
                web3j_password.as_str(),
                "043c5429c7872502531708ec0d821c711691402caf37ef7ba78a8c506f10653b",
            ),
        ] {
            let key = decrypt_keystore_v3(document, &secret_text(password)).expect("decrypt");
            assert_eq!(key.with_secret_bytes(|bytes| hex::encode(bytes)), secret);
        }
    }

    /// From wallet-core's `legacy-mnemonic.json`.
    #[test]
    fn bug_a_key_file_that_holds_a_phrase_is_named_a_seed_phrase() {
        const LEGACY_MNEMONIC: &str = r#"{"id":"629aad29-0b22-488e-a0e7-b4219d4f311c","crypto":{"ciphertext":"64b5b416bb2bef882eb7cc63ed92c064e53c818ec46351e07ac140e5ba871596f1595fe6cad8333147fe68c031ba001b79b64dd1edd513043134217b7ffe1903ca23b1fbe823671827e3b2dff69bbd448d9cb79a3321ec8801f2a995","cipherparams":{"iv":"7aaf7eb6f4b0e7d995e8eac67e4d52eb"},"kdf":"scrypt","kdfparams":{"r":8,"p":6,"n":4096,"dklen":32,"salt":"80132842c6cde8f9d04582932ef92c3cad3ba6b41e1296ef681692372886db86"},"mac":"01816d0a5c31cd03b644f2d756ac8167c2498808040cbace8c35c46dcf06b7a1","cipher":"aes-128-ctr"},"type":"mnemonic","version":3}"#;
        let refused = decrypt_keystore_v3(LEGACY_MNEMONIC, &secret_text("password"));
        assert!(matches!(refused, Err(KeyError::SeedPhrase)), "{refused:?}");
    }

    /// TRON wallets write either spelling of a TRON address, and neither is a bare EVM one.
    #[test]
    fn a_tron_key_files_address_is_no_mismatch() {
        let suite = vectors();
        for address in
            ["TQLCsShbQNXMTVCjprY64qZmEA4rBarpQp", "41f0cc5a2b8d4e7f9c1a3b5d7e9f0a2c4b6d8e0f12"]
        {
            let document = suite
                .pbkdf2
                .replace(r#""version":3"#, &format!(r#""address":"{address}","version":3"#));
            decrypt_keystore_v3(&document, &secret_text(&suite.password)).unwrap_or_else(|error| {
                panic!("{address}: {error}");
            });
        }
    }

    fn sealed(payload: &[u8], password: &SecretText) -> String {
        let params = serde_json::json!({"dklen": 32, "n": 2, "r": 8, "p": 1, "salt": "00"});
        let derived = derive_key("scrypt", &params, password).unwrap();
        let mut ciphertext = payload.to_vec();
        let aes_key = derived.first_chunk::<16>().unwrap();
        Aes128Ctr::new(aes_key.into(), (&[0u8; 16]).into()).apply_keystream(&mut ciphertext);
        let mac = Keccak256::new().chain_update(&derived[16..32]).chain_update(&ciphertext);
        let crypto = serde_json::json!({
            "cipher": "aes-128-ctr",
            "cipherparams": {"iv": "00".repeat(16)},
            "ciphertext": hex::encode(&ciphertext),
            "kdf": "scrypt",
            "kdfparams": params,
            "mac": hex::encode(mac.finalize()),
        });
        serde_json::json!({"crypto": crypto, "version": 3}).to_string()
    }

    #[test]
    fn only_a_payload_short_by_a_leading_zero_or_two_is_padded_to_a_key() {
        let password = secret_text("foo");
        for length in [17, 29, 33] {
            let refused = decrypt_keystore_v3(&sealed(&vec![0x6d; length], &password), &password);
            assert!(
                matches!(refused, Err(KeyError::InvalidKeyLength { got }) if got == length),
                "{length} bytes: {refused:?}"
            );
        }
        for length in 30..=32 {
            let key = decrypt_keystore_v3(&sealed(&vec![0x6d; length], &password), &password)
                .expect("the payload is a key");
            let expected = "00".repeat(32 - length) + &"6d".repeat(length);
            assert_eq!(key.with_secret_bytes(|secret| hex::encode(secret)), expected);
        }
    }

    #[test]
    fn bug_a_long_salt_cannot_stretch_the_scrypt_work_past_its_cap() {
        let suite = vectors();
        // 2^22 passes over a salt of 2^18 bytes.
        let document = suite
            .scrypt
            .replace(r#""n":262144"#, r#""n":2"#)
            .replace(r#""p":8"#, r#""p":1048576"#)
            .replace(
                "ab0c7876052600dd703518d6fc3fe8984592145b591fc8fb5c6d43190334ba19",
                &"00".repeat(1 << 18),
            );
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || {
            sender.send(decrypt_keystore_v3(&document, &secret_text(&suite.password)))
        });
        let outcome = receiver
            .recv_timeout(Duration::from_secs(5))
            .expect("a terabyte of work is refused before it starts");
        assert!(matches!(outcome, Err(KeyError::KeystoreParams)), "{outcome:?}");
    }
}
