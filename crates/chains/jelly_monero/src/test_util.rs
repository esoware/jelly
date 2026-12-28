use jelly_core::{Amount, Rejection, SignedTx};
use monero_interface::{FeeRate, ScannableBlock};
use monero_wallet::block::Block;
use monero_wallet::transaction::{Pruned, Transaction};
use serde::Deserialize;

use crate::adapter::MoneroAdapter;
use crate::balance::MoneroBalance;
use crate::broadcast::BroadcastRefusal;
use crate::fee;
use crate::sign::{key_images_of, parse_signed};
use crate::state::timelock_now_secs;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Recorded {
    pub spend_key: String,
    pub view_key: String,
    pub block: String,
    pub pruned_transactions: Vec<String>,
    pub output_index_for_first_ringct_output: Option<u64>,
    pub tx_hash: String,
    pub output_amount: u64,
}

pub fn recorded() -> Recorded {
    serde_json::from_str(include_str!("../tests/fixtures/test_chain_block.json"))
        .expect("the fixture parses")
}

pub fn recorded_block(recorded: &Recorded) -> ScannableBlock {
    let block = Block::read(&mut hex::decode(&recorded.block).expect("hex").as_slice())
        .expect("the block decodes");
    let transactions = recorded
        .pruned_transactions
        .iter()
        .map(|raw| {
            Transaction::<Pruned>::read(&mut hex::decode(raw).expect("hex").as_slice())
                .expect("the transaction decodes")
        })
        .collect();
    ScannableBlock {
        block,
        transactions,
        output_index_for_first_ringct_output: recorded.output_index_for_first_ringct_output,
    }
}

pub fn account_balance(adapter: &MoneroAdapter, major: u32) -> MoneroBalance {
    let guard = adapter.state().lock();
    guard.account_balance(major, guard.tip_height(), timelock_now_secs(adapter.clock()))
}

/// The coins that no block has spent and that a transaction on its way takes, in the first
/// account.
pub fn coins_in_use(adapter: &MoneroAdapter) -> Amount {
    let guard = adapter.state().lock();
    let in_use = guard.reserved_key_images();
    let coins = guard.outputs().iter().filter(|coin| {
        let is_held = coin.spend().is_some() || in_use.contains(&coin.key_image());
        is_held && coin.subaddress().major == 0 && guard.unspent(&coin.key_image()).is_some()
    });
    Amount::from_base_units(coins.map(|coin| u128::from(coin.amount())).sum())
}

pub fn in_flight(adapter: &MoneroAdapter) -> usize {
    adapter.state().lock().sends().in_flight_count()
}

pub fn key_images(signed: &SignedTx) -> Vec<[u8; 32]> {
    key_images_of(&parse_signed(signed.raw.as_bytes()).expect("the signed bytes decode"))
}

/// Named as monerod names the boolean it sets.
pub fn refusal(name: &str) -> Rejection {
    BroadcastRefusal::parse(name).expect("a refusal monerod has").into_rejection("")
}

pub fn estimated_fee(rate: FeeRate, inputs: usize) -> Amount {
    fee::estimate_fee(rate, inputs)
}
