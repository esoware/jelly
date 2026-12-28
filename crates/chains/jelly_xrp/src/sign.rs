use jelly_core::{KeyKind, KeyMaterial, RawTx, SignedTx, TxId, TxPreview};
use jelly_keypair::Secp256k1Key;
use sha2::{Digest as _, Sha512};

use crate::address::{classic_account, pubkey_address};
use crate::config::CHAIN;
use crate::error::XrpError;
use crate::payload::{Payment, SendKind};
use crate::preview;

const SIGNING_PREFIX: [u8; 4] = *b"STX\0";
const TXID_PREFIX: [u8; 4] = *b"TXN\0";

fn sha512_half(prefix: [u8; 4], bytes: &[u8]) -> [u8; 32] {
    let digest = Sha512::new().chain_update(prefix).chain_update(bytes).finalize();
    digest[..32].try_into().expect("a SHA-512 digest is 64 bytes")
}

pub(crate) fn txid(bytes: &[u8]) -> String {
    hex::encode_upper(sha512_half(TXID_PREFIX, bytes))
}

fn serialize(payment: &Payment, pubkey: &[u8; 33], signature: Option<&[u8]>) -> Vec<u8> {
    let account = classic_account(&payment.from).expect("a validated sender decodes");
    let destination = classic_account(&payment.to).expect("a validated recipient decodes");
    // Canonical binary format, with fields sorted by type code and then field code. Flags is
    // tfFullyCanonicalSig. A native amount clears bit 63 for XRP and sets bit 62 for positive.
    let (transaction_type, amount_drops) = match payment.kind {
        SendKind::Payment => (0u16, Some(payment.amount_drops)),
        SendKind::AccountDelete => (21, None),
    };
    let mut bytes = Vec::with_capacity(240);
    bytes.push(0x12);
    bytes.extend_from_slice(&transaction_type.to_be_bytes());
    bytes.push(0x22);
    bytes.extend_from_slice(&0x8000_0000u32.to_be_bytes());
    bytes.push(0x24);
    bytes.extend_from_slice(&payment.sequence.to_be_bytes());
    if let Some(tag) = payment.destination_tag {
        bytes.push(0x2e);
        bytes.extend_from_slice(&tag.to_be_bytes());
    }
    bytes.extend_from_slice(&[0x20, 0x1b]);
    bytes.extend_from_slice(&payment.last_ledger.to_be_bytes());
    if let Some(amount_drops) = amount_drops {
        bytes.push(0x61);
        bytes.extend_from_slice(&(amount_drops | 0x4000_0000_0000_0000).to_be_bytes());
    }
    bytes.push(0x68);
    bytes.extend_from_slice(&(payment.fee_drops | 0x4000_0000_0000_0000).to_be_bytes());
    bytes.extend_from_slice(&[0x73, 33]);
    bytes.extend_from_slice(pubkey);
    if let Some(signature) = signature {
        let length = u8::try_from(signature.len()).expect("a DER signature is at most 72 bytes");
        bytes.extend_from_slice(&[0x74, length]);
        bytes.extend_from_slice(signature);
    }
    bytes.extend_from_slice(&[0x81, 20]);
    bytes.extend_from_slice(&account);
    bytes.extend_from_slice(&[0x83, 20]);
    bytes.extend_from_slice(&destination);
    bytes
}

/// `payment` must have passed `Payment::validate`.
pub(crate) fn sign(
    payment: &Payment,
    approved: &TxPreview,
    key: &KeyMaterial,
) -> Result<SignedTx, XrpError> {
    if *approved != preview::of(payment) {
        return Err(XrpError::Invalid("The XRP payment does not match its preview."));
    }
    let not_owner = XrpError::Invalid("The signing key does not belong to this XRP account.");
    if key.kind() != KeyKind::Secp256k1 {
        return Err(not_owner);
    }
    let signer = Secp256k1Key::try_from(key)?;
    let pubkey = signer.public_compressed();
    if pubkey_address(&pubkey) != payment.from {
        return Err(not_owner);
    }
    let unsigned = serialize(payment, &pubkey, None);
    let digest = sha512_half(SIGNING_PREFIX, &unsigned);
    let signature = signer.sign_prehash_der(&digest);
    let bytes = serialize(payment, &pubkey, Some(&signature));
    let txid = TxId::new(CHAIN, txid(&bytes));
    Ok(SignedTx { raw: RawTx::from_bytes(bytes), txid })
}

#[cfg(test)]
mod tests {
    use jelly_core::{
        Amount,
        test_util::{assert_refused, key_material_of},
    };
    use serde::Deserialize;
    use serde_json::Value;

    use super::*;

    #[derive(Deserialize)]
    struct Vectors {
        vectors: Vec<Vector>,
    }

    #[derive(Deserialize)]
    struct Vector {
        kind: SendKind,
        private_key: String,
        from: String,
        to: String,
        tag: Option<u32>,
        amount_drops: u64,
        fee_drops: u64,
        sequence: u32,
        last_ledger: u32,
        blob: String,
        hash: String,
    }

    fn vectors() -> Vec<Vector> {
        let vectors: Vectors =
            serde_json::from_str(include_str!("../tests/vectors/signing.json")).unwrap();
        vectors.vectors
    }

    fn payment(vector: &Vector) -> Payment {
        Payment {
            kind: vector.kind,
            from: vector.from.clone(),
            to: vector.to.clone(),
            destination_tag: vector.tag,
            amount_drops: vector.amount_drops,
            fee_drops: vector.fee_drops,
            sequence: vector.sequence,
            first_ledger: vector.last_ledger - 19,
            last_ledger: vector.last_ledger,
            reserve_drops: match vector.kind {
                SendKind::Payment => 1_000_000,
                SendKind::AccountDelete => 0,
            },
            base_reserve_drops: 1_000_000,
            is_activation: false,
            is_unwanted: false,
        }
    }

    fn key(vector: &Vector, kind: KeyKind) -> KeyMaterial {
        key_material_of(kind, hex::decode(&vector.private_key).unwrap())
    }

    #[test]
    fn payments_and_account_deletions_match_xrpl_js_byte_for_byte() {
        for vector in vectors() {
            let payment = payment(&vector);
            payment.validate().unwrap();
            let key = key(&vector, KeyKind::Secp256k1);
            let signed = sign(&payment, &preview::of(&payment), &key).unwrap();
            assert_eq!(hex::encode_upper(signed.raw.as_bytes()), vector.blob);
            assert_eq!(signed.txid.value(), vector.hash);
        }
    }

    #[test]
    fn a_payment_the_ledger_applied_serializes_to_its_own_hash() {
        let row: Value =
            serde_json::from_str(include_str!("../tests/fixtures/payment_creating_account.json"))
                .unwrap();
        let applied = &row["tx"];
        let text = |field: &str| applied[field].as_str().unwrap().to_owned();
        let number = |field: &str| u32::try_from(applied[field].as_u64().unwrap()).unwrap();
        let payment = Payment {
            kind: SendKind::Payment,
            from: text("Account"),
            to: text("Destination"),
            destination_tag: None,
            amount_drops: text("Amount").parse().unwrap(),
            fee_drops: text("Fee").parse().unwrap(),
            sequence: number("Sequence"),
            first_ledger: number("ledger_index"),
            last_ledger: number("LastLedgerSequence"),
            reserve_drops: 0,
            base_reserve_drops: 1,
            is_activation: true,
            is_unwanted: false,
        };
        let pubkey = hex::decode(text("SigningPubKey")).unwrap().try_into().unwrap();
        let signature = hex::decode(text("TxnSignature")).unwrap();
        assert_eq!(txid(&serialize(&payment, &pubkey, Some(&signature))), text("hash"));
    }

    #[test]
    fn signing_refuses_a_changed_preview_or_a_foreign_key() {
        for vector in vectors() {
            let payment = payment(&vector);
            let approved = preview::of(&payment);
            let mut changed = approved.clone();
            changed.amount = Amount::from_base_units(20);
            let own_key = key(&vector, KeyKind::Secp256k1);
            assert_refused(
                &sign(&payment, &changed, &own_key).unwrap_err().into(),
                "The XRP payment does not match its preview.",
            );
            let other_key = key_material_of(KeyKind::Secp256k1, vec![1; 32]);
            assert_refused(
                &sign(&payment, &approved, &other_key).unwrap_err().into(),
                "The signing key does not belong to this XRP account.",
            );
            assert_refused(
                &sign(&payment, &approved, &key(&vector, KeyKind::Ed25519Seed)).unwrap_err().into(),
                "The signing key does not belong to this XRP account.",
            );
        }
    }
}
