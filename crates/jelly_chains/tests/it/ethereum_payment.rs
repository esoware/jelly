use std::iter::once;
use std::slice::from_ref;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use async_trait::async_trait;
use jelly_core::{
    AdapterBuilder, AdapterSet, BuildRequest, ChainAdapter, ChainId, ChainOutcome, TxDirection,
    TxOutcome,
    test_util::{FakeClock, endpoint},
};
use jelly_evm::{Answered, EvmAdapter, EvmError, EvmNode, Method, RpcCall};
use serde_json::{
    Value, json,
    value::{RawValue, to_raw_value},
};

use crate::common::{Desk, Listed};

/// The payment in the 0.5.0 database, which is the first of its address.
const TXID: &str = "0x48fb068d5f9df8259bc2465e8e368c0bc50ebc4f9bffb3ddff0c06dbbc06f5a7";
const PAYEE: &str = "0x5041ed759Dd4aFc3a72b8192C143F72f4724081A";
const SENT_WEI: u128 = 1_000_000_000_000_000_000;
const HELD_WEI: u128 = 5_000_000_000_000_000_000;
const QUOTED_FEE_WEI: u128 = 292_740_000_000_000;

const GAS_USED: u128 = 21_000;
const GAS_PRICE_WEI: u128 = 11_940_000_000;
const PAID_FEE_WEI: u128 = GAS_USED * GAS_PRICE_WEI;

const FIRST_TIP: u64 = 18_000_004;
const MINED_AT: u64 = FIRST_TIP + 1;
const NOW_SECS: u64 = FakeClock::DEFAULT_UNIX_MILLIS / 1_000;

/// Multicall3's `getCurrentBlockTimestamp`.
const BLOCK_TIME: &str = "0x0f28c97d";
/// Multicall3's `aggregate3`.
const AGGREGATE: &str = "0x82ad56cb";

/// Holds the payment in its mempool until it reaches the block that mines it.
#[derive(Debug, Clone)]
struct Node {
    tip: Arc<AtomicU64>,
}

fn quantity(value: impl Into<u128>) -> String {
    format!("{:#x}", value.into())
}

fn word(value: u128) -> String {
    format!("{value:064x}")
}

/// What `aggregate3` answers when it asks for the coin and then for each token.
fn balances(input: &str, held_wei: u128) -> String {
    let count = input.strip_prefix(AGGREGATE).and_then(|args| args.get(64..128));
    let count = u128::from_str_radix(count.expect("the balances are asked for"), 16);
    let count = count.expect("a count of calls");
    let offsets = (0..count).map(|index| word(32 * count + 128 * index));
    let amounts = (0..count).map(|index| if index == 0 { held_wei } else { 0 });
    let rows = amounts.map(|amount| [1, 64, 32, amount].map(word).concat());
    once(String::from("0x")).chain([word(32), word(count)]).chain(offsets).chain(rows).collect()
}

impl Node {
    fn answer(&self, call: &RpcCall) -> Value {
        let tip = self.tip.load(Ordering::SeqCst);
        let is_mined = tip >= MINED_AT;
        let held_wei = if is_mined { HELD_WEI - SENT_WEI - PAID_FEE_WEI } else { HELD_WEI };
        let params: Value = serde_json::from_str(call.params().get()).expect("it is json");
        let (block, block_hash) = (quantity(MINED_AT), format!("0x{}", word(MINED_AT.into())));
        match call.method() {
            Method::BlockNumber => json!(quantity(tip)),
            Method::GetTransactionCount => {
                let at = params[1].as_str().expect("a block");
                let has_payment = match at.strip_prefix("0x") {
                    Some(height) => u64::from_str_radix(height, 16).expect("a height") >= MINED_AT,
                    None => is_mined || at == "pending",
                };
                json!(quantity(has_payment))
            }
            Method::GetCode => json!("0x"),
            Method::GetLogs => json!([]),
            Method::FeeHistory => json!({
                "oldestBlock": quantity(tip),
                "baseFeePerGas": [quantity(GAS_PRICE_WEI), quantity(GAS_PRICE_WEI)],
                "gasUsedRatio": [0.5],
                "reward": [["0x1", "0x2", "0x3"]],
            }),
            Method::GetTransactionByHash if is_mined => {
                json!({ "hash": TXID, "blockNumber": block, "blockHash": block_hash })
            }
            Method::GetTransactionByHash => json!({ "hash": TXID }),
            Method::GetTransactionReceipt if is_mined => json!({
                "transactionHash": TXID,
                "status": "0x1",
                "gasUsed": quantity(GAS_USED),
                "effectiveGasPrice": quantity(GAS_PRICE_WEI),
                "blockNumber": block,
                "blockHash": block_hash,
            }),
            Method::GetTransactionReceipt => Value::Null,
            Method::Call => match params[0]["input"].as_str().expect("the input of a call") {
                BLOCK_TIME => json!(format!("0x{}", word(NOW_SECS.into()))),
                input => json!(balances(input, held_wei)),
            },
            method @ (Method::ChainId
            | Method::GetBlockByNumber
            | Method::GetBalance
            | Method::EstimateGas
            | Method::SendRawTransaction) => panic!("nothing asks for {method}: {params}"),
        }
    }
}

#[async_trait]
impl EvmNode for Node {
    async fn call(&self, call: &RpcCall) -> Result<Answered, EvmError> {
        self.batch(from_ref(call)).await
    }

    async fn batch(&self, calls: &[RpcCall]) -> Result<Answered, EvmError> {
        let answer = |call| to_raw_value(&self.answer(call)).expect("it is json");
        let answers: Vec<Box<RawValue>> = calls.iter().map(answer).collect();
        Ok(Answered::new(endpoint(), answers))
    }

    async fn broadcast(&self, call: &RpcCall) -> Result<Answered, EvmError> {
        self.call(call).await
    }
}

#[async_trait]
impl AdapterBuilder for Node {
    async fn build(&self, request: &BuildRequest) -> AdapterSet {
        let (node, cursors) = (Arc::new(self.clone()), Arc::clone(&request.cursors));
        let clock = Arc::new(FakeClock::default());
        let adapter = EvmAdapter::builder(&jelly_ethereum::PARAMS, node, cursors, clock).build();
        let adapter: Arc<dyn ChainAdapter> = Arc::new(adapter);
        once((ChainId::Ethereum, ChainOutcome::Built(adapter))).collect()
    }
}

#[tokio::test]
async fn an_ethereum_payment_from_0_5_0_is_followed_until_it_is_mined() {
    let node = Node { tip: Arc::new(AtomicU64::new(FIRST_TIP)) };
    let desk = Desk::upgraded(ChainId::Ethereum, Arc::new(node.clone())).await;
    let sent = |outcome, fee_wei, height| Listed {
        txid: String::from(TXID),
        direction: TxDirection::Outgoing,
        outcome,
        amount: SENT_WEI,
        fee: Some(fee_wei),
        height,
        counterparty: Some(String::from(PAYEE)),
    };
    desk.sync().await;
    assert_eq!(desk.activity().await, [sent(TxOutcome::Unknown, QUOTED_FEE_WEI, None)]);
    assert_eq!(desk.balance().await, HELD_WEI);

    node.tip.store(MINED_AT, Ordering::SeqCst);
    desk.sync().await;
    let mined = sent(TxOutcome::Success, PAID_FEE_WEI, Some(MINED_AT));
    assert_eq!(desk.activity().await, [mined]);
    assert_eq!(desk.balance().await, HELD_WEI - SENT_WEI - PAID_FEE_WEI);
    desk.engine.shutdown().await.unwrap();
}
