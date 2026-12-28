use std::collections::{BTreeMap, BTreeSet};

use jelly_core::{Amount, AssetId, TxDirection, TxId, TxOutcome, TxRecord, TxSource};
use serde::{Deserialize, Serialize};
use zcash_primitives::transaction::coinbase::is_coinbase;
use zcash_protocol::value::{BalanceError, Zatoshis};
use zcash_transparent::bundle::{OutPoint, TxOut};

use crate::address::{self, is_pay_to_pubkey, script};
use crate::client::TxInfo;
use crate::config::CHAIN;
use crate::entry::SPEC;
use crate::error::ZcashError;
use crate::payload::Payment;
use crate::zat::add;

/// Stored in the `zcash.transactions` scan cursor, so field names are a disk format.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Record {
    txid: String,
    direction: TxDirection,
    amount_zat: u64,
    /// Only the address that paid it has one.
    pub(crate) fee_zat: Option<u64>,
    pub(crate) counterparty: Option<String>,
    pub(crate) height: Option<u32>,
    timestamp: Option<i64>,
    /// The last block that can hold the transaction. `None` when it never expires, or was read
    /// before this was kept.
    expiry_height: Option<u32>,
    /// `None` when it was read before this was kept.
    #[serde(default)]
    pub(crate) is_reward: Option<bool>,
}

impl Record {
    /// A reward comes in with no sender, so any other record can't be one.
    pub(crate) fn rule_out_reward(&mut self) {
        if self.direction != TxDirection::Incoming || self.counterparty.is_some() {
            self.is_reward = Some(false);
        }
    }

    pub(crate) fn from_payment(payment: &Payment, txid: &str) -> Self {
        let recipient = script(&payment.to);
        let is_self = payment.sources.iter().any(|source| script(&source.address) == recipient);
        Self {
            txid: txid.to_owned(),
            direction: if is_self { TxDirection::SelfTransfer } else { TxDirection::Outgoing },
            amount_zat: if is_self {
                payment.amount_zat + payment.change_zat
            } else {
                payment.amount_zat
            },
            fee_zat: Some(payment.fee_zat),
            counterparty: (!is_self).then(|| payment.to.clone()),
            height: None,
            timestamp: None,
            expiry_height: Some(payment.expiry_height),
            is_reward: Some(false),
        }
    }

    /// Names the counterparty as `spelling` does when both are the same account. A script says
    /// nothing of the TEX address that was paid.
    pub(crate) fn spelled(mut self, spelling: Option<String>) -> Self {
        if let (Some(named), Some(spelling)) = (&mut self.counterparty, spelling)
            && address::script_pubkey(named) == address::script_pubkey(&spelling)
        {
            *named = spelling;
        }
        self
    }

    pub(crate) fn is_settled(&self, tip_height: u32) -> bool {
        self.height
            .is_some_and(|height| height <= tip_height.saturating_sub(SPEC.settled_confirmations))
    }

    pub(crate) const fn can_expire(&self) -> bool {
        self.expiry_height.is_some()
    }

    pub(crate) fn has_expired(&self, tip_height: u32) -> bool {
        self.expiry_height.is_some_and(|expiry_height| tip_height > expiry_height)
    }

    /// An expired transaction paid no fee. The amount stays what it tried to move.
    pub(crate) fn failed(&self, address_id: i64, tip_height: u32) -> TxRecord {
        let mut failed = self.tx_record(address_id, tip_height, TxOutcome::Failed);
        failed.fee = failed.fee.map(|_| Amount::ZERO);
        failed
    }

    pub(crate) fn tx_record(
        &self,
        address_id: i64,
        tip_height: u32,
        outcome: TxOutcome,
    ) -> TxRecord {
        let mut builder = TxRecord::builder(
            AssetId::Native(CHAIN),
            address_id,
            TxId::new(CHAIN, &self.txid),
            self.direction,
            Amount::from(self.amount_zat),
        )
        .outcome(outcome)
        .source(match outcome {
            TxOutcome::Success => TxSource::Whole,
            TxOutcome::Unknown => TxSource::Broadcast,
            TxOutcome::Failed | TxOutcome::Replaced => TxSource::Partial,
        });
        if let Some(fee_zat) = self.fee_zat {
            builder = builder.fee(Amount::from(fee_zat));
        }
        if let Some(counterparty) = &self.counterparty {
            builder = builder.counterparty(counterparty);
        }
        if let Some(height) = self.height {
            builder =
                builder.confirmed_at(u64::from(height), self.timestamp, u64::from(tip_height));
        } else if let Some(timestamp) = self.timestamp {
            builder = builder.seen_at(timestamp);
        }
        builder.build()
    }
}

/// Each record is what its address lost or gained. The fee goes to the owner of the first wallet
/// input, so the records add up to what left the wallet.
///
/// Strangers who helped fund it split its fee in a way it doesn't say, so the wallet's share stays
/// inside the amount.
pub(crate) fn summarize(
    info: &TxInfo,
    address: &str,
    own: &BTreeSet<String>,
    previous_outputs: &BTreeMap<OutPoint, TxOut<Zatoshis>>,
) -> Result<Record, ZcashError> {
    let owner_of = |output: &TxOut<Zatoshis>| {
        own.iter().map(String::as_str).find(|candidate| {
            output.script_pubkey() == &script(candidate) || is_pay_to_pubkey(output, candidate)
        })
    };
    let bundle = info.tx.transparent_bundle().ok_or(ZcashError::Protocol)?;
    let mut ours_in_zat = 0;
    let mut ours_out_zat = 0;
    let mut total_in_zat = 0;
    let mut total_out_zat = u64::from(info.tx.zip233_amount());
    let mut sender = None;
    let mut recipient = None;
    let mut stranger = None;
    let mut payer = None;
    let mut is_spender = false;
    let mut is_receiver = false;
    let mut has_stranger = false;
    if !is_coinbase(&info.tx) {
        for input in bundle.vin() {
            let output = previous_outputs.get(input.prevout()).ok_or(ZcashError::Protocol)?;
            let value_zat = u64::from(output.value());
            total_in_zat = add(total_in_zat, value_zat)?;
            let owner = owner_of(output);
            if owner == Some(address) {
                is_spender = true;
                ours_in_zat = add(ours_in_zat, value_zat)?;
            } else if sender.is_none() {
                sender = address::address_of(&output.script_pubkey().0.0);
            }
            match owner {
                Some(owner) => {
                    payer.get_or_insert(owner);
                }
                None => has_stranger = true,
            }
        }
    }
    // No address names a post-quantum output, but it still pays someone else.
    for output in bundle.pq_outputs() {
        total_out_zat = add(total_out_zat, u64::from(output.value()))?;
    }
    for output in bundle.vout() {
        let value_zat = u64::from(output.value());
        total_out_zat = add(total_out_zat, value_zat)?;
        let owner = owner_of(output);
        if owner == Some(address) {
            is_receiver = true;
            ours_out_zat = add(ours_out_zat, value_zat)?;
        } else {
            let named = address::address_of(&output.script_pubkey().0.0);
            if recipient.is_none() {
                recipient.clone_from(&named);
            }
            if stranger.is_none() && owner.is_none() {
                stranger = named;
            }
        }
    }
    if !is_spender && !is_receiver {
        return Err(ZcashError::Protocol);
    }
    let whole_fee_zat = info
        .tx
        .fee_paid::<BalanceError, _>(|point| Ok(previous_outputs.get(point).map(TxOut::value)))
        .map_err(|_| ZcashError::Protocol)?
        .map(u64::from);
    let fee_zat = whole_fee_zat
        .filter(|_| payer == Some(address) && !has_stranger)
        // Shielded or post-quantum funds make up a shortfall, and don't say whose they are.
        .filter(|fee_zat| total_in_zat >= total_out_zat + fee_zat);
    let cost_zat = add(ours_out_zat, fee_zat.unwrap_or_default())?;
    // What no output explains went to a shielded recipient we can't see.
    let (direction, amount_zat, counterparty) = if is_spender {
        match ours_in_zat.checked_sub(cost_zat) {
            Some(0) => (TxDirection::SelfTransfer, ours_out_zat, None),
            Some(lost_zat) => (TxDirection::Outgoing, lost_zat, stranger.or(recipient)),
            None => (TxDirection::Incoming, cost_zat - ours_in_zat, sender),
        }
    } else {
        (TxDirection::Incoming, ours_out_zat, sender)
    };
    Ok(Record {
        txid: info.tx.txid().to_string(),
        direction,
        amount_zat,
        fee_zat,
        counterparty,
        height: info.height,
        timestamp: info.block_unix_secs,
        expiry_height: Some(u32::from(info.tx.expiry_height())).filter(|height| *height > 0),
        is_reward: Some(is_coinbase(&info.tx)),
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use zcash_primitives::transaction::{Authorized, TransactionData, TxVersion};
    use zcash_protocol::{
        consensus::{BlockHeight, BranchId, MAIN_NETWORK},
        value::ZatBalance,
    };
    use zcash_script::script::Code;
    use zcash_transparent::{
        address::Script,
        bundle::{self, Bundle, TxIn},
    };

    use super::*;
    use crate::fixtures::key_address;

    const HEIGHT: u32 = 3_700_000;

    fn output(address: &str, value_zat: u64) -> TxOut<Zatoshis> {
        TxOut::new(Zatoshis::from_u64(value_zat).unwrap(), script(address))
    }

    fn pooled(
        funded: &[(&str, u64)],
        outputs: Vec<TxOut<Zatoshis>>,
    ) -> (TxInfo, BTreeMap<OutPoint, TxOut<Zatoshis>>) {
        let mut previous = BTreeMap::new();
        let mut vin = Vec::new();
        for (seed, (owner, value_zat)) in (1u8..).zip(funded) {
            let point = OutPoint::new([seed; 32], 0);
            previous.insert(point.clone(), output(owner, *value_zat));
            vin.push(TxIn::from_parts(point, Script(Code(vec![0, 0])), u32::MAX));
        }
        let tx = TransactionData::<Authorized>::from_parts(
            TxVersion::V5,
            BranchId::for_height(&MAIN_NETWORK, BlockHeight::from_u32(HEIGHT)),
            0,
            BlockHeight::from_u32(HEIGHT + 120),
            Some(Bundle::from_legacy_parts(vin, outputs, bundle::Authorized)),
            None,
            None,
            None,
        )
        .unwrap()
        .freeze()
        .unwrap();
        (TxInfo { tx: Arc::new(tx), height: Some(HEIGHT), block_unix_secs: None }, previous)
    }

    #[test]
    fn the_records_of_a_pooled_payment_add_up_to_the_payment() {
        let (first, second, theirs) = (key_address(7), key_address(8), key_address(9));
        let own = BTreeSet::from([first.clone(), second.clone()]);
        let (info, previous) = pooled(
            &[(&first, 70_000), (&second, 70_000)],
            vec![output(&theirs, 120_000), output(&first, 10_000)],
        );
        let paid = summarize(&info, &first, &own, &previous).unwrap();
        let joined = summarize(&info, &second, &own, &previous).unwrap();
        assert_eq!((paid.direction, paid.amount_zat), (TxDirection::Outgoing, 50_000));
        assert_eq!(paid.fee_zat, Some(10_000));
        assert_eq!((joined.direction, joined.amount_zat), (TxDirection::Outgoing, 70_000));
        assert_eq!(paid.amount_zat + joined.amount_zat, 120_000);
        for record in [&paid, &joined] {
            assert_eq!(record.counterparty.as_deref(), Some(theirs.as_str()));
        }
    }

    #[test]
    fn change_to_another_of_the_wallets_addresses_is_its_income() {
        let (change, spender, theirs) = (key_address(7), key_address(8), key_address(9));
        let own = BTreeSet::from([change.clone(), spender.clone()]);
        let (info, previous) =
            pooled(&[(&spender, 140_000)], vec![output(&change, 10_000), output(&theirs, 120_000)]);
        let sent = summarize(&info, &spender, &own, &previous).unwrap();
        assert_eq!((sent.direction, sent.amount_zat), (TxDirection::Outgoing, 130_000));
        assert_eq!(sent.counterparty.as_deref(), Some(theirs.as_str()));
        let received = summarize(&info, &change, &own, &previous).unwrap();
        assert_eq!((received.direction, received.amount_zat), (TxDirection::Incoming, 10_000));
        assert_eq!(sent.amount_zat - received.amount_zat, 120_000);
    }

    #[test]
    fn bug_a_payment_strangers_helped_fund_costs_the_address_only_what_it_put_in() {
        let (ours, theirs) = (key_address(7), key_address(9));
        let own = BTreeSet::from([ours.clone()]);
        let (info, previous) =
            pooled(&[(&ours, 20_000), (&theirs, 980_000)], vec![output(&theirs, 900_000)]);
        let record = summarize(&info, &ours, &own, &previous).unwrap();
        assert_eq!(record.direction, TxDirection::Outgoing);
        assert_eq!(
            record.amount_zat + record.fee_zat.unwrap_or_default(),
            20_000,
            "expected the amount and fee to add up to the 20000 zatoshis the address spent, not \
             the whole fee the strangers mostly paid, got {record:?}"
        );
    }

    #[test]
    fn bug_value_removed_from_circulation_is_recorded_as_spent() {
        let ours = key_address(7);
        let own = BTreeSet::from([ours.clone()]);
        let (spending, previous) = pooled(&[(&ours, 100_000)], vec![output(&ours, 38_000)]);
        // ZIP 233: a v7 transaction can remove value from circulation, which no output shows.
        let tx = TransactionData::<Authorized>::from_parts_v7(
            BranchId::Nu8,
            0,
            BlockHeight::from_u32(HEIGHT + 120),
            ZatBalance::const_from_i64(62_000),
            |point| previous.get(point).map(TxOut::value),
            Zatoshis::const_from_u64(60_000),
            Zatoshis::const_from_u64(2_000),
            spending.tx.transparent_bundle().cloned(),
            None,
            None,
            None,
        )
        .unwrap()
        .freeze()
        .unwrap();
        let info = TxInfo { tx: Arc::new(tx), ..spending };
        let record = summarize(&info, &ours, &own, &previous).unwrap();
        assert_eq!(
            (record.direction, record.amount_zat, record.fee_zat),
            (TxDirection::Outgoing, 60_000, Some(2_000)),
            "expected the 60000 zatoshis that left the wallet for no one to be spent, not a \
             transfer to itself that lost only the fee"
        );
    }
}
