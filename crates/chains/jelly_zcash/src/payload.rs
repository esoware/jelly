use std::collections::BTreeSet;

use jelly_core::TxPayload;
use serde::{Deserialize, Serialize};
use zcash_primitives::transaction::TxVersion;
use zcash_protocol::{TxId, consensus::BranchId, value::Zatoshis};
use zcash_transparent::bundle::{OutPoint, TxOut};

use crate::address::{CODEC, is_key_address, script};
use crate::config::{DUST_ZAT, MAX_INPUTS, branch_at, expiry_at};
use crate::entry::ENTRY;
use crate::error::ZcashError;
use crate::fee::{conventional_fee, max_fee_multiple};
use crate::zat::{add, zatoshis};

pub(crate) const INVALID_PAYMENT: ZcashError =
    ZcashError::Invalid("The Zcash payment is not valid. Build it again.");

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

/// Stored in the `UnsignedTx` payload and the `zcash.sends` reservation, so field names
/// are a disk format. `sources` keep the request's order, and change goes to the first.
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
    #[serde(default, skip_serializing_if = "LeftOut::is_empty")]
    pub(crate) left_out: LeftOut,
}

/// What a payment of the maximum leaves in the wallet. Stored inside `Payment`, so field names are a
/// disk format.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LeftOut {
    pub(crate) unconfirmed_zat: u64,
    pub(crate) rewards_zat: u64,
    /// The coins past the most one payment can hold.
    pub(crate) overflow_count: usize,
    pub(crate) overflow_zat: u64,
}

impl LeftOut {
    fn is_empty(&self) -> bool {
        *self == Self::default()
    }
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

    /// Holds a payment to the rules this release builds and signs by.
    pub(crate) fn validate(&self) -> Result<(), ZcashError> {
        self.validate_stored()?;
        let is_canonical = |address: &str| {
            ENTRY.validate_address(address).is_ok_and(|checked| checked.value() == address)
        };
        let addresses: BTreeSet<&str> =
            self.sources.iter().map(|source| source.address.as_str()).collect();
        let address_ids: BTreeSet<i64> =
            self.sources.iter().map(|source| source.address_id).collect();
        if addresses.len() != self.sources.len()
            || address_ids.len() != self.sources.len()
            || self.inputs.len() > MAX_INPUTS
            || !TxVersion::V5.valid_in_branch(self.branch())
            || expiry_at(self.target_height).ok() != Some(self.expiry_height)
            || self.amount_zat < DUST_ZAT
            || (self.change_zat != 0 && self.change_zat < DUST_ZAT)
            || !self
                .sources
                .iter()
                .all(|source| is_key_address(&source.address) && is_canonical(&source.address))
            || !is_canonical(&self.to)
        {
            return Err(INVALID_PAYMENT);
        }
        let spenders: BTreeSet<&str> =
            self.inputs.iter().map(|coin| coin.address.as_str()).collect();
        let change_address = self.change_address();
        let is_moved = |address: &str| {
            spenders.contains(address) || (self.change_zat > 0 && address == change_address)
        };
        if !addresses.iter().all(|address| is_moved(address)) {
            return Err(INVALID_PAYMENT);
        }
        let recipient = script(&self.to);
        let change = script(change_address);
        let plain_zat = conventional_fee(self.target_height, &self.inputs, &[&recipient])?;
        let with_change_zat =
            conventional_fee(self.target_height, &self.inputs, &[&recipient, &change])?;
        let paid_zat = self.fee_zat.checked_sub(self.dropped_change_zat).ok_or(INVALID_PAYMENT)?;
        let maximum_zat = with_change_zat * max_fee_multiple(self.target_height);
        let is_fee_valid = if self.change_zat > 0 {
            self.dropped_change_zat == 0 && paid_zat >= with_change_zat && paid_zat <= maximum_zat
        } else {
            self.dropped_change_zat < DUST_ZAT && paid_zat >= plain_zat && paid_zat <= maximum_zat
        };
        is_fee_valid.then_some(()).ok_or(INVALID_PAYMENT)
    }

    /// Holds a sent payment only to its own numbers. The release that built it can have known other
    /// upgrades, expiries, and fees than this one.
    pub(crate) fn validate_stored(&self) -> Result<(), ZcashError> {
        let is_payable = |address: &str| CODEC.script_pubkey(address).is_some();
        if self.sources.is_empty()
            || self.inputs.is_empty()
            || !self.sources.iter().all(|source| is_payable(&source.address))
            || !is_payable(&self.to)
        {
            return Err(INVALID_PAYMENT);
        }
        let mut outpoints = BTreeSet::new();
        let mut total_zat = 0;
        for coin in &self.inputs {
            if hash_bytes(&coin.txid).is_err()
                || !outpoints.insert((&coin.txid, coin.index))
                || coin.value_zat == 0
                || !self.sources.iter().any(|source| source.address == coin.address)
            {
                return Err(INVALID_PAYMENT);
            }
            total_zat = add(total_zat, coin.value_zat).map_err(|_| INVALID_PAYMENT)?;
        }
        let spent_zat = add(self.amount_zat, self.change_zat)
            .and_then(|sum_zat| add(sum_zat, self.fee_zat))
            .map_err(|_| INVALID_PAYMENT)?;
        (spent_zat == total_zat).then_some(()).ok_or(INVALID_PAYMENT)
    }

    pub(crate) fn encode(&self) -> TxPayload {
        TxPayload::from_bytes(serde_json::to_vec(self).expect("a payment serializes"))
    }

    pub(crate) fn decode(payload: &TxPayload) -> Result<Self, ZcashError> {
        let payment: Self =
            serde_json::from_slice(payload.as_bytes()).map_err(|_| INVALID_PAYMENT)?;
        payment.validate()?;
        Ok(payment)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::{OWNER, RECIPIENT};

    #[test]
    fn only_a_stored_send_can_have_an_expiry_this_release_gives_no_payment() {
        // NU6.3 starts at 3428143 and NU7 at 3543405.
        for (target_height, expiry_blocks, is_valid) in [
            (3_428_142, 0, true),
            (3_428_142, 40, false),
            (3_543_364, 40, true),
            (3_543_365, 39, true),
            (3_543_365, 40, false),
            (3_543_405, 120, true),
            (3_543_405, 40, false),
        ] {
            let payment = Payment {
                sources: vec![Source { address_id: 1, address: OWNER.to_owned() }],
                to: RECIPIENT.to_owned(),
                target_height,
                expiry_height: target_height + expiry_blocks,
                inputs: vec![Utxo {
                    txid: "11".repeat(32),
                    index: 0,
                    value_zat: 100_000,
                    address: OWNER.to_owned(),
                }],
                amount_zat: 90_000,
                change_zat: 0,
                fee_zat: 10_000,
                dropped_change_zat: 0,
                left_out: LeftOut::default(),
            };
            assert_eq!(
                (payment.validate().is_ok(), payment.validate_stored().is_ok()),
                (is_valid, true),
                "{expiry_blocks} blocks from height {target_height}"
            );
        }
    }
}
