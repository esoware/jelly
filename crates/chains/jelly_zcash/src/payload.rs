use std::collections::BTreeSet;

use jelly_core::{Amount, TxPayload};
use serde::{Deserialize, Serialize};
use zcash_primitives::transaction::TxVersion;
use zcash_protocol::{TxId, consensus::BranchId, value::Zatoshis};
use zcash_transparent::bundle::{OutPoint, TxOut};

use crate::address::{self, is_key_address, script};
use crate::config::{DUST_ZAT, MAX_INPUTS, branch_at, expiry_at};
use crate::entry::ENTRY;
use crate::error::ZcashError;
use crate::fee::{MAX_FEE_MULTIPLE, conventional_fee};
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
/// are a disk format. Change goes to the first of `sources`.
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
    pub(crate) held: HeldCoins,
    /// The coins past the most one payment can hold.
    pub(crate) overflow_count: usize,
    pub(crate) overflow_zat: u64,
}

/// Coins in the balance that a payment can't spend, each under one reason. Stored inside
/// `Payment`, so field names are a disk format.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HeldCoins {
    /// Paid by someone else and still in the mempool, where the payment can expire.
    pub unconfirmed: Amount,
    /// Zcash forbids transparent outputs in a transaction that spends a coinbase, and every payment
    /// built here has one.
    pub rewards: Amount,
    /// These need an unlocking script this adapter never signs.
    pub in_pubkey_outputs: Amount,
}

impl HeldCoins {
    pub(crate) fn covers(&self, missing_zat: u64) -> bool {
        [self.unconfirmed, self.rewards, self.in_pubkey_outputs]
            .into_iter()
            .try_fold(Amount::ZERO, Amount::checked_add)
            .is_some_and(|total| !total.is_zero() && total >= Amount::from(missing_zat))
    }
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
        if addresses != spenders {
            return Err(INVALID_PAYMENT);
        }
        let conventional_zat = conventional_fee(self.target_height, self.inputs.len());
        let paid_zat = self.fee_zat.checked_sub(self.dropped_change_zat).ok_or(INVALID_PAYMENT)?;
        let is_dropped_change_valid = if self.change_zat > 0 {
            self.dropped_change_zat == 0
        } else {
            self.dropped_change_zat < DUST_ZAT
        };
        if !is_dropped_change_valid
            || !(conventional_zat..=conventional_zat * MAX_FEE_MULTIPLE).contains(&paid_zat)
        {
            return Err(INVALID_PAYMENT);
        }
        Ok(())
    }

    /// Holds a sent payment only to its own numbers. The release that built it can have known other
    /// upgrades, expiries, and fees than this one.
    pub(crate) fn validate_stored(&self) -> Result<(), ZcashError> {
        let is_payable = |address: &str| address::script_pubkey(address).is_some();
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
    fn only_a_stored_send_can_pay_change_to_a_source_that_pays_nothing() {
        // Jelly 0.5.0 returned change to the first source of the request, whichever coins it spent.
        let source = |address_id, address: &str| Source { address_id, address: address.to_owned() };
        let target_height = 3_700_000;
        let payment = Payment {
            sources: vec![source(1, RECIPIENT), source(2, OWNER)],
            to: OWNER.to_owned(),
            target_height,
            expiry_height: expiry_at(target_height).unwrap(),
            inputs: vec![Utxo {
                txid: "11".repeat(32),
                index: 0,
                value_zat: 100_000,
                address: OWNER.to_owned(),
            }],
            amount_zat: 50_000,
            change_zat: 48_000,
            fee_zat: 2_000,
            dropped_change_zat: 0,
            left_out: LeftOut::default(),
        };
        payment.validate_stored().unwrap();
        payment.validate().unwrap_err();
        Payment { sources: vec![source(2, OWNER)], ..payment }.validate().unwrap();
    }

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
