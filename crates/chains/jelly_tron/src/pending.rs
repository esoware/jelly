//! After an ambiguous failure, resend the identical bytes. A fresh timestamp would make a
//! second payment.

use jelly_core::{Amount, AssetId, TxDirection, TxId, TxOutcome, TxRecord, TxRecordBuilder};
use serde::{Deserialize, Serialize};

use crate::error::TronError;
use crate::raw::{self, Header};
use crate::rpc::{BlockRef, ContractResult, TransactionInfo};

/// java-tron's `ChainConstant.BLOCK_PRODUCED_INTERVAL`. Two blocks are never closer.
const BLOCK_MILLIS: i64 = 3_000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Tracked {
    pub(crate) txid: String,
    pub(crate) address_id: i64,
    pub(crate) owner: String,
    pub(crate) recipient: String,
    pub(crate) asset: AssetId,
    pub(crate) amount: Amount,
    #[serde(rename = "expirationMs")]
    pub(crate) expiration_millis: i64,
    /// Signed bytes, hex, kept for a resend. A signed transaction is public.
    pub(crate) raw: String,
    #[serde(rename = "sent")]
    pub(crate) is_sent: bool,
    /// The block it was last reported in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) height: Option<u64>,
    /// Whether an endpoint can have got these bytes from more than one attempt.
    #[serde(skip)]
    pub(crate) is_reoffered: bool,
}

impl Tracked {
    pub(crate) fn header(&self) -> Result<Header, TronError> {
        let signed = hex::decode(&self.raw)
            .map_err(|_| TronError::Foreign { detail: "stored bytes that are not hex" })?;
        let (raw_data, _) = raw::signed_parts(&signed)?;
        Ok(raw::decode(&raw_data)?.header)
    }

    fn record(&self, moved: Amount, outcome: TxOutcome, fee: Amount) -> TxRecordBuilder {
        let direction = if self.recipient == self.owner {
            TxDirection::SelfTransfer
        } else {
            TxDirection::Outgoing
        };
        TxRecord::builder(
            self.asset,
            self.address_id,
            TxId::new(self.asset.chain(), &self.txid),
            direction,
            moved,
        )
        .outcome(outcome)
        .counterparty(self.recipient.clone())
        .fee(fee)
    }

    pub(crate) fn landed_record(&self, landed: &Landed, tip_height: u64) -> TxRecord {
        let (outcome, moved) = if landed.result.is_success() {
            (TxOutcome::Success, self.amount)
        } else {
            (TxOutcome::Failed, Amount::ZERO)
        };
        let mut record = self.record(moved, outcome, Amount::from(landed.fee_sun)).confirmed_at(
            landed.height,
            landed.timestamp_millis.map(millis_to_secs),
            tip_height,
        );
        if matches!(self.asset, AssetId::Token(_)) {
            record = record.read_from_call();
        }
        record.build()
    }

    pub(crate) fn expired_record(&self, head_unix_secs: i64) -> TxRecord {
        self.record(Amount::ZERO, TxOutcome::Failed, Amount::ZERO).seen_at(head_unix_secs).build()
    }
}

pub(crate) const fn millis_to_secs(millis: i64) -> i64 {
    millis / 1_000
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Landed {
    pub(crate) height: u64,
    pub(crate) timestamp_millis: Option<i64>,
    pub(crate) fee_sun: u64,
    pub(crate) result: ContractResult,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Verdict {
    Landed {
        landed: Landed,
        is_settled: bool,
    },
    InFlight,
    /// Can never land, so a rebuild is safe.
    Expired,
}

/// `last_height` is the last block the send can be in. Until that solidifies, a node a few blocks
/// behind can miss it, or a fork can put it there.
pub(crate) fn verdict(
    info: &TransactionInfo,
    is_held: bool,
    tip: &BlockRef,
    last_height: u64,
) -> Verdict {
    if let Some(height) = info.height() {
        let landed = Landed {
            height,
            timestamp_millis: info.timestamp_millis(),
            fee_sun: info.fee_sun(),
            result: info.result(),
        };
        return Verdict::Landed { landed, is_settled: tip.has_settled(height) };
    }
    if is_held || !tip.has_settled(last_height) {
        return Verdict::InFlight;
    }
    Verdict::Expired
}

/// Counted from the block the header names by its low sixteen bits, so a missed slot or a head far
/// past it only puts the answer too high. A head before that block is no use here.
///
/// The last block is one more, since java-tron can judge a block by the time of the one before.
pub(crate) fn last_height(header: &Header, tip: &BlockRef) -> u64 {
    let named = u64::from(u16::from_be_bytes(header.ref_block_bytes));
    let blocks_since = tip.number.wrapping_sub(named) % (1 << 16);
    let window_millis = header.expiration_millis.saturating_sub(header.timestamp_millis);
    let window_blocks = u64::try_from(window_millis / BLOCK_MILLIS).unwrap_or_default() + 1;
    tip.number.saturating_sub(blocks_since) + window_blocks
}

/// java-tron refuses a transaction whose expiration isn't after the head block's timestamp.
pub(crate) const fn has_expired(tip: &BlockRef, expiration_millis: i64) -> bool {
    tip.timestamp_millis >= expiration_millis
}

#[cfg(test)]
mod tests {
    use jelly_core::TokenId;

    use super::*;
    use crate::fixtures::{header, tracked};

    fn info(body: &str) -> TransactionInfo {
        serde_json::from_str(body).expect("a receipt decodes")
    }

    fn tip(number: u64, timestamp_millis: i64) -> BlockRef {
        BlockRef { number, block_id: [0u8; 32], timestamp_millis }
    }

    #[test]
    fn a_receipt_means_it_landed_and_it_settles_once_it_is_deep_enough() {
        let receipt = info(r#"{"id":"aa","blockNumber":100,"blockTimeStamp":1000,"fee":265000}"#);
        let shallow = verdict(&receipt, false, &tip(100, 0), 1_000_000);
        let Verdict::Landed { landed, is_settled } = shallow else {
            panic!("a receipt is a landing");
        };
        assert_eq!(landed.height, 100);
        assert_eq!(landed.fee_sun, 265_000);
        assert_eq!(landed.result, ContractResult::Success);
        assert!(!is_settled, "one block deep is not solidified");

        let deep = verdict(&receipt, false, &tip(118, 0), 1_000_000);
        assert!(matches!(deep, Verdict::Landed { is_settled: true, .. }));
    }

    #[test]
    fn no_receipt_is_in_flight_while_a_node_holds_it_or_the_window_is_open() {
        let missing = info("{}");
        assert_eq!(verdict(&missing, true, &tip(9_000, 0), 1_000), Verdict::InFlight);
        assert_eq!(verdict(&missing, false, &tip(1_000, 0), 1_000), Verdict::InFlight);
        assert_eq!(verdict(&missing, false, &tip(1_017, 0), 1_000), Verdict::InFlight);
        assert_eq!(
            verdict(&missing, false, &tip(1_018, 0), 1_000),
            Verdict::Expired,
            "nineteen blocks deep is solidified"
        );
    }

    #[test]
    fn a_window_ends_no_earlier_than_the_last_block_that_could_take_the_send() {
        let header = header();
        let built_on = 85_304_913;
        for blocks in [0, 1, 200, 65_535] {
            assert_eq!(last_height(&header, &tip(built_on + blocks, 0)), built_on + 201);
        }
        assert_eq!(
            last_height(&header, &tip(built_on + 65_536, 0)),
            built_on + 65_737,
            "the block's low bits come round again, which only makes the wait longer"
        );
    }

    #[test]
    fn a_landed_failure_moves_nothing_and_still_records_the_fee_it_burned() {
        let receipt = info(
            r#"{"id":"aa","blockNumber":9,"blockTimeStamp":9000,"fee":345000,"receipt":{"result":"OUT_OF_ENERGY"}}"#,
        );
        let Verdict::Landed { landed, .. } = verdict(&receipt, false, &tip(9, 0), 1) else {
            panic!("a receipt is a landing");
        };
        let record = tracked("aa", 7).landed_record(&landed, 9);
        assert_eq!(record.outcome, TxOutcome::Failed);
        assert_eq!(record.amount, Amount::ZERO, "a failure never contributes to a total");
        assert_eq!(record.fee, Some(Amount::from_base_units(345_000)));
        assert_eq!(record.height, Some(9));
        assert_eq!(record.timestamp, Some(9), "milliseconds become seconds");
        assert_eq!(record.confirmations, 1);
        assert_eq!(record.direction, TxDirection::Outgoing);
    }

    #[test]
    fn only_a_landed_token_send_is_marked_as_read_from_its_call() {
        let landed = Landed {
            height: 9,
            timestamp_millis: None,
            fee_sun: 0,
            result: ContractResult::Success,
        };
        let token =
            Tracked { asset: AssetId::Token(TokenId::UsdtTrc20.into()), ..tracked("aa", 7) };
        assert!(token.landed_record(&landed, 9).is_from_call);
        assert!(!tracked("aa", 7).landed_record(&landed, 9).is_from_call);
    }

    #[test]
    fn a_send_that_expired_records_a_zero_fee_because_nothing_was_charged() {
        let record = tracked("aa", 7).expired_record(millis_to_secs(1_786_599_999_000));
        assert_eq!(record.outcome, TxOutcome::Failed);
        assert_eq!(record.fee, Some(Amount::ZERO));
        assert_eq!(record.height, None);
        assert_eq!(record.timestamp, Some(1_786_599_999));
    }

    #[test]
    fn a_send_to_the_spending_address_itself_is_reported_as_one() {
        let entry = Tracked { recipient: String::from("TOwner"), ..tracked("aa", 7) };
        let landed = Landed {
            height: 1,
            timestamp_millis: None,
            fee_sun: 0,
            result: ContractResult::Success,
        };
        assert_eq!(entry.landed_record(&landed, 1).direction, TxDirection::SelfTransfer);
        assert_eq!(entry.expired_record(9).direction, TxDirection::SelfTransfer);
    }

    #[test]
    fn a_tracked_send_round_trips_through_its_stored_form() {
        let token =
            Tracked { asset: AssetId::Token(TokenId::UsdtTrc20.into()), ..tracked("aa", 7) };
        let json = serde_json::to_string(&token).expect("it encodes");
        let back: Tracked = serde_json::from_str(&json).expect("it decodes");
        assert_eq!(back, token);
        assert!(json.contains("\"1000\""), "money crosses as a decimal string");
        assert!(json.contains("\"expirationMs\":"), "{json}");
        assert!(json.contains("\"sent\":"), "{json}");
    }
}
