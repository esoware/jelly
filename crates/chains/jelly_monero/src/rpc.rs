use std::collections::BTreeMap;

use jelly_core::EndpointLabel;
use jelly_net::NetError;
use monero_wallet::transaction::{Pruned, Transaction};
use serde::Deserialize;

use crate::broadcast::{BroadcastRefusal, BroadcastReply};
use crate::fee::{FeeLadder, MAX_PICONERO_PER_WEIGHT, TIER_CEILINGS_PICONERO};

const TARGET: &str = "jelly::monero::rpc";

const FEE_ABOVE_CEILING: &str = "the node quoted a fee above the ceiling";

/// A daemon that omits `quantization_mask` quantizes by one.
#[derive(Debug, Deserialize)]
pub(crate) struct FeeEstimateAnswer {
    status: String,
    fees: Option<Vec<u64>>,
    #[serde(default = "one")]
    quantization_mask: u64,
}

const fn one() -> u64 {
    1
}

impl FeeEstimateAnswer {
    pub(crate) fn ladder(&self, endpoint: &EndpointLabel) -> Result<FeeLadder, NetError> {
        if self.status != "OK" {
            return Err(NetError::protocol(endpoint, "the node reported no fee estimate"));
        }
        // The fourth tier is wallet2's priority tier, which no level pays.
        let Some([unimportant, normal, elevated, ..]) = self.fees.as_deref() else {
            return Err(NetError::protocol(endpoint, "the node quoted fewer than three fee tiers"));
        };
        let per_weight = [*unimportant, *normal, *elevated];
        // Rounding up to a mask at the ceiling adds at most one weight unit's fee.
        if self.quantization_mask > MAX_PICONERO_PER_WEIGHT {
            return Err(NetError::protocol(endpoint, "the node rounds fees up too far"));
        }
        let ladder = FeeLadder::new(per_weight, self.quantization_mask)
            .ok_or_else(|| NetError::protocol(endpoint, "the node quoted a zero fee"))?;
        for (rate, ceiling) in ladder.rates().iter().zip(TIER_CEILINGS_PICONERO) {
            if rate.per_weight() > ceiling {
                tracing::debug!(
                    target: TARGET,
                    %endpoint,
                    piconero_per_weight = rate.per_weight(),
                    ceiling_piconero_per_weight = ceiling,
                    "a quoted fee is above its ceiling"
                );
                return Err(NetError::protocol(endpoint, FEE_ABOVE_CEILING));
            }
        }
        Ok(ladder)
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct InfoAnswer {
    pub(crate) status: String,
    pub(crate) height: u64,
    pub(crate) block_weight_limit: u64,
}

/// Read apart from [`InfoAnswer`], so a tip needs none of the fields a fee does.
#[derive(Debug, Deserialize)]
pub(crate) struct TipAnswer {
    pub(crate) status: String,
    pub(crate) nettype: Option<String>,
    pub(crate) height: u64,
    pub(crate) synchronized: bool,
}

/// monerod leaves out an array that would be empty.
#[derive(Debug, Deserialize)]
pub(crate) struct TransactionsAnswer {
    status: String,
    #[serde(default)]
    txs: Vec<HeldTransaction>,
    #[serde(default)]
    missed_tx: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct HeldTransaction {
    tx_hash: String,
    in_pool: bool,
    pruned_as_hex: String,
    prunable_hash: String,
}

impl HeldTransaction {
    /// `None` unless it's the transaction it's said to be.
    fn read(&self) -> Option<([u8; 32], Transaction<Pruned>)> {
        let bytes = hex::decode(&self.pruned_as_hex).ok()?;
        let mut left = bytes.as_slice();
        let transaction = Transaction::<Pruned>::read(&mut left).ok()?;
        let txid = transaction.hash_with_prunable_hash(hash_in(&self.prunable_hash)?)?;
        (left.is_empty() && hash_in(&self.tx_hash) == Some(txid)).then_some((txid, transaction))
    }
}

fn hash_in(text: &str) -> Option<[u8; 32]> {
    hex::decode(text).ok()?.try_into().ok()
}

#[derive(Debug, Deserialize)]
pub(crate) struct PoolHashesAnswer {
    status: String,
    #[serde(default)]
    tx_hashes: Vec<String>,
}

impl PoolHashesAnswer {
    pub(crate) fn txids(&self) -> Option<Vec<[u8; 32]>> {
        if self.status != "OK" {
            return None;
        }
        self.tx_hashes.iter().map(|text| hash_in(text)).collect()
    }
}

impl TransactionsAnswer {
    pub(crate) fn holds(&self, txid: &str) -> Option<bool> {
        if self.status != "OK" {
            return None;
        }
        if self.txs.iter().any(|held| held.tx_hash == txid) {
            return Some(true);
        }
        self.missed_tx.iter().any(|missed| missed == txid).then_some(false)
    }

    /// By transaction id, and unchecked. A false one gives its transaction another id.
    pub(crate) fn prunable_hashes(&self) -> Option<BTreeMap<[u8; 32], [u8; 32]>> {
        if self.status != "OK" {
            return None;
        }
        self.txs
            .iter()
            .map(|held| Some((hash_in(&held.tx_hash)?, hash_in(&held.prunable_hash)?)))
            .collect()
    }

    pub(crate) fn pooled(&self) -> Option<Vec<([u8; 32], Transaction<Pruned>)>> {
        let is_answered = self.status == "OK";
        let pooled = self.txs.iter().filter(|held| held.in_pool);
        is_answered.then(|| pooled.filter_map(HeldTransaction::read).collect())
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct PoolStatsAnswer {
    pub(crate) status: String,
    pub(crate) pool_stats: PoolStats,
}

#[derive(Debug, Deserialize)]
pub(crate) struct PoolStats {
    /// monerod sums transaction weights here, not bytes.
    pub(crate) bytes_total: u64,
}

#[derive(Debug, Deserialize)]
pub(crate) struct HeadersAnswer {
    pub(crate) status: String,
    pub(crate) headers: Vec<Header>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct Header {
    pub(crate) height: u64,
    pub(crate) hash: String,
    pub(crate) block_weight: u64,
}

#[derive(Debug, Deserialize)]
pub(crate) struct SendRawAnswer {
    status: String,
    #[serde(default)]
    double_spend: bool,
    #[serde(default)]
    invalid_input: bool,
    #[serde(default)]
    overspend: bool,
    #[serde(default)]
    fee_too_low: bool,
    #[serde(default)]
    low_mixin: bool,
    #[serde(default)]
    invalid_output: bool,
    #[serde(default)]
    too_few_outputs: bool,
    #[serde(default)]
    too_big: bool,
    #[serde(default)]
    reason: String,
}

impl SendRawAnswer {
    const fn is_set(&self, refusal: BroadcastRefusal) -> bool {
        match refusal {
            BroadcastRefusal::DoubleSpend => self.double_spend,
            BroadcastRefusal::InvalidInput => self.invalid_input,
            BroadcastRefusal::Overspend => self.overspend,
            BroadcastRefusal::FeeTooLow => self.fee_too_low,
            BroadcastRefusal::LowMixin => self.low_mixin,
            BroadcastRefusal::InvalidOutput => self.invalid_output,
            BroadcastRefusal::TooFewOutputs => self.too_few_outputs,
            BroadcastRefusal::TooBig => self.too_big,
            BroadcastRefusal::Unclassified => false,
        }
    }

    /// monerod answers this from `CHECK_CORE_READY`, before it reads the transaction.
    pub(crate) fn is_busy(&self) -> bool {
        self.status == "BUSY"
    }

    fn refusal(&self) -> Option<BroadcastRefusal> {
        BroadcastRefusal::ALL.into_iter().find(|refusal| self.is_set(*refusal))
    }

    /// monerod also answers `OK` for a transaction already in its pool, so resending
    /// is safe. It sets a boolean for every refusal and sends their words only to its log.
    pub(crate) fn read(&self) -> BroadcastReply {
        if self.status == "OK" {
            return BroadcastReply::Accepted;
        }
        let refusal = self.refusal().unwrap_or(BroadcastRefusal::Unclassified);
        BroadcastReply::Refused(refusal.into_rejection(&self.reason))
    }
}

#[cfg(test)]
mod tests {
    use jelly_core::test_util::endpoint;
    use monero_interface::FeeRate;
    use serde_json::json;

    use super::*;
    use crate::fee::{MoneroPriority, estimate_fee, estimate_weight};

    fn estimate(json: &str) -> FeeEstimateAnswer {
        serde_json::from_str(json).expect("the fixture parses")
    }

    #[test]
    fn a_modern_daemon_quotes_every_tier_in_one_answer() {
        let answer = estimate(
            r#"{"status":"OK","fees":[20000,80000,320000,4000000],"fee":20000,
                "quantization_mask":10000}"#,
        );
        let ladder = answer.ladder(&endpoint()).expect("a ladder");
        assert_eq!(ladder.rate(MoneroPriority::Unimportant).per_weight(), 20_000);
        assert_eq!(ladder.rate(MoneroPriority::Normal).per_weight(), 80_000);
        assert_eq!(ladder.rate(MoneroPriority::Elevated).per_weight(), 320_000);
        assert_eq!(
            ladder.rate(MoneroPriority::Unimportant),
            FeeRate::new(20_000, 10_000).expect("a rate"),
            "every rate carries the daemon's quantization mask"
        );
    }

    /// The four tiers of each case in monero's `wallet_fee_cases_from_pdf`, in
    /// `tests/unit_tests/scaling_2021.cpp`.
    #[test]
    fn the_fee_tiers_of_the_2021_scaling_paper_are_taken() {
        for fees in [
            [20_000, 80_000, 320_000, 4_000_000],
            [20_000, 80_000, 320_000, 1_300_000],
            [890, 3_600, 68_000, 850_000],
            [800, 3_200, 64_000, 800_000],
            [800, 3_200, 64_000, 260_000],
        ] {
            let body = json!({"status": "OK", "fees": fees, "quantization_mask": 10_000});
            let ladder = estimate(&body.to_string()).ladder(&endpoint()).expect("a ladder");
            assert_eq!(ladder.rates().map(|rate| rate.per_weight())[..], fees[..3]);
        }
        let rate = FeeRate::new(890, 10_000).expect("a rate");
        assert_eq!(estimate_fee(rate, 1).base_units(), 1_370_000);
    }

    #[test]
    fn bug_each_tier_has_a_ceiling_of_its_own() {
        // wallet2's `MAX_2021_FEES_PER_BYTE`.
        let maxima = [1_200_000, 4_700_000, 19_000_000];
        let quoted = |fees: [u64; 3]| {
            let body = json!({"status": "OK", "fees": fees, "quantization_mask": 10_000});
            estimate(&body.to_string()).ladder(&endpoint())
        };
        assert_eq!(quoted(maxima).expect("a ladder").rates().map(|rate| rate.per_weight()), maxima);
        for tier in 0..3 {
            let mut fees = maxima;
            fees[tier] += 1;
            let refused = quoted(fees);
            assert!(
                matches!(refused, Err(NetError::Protocol { detail: FEE_ABOVE_CEILING, .. })),
                "expected {fees:?} to be refused for its tier {tier}, got {refused:?}"
            );
        }
    }

    #[test]
    fn the_pool_weight_is_read_off_the_pool_statistics() {
        let answer: PoolStatsAnswer = serde_json::from_str(
            r#"{"status":"OK","untrusted":false,"pool_stats":{"bytes_total":412345,
                "bytes_min":1500,"bytes_max":40000,"bytes_med":2200,"fee_total":91000000,
                "oldest":1700000000,"txs_total":120,"num_failing":0,"num_10m":3,
                "num_not_relayed":0,"histo_98pc":0,"histo":[{"txs":3,"bytes":6000}],
                "num_double_spends":0}}"#,
        )
        .expect("the fixture parses");
        assert_eq!(answer.status, "OK");
        assert_eq!(answer.pool_stats.bytes_total, 412_345);
    }

    #[test]
    fn a_quote_above_the_ceiling_a_zero_rate_a_short_table_or_a_failed_status_is_refused() {
        let cases = [
            r#"{"status":"OK","fees":[1,2,999999999999,4],"fee":1,"quantization_mask":1}"#,
            r#"{"status":"OK","fees":[0,2,3,4],"fee":1,"quantization_mask":1}"#,
            r#"{"status":"OK","fees":[1,2],"fee":1,"quantization_mask":1}"#,
            r#"{"status":"Failed","fee":1,"quantization_mask":1}"#,
        ];
        let seen: Vec<NetError> = cases
            .into_iter()
            .map(|case| {
                estimate(case).ladder(&endpoint()).expect_err("every one of these is unusable")
            })
            .collect();
        assert!(
            matches!(seen[0], NetError::Protocol { detail: FEE_ABOVE_CEILING, .. }),
            "{seen:?}"
        );
        for rest in &seen[1..] {
            assert!(matches!(rest, NetError::Protocol { .. }), "{rest:?}");
        }
    }

    #[test]
    fn bug_a_quantization_mask_cannot_lift_a_fee_past_the_ceiling() {
        // monerod's own mask is 10^4, from `PER_KB_FEE_QUANTIZATION_DECIMALS`. This is 5 XMR.
        let answer = estimate(
            r#"{"status":"OK","fees":[20000,80000,320000,4000000],"fee":20000,
                "quantization_mask":5000000000000}"#,
        );
        let ceiling = u128::from(MAX_PICONERO_PER_WEIGHT) * u128::from(estimate_weight(1));
        let fee = answer
            .ladder(&endpoint())
            .ok()
            .map(|ladder| estimate_fee(ladder.rate(MoneroPriority::Unimportant), 1).base_units());
        assert!(
            fee.is_none_or(|fee| fee <= ceiling),
            "expected a quote that costs more than {ceiling} piconero to be refused, but a \
             one-input transaction pays {fee:?}"
        );
    }

    #[test]
    fn a_broadcast_answer_is_read_from_its_booleans_and_not_its_words() {
        let ok: SendRawAnswer = serde_json::from_str(r#"{"status":"OK"}"#).expect("parses");
        assert_eq!(ok.read(), BroadcastReply::Accepted);

        let reason = "transaction fee is too low";
        for (boolean, refusal) in [
            ("double_spend", BroadcastRefusal::DoubleSpend),
            ("sanity_check_failed", BroadcastRefusal::Unclassified),
        ] {
            let answer: SendRawAnswer = serde_json::from_value(
                json!({"status": "Failed", boolean: true, "reason": reason}),
            )
            .expect("parses");
            assert_eq!(answer.read(), BroadcastReply::Refused(refusal.into_rejection(reason)));
        }
    }

    #[test]
    fn the_most_specific_boolean_set_classifies_the_refusal() {
        let several: SendRawAnswer = serde_json::from_str(
            r#"{"status":"Failed","fee_too_low":true,"overspend":false,"too_big":true}"#,
        )
        .expect("parses");
        assert_eq!(several.refusal(), Some(BroadcastRefusal::FeeTooLow));
        let none: SendRawAnswer = serde_json::from_str(r#"{"status":"Failed"}"#).expect("parses");
        assert_eq!(none.refusal(), None);
    }
}
