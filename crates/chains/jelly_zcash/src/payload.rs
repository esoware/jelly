use jelly_core::UnsignedTx;
use serde::{Deserialize, Serialize};
use zcash_protocol::{TxId, consensus::BranchId, value::Zatoshis};
use zcash_transparent::bundle::{OutPoint, TxOut};

use crate::address::script;
use crate::config::branch_at;
use crate::error::ZcashError;
use crate::zat::zatoshis;

/// Stored inside `Payment`, so field names are a disk format.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Source {
    pub(crate) address_id: i64,
    pub(crate) address: String,
}

/// Stored inside `Payment`, so field names are a disk format.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Utxo {
    pub(crate) txid: String,
    pub(crate) index: u32,
    pub(crate) value_zat: u64,
    pub(crate) address: String,
}

impl Utxo {
    pub(crate) fn outpoint(&self) -> OutPoint {
        OutPoint::new(hash_bytes(&self.txid).expect("a coin's txid was checked"), self.index)
    }
}

/// Stored in the `zcash.sends` reservation, so field names are a disk format. `sources` keep the
/// request's order, and change goes to the first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Payment {
    pub(crate) sources: Vec<Source>,
    pub(crate) to: String,
    pub(crate) target_height: u32,
    pub(crate) expiry_height: u32,
    pub(crate) inputs: Vec<Utxo>,
    pub(crate) amount_zat: u64,
    pub(crate) change_zat: u64,
    pub(crate) fee_zat: u64,
    /// Change too small to keep, which `fee_zat` includes.
    pub(crate) dropped_change_zat: u64,
    /// What the review says that a payment of the maximum leaves in the wallet.
    #[serde(skip)]
    pub(crate) left_out: Vec<String>,
}

impl Payment {
    pub(crate) fn branch(&self) -> BranchId {
        branch_at(self.target_height)
    }

    pub(crate) fn change_address(&self) -> &str {
        &self.sources[0].address
    }

    pub(crate) fn outputs(&self) -> Vec<TxOut<Zatoshis>> {
        let mut outputs = vec![TxOut::new(zatoshis(self.amount_zat), script(&self.to))];
        if self.change_zat > 0 {
            outputs.push(TxOut::new(zatoshis(self.change_zat), script(self.change_address())));
        }
        outputs
    }

    pub(crate) fn of(tx: &UnsignedTx) -> Result<&Self, ZcashError> {
        tx.payload.read().ok_or(ZcashError::Internal("not a Zcash payment"))
    }
}

pub(crate) fn txid_text(point: &OutPoint) -> String {
    TxId::from_bytes(*point.hash()).to_string()
}

pub(crate) fn hash_bytes(hash: &str) -> Result<[u8; 32], ZcashError> {
    if hash.len() != 64 || !hash.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')) {
        return Err(ZcashError::Protocol);
    }
    let mut bytes = [0; 32];
    hex::decode_to_slice(hash, &mut bytes).map_err(|_| ZcashError::Protocol)?;
    bytes.reverse();
    Ok(bytes)
}
