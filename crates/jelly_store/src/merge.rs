use jelly_core::{
    Amount, TxCall, TxDetection, TxDirection, TxHeight, TxId, TxOutcome, TxRecord, TxSource,
};

/// What a later record can change in a stored row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Facts {
    pub(crate) direction: TxDirection,
    pub(crate) outcome: TxOutcome,
    pub(crate) detection: TxDetection,
    pub(crate) amount: Amount,
    pub(crate) fee: Option<Amount>,
    pub(crate) rent: Option<Amount>,
    pub(crate) counterparty: Option<String>,
    pub(crate) pays_for: Option<String>,
    pub(crate) height: TxHeight,
    pub(crate) timestamp_unix_secs: Option<i64>,
    pub(crate) replaced_txid: Option<String>,
    pub(crate) is_cancel: bool,
    pub(crate) reference: Option<String>,
    pub(crate) call: Option<TxCall>,
}

fn value(txid: &TxId) -> String {
    txid.value().to_owned()
}

impl Facts {
    pub(crate) fn of(record: &TxRecord) -> Self {
        Self {
            direction: record.direction,
            outcome: record.outcome,
            detection: record.detection,
            amount: record.amount,
            fee: record.fee,
            rent: record.rent,
            counterparty: record.counterparty.clone(),
            pays_for: record.pays_for.as_ref().map(value),
            height: record.height,
            timestamp_unix_secs: record.timestamp,
            replaced_txid: record.replaced.as_ref().map(|replaced| value(&replaced.txid)),
            is_cancel: record.replaced.as_ref().is_some_and(|replaced| replaced.is_canceled),
            reference: record.reference.clone(),
            call: record.call,
        }
    }

    pub(crate) fn merged(&self, record: &TxRecord) -> Self {
        // Only the send itself knows these, and it can be filed after a pass saw it.
        let sent = Self::of(record);
        let stored = Self {
            replaced_txid: self.replaced_txid.clone().or(sent.replaced_txid),
            is_cancel: self.is_cancel || sent.is_cancel,
            reference: record.reference.clone().or_else(|| self.reference.clone()),
            call: record.call.or(self.call),
            ..self.clone()
        };
        let is_stored_full = stored.detection == TxDetection::Full;
        let was_read = stored.outcome != TxOutcome::Unknown || stored.height != TxHeight::Unknown;
        if record.source == TxSource::Broadcast && is_stored_full && was_read {
            return stored;
        }
        let seen = Self::of(record);
        // A reverted call logged no transfer to yield to.
        let should_yield = seen.detection == TxDetection::BalanceDelta
            || (record.source == TxSource::Call && seen.outcome != TxOutcome::Failed);
        let (direction, amount, counterparty) = if is_stored_full && should_yield {
            (stored.direction, stored.amount, stored.counterparty)
        } else {
            (seen.direction, seen.amount, seen.counterparty.or(stored.counterparty))
        };
        // Such a record says that nothing moved. The row says how much was meant to.
        let has_not_run = matches!(seen.outcome, TxOutcome::Failed | TxOutcome::Replaced);
        let amount =
            if has_not_run && is_stored_full && amount.is_zero() { stored.amount } else { amount };
        // On other chains, a record without a height is one whose block isn't known yet. It can't
        // undo a mined position.
        let is_in_mempool = record.source == TxSource::Whole
            && seen.height == TxHeight::Unknown
            && record.asset.chain().is_utxo();
        let was_mined = stored.height != TxHeight::Unknown;
        Self {
            direction,
            outcome: if seen.outcome == TxOutcome::Unknown { stored.outcome } else { seen.outcome },
            detection: if is_stored_full { stored.detection } else { seen.detection },
            amount,
            fee: if record.source == TxSource::Whole { seen.fee } else { seen.fee.or(stored.fee) },
            rent: seen.rent.or(stored.rent),
            counterparty,
            pays_for: seen.pays_for.or(stored.pays_for).filter(|_| record.can_be_speed_up),
            height: match seen.height {
                TxHeight::Unknown if is_in_mempool => TxHeight::Unknown,
                TxHeight::Unknown => stored.height,
                TxHeight::StandIn(_) if was_mined => stored.height,
                TxHeight::StandIn(_) | TxHeight::Block(_) => seen.height,
            },
            // The block's time goes with the block. An unmined row keeps when it was first seen.
            timestamp_unix_secs: if is_in_mempool && was_mined {
                seen.timestamp_unix_secs
            } else {
                seen.timestamp_unix_secs.or(stored.timestamp_unix_secs)
            },
            replaced_txid: stored.replaced_txid,
            is_cancel: stored.is_cancel,
            reference: stored.reference,
            call: stored.call,
        }
    }
}

#[cfg(test)]
mod tests {
    use jelly_core::{AssetId, ChainId, ReplacedTx, TxRecordBuilder};

    use super::*;

    fn record(chain: ChainId) -> TxRecordBuilder {
        let txid = TxId::new(chain, "tx");
        let amount = Amount::from_base_units(5);
        TxRecord::builder(AssetId::Native(chain), 1, txid, TxDirection::Outgoing, amount)
    }

    fn at(chain: ChainId, height: TxHeight) -> TxRecordBuilder {
        match height {
            TxHeight::Unknown => record(chain),
            TxHeight::StandIn(height) => record(chain).confirmed_near(height, Some(9), height),
            TxHeight::Block(height) => record(chain).confirmed_at(height, Some(9), height),
        }
    }

    #[test]
    fn a_block_replaces_any_height_and_a_stand_in_only_a_missing_one() {
        use TxHeight::{Block, StandIn, Unknown};

        for (stored, seen, expected) in [
            (Unknown, Unknown, Unknown),
            (Unknown, StandIn(2), StandIn(2)),
            (Unknown, Block(2), Block(2)),
            (StandIn(1), Unknown, StandIn(1)),
            (StandIn(1), StandIn(2), StandIn(1)),
            (StandIn(1), Block(2), Block(2)),
            (Block(1), Unknown, Block(1)),
            (Block(1), StandIn(2), Block(1)),
            (Block(1), Block(2), Block(2)),
        ] {
            for source in [TxSource::Partial, TxSource::Call, TxSource::Whole] {
                let stored = Facts::of(&at(ChainId::Tron, stored).build());
                let merged = stored.merged(&at(ChainId::Tron, seen).source(source).build());
                assert_eq!(merged.height, expected, "{stored:?} then {seen:?} from {source:?}");
            }
        }
    }

    #[test]
    fn only_a_whole_utxo_record_without_a_block_takes_a_block_back() {
        for (chain, source, is_taken_back) in [
            (ChainId::Bitcoin, TxSource::Whole, true),
            (ChainId::Zcash, TxSource::Whole, true),
            (ChainId::Bitcoin, TxSource::Partial, false),
            (ChainId::Tron, TxSource::Whole, false),
        ] {
            let mined = Facts::of(&at(chain, TxHeight::Block(1)).build());
            let merged = mined.merged(&record(chain).source(source).build());
            let expected = if is_taken_back { (None, None) } else { (Some(1), Some(9)) };
            let found = (merged.height.value(), merged.timestamp_unix_secs);
            assert_eq!(found, expected, "{chain} from {source:?}");
        }
    }

    #[test]
    fn a_broadcast_fills_in_a_pending_row_and_changes_no_other() {
        let sent = record(ChainId::Bitcoin)
            .outcome(TxOutcome::Unknown)
            .source(TxSource::Broadcast)
            .fee(Amount::from_base_units(1))
            .build();
        for (outcome, height, is_changed) in [
            (TxOutcome::Unknown, TxHeight::Unknown, true),
            (TxOutcome::Unknown, TxHeight::Block(1), false),
            (TxOutcome::Success, TxHeight::Unknown, false),
            (TxOutcome::Failed, TxHeight::Unknown, false),
            (TxOutcome::Replaced, TxHeight::Unknown, false),
        ] {
            let stored = Facts::of(&at(ChainId::Bitcoin, height).outcome(outcome).build());
            let merged = stored.merged(&sent);
            assert_eq!(merged != stored, is_changed, "{outcome:?} at {height:?}");
        }
    }

    #[test]
    fn a_read_that_leaves_the_call_out_keeps_the_stored_one() {
        let named = Facts::of(&record(ChainId::Ethereum).call(Some(TxCall::Approval)).build());
        let unread = record(ChainId::Ethereum).build();
        assert_eq!(named.merged(&unread).call, Some(TxCall::Approval));
        assert_eq!(Facts::of(&unread).merged(&record(ChainId::Ethereum).build()).call, None);
    }

    /// A pass can see a replacement before the send that made it is filed.
    #[test]
    fn a_broadcast_says_what_it_replaced_and_carries_whenever_it_is_filed() {
        let original = TxId::new(ChainId::Ethereum, "stuck");
        let sent = record(ChainId::Ethereum).source(TxSource::Broadcast);
        let replaced = ReplacedTx { txid: original, is_canceled: true };
        let mut sent = sent.replaced(Some(replaced)).build();
        sent.reference = Some(String::from("rent"));
        for height in [TxHeight::Unknown, TxHeight::Block(1)] {
            let merged = Facts::of(&at(ChainId::Ethereum, height).build()).merged(&sent);
            assert_eq!(merged.replaced_txid.as_deref(), Some("stuck"), "{height:?}");
            assert!(merged.is_cancel, "{height:?}");
            assert_eq!(merged.reference.as_deref(), Some("rent"), "{height:?}");
        }
    }
}
