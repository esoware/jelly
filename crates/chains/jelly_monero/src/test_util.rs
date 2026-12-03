use jelly_core::{Amount, CoreError, CursorBytes, CursorScope, CursorStore, Rejection, SignedTx};
use monero_interface::FeeRate;

use crate::adapter::MoneroAdapter;
use crate::balance::MoneroBalance;
use crate::broadcast::BroadcastRefusal;
use crate::fee;
use crate::params::{SCAN_STREAM, SENDS_SLOT};
use crate::sign::{key_images_of, parse_signed};
use crate::state::timelock_now_secs;

pub fn account_balance(adapter: &MoneroAdapter, major: u32) -> MoneroBalance {
    let guard = adapter.state().lock();
    guard.account_balance(major, guard.tip_height(), timelock_now_secs(adapter.clock()))
}

pub fn in_flight(adapter: &MoneroAdapter) -> usize {
    adapter.state().lock().in_flight_count()
}

pub async fn stored_scan(cursors: &dyn CursorStore) -> Result<Option<CursorBytes>, CoreError> {
    cursors.load_scan(CursorScope::Wallet, SCAN_STREAM).await
}

pub async fn replace_scan(cursors: &dyn CursorStore, blob: CursorBytes) -> Result<(), CoreError> {
    cursors.advance(CursorScope::Wallet, SCAN_STREAM, blob).await
}

pub async fn stored_sends(cursors: &dyn CursorStore) -> Result<Option<CursorBytes>, CoreError> {
    cursors.load_reservation(CursorScope::Wallet, SENDS_SLOT).await
}

pub async fn replace_sends(cursors: &dyn CursorStore, blob: CursorBytes) -> Result<(), CoreError> {
    cursors.reserve(CursorScope::Wallet, SENDS_SLOT, blob).await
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
