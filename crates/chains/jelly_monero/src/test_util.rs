use jelly_core::{Amount, Rejection, SignedTx};
use monero_interface::FeeRate;

use crate::adapter::MoneroAdapter;
use crate::balance::MoneroBalance;
use crate::broadcast::BroadcastRefusal;
use crate::fee;
use crate::sign::{key_images_of, parse_signed};
use crate::state::timelock_now_secs;

pub fn account_balance(adapter: &MoneroAdapter, major: u32) -> MoneroBalance {
    let guard = adapter.state().lock();
    guard.account_balance(major, guard.tip_height(), timelock_now_secs(adapter.clock()))
}

pub fn in_flight(adapter: &MoneroAdapter) -> usize {
    adapter.state().lock().sends().in_flight_count()
}

pub fn key_images(signed: &SignedTx) -> Vec<[u8; 32]> {
    key_images_of(&parse_signed(signed.raw.as_bytes()).expect("the signed bytes decode"))
}

pub fn refusal(reason: &str) -> Rejection {
    BroadcastRefusal::classify(reason).into_rejection(reason)
}

pub fn estimated_fee(rate: FeeRate, inputs: usize) -> Amount {
    fee::estimate_fee(rate, inputs)
}
