use jelly_core::{KeyKind, KeyMaterial, RawTx, SignedTx, TxId, UnsignedTx};
use monero_wallet::send::SendError;
use monero_wallet::transaction::{Input, PotentiallyPruned, Transaction};
use rand_core_06::OsRng;

use crate::account::MoneroAccount;
use crate::error::MoneroError;
use crate::params::{CHAIN, check_chain};
use crate::payload::UnsignedPayload;
use crate::pending::InFlight;

pub(crate) fn sign(
    account: &MoneroAccount,
    tx: &UnsignedTx,
    key: &KeyMaterial,
    tip: u64,
    max_age_blocks: u64,
) -> Result<(SignedTx, InFlight), MoneroError> {
    check_chain(tx.chain())?;
    if key.kind() != KeyKind::MoneroSpend {
        return Err(MoneroError::WrongKeyKind { got: key.kind() });
    }

    let &UnsignedPayload { ref signable, public_spend, build_height, subaddress, ref endpoint } =
        tx.payload.read().ok_or(MoneroError::Payload)?;
    if public_spend != account.public_spend() {
        return Err(MoneroError::PayloadForeignAccount);
    }
    let age = tip.saturating_sub(build_height);
    if age > max_age_blocks {
        return Err(MoneroError::PayloadStale { age, maximum: max_age_blocks });
    }

    let scalar = key.with_bytes(|bytes| {
        let spend = <&[u8; 32]>::try_from(bytes)
            .map_err(|_| MoneroError::WrongKeyLength { got: bytes.len() })?;
        account.signing_key(spend)
    })?;

    let signed = signable.clone().sign(&mut OsRng, &scalar).map_err(|error| {
        // The key already matched this account, so a wrong-key failure here means
        // the payload spends another account's outputs.
        if matches!(error, SendError::WrongPrivateKey) {
            MoneroError::PayloadForeignAccount
        } else {
            MoneroError::Sign(error)
        }
    })?;

    let txid = signed.hash();
    let raw = signed.serialize();
    let send = InFlight {
        txid,
        key_images: key_images_of(&signed),
        raw: raw.clone(),
        // The broadcast raises it to the height it goes out at.
        sent_at_height: build_height,
        amount_piconero: u64::try_from(tx.preview.amount.base_units())
            .expect("the preview's amount is the u64 the build sent"),
        recipient: tx.preview.to.clone(),
        subaddress,
        endpoint: endpoint.clone(),
    };
    let txid = TxId::new(CHAIN, hex::encode(txid));
    Ok((SignedTx { raw: RawTx::from_bytes(raw), txid }, send))
}

pub(crate) fn key_images_of<P: PotentiallyPruned>(transaction: &Transaction<P>) -> Vec<[u8; 32]> {
    transaction
        .prefix()
        .inputs
        .iter()
        .filter_map(|input| match input {
            Input::ToKey { key_image, .. } => Some(key_image.to_bytes()),
            Input::Gen(_) => None,
        })
        .collect()
}

pub(crate) fn parse_signed(raw: &[u8]) -> Result<Transaction, MoneroError> {
    let mut bytes = raw;
    let transaction = Transaction::read(&mut bytes)
        .map_err(|_| MoneroError::SignedTx { detail: "it does not decode" })?;
    if !bytes.is_empty() {
        return Err(MoneroError::SignedTx { detail: "it has trailing bytes" });
    }
    Ok(transaction)
}
