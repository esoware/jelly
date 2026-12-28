use jelly_core::{KeyKind, KeyMaterial, RawTx, SignedTx, TxId, UnsignedTx};
use jelly_keypair::Secp256k1Key;

use crate::address::Body;
use crate::config::CHAIN;
use crate::error::TronError;
use crate::payload::{Facts, TronPayload};
use crate::raw;
use crate::token::TokenTable;

pub(crate) fn sign(
    unsigned: &UnsignedTx,
    key: &KeyMaterial,
    tokens: &TokenTable,
) -> Result<(Facts, SignedTx), TronError> {
    if key.kind() != KeyKind::Secp256k1 {
        return Err(TronError::WrongKeyKind { got: key.kind() });
    }
    let payload = TronPayload::decode(&unsigned.payload)?;
    let facts = payload.facts(tokens)?;
    matches_preview(unsigned, &facts)?;

    let signer = Secp256k1Key::try_from(key)?;
    if Body::from_key(&signer) != facts.owner {
        return Err(TronError::KeyNotOwner);
    }

    let digest = payload.txid();
    let signature = signer.sign_prehash_recoverable(&digest);
    let signed = SignedTx {
        raw: RawTx::from_bytes(raw::signed_bytes(payload.raw_data(), &signature)),
        txid: TxId::new(CHAIN, hex::encode(digest)),
    };
    Ok((facts, signed))
}

fn matches_preview(unsigned: &UnsignedTx, facts: &Facts) -> Result<(), TronError> {
    let preview = &unsigned.preview;
    if preview.chain != CHAIN {
        return Err(TronError::ForeignChain { chain: preview.chain });
    }
    if preview.from != [facts.owner.to_string()]
        || preview.to != facts.recipient.to_string()
        || preview.amount != facts.amount
        || preview.asset != facts.asset
    {
        return Err(TronError::PreviewMismatch);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use jelly_core::{
        Amount, AssetId, ChainId, TokenId, TxPayload, TxPreview,
        test_util::{key_material, key_material_of},
    };

    use serde_json::Value;

    use super::*;
    use crate::fixtures::{body, header};
    use crate::raw::Header;
    use crate::test_util::{OWNER, OWNER_KEY, RECIPIENT};

    fn sign(tx: &UnsignedTx, key: &KeyMaterial) -> Result<(Facts, SignedTx), TronError> {
        super::sign(tx, key, &TokenTable::new(&[]))
    }

    fn material(secret: [u8; 32]) -> KeyMaterial {
        key_material_of(KeyKind::Secp256k1, secret.to_vec())
    }

    fn unsigned(from: &str, to: &str, amount_sun: u64) -> UnsignedTx {
        unsigned_with(&header(), from, to, amount_sun)
    }

    fn unsigned_with(header: &Header, from: &str, to: &str, amount_sun: u64) -> UnsignedTx {
        let raw_data =
            raw::transfer(header, &body(from), &body(to), amount_sun).expect("a transfer builds");
        let payload = TronPayload::new(raw_data);
        let facts = payload.facts(&TokenTable::new(&[])).expect("it reads back");
        let preview = TxPreview {
            chain: ChainId::Tron,
            asset: facts.asset,
            from: vec![facts.owner.to_string()],
            to: facts.recipient.to_string(),
            destination_tag: None,
            amount: facts.amount,
            fee: Amount::ZERO,
            rent: None,
            details: Vec::new(),
            warnings: Vec::new(),
        };
        UnsignedTx { preview, payload: payload.encode() }
    }

    #[test]
    fn a_transfer_another_wallet_signed_gets_the_same_id_and_signature() {
        let vectors: Value = serde_json::from_str(include_str!("../tests/vectors/signing.json"))
            .expect("the vector file parses");
        let vector = &vectors["published"];
        let text = |field: &str| vector[field].as_str().expect("a text field");
        let bytes = |field: &str| hex::decode(text(field)).expect("a hex field");
        let millis = |field: &str| vector[field].as_i64().expect("a time");
        let header = Header {
            ref_block_bytes: bytes("refBlockBytes").try_into().expect("two bytes"),
            ref_block_hash: bytes("refBlockHash").try_into().expect("eight bytes"),
            timestamp_millis: millis("timestampMs"),
            expiration_millis: millis("expirationMs"),
            fee_limit_sun: 0,
        };
        let amount_sun = vector["amountSun"].as_u64().expect("an amount");
        let tx = unsigned_with(&header, text("from"), text("to"), amount_sun);
        let key = key_material_of(KeyKind::Secp256k1, bytes("secret"));

        let (_, signed) = sign(&tx, &key).expect("the owner signs");
        assert_eq!(signed.txid.value(), text("txid"));
        let (_, signature) = raw::signed_parts(signed.raw.as_bytes()).expect("a signed form");
        assert_eq!(hex::encode(signature), text("signature"));
    }

    #[test]
    fn a_key_that_does_not_hold_the_owner_address_is_refused() {
        let tx = unsigned(RECIPIENT, OWNER, 1_000_000);
        let error = sign(&tx, &material(OWNER_KEY)).expect_err("the signer must hold the owner");
        assert!(matches!(error, TronError::KeyNotOwner), "{error:?}");
    }

    #[test]
    fn a_key_on_another_curve_or_of_the_wrong_length_is_refused() {
        let tx = unsigned(OWNER, RECIPIENT, 1);
        let ed25519 = key_material(KeyKind::Ed25519Seed, 7);
        assert!(matches!(
            sign(&tx, &ed25519),
            Err(TronError::WrongKeyKind { got: KeyKind::Ed25519Seed })
        ));

        let zero = key_material(KeyKind::Secp256k1, 0);
        assert!(
            matches!(sign(&tx, &zero), Err(TronError::Signing(_))),
            "zero is not a valid secret key"
        );
        let short = key_material_of(KeyKind::Secp256k1, vec![1u8; 31]);
        assert!(
            matches!(sign(&tx, &short), Err(TronError::Signing(_))),
            "a secret key is thirty-two bytes"
        );
    }

    #[test]
    fn nothing_may_be_signed_that_the_preview_does_not_state() {
        let changes: [fn(&mut TxPreview); 4] = [
            |preview| preview.from = vec![RECIPIENT.to_owned()],
            |preview| preview.to = OWNER.to_owned(),
            |preview| preview.amount = Amount::from_base_units(2_000_000),
            |preview| preview.asset = AssetId::Token(TokenId::UsdtTrc20.into()),
        ];
        for change in changes {
            let mut tx = unsigned(OWNER, RECIPIENT, 1_000_000);
            change(&mut tx.preview);
            let signed = sign(&tx, &material(OWNER_KEY));
            assert!(matches!(signed, Err(TronError::PreviewMismatch)), "{:?}", tx.preview);
        }

        let mut foreign = unsigned(OWNER, RECIPIENT, 1_000_000);
        foreign.preview.chain = ChainId::Ethereum;
        assert!(matches!(
            sign(&foreign, &material(OWNER_KEY)),
            Err(TronError::ForeignChain { chain: ChainId::Ethereum })
        ));
    }

    #[test]
    fn a_payload_this_build_did_not_produce_is_refused_before_a_key_is_touched() {
        let mut tx = unsigned(OWNER, RECIPIENT, 1_000_000);
        let raw_data = TronPayload::decode(&tx.payload).expect("a payload").raw_data().to_vec();
        tx.payload = TxPayload::from_bytes(raw_data);
        // A zero key fails as `Signing` if read before the payload.
        let unusable = key_material(KeyKind::Secp256k1, 0);
        let error = sign(&tx, &unusable).expect_err("an unframed payload");
        assert!(matches!(error, TronError::Payload { .. }), "{error:?}");
    }
}
