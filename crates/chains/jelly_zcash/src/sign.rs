use jelly_core::{KeyKind, KeyMaterial, RawTx, SignedTx, TxId, TxPreview};
use jelly_keypair::Secp256k1Key;
use zcash_primitives::transaction::{
    Authorization, Authorized, Transaction, TransactionData, TxVersion,
    sighash::{PrecomputedSighashData, SignableInput},
};
use zcash_protocol::{
    consensus::{BlockHeight, BranchId},
    value::Zatoshis,
};
use zcash_script::{pv, script::Component};
use zcash_transparent::{
    address::Script,
    bundle::{self, Bundle, EffectsOnly, OutPoint, TxIn, TxOut},
    sighash::{self, SighashType, TransparentSigningContext},
};

use crate::address::{pubkey_address, script};
use crate::config::CHAIN;
use crate::error::ZcashError;
use crate::payload::Payment;
use crate::preview;
use crate::zat::zatoshis;

// Zcash's maximum block size, which also bounds a transaction.
const MAX_TX_BYTES: usize = 2_000_000;
const FOREIGN_KEY: &str = "The signing key does not own these Zcash inputs.";

#[derive(Debug)]
struct Signing;

impl Authorization for Signing {
    type TransparentAuth = EffectsOnly;
    type SaplingAuth = <Authorized as Authorization>::SaplingAuth;
    type OrchardAuth = <Authorized as Authorization>::OrchardAuth;
}

pub(crate) fn decode(raw: &[u8]) -> Result<Transaction, ZcashError> {
    if raw.len() > MAX_TX_BYTES {
        return Err(ZcashError::Protocol);
    }
    let mut remaining = raw;
    // A v5 transaction carries its own branch id. Earlier versions are read only for the
    // txid and bundles, and neither depends on the branch.
    let tx =
        Transaction::read(&mut remaining, BranchId::Sprout).map_err(|_| ZcashError::Protocol)?;
    if !remaining.is_empty() {
        return Err(ZcashError::Protocol);
    }
    Ok(tx)
}

/// `payment` must have passed `Payment::validate_stored`.
pub(crate) fn matches_payment(tx: &Transaction, payment: &Payment) -> bool {
    let Some(bundle) = tx.transparent_bundle() else {
        return false;
    };
    tx.version() == TxVersion::V5
        && tx.lock_time() == 0
        && u32::from(tx.expiry_height()) == payment.expiry_height
        && tx.sprout_bundle().is_none()
        && tx.sapling_bundle().is_none()
        && tx.orchard_bundle().is_none()
        && tx.ironwood_bundle().is_none()
        && !bundle.has_pq()
        && bundle.vin().len() == payment.inputs.len()
        && bundle.vout() == payment.outputs()
        && bundle.vin().iter().zip(&payment.inputs).all(|(input, coin)| {
            *input.prevout() == coin.outpoint()
                && input.sequence() == u32::MAX
                && !input.script_sig().0.0.is_empty()
        })
}

struct Signer {
    key: Secp256k1Key,
    pubkey: [u8; 33],
}

fn signers(payment: &Payment, keys: &[KeyMaterial]) -> Result<Vec<Signer>, ZcashError> {
    if keys.len() != payment.sources.len()
        || keys.iter().any(|key| key.kind() != KeyKind::Secp256k1)
    {
        return Err(ZcashError::Invalid(FOREIGN_KEY));
    }
    let mut signers = Vec::with_capacity(keys.len());
    for (source, material) in payment.sources.iter().zip(keys) {
        let key = Secp256k1Key::try_from(material)?;
        let pubkey = key.public_compressed();
        if pubkey_address(&pubkey)? != source.address {
            return Err(ZcashError::Invalid(FOREIGN_KEY));
        }
        signers.push(Signer { key, pubkey });
    }
    Ok(signers)
}

fn sighash_data<A: Authorization>(
    data: TransactionData<A>,
    spent: &[(OutPoint, TxOut<Zatoshis>)],
) -> PrecomputedSighashData<A> {
    let context = TransparentSigningContext::new(spent.to_vec(), Vec::new());
    PrecomputedSighashData::new_zip244_with_context(data, &(), &context)
        .expect("a v5 transaction with each coin it spends has a signing hash")
}

fn sighash_of<A: Authorization>(
    hasher: &PrecomputedSighashData<A>,
    index: usize,
    coin: &TxOut<Zatoshis>,
) -> [u8; 32] {
    let bundle = hasher.tx().transparent_bundle().expect("the transaction spends coins");
    let script = coin.script_pubkey();
    let signable = sighash::SignableInput::from_parts(
        bundle,
        SighashType::ALL,
        index,
        script,
        script,
        coin.value(),
    )
    .expect("the index is one of the bundle's inputs");
    *hasher
        .signature_hash(&SignableInput::Transparent(signable))
        .expect("the hasher knows every coin")
        .as_ref()
}

/// `payment` must have passed `Payment::decode`. `keys` is in source order.
pub(crate) fn sign(
    payment: &Payment,
    approved: &TxPreview,
    keys: &[KeyMaterial],
) -> Result<SignedTx, ZcashError> {
    if preview::of(payment) != *approved {
        return Err(ZcashError::Invalid("The Zcash payment no longer matches its preview."));
    }
    let signers = signers(payment, keys)?;
    let mut spent = Vec::with_capacity(payment.inputs.len());
    let mut owners = Vec::with_capacity(payment.inputs.len());
    for coin in &payment.inputs {
        let position = payment
            .sources
            .iter()
            .position(|source| source.address == coin.address)
            .expect("a valid payment spends only its sources' coins");
        spent.push((coin.outpoint(), TxOut::new(zatoshis(coin.value_zat), script(&coin.address))));
        owners.push(&signers[position]);
    }
    let inputs = spent
        .iter()
        .map(|(outpoint, _)| TxIn::from_parts(outpoint.clone(), (), u32::MAX))
        .collect();
    let outputs = payment.outputs();
    let data = TransactionData::<Signing>::from_parts(
        TxVersion::V5,
        payment.branch(),
        0,
        BlockHeight::from_u32(payment.expiry_height),
        Some(Bundle::from_legacy_parts(inputs, outputs.clone(), EffectsOnly)),
        None,
        None,
        None,
    )
    .expect("a transparent transaction has no shielded balance");
    let hasher = sighash_data(data, &spent);
    let mut signed_inputs = Vec::with_capacity(spent.len());
    for (index, ((outpoint, coin), owner)) in spent.iter().zip(&owners).enumerate() {
        let digest = sighash_of(&hasher, index, coin);
        let mut signature = owner.key.sign_prehash_der(&digest);
        signature.push(SighashType::ALL.encode());
        let unlock = Component(vec![
            pv::push_value(&signature).expect("a signature fits in one push"),
            pv::push_value(&owner.pubkey).expect("a public key fits in one push"),
        ]);
        signed_inputs.push(TxIn::from_parts(outpoint.clone(), Script::from(unlock), u32::MAX));
    }
    let signed = TransactionData::<Authorized>::from_parts(
        TxVersion::V5,
        payment.branch(),
        0,
        BlockHeight::from_u32(payment.expiry_height),
        Some(Bundle::from_legacy_parts(signed_inputs, outputs, bundle::Authorized)),
        None,
        None,
        None,
    )
    .expect("a transparent transaction has no shielded balance")
    .freeze()
    .expect("a signed payment is a valid transaction");
    let mut raw = Vec::new();
    signed.write(&mut raw).expect("a transaction writes to a vector");
    Ok(SignedTx { raw: RawTx::from_bytes(raw), txid: TxId::new(CHAIN, signed.txid().to_string()) })
}

#[cfg(test)]
mod tests {
    use std::{iter, slice};

    use jelly_keypair::verification_context;
    use secp256k1::{Message, PublicKey, ecdsa::Signature};
    use serde::Deserialize;
    use zcash_primitives::transaction::coinbase::is_coinbase;
    use zcash_script::script::Code;

    use super::*;
    use crate::config::expiry_at;
    use crate::entry::ENTRY;
    use crate::fixtures::{RECIPIENT, key, key_address};
    use crate::payload::{LeftOut, Source, Utxo};

    #[derive(Deserialize)]
    struct Vector {
        tx: String,
        txid: String,
        amounts: Vec<u64>,
        scripts: Vec<String>,
        index: usize,
        sighash: String,
    }

    fn vectors() -> Vec<Vector> {
        serde_json::from_str(include_str!("../tests/vectors/zip244.json")).unwrap()
    }

    #[test]
    fn official_zip244_vectors_pin_byte_order_amounts_scripts_and_signing_hashes() {
        let vectors = vectors();
        assert_eq!(vectors.len(), 3);
        for vector in vectors {
            let tx = decode(&hex::decode(&vector.tx).unwrap()).unwrap();
            assert_eq!(hex::encode(tx.txid().as_ref()), vector.txid);
            let spent: Vec<(OutPoint, TxOut<Zatoshis>)> = tx
                .transparent_bundle()
                .unwrap()
                .vin()
                .iter()
                .zip(vector.amounts.iter().zip(&vector.scripts))
                .map(|(input, (value, script))| {
                    let script = Script(Code(hex::decode(script).unwrap()));
                    let coin = TxOut::new(Zatoshis::from_u64(*value).unwrap(), script);
                    (input.prevout().clone(), coin)
                })
                .collect();
            let hasher = sighash_data(tx.into_data(), &spent);
            let digest = sighash_of(&hasher, vector.index, &spent[vector.index].1);
            assert_eq!(hex::encode(digest), vector.sighash);
        }
    }

    #[test]
    fn generated_signatures_authenticate_every_input_by_its_own_sources_key() {
        let (first, second) = (key(7), key(8));
        let (first_address, second_address) = (key_address(7), key_address(8));
        let coin = |txid: &str, index, value_zat, address: &str| Utxo {
            txid: txid.repeat(32),
            index,
            value_zat,
            address: address.to_owned(),
        };
        let payment = Payment {
            sources: vec![
                Source { address_id: 1, address: first_address.clone() },
                Source { address_id: 2, address: second_address.clone() },
            ],
            to: RECIPIENT.to_owned(),
            target_height: 3_514_159,
            expiry_height: expiry_at(3_514_159).unwrap(),
            inputs: vec![
                coin("22", 2, 200_000, &second_address),
                coin("11", 0, 100_000, &first_address),
                coin("33", 1, 50_000, &second_address),
            ],
            amount_zat: 300_000,
            change_zat: 35_000,
            fee_zat: 15_000,
            dropped_change_zat: 0,
            left_out: LeftOut::default(),
        };
        payment.validate().unwrap();
        let approved = preview::of(&payment);
        assert_eq!(approved.from, [first_address.clone(), second_address]);
        let keys = [first.key_material(), second.key_material()];
        let signed = sign(&payment, &approved, &keys).unwrap();
        let tx = decode(signed.raw.as_bytes()).unwrap();
        let spent: Vec<(OutPoint, TxOut<Zatoshis>)> = payment
            .inputs
            .iter()
            .map(|coin| {
                let script = script(&coin.address);
                (coin.outpoint(), TxOut::new(Zatoshis::from_u64(coin.value_zat).unwrap(), script))
            })
            .collect();
        let hasher = sighash_data(tx.into_data(), &spent);
        let bundle = hasher.tx().transparent_bundle().unwrap();
        assert_eq!(bundle.vout()[1].script_pubkey(), &script(&first_address));
        for (index, input) in bundle.vin().iter().enumerate() {
            let bytes = &input.script_sig().0.0;
            let signature_length = usize::from(bytes[0]);
            assert_eq!(bytes[signature_length], 1);
            assert_eq!(bytes[signature_length + 1], 33);
            let signature = Signature::from_der(&bytes[1..signature_length]).unwrap();
            let pubkey = PublicKey::from_slice(&bytes[signature_length + 2..]).unwrap();
            let digest = sighash_of(&hasher, index, &spent[index].1);
            verification_context()
                .verify_ecdsa(&Message::from_digest(digest), &signature, &pubkey)
                .unwrap();
            assert_eq!(pubkey_address(&pubkey.serialize()).unwrap(), payment.inputs[index].address);
        }

        let swapped = [second.key_material(), first.key_material()];
        let refused = sign(&payment, &approved, &swapped);
        assert!(matches!(refused, Err(ZcashError::Invalid(FOREIGN_KEY))), "{refused:?}");
        let missing = [first.key_material()];
        let refused = sign(&payment, &approved, &missing);
        assert!(matches!(refused, Err(ZcashError::Invalid(FOREIGN_KEY))), "{refused:?}");
    }

    #[derive(Deserialize)]
    struct Mined {
        secret: String,
        from: String,
        to: String,
        signed: Vec<MinedPayment>,
        version_4: Vec<MinedTx>,
    }

    #[derive(Deserialize)]
    struct MinedPayment {
        input: MinedCoin,
        target_height: u32,
        expiry_height: u32,
        amount_zat: u64,
        change_zat: u64,
        fee_zat: u64,
        tx: String,
        txid: String,
    }

    #[derive(Deserialize)]
    struct MinedCoin {
        txid: String,
        index: u32,
        value_zat: u64,
    }

    #[derive(Deserialize)]
    struct MinedTx {
        tx: String,
        txid: String,
        output_zats: Vec<u64>,
    }

    fn mined() -> Mined {
        serde_json::from_str(include_str!("../tests/vectors/mainnet.json")).unwrap()
    }

    #[test]
    fn payments_the_network_mined_are_signed_byte_for_byte() {
        let Mined { secret, from, to, signed, .. } = mined();
        let key = ENTRY.import_key(&secret, None).unwrap().material;
        assert_eq!(signed.len(), 2);
        for expected in signed {
            let payment = Payment {
                sources: vec![Source { address_id: 1, address: from.clone() }],
                to: to.clone(),
                target_height: expected.target_height,
                expiry_height: expected.expiry_height,
                inputs: vec![Utxo {
                    txid: expected.input.txid,
                    index: expected.input.index,
                    value_zat: expected.input.value_zat,
                    address: from.clone(),
                }],
                amount_zat: expected.amount_zat,
                change_zat: expected.change_zat,
                fee_zat: expected.fee_zat,
                dropped_change_zat: 0,
                left_out: LeftOut::default(),
            };
            payment.validate().unwrap();
            let signed = sign(&payment, &preview::of(&payment), slice::from_ref(&key)).unwrap();
            assert_eq!(hex::encode(signed.raw.as_bytes()), expected.tx);
            assert_eq!(signed.txid.value(), expected.txid);
        }
    }

    #[test]
    fn a_version_4_transaction_decodes_to_its_own_id_and_outputs() {
        let transactions = mined().version_4;
        assert_eq!(transactions.len(), 3);
        for expected in transactions {
            let tx = decode(&hex::decode(&expected.tx).unwrap()).unwrap();
            assert_eq!(tx.txid().to_string(), expected.txid);
            let bundle = tx.transparent_bundle().unwrap();
            let values: Vec<u64> =
                bundle.vout().iter().map(|output| u64::from(output.value())).collect();
            assert_eq!(values, expected.output_zats, "{}", expected.txid);
        }
    }

    #[derive(Deserialize)]
    struct Version7 {
        vectors: Vec<Version7Vector>,
    }

    #[derive(Deserialize)]
    struct Version7Vector {
        name: String,
        tx: String,
        txid: String,
        legacy_output_zats: Vec<u64>,
        post_quantum_outputs: usize,
    }

    #[test]
    fn a_version_7_transaction_lists_its_legacy_outputs_before_its_post_quantum_ones() {
        let Version7 { vectors } =
            serde_json::from_str(include_str!("../tests/vectors/zip248.json")).unwrap();
        assert_eq!(vectors.len(), 5);
        for vector in vectors {
            let tx = decode(&hex::decode(&vector.tx).unwrap()).unwrap();
            assert_eq!(hex::encode(tx.txid().as_ref()), vector.txid, "{}", vector.name);
            assert_eq!(is_coinbase(&tx), vector.name == "COINBASE", "{}", vector.name);
            let bundle = tx.transparent_bundle().unwrap();
            let output_count = vector.legacy_output_zats.len() + vector.post_quantum_outputs;
            let outputs: Vec<Option<u64>> = (0..u32::try_from(output_count).unwrap())
                .map(|index| {
                    let output = bundle.output(index).expect("the index names an output");
                    output.legacy().map(|output| u64::from(output.value()))
                })
                .collect();
            let expected: Vec<Option<u64>> = vector
                .legacy_output_zats
                .into_iter()
                .map(Some)
                .chain(iter::repeat_n(None, vector.post_quantum_outputs))
                .collect();
            assert_eq!(outputs, expected, "{}", vector.name);
            assert!(bundle.output(u32::try_from(output_count).unwrap()).is_none());
        }
    }

    #[test]
    fn the_transaction_decoder_refuses_trailing_and_truncated_bytes() {
        let mut bytes = hex::decode(&vectors()[0].tx).unwrap();
        bytes.push(0);
        decode(&bytes).unwrap_err();
        bytes.truncate(bytes.len() - 2);
        decode(&bytes).unwrap_err();
    }
}
