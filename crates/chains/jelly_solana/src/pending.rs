use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use jelly_core::{
    Amount, AssetId, TxDetection, TxDirection, TxId, TxOutcome, TxRecord, TxRecordBuilder,
};
use serde::{Deserialize, Serialize};

use crate::config::NATIVE;
use crate::rpc::SignatureStatus;
use crate::sign;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Tracked {
    pub(crate) signature: String,
    pub(crate) address_id: i64,
    pub(crate) payer: String,
    pub(crate) asset: AssetId,
    pub(crate) amount: u64,
    pub(crate) recipient: String,
    pub(crate) expiry_height: u64,
    /// Base64. A signed transaction is public, so storing it is safe.
    pub(crate) raw: String,
    #[serde(rename = "sent")]
    pub(crate) is_sent: bool,
}

impl Tracked {
    pub(crate) fn raw_bytes(&self) -> Option<Vec<u8>> {
        BASE64.decode(&self.raw).ok()
    }

    fn amount(&self) -> Amount {
        Amount::from(self.amount)
    }

    fn direction(&self) -> TxDirection {
        if self.recipient == self.payer { TxDirection::SelfTransfer } else { TxDirection::Outgoing }
    }

    pub(crate) fn is_signed_message(&self, message: &[u8]) -> bool {
        self.raw_bytes()
            .is_some_and(|bytes| bytes.get(sign::SIGNATURE_OVERHEAD_BYTES..) == Some(message))
    }

    /// Carries no fee, so the store keeps its figure until the signature walk writes the
    /// charged one. A failure is recorded as the walk reads it, a native outgoing zero.
    pub(crate) fn landed_record(&self, slot: u64, tip_slot: u64, is_failed: bool) -> TxRecord {
        let (asset, direction, moved, outcome) = if is_failed {
            (NATIVE, TxDirection::Outgoing, Amount::ZERO, TxOutcome::Failed)
        } else {
            (self.asset, self.direction(), self.amount(), TxOutcome::Success)
        };
        self.record(asset, direction, moved, outcome).confirmed_at(slot, None, tip_slot).build()
    }

    /// Settles the token row the submission wrote, since a failure is recorded as native. The
    /// native record carries the fee.
    pub(crate) fn failed_token_record(&self, slot: u64, tip_slot: u64) -> Option<TxRecord> {
        let AssetId::Token(_) = self.asset else { return None };
        let record = self
            .record(self.asset, self.direction(), Amount::ZERO, TxOutcome::Failed)
            .fee(Amount::ZERO)
            .rent(Amount::ZERO)
            .confirmed_at(slot, None, tip_slot)
            .build();
        Some(record)
    }

    /// Without `seen_at_secs` the store stamps the time, so the record never carries the Unix
    /// epoch.
    pub(crate) fn expired_record(&self, seen_at_secs: Option<i64>) -> TxRecord {
        let mut builder = self
            .record(self.asset, self.direction(), self.amount(), TxOutcome::Failed)
            .fee(Amount::ZERO)
            .rent(Amount::ZERO);
        if let Some(seen_at_secs) = seen_at_secs {
            builder = builder.seen_at(seen_at_secs);
        }
        builder.build()
    }

    fn record(
        &self,
        asset: AssetId,
        direction: TxDirection,
        amount: Amount,
        outcome: TxOutcome,
    ) -> TxRecordBuilder {
        TxRecord::builder(
            asset,
            self.address_id,
            TxId::new(asset.chain(), &self.signature),
            direction,
            amount,
        )
        .outcome(outcome)
        .detection(TxDetection::Full)
        .counterparty(self.recipient.clone())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Verdict {
    Landed {
        slot: u64,
        is_failed: bool,
        is_settled: bool,
    },
    InFlight,
    /// No status past the last valid block height, so a rebuild is safe.
    Expired,
}

pub(crate) fn verdict(
    status: Option<&SignatureStatus>,
    block_height: Option<u64>,
    expiry_height: u64,
) -> Verdict {
    match status {
        Some(status) => Verdict::Landed {
            slot: status.slot,
            is_failed: status.err.is_some(),
            is_settled: status.is_settled(),
        },
        None if block_height.is_some_and(|height| height > expiry_height) => Verdict::Expired,
        None => Verdict::InFlight,
    }
}

#[cfg(test)]
mod tests {
    use jelly_core::TokenId;

    use super::*;
    use crate::fixtures;
    use crate::rpc::{Commitment, TransactionFailure};

    fn tracked() -> Tracked {
        fixtures::tracked("sig", 7)
    }

    fn status(slot: u64, is_failed: bool, level: Option<Commitment>) -> SignatureStatus {
        SignatureStatus {
            slot,
            err: is_failed.then(|| TransactionFailure::new("InstructionError")),
            confirmation_status: level,
        }
    }

    #[test]
    fn a_status_means_it_landed_and_settles_only_on_a_vote() {
        let seen = status(100, false, Some(Commitment::Processed));
        assert_eq!(
            verdict(Some(&seen), Some(1), 330),
            Verdict::Landed { slot: 100, is_failed: false, is_settled: false }
        );
        let voted = status(100, false, Some(Commitment::Confirmed));
        assert_eq!(
            verdict(Some(&voted), Some(1), 330),
            Verdict::Landed { slot: 100, is_failed: false, is_settled: true }
        );
        let reverted = status(100, true, Some(Commitment::Finalized));
        assert_eq!(
            verdict(Some(&reverted), Some(1), 330),
            Verdict::Landed { slot: 100, is_failed: true, is_settled: true }
        );
    }

    #[test]
    fn no_status_is_in_flight_until_the_block_height_passes_the_window() {
        assert_eq!(verdict(None, Some(1), 330), Verdict::InFlight);
        assert_eq!(verdict(None, Some(330), 330), Verdict::InFlight, "the last valid height");
        assert_eq!(verdict(None, Some(331), 330), Verdict::Expired);
        assert_eq!(verdict(None, None, 330), Verdict::InFlight, "the silent endpoint's is unknown");
    }

    #[test]
    fn a_landed_record_keeps_the_fee_the_submission_wrote_and_a_dead_one_zeroes_it() {
        let entry = tracked();
        let landed = entry.landed_record(100, 105, false);
        assert_eq!(landed.outcome, TxOutcome::Success);
        assert_eq!(landed.direction, TxDirection::Outgoing);
        assert_eq!(landed.detection, TxDetection::Full);
        assert_eq!(landed.amount, Amount::from_base_units(1_000));
        assert_eq!(landed.height, Some(100));
        assert_eq!(landed.confirmations, 6);
        assert_eq!(landed.fee, None, "a fee that was charged is not overwritten with an estimate");
        assert_eq!(landed.rent, None, "nor a rent the review estimated");

        let failed = entry.landed_record(100, 100, true);
        assert_eq!(failed.outcome, TxOutcome::Failed);
        assert_eq!(failed.fee, None);

        let dead = entry.expired_record(Some(1_700_000_000));
        assert_eq!(dead.outcome, TxOutcome::Failed);
        assert_eq!(dead.fee, Some(Amount::ZERO), "nothing was charged");
        assert_eq!(dead.rent, Some(Amount::ZERO), "and no account was opened");
        assert_eq!(dead.height, None);
        assert_eq!(dead.timestamp, Some(1_700_000_000));
    }

    #[test]
    fn a_dead_record_with_no_clock_reading_carries_no_timestamp() {
        let dead = tracked().expired_record(None);
        assert_eq!(dead.timestamp, None);
        assert_eq!(dead.fee, Some(Amount::ZERO));
        assert_eq!(dead.outcome, TxOutcome::Failed);
    }

    #[test]
    fn a_send_to_the_payer_itself_is_reported_as_a_self_transfer() {
        let entry = Tracked { recipient: String::from("payer"), ..tracked() };
        let record = entry.landed_record(1, 1, false);
        assert_eq!(record.direction, TxDirection::SelfTransfer);
    }

    #[test]
    fn a_tracked_send_round_trips_with_its_asset() {
        let token = Tracked { asset: AssetId::Token(TokenId::UsdcSpl), is_sent: true, ..tracked() };
        let json = serde_json::to_string(&token).expect("it encodes");
        assert!(json.contains(r#""sent":true"#), "{json}");
        let back: Tracked = serde_json::from_str(&json).expect("it decodes");
        assert_eq!(back, token);
        assert_eq!(back.landed_record(1, 1, false).asset, AssetId::Token(TokenId::UsdcSpl));
    }
}
