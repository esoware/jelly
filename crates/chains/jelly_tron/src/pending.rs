//! After an ambiguous failure, resend the identical bytes. A fresh timestamp would make a
//! second payment.

use jelly_core::{
    Amount, AssetId, TxDirection, TxId, TxOutcome, TxRecord, TxRecordBuilder, TxSource,
};
use serde::{Deserialize, Serialize};

use crate::error::TronError;
use crate::raw::{self, Header};
use crate::rpc::{BlockRef, TransactionInfo};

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
    /// Offered in more than one attempt, so a refusal of one proves nothing.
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

    pub(crate) const fn is_call(&self) -> bool {
        matches!(self.asset, AssetId::Token(_))
    }

    fn record(&self, moved: Amount, outcome: TxOutcome) -> TxRecordBuilder {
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
    }

    /// For one whose submission never got to record it.
    pub(crate) fn sent_record(&self) -> TxRecord {
        self.record(self.amount, TxOutcome::Unknown).source(TxSource::Broadcast).build()
    }

    pub(crate) fn landed_record(&self, landed: &Landed, tip_height: u64) -> TxRecord {
        let has_failed = landed.outcome == TxOutcome::Failed;
        let moved = if has_failed { Amount::ZERO } else { self.amount };
        let mut record = self
            .record(moved, landed.outcome)
            .fee(Amount::from(landed.fee_sun))
            .confirmed_at(landed.height, landed.timestamp_millis.map(millis_to_secs), tip_height);
        if self.is_call() {
            record = record.source(TxSource::Call);
        }
        record.build()
    }

    pub(crate) fn expired_record(&self, head_unix_secs: i64) -> TxRecord {
        self.record(self.amount, TxOutcome::Failed)
            .fee(Amount::ZERO)
            .seen_at(head_unix_secs)
            .build()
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
    pub(crate) outcome: TxOutcome,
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

/// `is_held` while a block could still take the send.
pub(crate) fn verdict(
    info: &TransactionInfo,
    is_call: bool,
    is_held: bool,
    tip: &BlockRef,
) -> Verdict {
    if let Some(height) = info.height() {
        let landed = Landed {
            height,
            timestamp_millis: info.timestamp_millis(),
            fee_sun: info.fee_sun(),
            outcome: info.outcome(is_call),
        };
        return Verdict::Landed { landed, is_settled: tip.has_settled(height) };
    }
    if is_held { Verdict::InFlight } else { Verdict::Expired }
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
    tip.number.saturating_sub(blocks_since).saturating_add(window_blocks)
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
        let shallow = verdict(&receipt, false, false, &tip(100, 0));
        let Verdict::Landed { landed, is_settled } = shallow else {
            panic!("a receipt is a landing");
        };
        assert_eq!(landed.height, 100);
        assert_eq!(landed.fee_sun, 265_000);
        assert_eq!(landed.outcome, TxOutcome::Success);
        assert!(!is_settled, "one block deep is not solidified");

        let deep = verdict(&receipt, false, false, &tip(118, 0));
        assert!(matches!(deep, Verdict::Landed { is_settled: true, .. }));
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
        let before_wrap = Header { ref_block_bytes: [0xff, 0xf0], ..header };
        assert_eq!(last_height(&before_wrap, &tip(0x1_0002, 0)), 0xfff0 + 201);
        let named = Header { ref_block_bytes: [0xff, 0xff], ..before_wrap };
        assert_eq!(last_height(&named, &tip(u64::MAX, 0)), u64::MAX, "no height makes it panic");
    }

    #[test]
    fn only_a_landed_token_send_is_marked_as_read_from_its_call() {
        let landed =
            Landed { height: 9, timestamp_millis: None, fee_sun: 0, outcome: TxOutcome::Success };
        let token =
            Tracked { asset: AssetId::Token(TokenId::UsdtTrc20.into()), ..tracked("aa", 7) };
        assert_eq!(token.landed_record(&landed, 9).source, TxSource::Call);
        assert_ne!(tracked("aa", 7).landed_record(&landed, 9).source, TxSource::Call);
    }

    #[test]
    fn a_send_to_the_spending_address_itself_is_reported_as_one() {
        let entry = Tracked { recipient: String::from("TOwner"), ..tracked("aa", 7) };
        let landed =
            Landed { height: 1, timestamp_millis: None, fee_sun: 0, outcome: TxOutcome::Success };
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
