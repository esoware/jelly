use std::sync::Arc;

use jelly_vault::{
    Argon2Params, MasterKey, MasterKeyStore as _, Vault, VaultError,
    test_util::{FailingKeyStore, password},
};
use serde_json::Value;

use crate::common::{Forge, TEST_PASSWORD, WALLET_ID, filled};

type Mutation = (&'static str, fn(&mut Forge));

#[test]
fn tampering_with_any_field_never_reads_as_a_wrong_password() {
    let cases: [Mutation; 14] = [
        ("magic", |document| document.set("/magic", Value::from("jelly-vault-x"))),
        ("wallet_id", |document| document.set("/wallet_id", Value::from("some-other-wallet"))),
        ("kdf.algorithm", |document| document.set("/kdf/algorithm", Value::from("argon2i"))),
        ("kdf.version", |document| document.set("/kdf/version", Value::from(16u32))),
        ("kdf.m_cost_kib", |document| document.set("/kdf/m_cost_kib", Value::from(262_144u32))),
        ("kdf.t_cost", |document| document.set("/kdf/t_cost", Value::from(9u32))),
        ("kdf.p_cost", |document| document.set("/kdf/p_cost", Value::from(2u32))),
        ("kdf.salt", |document| document.flip_hex_byte("/kdf/salt", 0)),
        ("hkdf.hash", |document| document.set("/hkdf/hash", Value::from("sha512"))),
        ("hkdf.salt", |document| document.flip_hex_byte("/hkdf/salt", 0)),
        ("aead.algorithm", |document| document.set("/aead/algorithm", Value::from("aes256gcm"))),
        ("aead.nonce", |document| document.flip_hex_byte("/aead/nonce", 0)),
        ("commitment", |document| document.flip_hex_byte("/commitment", 0)),
        ("ciphertext", |document| document.flip_hex_byte("/ciphertext", 0)),
    ];

    for (name, mutate) in cases {
        let fixture = filled();
        let mut forge = fixture.forge();
        mutate(&mut forge);
        forge.write();

        match fixture.unlock() {
            Err(VaultError::WrongPassword) => {
                panic!("{name}: tampering must never look like a wrong password")
            }
            Err(_) => {}
            Ok(_) => panic!("{name}: a tampered file must not open"),
        }
    }
}

/// The file sets no upper limit, so only the header's MAC keeps one that asks for 4 TiB from
/// reaching the KDF.
#[test]
fn a_huge_kdf_cost_is_corruption_before_the_kdf_runs() {
    let fixture = filled();
    let mut forge = fixture.forge();
    forge.set("/kdf/m_cost_kib", Value::from(u32::MAX));
    forge.set("/kdf/t_cost", Value::from(u32::MAX));
    forge.write();
    let refused = fixture.unlock();
    assert!(matches!(refused, Err(VaultError::Corrupt { .. })), "{refused:?}");
}

#[test]
fn a_different_master_key_cannot_verify_the_header() {
    let fixture = filled();
    fixture.store().put(WALLET_ID, &MasterKey::from_bytes([0xab; 32])).expect("swap the key");
    assert!(matches!(fixture.unlock(), Err(VaultError::Corrupt { .. })));
}

#[test]
fn a_handle_for_another_wallet_refuses_the_file() {
    let fixture = filled();
    assert!(matches!(
        fixture.handle("some-other-wallet", Argon2Params::MINIMUM).unlock(&password(TEST_PASSWORD)),
        Err(VaultError::Corrupt { .. })
    ));
}

#[test]
fn a_truncated_file_is_rejected_before_any_key_is_touched() {
    let fixture = filled();
    let bytes = fixture.read_file();
    fixture.install(&bytes[..bytes.len() / 2]);
    // Any keychain access through this handle fails, so `Malformed` proves there was none.
    let keyless =
        Vault::new(fixture.path(), WALLET_ID, Arc::new(FailingKeyStore), Argon2Params::MINIMUM);
    assert!(matches!(keyless.unlock(&password(TEST_PASSWORD)), Err(VaultError::Malformed(_))));
}

#[test]
fn an_added_or_removed_field_is_not_a_vault() {
    let fixture = filled();
    let bytes = fixture.read_file();
    let mut json: Value = serde_json::from_slice(&bytes).expect("json");
    json.as_object_mut().expect("object").insert(String::from("extra"), Value::Null);
    fixture.install(&serde_json::to_vec(&json).expect("encode"));
    assert!(matches!(fixture.unlock(), Err(VaultError::Malformed(_))));

    let mut json: Value = serde_json::from_slice(&bytes).expect("json");
    json.as_object_mut().expect("object").remove("commitment");
    fixture.install(&serde_json::to_vec(&json).expect("encode"));
    assert!(matches!(fixture.unlock(), Err(VaultError::Malformed(_))));
}

#[test]
fn a_newer_format_is_named_whatever_else_it_changed() {
    let fixture = filled();
    let mut json: Value = serde_json::from_slice(&fixture.read_file()).expect("json");
    let object = json.as_object_mut().expect("object");
    object.insert(String::from("format_version"), Value::from(4u32));
    fixture.install(&serde_json::to_vec(object).expect("encode"));
    assert!(matches!(fixture.unlock(), Err(VaultError::UnsupportedVersion { found: 4, .. })));

    let mut json: Value = serde_json::from_slice(&fixture.read_file()).expect("json");
    let object = json.as_object_mut().expect("object");
    object.insert(String::from("extra"), Value::Null);
    object.remove("commitment");
    fixture.install(&serde_json::to_vec(object).expect("encode"));
    assert!(matches!(fixture.unlock(), Err(VaultError::UnsupportedVersion { found: 4, .. })));
}
