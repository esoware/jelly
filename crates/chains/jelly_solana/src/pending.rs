use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use jelly_core::{
    Amount, AssetId, EndpointLabel, TxDirection, TxId, TxOutcome, TxRecord, TxRecordBuilder,
    TxSource,
};
use serde::{Deserialize, Serialize};

use crate::client::{StatusReading, Tip};
use crate::config::{NATIVE, SolanaConfig};
use crate::rpc::{ListedSend, SignatureStatus};
use crate::sign;

/// Agave's `MAX_PROCESSING_AGE`.
pub(crate) const BLOCKHASH_BLOCKS: u64 = 150;

/// Far past what mainnet needs, since it skips about one slot in twenty.
const MAX_SLOTS_PER_BLOCK: u64 = 2;

/// For a stretch that skipped more.
const SKIPPED_SLOTS: u64 = 1_500;

/// Far longer than mainnet takes for the blocks of a window, about a minute.
const WINDOW_SECS: i64 = 300;

const LONG_CLOSED_SECS: i64 = 3_600;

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
    /// The Unix time by which its window is closed, whatever an endpoint says. Set by the first pass
    /// that follows it, and missing in a send 0.5.0 stored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) closes_secs: Option<i64>,
    /// The fee and any rent deposit. Zero in a send an older build stored.
    #[serde(default)]
    pub(crate) charge_lamports: u64,
    /// Base64. A signed transaction is public, so storing it is safe.
    pub(crate) raw: String,
    #[serde(rename = "sent")]
    pub(crate) is_sent: bool,
    /// Endpoints that took it. A node retries what it took by itself and ignores a resend.
    #[serde(skip)]
    pub(crate) had_by: Vec<EndpointLabel>,
}

impl Tracked {
    pub(crate) fn raw_bytes(&self) -> Option<Vec<u8>> {
        BASE64.decode(&self.raw).ok()
    }

    pub(crate) fn date(&mut self, block_height: u64, now_secs: i64) {
        let latest = now_secs.saturating_add(WINDOW_SECS);
        self.closes_secs = Some(match self.closes_secs {
            // Later only if the local clock was set back since.
            Some(closes_secs) => closes_secs.min(latest),
            None if block_height > self.expiry_height => now_secs,
            None => latest,
        });
    }

    /// For an hour by the local clock.
    pub(crate) fn is_long_closed(&self, now_secs: i64) -> bool {
        self.closes_secs
            .is_some_and(|closes_secs| now_secs.saturating_sub(closes_secs) >= LONG_CLOSED_SECS)
    }

    fn amount(&self) -> Amount {
        Amount::from(self.amount)
    }

    pub(crate) fn spends(&self, asset: AssetId) -> u64 {
        let is_moved = self.asset == asset && self.recipient != self.payer;
        let moved = if is_moved { self.amount } else { 0 };
        let charged = if asset == NATIVE { self.charge_lamports } else { 0 };
        moved.saturating_add(charged)
    }

    fn direction(&self) -> TxDirection {
        if self.recipient == self.payer { TxDirection::SelfTransfer } else { TxDirection::Outgoing }
    }

    pub(crate) fn is_signed_message(&self, message: &[u8]) -> bool {
        self.raw_bytes()
            .is_some_and(|bytes| bytes.get(sign::SIGNATURE_OVERHEAD_BYTES..) == Some(message))
    }

    /// For one whose submission never got to record it.
    pub(crate) fn sent_record(&self) -> TxRecord {
        self.record(self.asset, self.direction(), self.amount(), TxOutcome::Unknown)
            .source(TxSource::Broadcast)
            .build()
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
    /// Only a guess from a missing status, since a node has none for a send past its ledger.
    Expired,
}

pub(crate) fn landed(status: &SignatureStatus) -> Verdict {
    Verdict::Landed {
        slot: status.slot,
        is_failed: status.err.is_some(),
        is_settled: status.is_settled(),
    }
}

pub(crate) fn verdict(reading: &StatusReading, tip: Tip, expiry_height: u64) -> Verdict {
    match reading.status {
        Some(ref status) => landed(status),
        None if tip.slot_past(expiry_height).is_some_and(|past| past <= reading.slot) => {
            Verdict::Expired
        }
        None => Verdict::InFlight,
    }
}

/// Rooted rows of one payer, newest first, cut off at [`SolanaConfig::MAX_SIGNATURE_PAGE`].
#[derive(Debug, Clone)]
pub(crate) struct Listing {
    pub(crate) tip: Tip,
    pub(crate) rows: Vec<ListedSend>,
    pub(crate) first_slot: Option<u64>,
}

impl Listing {
    /// `None` when the node's ledger or the page stops short of where the send could have landed.
    pub(crate) fn verdict(&self, entry: &Tracked) -> Option<Verdict> {
        if let Some(row) = self.rows.iter().find(|row| row.signature == entry.signature) {
            let is_failed = row.err.is_some();
            return Some(Verdict::Landed { slot: row.slot, is_failed, is_settled: true });
        }
        let blocks_past = self.tip.block_height.checked_sub(entry.expiry_height)?;
        let slots_back = blocks_past
            .saturating_add(BLOCKHASH_BLOCKS)
            .saturating_mul(MAX_SLOTS_PER_BLOCK)
            .saturating_add(SKIPPED_SLOTS);
        let built_after = self.tip.slot.saturating_sub(slots_back);
        let is_kept = self.first_slot.is_some_and(|first_slot| first_slot <= built_after);
        let is_listed_through = self.rows.len() < SolanaConfig::MAX_SIGNATURE_PAGE as usize
            || self.rows.last().is_some_and(|row| row.slot < built_after);
        (blocks_past > 0 && is_kept && is_listed_through).then_some(Verdict::Expired)
    }
}

#[cfg(test)]
mod tests {
    use jelly_core::{TokenId, TxDetection, test_util::endpoint};

    use super::*;
    use crate::fixtures;
    use crate::rpc::{Commitment, TransactionFailure};

    fn tracked() -> Tracked {
        fixtures::tracked("sig", 7)
    }

    const TIP: Tip = Tip { slot: 1_000, block_height: 331 };

    fn landed(slot: u64, is_failed: bool, level: Commitment) -> StatusReading {
        let status = SignatureStatus {
            slot,
            err: is_failed.then(|| TransactionFailure::new("InstructionError")),
            confirmation_status: Some(level),
        };
        StatusReading { status: Some(status), slot: 100, endpoint: endpoint() }
    }

    #[test]
    fn a_status_means_it_landed_and_settles_only_on_a_vote() {
        let seen = landed(100, false, Commitment::Processed);
        assert_eq!(
            verdict(&seen, TIP, 330),
            Verdict::Landed { slot: 100, is_failed: false, is_settled: false }
        );
        let voted = landed(100, false, Commitment::Confirmed);
        assert_eq!(
            verdict(&voted, TIP, 330),
            Verdict::Landed { slot: 100, is_failed: false, is_settled: true }
        );
        let reverted = landed(100, true, Commitment::Finalized);
        assert_eq!(
            verdict(&reverted, TIP, 330),
            Verdict::Landed { slot: 100, is_failed: true, is_settled: true }
        );
    }

    #[test]
    fn no_status_is_in_flight_until_the_answers_own_slot_is_past_the_window() {
        let silent_at = |slot| StatusReading { status: None, slot, endpoint: endpoint() };
        for (block_height, slot, expected) in [
            (1, 1_000, Verdict::InFlight),
            (330, 1_000, Verdict::InFlight),
            (331, 999, Verdict::InFlight),
            (331, 1_000, Verdict::Expired),
            (340, 990, Verdict::InFlight),
            (340, 991, Verdict::Expired),
        ] {
            let tip = Tip { block_height, ..TIP };
            assert_eq!(verdict(&silent_at(slot), tip, 330), expected, "{block_height} at {slot}");
        }
    }

    #[test]
    fn a_listing_calls_a_send_dead_only_when_it_reaches_back_past_it() {
        const EXPIRY: u64 = 1_000_000;
        const SLOT: u64 = 9_000_000;
        let entry = Tracked { expiry_height: EXPIRY, ..tracked() };
        let row =
            |signature: &str, slot| ListedSend { signature: signature.to_owned(), slot, err: None };
        let listing = |blocks_past: u64, first_slot, rows| Listing {
            tip: Tip { slot: SLOT, block_height: EXPIRY + blocks_past },
            rows,
            first_slot,
        };
        let full_page = |oldest_slot| {
            let count = SolanaConfig::MAX_SIGNATURE_PAGE as usize;
            vec![row("another", oldest_slot); count]
        };
        for (case, listing, expected) in [
            ("whole ledger", listing(1, Some(0), Vec::new()), Some(Verdict::Expired)),
            (
                "days of ledger",
                listing(1, Some(SLOT - 500_000), Vec::new()),
                Some(Verdict::Expired),
            ),
            ("still valid", listing(0, Some(0), Vec::new()), None),
            ("pruned since", listing(1_000_000, Some(SLOT - 500_000), Vec::new()), None),
            ("freshly started", listing(1, Some(SLOT - 160), Vec::new()), None),
            ("ledger unreported", listing(1, None, Vec::new()), None),
            ("cut off after it", listing(1, Some(0), full_page(SLOT - 10)), None),
            (
                "cut off before it",
                listing(1, Some(0), full_page(SLOT - 5_000)),
                Some(Verdict::Expired),
            ),
            (
                "listed",
                listing(1, None, vec![row("sig", 7)]),
                Some(Verdict::Landed { slot: 7, is_failed: false, is_settled: true }),
            ),
        ] {
            assert_eq!(listing.verdict(&entry), expected, "{case}");
        }
    }

    #[test]
    fn a_landed_record_keeps_the_fee_the_submission_wrote_and_a_dead_one_zeroes_it() {
        let entry = tracked();
        let landed = entry.landed_record(100, 105, false);
        assert_eq!(landed.outcome, TxOutcome::Success);
        assert_eq!(landed.direction, TxDirection::Outgoing);
        assert_eq!(landed.detection, TxDetection::Full);
        assert_eq!(landed.amount, Amount::from_base_units(1_000));
        assert_eq!(landed.height.value(), Some(100));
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
        assert_eq!(dead.height.value(), None);
        assert_eq!(dead.timestamp, Some(1_700_000_000));
    }

    #[test]
    fn a_send_to_the_payer_itself_is_reported_as_a_self_transfer() {
        let entry = Tracked { recipient: String::from("payer"), ..tracked() };
        let record = entry.landed_record(1, 1, false);
        assert_eq!(record.direction, TxDirection::SelfTransfer);
    }

    #[test]
    fn a_tracked_send_round_trips_with_its_asset() {
        let token =
            Tracked { asset: AssetId::Token(TokenId::UsdcSpl.into()), is_sent: true, ..tracked() };
        let json = serde_json::to_string(&token).expect("it encodes");
        assert!(json.contains(r#""sent":true"#), "{json}");
        let back: Tracked = serde_json::from_str(&json).expect("it decodes");
        assert_eq!(back, token);
        assert_eq!(back.landed_record(1, 1, false).asset, AssetId::Token(TokenId::UsdcSpl.into()));
    }
}
