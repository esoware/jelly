use jelly_core::{KeyKind, KeyMaterial, RawTx, SignedTx, TxId, UnsignedTx};
use monero_wallet::send::SendError;
use monero_wallet::transaction::{Input, PotentiallyPruned, Transaction};
use rand_core_06::OsRng;
use zeroize::Zeroizing;

use crate::account::MoneroAccount;
use crate::error::MoneroError;
use crate::params::{CHAIN, check_chain};
use crate::payload::UnsignedPayload;
use crate::subaddress::Subaddress;
use crate::tx_key::TxKey;

pub(crate) struct Signed {
    pub tx: SignedTx,
    pub txid: [u8; 32],
    pub tx_key: TxKey,
    pub endpoint: String,
    pub key_images: Vec<[u8; 32]>,
    pub build_height: u64,
    /// From the preview. A Monero transaction hides its amounts, so a send that never
    /// lands is reported with this.
    pub amount_piconero: u64,
    pub recipient: String,
    pub subaddress: Subaddress,
}

pub(crate) fn sign(
    account: &MoneroAccount,
    tx: &UnsignedTx,
    key: &KeyMaterial,
    tip: u64,
    max_age_blocks: u64,
) -> Result<Signed, MoneroError> {
    check_chain(tx.chain())?;
    if key.kind() != KeyKind::MoneroSpend {
        return Err(MoneroError::WrongKeyKind { got: key.kind() });
    }

    let &UnsignedPayload {
        ref signable,
        ref tx_key,
        public_spend,
        build_height,
        subaddress,
        ref endpoint,
    } = UnsignedPayload::of(tx)?;
    if public_spend != account.public_spend() {
        return Err(MoneroError::PayloadForeignAccount);
    }
    let age = tip.saturating_sub(build_height);
    if age > max_age_blocks {
        return Err(MoneroError::PayloadStale { age, maximum: max_age_blocks });
    }

    let spend = key.with_bytes(|bytes| {
        if bytes.len() != 32 {
            return Err(MoneroError::WrongKeyLength { got: bytes.len() });
        }
        let mut spend = Zeroizing::new([0u8; 32]);
        spend.copy_from_slice(bytes);
        Ok(spend)
    })?;
    let scalar = account.signing_key(&spend)?;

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
    let amount_piconero = u64::try_from(tx.preview.amount.base_units())
        .expect("the preview's amount is the u64 the build sent");
    Ok(Signed {
        tx: SignedTx {
            raw: RawTx::from_bytes(signed.serialize()),
            txid: TxId::new(CHAIN, hex::encode(txid)),
        },
        txid,
        tx_key: tx_key.clone(),
        endpoint: endpoint.clone(),
        key_images: key_images_of(&signed),
        build_height,
        amount_piconero,
        recipient: tx.preview.to.clone(),
        subaddress,
    })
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
