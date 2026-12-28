//! The signatures are from the message tests of Electrum, its Litecoin fork, and wallet-core.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use bitcoin::hashes::{Hash as _, sha256d};
use bitcoin::secp256k1::ecdsa::{RecoverableSignature, RecoveryId};
use bitcoin::secp256k1::{Message, Secp256k1};
use bitcoin::{CompressedPublicKey, ScriptBuf};
use jelly_core::{
    ChainEntry, KeyError, KeyKind, KeyMaterial, ScriptKind, test_util::key_material_of,
};
use jelly_utxo::UtxoParams;

use crate::common::{BITCOIN, BITCOIN_CASH, DOGECOIN, LITECOIN};

fn imported(entry: &dyn ChainEntry, wif: &str) -> KeyMaterial {
    entry.import_key(wif, None).expect("the vector's key").material
}

/// The P2PKH address of the key that signed.
fn signer(params: &UtxoParams, magic: &str, text: &str, signature: &str) -> Option<String> {
    let bytes = BASE64.decode(signature).ok()?;
    let recovery_id = RecoveryId::from_i32(i32::from(bytes[0] - 31)).ok()?;
    let signature = RecoverableSignature::from_compact(&bytes[1..], recovery_id).ok()?;
    // A length up to 252 takes one byte.
    let mut prefixed = vec![u8::try_from(magic.len()).ok()?];
    prefixed.extend(magic.as_bytes());
    prefixed.push(u8::try_from(text.len()).ok()?);
    prefixed.extend(text.as_bytes());
    let digest = Message::from_digest(sha256d::Hash::hash(&prefixed).to_byte_array());
    let pubkey = Secp256k1::verification_only().recover_ecdsa(&digest, &signature).ok()?;
    let script = ScriptBuf::new_p2pkh(&CompressedPublicKey(pubkey).pubkey_hash());
    params.codec.address_of(script.as_bytes())
}

const BRINK: &str = "Chancellor on brink of second bailout for banks";
const BITCOIN_PREFIX: &str = "Bitcoin Signed Message:\n";
const LITECOIN_PREFIX: &str = "Litecoin Signed Message:\n";

#[test]
fn a_legacy_address_signs_as_wallet_core_does() {
    let secret = "afeefca74d9a325cf1d6b6911d61a65c32afa8e02bd5e78e2e4ac2910bab45f5";
    let key = key_material_of(KeyKind::Secp256k1, hex::decode(secret).unwrap());
    let script = Some(ScriptKind::P2pkh);
    let address = jelly_bitcoin::ENTRY.address(&key, script).unwrap();
    assert_eq!(address, "19cAJn4Ms8jodBBGtroBNNpCZiHAWGAq7X");
    for (text, expected) in [
        (
            "test signature",
            "ILH5K7JQLaRGaKGXXH5mYM6FIIy9IWyY4JUPI+PHYY4WaupxUbg+zy0bhBCrDuehy9x4WidwjkRR1GSLnWvOXBo=",
        ),
        (
            "another text",
            "H7vrF2C+TlFiHyegAw3QLv6SK0myuEEXUOgfx0+Qio1YVDuSa6p/OHpoQVlUt3F8QJdbdZN9M1h/fYEAnEz16V0=",
        ),
    ] {
        // Bitcoin Cash kept Bitcoin's prefix.
        for entry in [jelly_bitcoin::ENTRY, jelly_bitcoin_cash::ENTRY] {
            assert_eq!(entry.sign_message(&key, script, text).unwrap(), expected, "{text}");
        }
    }
}

/// Electrum signs again until `r` is low, which Core does for payments and not for messages, so its
/// signature can differ. Both have to name the same signer of the same digest.
#[test]
fn a_legacy_address_signs_what_electrum_signs() {
    for (entry, params, prefix, wif, address, electrum) in [
        (
            jelly_bitcoin::ENTRY,
            BITCOIN,
            BITCOIN_PREFIX,
            "L1TnU2zbNaAqMoVh65Cyvmcjzbrj41Gs9iTLcWbpJCMynXuap6UN",
            "15hETetDmcXm1mM4sEf7U2KXC9hDHFMSzz",
            "Hzsu0U/THAsPz/MSuXGBKSULz2dTfmrg1NsAhFp+wH5aKfmX4Db7ExLGa7FGn0m6Mf43KsbEOWpvUUUBTM3Uusw=",
        ),
        (
            jelly_litecoin::ENTRY,
            LITECOIN,
            LITECOIN_PREFIX,
            "T7J3unHmmx9S8e8Zdi9r98A7wTW386HkxvMbUKEMsAY9JRWfbSe6",
            "LPvBisC3rGmpGa3E3NeQk3PHQN4VS237y2",
            "IHGAMaPxjrn3CD19S7J5KAq4xF6mdLznsSL8SrqhNwficUHlK5wSth6/JiZ/pEyo92nkUoA+kL9VJpjLnKJKTmM=",
        ),
    ] {
        let key = imported(entry, wif);
        let signed = entry.sign_message(&key, Some(ScriptKind::P2pkh), BRINK).unwrap();
        for signature in [electrum, &signed] {
            let signer = signer(&params, prefix, BRINK, signature);
            assert_eq!(signer.as_deref(), Some(address), "{signature}");
        }
    }
}

/// Electrum heads these with the P2PKH byte, and the rest is the same.
#[test]
fn a_segwit_address_signs_with_the_header_bip_137_gives_its_type() {
    let entry = jelly_bitcoin::ENTRY;
    let key = imported(entry, "L1cgMEnShp73r9iCukoPE3MogLeueNYRD9JVsfT1zVHyPBR3KqBY");
    let electrum =
        "HyFaND+87TtVbRhkTfT3mPNBCQcJ32XXtNZGW8sFldJsNpOPCegEmdcCf5Thy18hdMH88GLxZLkOby/EwVUuSeA=";
    for (script, address, shift) in [
        (ScriptKind::P2shP2wpkh, "3DYoBqQ5N6dADzyQjy9FT1Ls4amiYVaqTG", 4),
        (ScriptKind::P2wpkh, "bc1qq2tmmcngng78nllq2pvrkchcdukemtj56uyue0", 8),
    ] {
        assert_eq!(entry.address(&key, Some(script)).unwrap(), address);
        let mut expected = BASE64.decode(electrum).unwrap();
        expected[0] += shift;
        let signed = entry.sign_message(&key, Some(script), "Electrum").unwrap();
        assert_eq!(signed, BASE64.encode(expected), "{address}");
    }
}

#[test]
fn a_taproot_address_signs_nothing() {
    let key =
        imported(jelly_bitcoin::ENTRY, "L1cgMEnShp73r9iCukoPE3MogLeueNYRD9JVsfT1zVHyPBR3KqBY");
    let refused = jelly_bitcoin::ENTRY.sign_message(&key, Some(ScriptKind::P2tr), "Electrum");
    assert!(matches!(refused, Err(KeyError::TaprootMessage)), "{refused:?}");
}

/// libdogecoin's test signs with this key and has no fixed signature. Its prefix is in
/// `src/sign.c`.
#[test]
fn a_dogecoin_message_carries_its_own_prefix() {
    const ADDRESS: &str = "D8mQ2sKYpLbFCQLhGeHCPBmkLJRi6kRoSg";
    let (entry, text) = (jelly_dogecoin::ENTRY, "Hello World!");
    let key = imported(entry, "QWCcckTzUBiY1g3GFixihAscwHAKXeXY76v7Gcxhp3HUEAcBv33i");
    let script = Some(ScriptKind::P2pkh);
    assert_eq!(entry.address(&key, script).unwrap(), ADDRESS);
    let signed = entry.sign_message(&key, script, text).unwrap();
    let signer = signer(&DOGECOIN, "Dogecoin Signed Message:\n", text, &signed);
    assert_eq!(signer.as_deref(), Some(ADDRESS));
}

/// Read as bytes, a hash passed off as a message can be a payment.
#[test]
fn hex_is_signed_as_the_text_it_is() {
    let (entry, text) = (jelly_bitcoin::ENTRY, "0x456c65637472756d");
    let key = imported(entry, "L1TnU2zbNaAqMoVh65Cyvmcjzbrj41Gs9iTLcWbpJCMynXuap6UN");
    let signed = entry.sign_message(&key, Some(ScriptKind::P2pkh), text).unwrap();
    let signer = signer(&BITCOIN, BITCOIN_PREFIX, text, &signed);
    assert_eq!(signer.as_deref(), Some("15hETetDmcXm1mM4sEf7U2KXC9hDHFMSzz"));
}

#[test]
fn every_chain_signs_behind_the_prefix_of_its_reference_client() {
    let magic = |params: UtxoParams| params.message_magic;
    assert_eq!(magic(BITCOIN), BITCOIN_PREFIX);
    assert_eq!(magic(BITCOIN_CASH), BITCOIN_PREFIX);
    assert_eq!(magic(LITECOIN), LITECOIN_PREFIX);
    assert_eq!(magic(DOGECOIN), "Dogecoin Signed Message:\n");
}
