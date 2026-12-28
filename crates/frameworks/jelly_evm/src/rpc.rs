//! Answer types carry only the members the adapter reads, so an endpoint can't make
//! the process allocate fields nothing uses.

use alloy::primitives::{Address, B256, Bytes, U256};
use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize};

use crate::error::EvmError;
use crate::{abi, units};

/// An estimate sets `from`, because some providers check the value against the
/// sender's balance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CallObject {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) from: Option<Address>,
    pub(crate) to: Address,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) value: Option<U256>,
    #[serde(skip_serializing_if = "no_calldata")]
    pub(crate) input: Bytes,
}

/// Some providers read an `input` of `0x` as a request to run empty code.
fn no_calldata(input: &Bytes) -> bool {
    input.as_ref().is_empty()
}

impl CallObject {
    pub(crate) fn read(to: Address, data: Vec<u8>) -> Self {
        Self { from: None, to, value: None, input: Bytes::from(data) }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LogFilter {
    #[serde(with = "alloy::serde::quantity")]
    pub(crate) from_block: u64,
    #[serde(with = "alloy::serde::quantity")]
    pub(crate) to_block: u64,
    pub(crate) address: Vec<Address>,
    pub(crate) topics: Vec<Option<Vec<B256>>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LogEntry {
    pub(crate) address: Address,
    #[serde(default)]
    pub(crate) topics: Vec<B256>,
    #[serde(default)]
    pub(crate) data: Bytes,
    #[serde(default, with = "alloy::serde::quantity::opt")]
    pub(crate) block_number: Option<u64>,
    /// Only newer nodes serve this.
    #[serde(default, with = "alloy::serde::quantity::opt")]
    pub(crate) block_timestamp: Option<u64>,
    pub(crate) transaction_hash: Option<B256>,
    #[serde(default, with = "alloy::serde::quantity::opt")]
    pub(crate) log_index: Option<u64>,
    /// Set when a reorg removed the log. Nothing may be recorded from one.
    #[serde(default)]
    pub(crate) removed: bool,
}

impl LogEntry {
    /// Both members are required, because defaulting either would collapse distinct
    /// transfers onto one key.
    pub(crate) const fn position(&self) -> Option<(B256, u64)> {
        match (self.transaction_hash, self.log_index) {
            (Some(hash), Some(index)) => Some((hash, index)),
            _ => None,
        }
    }
}

/// Nodes omit `status` and `effectiveGasPrice` from very old receipts. Absent means
/// unknown, never failed or free.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Receipt {
    pub(crate) transaction_hash: B256,
    #[serde(default, with = "alloy::serde::quantity::opt")]
    pub(crate) status: Option<u8>,
    #[serde(default, with = "alloy::serde::quantity::opt")]
    pub(crate) gas_used: Option<u64>,
    #[serde(default, with = "alloy::serde::quantity::opt")]
    pub(crate) effective_gas_price: Option<u128>,
    #[serde(default, with = "alloy::serde::quantity::opt")]
    pub(crate) l1_fee: Option<u128>,
    #[serde(default, with = "alloy::serde::quantity::opt")]
    pub(crate) operator_fee_scalar: Option<u128>,
    #[serde(default, with = "alloy::serde::quantity::opt")]
    pub(crate) operator_fee_constant: Option<u128>,
    #[serde(default, with = "alloy::serde::quantity::opt")]
    pub(crate) block_number: Option<u64>,
    pub(crate) block_hash: Option<B256>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) logs: Option<Vec<ReceiptLog>>,
}

/// What an OP Stack chain can charge on top of gas and data. OP Mainnet and Base charge nothing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct OperatorFee {
    pub(crate) scalar: u128,
    pub(crate) constant_wei: u128,
}

impl OperatorFee {
    /// In Jovian's form. Isthmus divided by a million instead, while neither chain charged one.
    pub(crate) fn wei(self, gas: u64) -> Option<u128> {
        self.scalar.checked_mul(100)?.checked_mul(gas.into())?.checked_add(self.constant_wei)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ReceiptLog {
    #[serde(default)]
    topics: Vec<B256>,
}

impl Receipt {
    /// For a mined transaction whose receipt is gone.
    pub(crate) const fn unstated(transaction_hash: B256, landing: Landing) -> Self {
        Self {
            transaction_hash,
            status: None,
            gas_used: None,
            effective_gas_price: None,
            l1_fee: None,
            operator_fee_scalar: None,
            operator_fee_constant: None,
            block_number: Some(landing.height),
            block_hash: landing.block_hash,
            logs: None,
        }
    }

    /// Tokens from before ERC-20 settled log the payer as data, not as a topic.
    pub(crate) fn can_have_paid_tokens(&self, payer: Address) -> bool {
        self.logs.as_ref().is_none_or(|logs| {
            logs.iter().any(|log| {
                log.topics.first() == Some(&abi::TRANSFER_TOPIC)
                    && log.topics.get(1).is_none_or(|from| *from == payer.into_word())
            })
        })
    }

    pub(crate) const fn landing(&self) -> Option<Landing> {
        match self.block_number {
            Some(height) => Some(Landing { height, block_hash: self.block_hash }),
            None => None,
        }
    }

    pub(crate) const fn execution(&self) -> Execution {
        match self.status {
            Some(1) => Execution::Succeeded,
            Some(_) => Execution::Reverted,
            None => Execution::Unknown,
        }
    }

    pub(crate) fn fee_wei(&self) -> Option<u128> {
        let used = self.gas_used?;
        let price = self.effective_gas_price?;
        let operator_fee = OperatorFee {
            scalar: self.operator_fee_scalar.unwrap_or(0),
            constant_wei: self.operator_fee_constant.unwrap_or(0),
        };
        price
            .checked_mul(u128::from(used))?
            .checked_add(self.l1_fee.unwrap_or(0))?
            .checked_add(operator_fee.wei(used)?)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Landing {
    pub(crate) height: u64,
    pub(crate) block_hash: Option<B256>,
}

/// `block_number` is null in the mempool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct KnownTx {
    pub(crate) hash: Option<B256>,
    #[serde(default, with = "alloy::serde::quantity::opt")]
    pub(crate) block_number: Option<u64>,
    pub(crate) block_hash: Option<B256>,
    /// What an OP Stack deposit creates for its sender before it moves the value.
    #[serde(default, with = "alloy::serde::quantity::opt")]
    pub(crate) mint: Option<u128>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub(crate) struct BlockHead {
    #[serde(with = "alloy::serde::quantity")]
    pub(crate) timestamp: u64,
}

impl Landing {
    pub(crate) fn is_same(self, other: Self) -> bool {
        match (self.block_hash, other.block_hash) {
            (Some(left), Some(right)) => left == right,
            _ => self.height == other.height,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Execution {
    Succeeded,
    Reverted,
    Unknown,
}

/// `gasUsedRatio` is a float, so it isn't read.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(crate) struct FeeHistory {
    /// Some providers omit the trailing prediction for the next block. One that names no base fee at
    /// all has no block to report.
    #[serde(rename = "baseFeePerGas", deserialize_with = "last_of")]
    next_base_fee: U256,
    /// Some providers omit this, and empty blocks give all-zero rows.
    pub(crate) reward: Option<Vec<Vec<U256>>>,
}

fn last_of<'de, D: Deserializer<'de>>(source: D) -> Result<U256, D::Error> {
    let fees: Vec<U256> = Vec::deserialize(source)?;
    fees.last().copied().ok_or_else(|| D::Error::invalid_length(0, &"a base fee"))
}

impl FeeHistory {
    pub(crate) fn predicted_base_fee(&self) -> Result<u128, EvmError> {
        units::to_u128("base fee", self.next_base_fee)
    }

    /// Drops all-zero rows, because empty blocks don't make the chain free. A zero in a
    /// busy block is a real tip and stays, so every column samples the same blocks.
    pub(crate) fn column(&self, index: usize) -> Result<Vec<u128>, EvmError> {
        let Some(rows) = self.reward.as_ref() else {
            return Ok(Vec::new());
        };
        let mut values = Vec::with_capacity(rows.len());
        for row in rows {
            if row.iter().all(U256::is_zero) {
                continue;
            }
            let Some(value) = row.get(index) else { continue };
            values.push(units::to_u128("priority fee", *value)?);
        }
        Ok(values)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_filter_serializes_its_positional_topics_with_holes() {
        let owner: Address = "0xd8dA6BF26964aF9D7eEd9e03E53415D37aA96045".parse().expect("address");
        let filter = LogFilter {
            from_block: 10,
            to_block: 4_096,
            address: vec![owner],
            topics: vec![Some(vec![B256::ZERO]), None, Some(vec![B256::ZERO])],
        };
        let text = serde_json::to_string(&filter).expect("it serializes");
        assert!(text.contains(r#""fromBlock":"0xa""#), "{text}");
        assert!(text.contains(r#""toBlock":"0x1000""#), "{text}");
        assert!(text.contains(r#""topics":[["0x00"#), "{text}");
        assert!(text.contains("null"), "a hole is a null element: {text}");
    }

    #[test]
    fn a_call_object_omits_what_it_does_not_set() {
        let to: Address = "0xd8dA6BF26964aF9D7eEd9e03E53415D37aA96045".parse().expect("address");
        let text = serde_json::to_string(&CallObject::read(to, Vec::new())).expect("serializes");
        assert!(!text.contains("from"), "{text}");
        assert!(!text.contains("value"), "{text}");
        assert!(!text.contains("input"), "{text}");
    }

    #[test]
    fn a_mined_receipt_carries_its_block() {
        let body = r#"{
            "transactionHash":"0x2200000000000000000000000000000000000000000000000000000000000001",
            "status":"0x1","gasUsed":"0x5208","effectiveGasPrice":"0x4a817c800",
            "blockNumber":"0x112a881",
            "blockHash":"0xaa00000000000000000000000000000000000000000000000000000000000002",
            "logs":[],"transactionIndex":"0x2","type":"0x2"
        }"#;
        let receipt: Receipt = serde_json::from_str(body).expect("it decodes");
        assert_eq!(receipt.execution(), Execution::Succeeded);
        assert_eq!(receipt.fee_wei(), Some(21_000 * 20_000_000_000));
        let landing = receipt.landing().expect("a landing");
        assert_eq!(landing.height, 18_000_001);
        assert!(landing.block_hash.is_some());
    }

    /// Recorded from Base.
    #[test]
    fn an_op_stack_receipt_counts_its_l1_data_fee_in_the_fee() {
        let body = r#"{
            "transactionHash":"0x1f1a0a2f5568b22f6c1b539336ebe1c09b471df2c2097506feaa7275b747f676",
            "status":"0x1","gasUsed":"0x3dcdb","effectiveGasPrice":"0xdce291f",
            "blockNumber":"0x32213ee",
            "blockHash":"0x068830ab3dd4246c572b4cf36055027572cdac1f812b84073305f242f27b0220",
            "l1GasPrice":"0x5ac004e","l1GasUsed":"0x6bf","l1Fee":"0x3cfa998f",
            "l1BaseFeeScalar":"0x8dd","l1BlobBaseFee":"0x56ffb1","l1BlobBaseFeeScalar":"0x101c12"
        }"#;
        let receipt: Receipt = serde_json::from_str(body).expect("it decodes");
        assert_eq!(receipt.l1_fee, Some(0x3cfa_998f));
        assert_eq!(receipt.fee_wei(), Some(0x3dcdb * 0xdce_291f + 0x3cfa_998f));
    }

    /// A vector of `MetaMask`'s.
    #[test]
    fn an_op_stack_receipt_counts_its_operator_fee_in_the_fee() {
        let body = r#"{
            "transactionHash":"0x1f1a0a2f5568b22f6c1b539336ebe1c09b471df2c2097506feaa7275b747f676",
            "status":"0x1","gasUsed":"0x5208","effectiveGasPrice":"0x3b9aca00","l1Fee":"0x64",
            "operatorFeeScalar":"0x1","operatorFeeConstant":"0xa","daFootprintGasScalar":"0x190"
        }"#;
        let receipt: Receipt = serde_json::from_str(body).expect("it decodes");
        assert_eq!(receipt.fee_wei(), Some(21_000_002_100_110));
    }

    #[test]
    fn a_receipt_with_no_status_reports_an_unknown_execution_rather_than_a_failure() {
        let body = r#"{
            "transactionHash":"0x1111111111111111111111111111111111111111111111111111111111111111",
            "gasUsed":"0x5208"
        }"#;
        let receipt: Receipt = serde_json::from_str(body).expect("it decodes");
        assert_eq!(receipt.execution(), Execution::Unknown);
        assert_eq!(receipt.fee_wei(), None, "no gas price is no fee, not a free transaction");
        assert_eq!(receipt.landing(), None);
    }

    #[test]
    fn an_inclusion_is_compared_by_hash_when_both_sides_have_one() {
        let left = Landing { height: 10, block_hash: Some(B256::repeat_byte(1)) };
        let moved = Landing { height: 10, block_hash: Some(B256::repeat_byte(2)) };
        assert!(left.is_same(left));
        assert!(!left.is_same(moved), "the same height in another block is another inclusion");

        let bare = Landing { height: 10, block_hash: None };
        assert!(bare.is_same(Landing { height: 10, block_hash: Some(B256::ZERO) }));
        assert!(!bare.is_same(Landing { height: 11, block_hash: None }));
    }

    #[test]
    fn a_fee_history_reads_its_prediction_and_drops_the_zeros_empty_blocks_report() {
        let body = r#"{
            "oldestBlock":"0x1",
            "baseFeePerGas":["0x1","0x2","0x3","0x4"],
            "gasUsedRatio":[0.0,0.5,0.62],
            "reward":[["0x0","0x0"],["0x0","0x77359400"],["0x3b9aca00","0x77359400"]]
        }"#;
        let history: FeeHistory = serde_json::from_str(body).expect("it decodes");
        assert_eq!(history.predicted_base_fee().expect("a base fee"), 4);
        assert_eq!(
            history.column(0).expect("a column"),
            vec![0, 1_000_000_000],
            "the empty block is dropped and a busy block's zero tip is kept"
        );
        assert_eq!(history.column(1).expect("a column"), vec![2_000_000_000, 2_000_000_000]);
        assert!(history.column(7).expect("a missing column").is_empty());

        let bare: FeeHistory =
            serde_json::from_str(r#"{"baseFeePerGas":["0x0"]}"#).expect("it decodes");
        assert_eq!(bare.predicted_base_fee().expect("zero"), 0);
        assert!(bare.column(0).expect("no rewards").is_empty());
    }
}
