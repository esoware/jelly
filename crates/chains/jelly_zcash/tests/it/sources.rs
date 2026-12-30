use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use async_trait::async_trait;
use jelly_core::{
    Amount, ChainAdapter as _, ChainError, CoreError, CursorBytes, CursorScope, CursorStore,
    Deadline, HeldReservation, KeyMaterial, ReservationSlot, ScanAdvance, ScanStream, ScriptKind,
    SendAmount, TxOutcome, TxRecord, TxRequest,
    test_util::{FakeEventSink, MemoryCursorStore, WatchedAddressBuilder},
};
use jelly_keypair::Secp256k1Key;
use jelly_zcash::{ENTRY, ZcashAdapter};
use serde_json::json;
use zcash_primitives::transaction::Transaction;
use zcash_protocol::consensus::BranchId;
use zcash_transparent::bundle::OutPoint;

use super::common::{
    CHAIN, HEIGHT, Node, OWNER, RECIPIENT, consolidation, document, key, request, transaction,
    watched,
};

const SECOND_ID: i64 = 2;
const SECOND_COIN_ZAT: u64 = 300_000;

fn second_key() -> KeyMaterial {
    Secp256k1Key::from_secret_bytes(&[9; 32]).expect("nine is a scalar").key_material()
}

async fn two_sources() -> (Arc<Node>, ZcashAdapter, String) {
    let node = Node::new();
    let second =
        ENTRY.address(&second_key(), Some(ScriptKind::P2pkh)).expect("the key has an address");
    let coin = transaction(OutPoint::new([43; 32], 0), &second, SECOND_COIN_ZAT);
    let txid = coin.txid().to_string();
    {
        let mut state = node.state.lock();
        state.transactions.insert(txid.clone(), document(&coin, Some(HEIGHT)));
        state.address_coins.insert(
            second.clone(),
            json!([{"txid":txid,"vout":0,"value":"300000","confirmations":1}]),
        );
    }
    let adapter = node.adapter().await;
    adapter
        .set_watch_set(&[watched(), WatchedAddressBuilder::new(SECOND_ID, CHAIN, &second).build()])
        .await
        .expect("both addresses are watchable");
    (node, adapter, second)
}

fn pooled(sources: &[i64], amount_zat: u128) -> TxRequest {
    TxRequest {
        from_address_ids: sources.to_vec(),
        amount: SendAmount::Exact { value: Amount::from_base_units(amount_zat) },
        ..request()
    }
}

#[tokio::test]
async fn a_payment_pools_the_coins_of_its_sources_with_change_to_the_first() {
    let (node, adapter, second) = two_sources().await;
    let request = pooled(&[1, SECOND_ID], 1_200_000);
    assert_eq!(adapter.quote_fee(&request).await.unwrap().fee.base_units(), 10_000);
    let unsigned = adapter.build_tx(&request).await.unwrap();
    assert_eq!(unsigned.preview.from, [OWNER.to_owned(), second.clone()]);
    assert_eq!(unsigned.preview.amount.base_units(), 1_200_000);

    let signed = adapter.sign_tx(&unsigned, &[key(), second_key()]).unwrap();
    let decoded = Transaction::read(signed.raw.as_bytes(), BranchId::Sprout).unwrap();
    let bundle = decoded.transparent_bundle().unwrap();
    assert_eq!(bundle.vin().len(), 2);
    assert_eq!(u64::from(bundle.vout()[1].value()), 90_000);
    let owner_script = ENTRY.script_pubkey(OWNER).unwrap();
    assert_eq!(bundle.vout()[1].script_pubkey().0.0, owner_script, "change goes to the first");

    let swapped = adapter.sign_tx(&unsigned, &[second_key(), key()]);
    assert!(matches!(swapped, Err(ChainError::InvalidInput { .. })), "{swapped:?}");

    assert_eq!(adapter.broadcast(&signed).await.unwrap(), signed.txid);
    let raw_hex = hex::encode(signed.raw.as_bytes());
    for address_id in [1, SECOND_ID] {
        let saved = node
            .cursors
            .load_reservation(CursorScope::Address(address_id), ReservationSlot::ZcashSends)
            .await
            .unwrap()
            .expect("a reservation");
        assert!(saved.with_bytes(|bytes| String::from_utf8_lossy(bytes).contains(&raw_hex)));
    }
    let again = adapter.quote_fee(&request).await.unwrap_err();
    assert!(matches!(again, ChainError::InsufficientFunds { .. }), "{again:?}");
}

#[tokio::test]
async fn bug_a_source_with_no_coin_spent_is_not_tied_to_the_payment_by_its_change() {
    let (_node, adapter, _second) = two_sources().await;
    let unsigned = adapter.build_tx(&pooled(&[SECOND_ID, 1], 500_000)).await.unwrap();
    assert_eq!(unsigned.preview.from, [OWNER]);
    let signed = adapter.sign_tx(&unsigned, &[key()]).unwrap();
    let decoded = Transaction::read(signed.raw.as_bytes(), BranchId::Sprout).unwrap();
    let bundle = decoded.transparent_bundle().unwrap();
    assert_eq!(bundle.vin().len(), 1);
    let owner_script = ENTRY.script_pubkey(OWNER).unwrap();
    assert_eq!(bundle.vout()[1].script_pubkey().0.0, owner_script);
    assert_eq!(u64::from(bundle.vout()[1].value()), 490_000);
}

#[tokio::test]
async fn a_send_max_spends_every_source() {
    let (_node, adapter, _second) = two_sources().await;
    let request =
        TxRequest { from_address_ids: vec![1, SECOND_ID], amount: SendAmount::Max, ..request() };
    let quote = adapter.quote_fee(&request).await.unwrap();
    assert_eq!(quote.max_amount.unwrap().base_units(), 1_300_000 - 10_000);
}

#[tokio::test]
async fn a_failed_send_write_releases_every_source() {
    let (node, _, second) = two_sources().await;
    let cursors = Arc::new(MemoryCursorStore::default());
    let adapter = node.adapter_over(Arc::<MemoryCursorStore>::clone(&cursors));
    adapter
        .set_watch_set(&[watched(), WatchedAddressBuilder::new(SECOND_ID, CHAIN, &second).build()])
        .await
        .unwrap();
    let request = pooled(&[1, SECOND_ID], 1_200_000);
    let unsigned = adapter.build_tx(&request).await.unwrap();
    let signed = adapter.sign_tx(&unsigned, &[key(), second_key()]).unwrap();
    cursors.reservation_refusal().store(true, Ordering::SeqCst);
    adapter.broadcast(&signed).await.unwrap_err();
    assert!(node.state.lock().submissions.is_empty());
    cursors.reservation_refusal().store(false, Ordering::SeqCst);
    adapter.build_tx(&request).await.unwrap();
}

#[derive(Debug, Default)]
struct RefusingSecondSource {
    stored: MemoryCursorStore,
}

const fn refused() -> CoreError {
    CoreError::internal_without_source("the store refused the second source")
}

#[async_trait]
impl CursorStore for RefusingSecondSource {
    async fn load_scans(
        &self,
        scopes: &[CursorScope],
        streams: &[ScanStream],
    ) -> Result<Vec<ScanAdvance>, CoreError> {
        self.stored.load_scans(scopes, streams).await
    }

    async fn load_reservations(
        &self,
        scopes: &[CursorScope],
        slots: &[ReservationSlot],
    ) -> Result<Vec<HeldReservation>, CoreError> {
        self.stored.load_reservations(scopes, slots).await
    }

    async fn advance(
        &self,
        scope: CursorScope,
        stream: ScanStream,
        cursor: CursorBytes,
    ) -> Result<(), CoreError> {
        self.stored.advance(scope, stream, cursor).await
    }

    async fn reserve(
        &self,
        scope: CursorScope,
        slot: ReservationSlot,
        payload: CursorBytes,
    ) -> Result<(), CoreError> {
        if scope == CursorScope::Address(SECOND_ID) {
            return Err(refused());
        }
        self.stored.reserve(scope, slot, payload).await
    }

    async fn reserve_all(&self, reservations: Vec<HeldReservation>) -> Result<(), CoreError> {
        if reservations.iter().any(|row| row.scope == CursorScope::Address(SECOND_ID)) {
            return Err(refused());
        }
        self.stored.reserve_all(reservations).await
    }
}

#[tokio::test]
async fn a_send_write_that_fails_for_a_later_source_is_stored_for_none() {
    let (node, _, second) = two_sources().await;
    let cursors = Arc::new(RefusingSecondSource::default());
    let adapter = node.adapter_over(Arc::<RefusingSecondSource>::clone(&cursors));
    adapter
        .set_watch_set(&[watched(), WatchedAddressBuilder::new(SECOND_ID, CHAIN, &second).build()])
        .await
        .unwrap();
    let unsigned = adapter.build_tx(&pooled(&[1, SECOND_ID], 1_200_000)).await.unwrap();
    let signed = adapter.sign_tx(&unsigned, &[key(), second_key()]).unwrap();
    adapter.broadcast(&signed).await.unwrap_err();
    assert!(node.state.lock().submissions.is_empty());
    let stored = cursors
        .load_reservations(
            &[CursorScope::Address(1), CursorScope::Address(SECOND_ID)],
            &[ReservationSlot::ZcashSends],
        )
        .await
        .unwrap();
    assert!(stored.is_empty(), "no source may hold a send that was never broadcast");
}

#[tokio::test]
async fn a_payment_from_no_source_or_an_unwatched_one_is_refused() {
    let (_node, adapter, _second) = two_sources().await;
    for sources in [&[][..], &[1, 99][..]] {
        let error = adapter.quote_fee(&pooled(sources, 500_000)).await.unwrap_err();
        assert!(matches!(error, ChainError::InvalidInput { .. }), "{sources:?}: {error:?}");
    }
}

/// Both addresses paid the recipient together.
fn pooled_history(has_owner_paid_first: bool) -> (Arc<Node>, String) {
    let node = Node::new();
    let second =
        ENTRY.address(&second_key(), Some(ScriptKind::P2pkh)).expect("the key has an address");
    let stranger = transaction(OutPoint::NULL, RECIPIENT, SECOND_COIN_ZAT + 10_000);
    let point = |tx: &Transaction| OutPoint::new(*tx.txid().as_ref(), 0);
    let coin = transaction(point(&stranger), &second, SECOND_COIN_ZAT);
    let mut spent = vec![point(&node.funding), point(&coin)];
    if !has_owner_paid_first {
        spent.reverse();
    }
    let payment = consolidation(spent, RECIPIENT, 1_290_000);
    let mut state = node.state.lock();
    for tx in [&stranger, &coin, &payment] {
        state.transactions.insert(tx.txid().to_string(), document(tx, Some(HEIGHT - 20)));
    }
    state.history.insert(0, payment.txid().to_string());
    let theirs = vec![payment.txid().to_string(), coin.txid().to_string()];
    state.address_history.insert(second.clone(), theirs);
    drop(state);
    (node, second)
}

type Rows = BTreeMap<(i64, String), TxRecord>;

/// Mirrors the engine's store, which keeps the row of a record no pass repeats and deletes an
/// address's rows with it.
async fn sync_into(rows: &mut Rows, adapter: &ZcashAdapter, second: &str, ids: &[i64]) {
    let addresses: Vec<_> =
        [watched(), WatchedAddressBuilder::new(SECOND_ID, CHAIN, second).build()]
            .into_iter()
            .filter(|address| ids.contains(&address.id))
            .collect();
    adapter.set_watch_set(&addresses).await.expect("the addresses are watched");
    let events = FakeEventSink::new();
    let progress = adapter.sync(Deadline::NEVER, &events).await.expect("a pass");
    assert!(progress.is_history_complete, "one pass reads it all");
    let records = events.records();
    assert!(records.iter().all(|record| record.is_whole), "a stored fee would stay");
    rows.retain(|(address_id, _), _| ids.contains(address_id));
    rows.extend(
        records
            .into_iter()
            .map(|record| ((record.address_id, record.txid.value().to_owned()), record)),
    );
}

#[tokio::test]
async fn adding_an_address_never_used_reads_no_settled_transaction_again() {
    let node = Node::new();
    let second =
        ENTRY.address(&second_key(), Some(ScriptKind::P2pkh)).expect("the key has an address");
    {
        let mut state = node.state.lock();
        state.has_history_txs = false;
        state.height = HEIGHT + 20;
        state.address_history.insert(second.clone(), Vec::new());
    }
    let adapter = node.adapter().await;
    let mut rows = Rows::new();
    sync_into(&mut rows, &adapter, &second, &[1]).await;
    let before = rows.clone();
    let first_reads = node.state.lock().single_reads;
    assert!(first_reads > 0 && !before.is_empty());

    for ids in [&[1, SECOND_ID][..], &[1, SECOND_ID]] {
        sync_into(&mut rows, &adapter, &second, ids).await;
        assert_eq!(rows, before);
        assert_eq!(node.state.lock().single_reads, first_reads);
    }
    sync_into(&mut rows, &adapter, &second, &[1]).await;
    assert!(node.state.lock().single_reads > first_reads, "a lost address may have paid a fee");
}

#[tokio::test]
async fn a_change_of_addresses_leaves_the_records_a_first_sync_would_make() {
    for (before, after) in [
        (&[1][..], &[1, SECOND_ID][..]),
        (&[SECOND_ID], &[1, SECOND_ID]),
        (&[1, SECOND_ID], &[1]),
        (&[1, SECOND_ID], &[SECOND_ID]),
    ] {
        for has_owner_paid_first in [true, false] {
            let (fresh, second) = pooled_history(has_owner_paid_first);
            let mut expected = Rows::new();
            sync_into(&mut expected, &fresh.adapter().await, &second, after).await;

            let (node, _) = pooled_history(has_owner_paid_first);
            let adapter = node.adapter().await;
            let mut rows = Rows::new();
            for ids in [before, after] {
                sync_into(&mut rows, &adapter, &second, ids).await;
            }
            assert_eq!(rows, expected, "{before:?} {after:?} {has_owner_paid_first}");
        }
    }
}

#[tokio::test]
async fn bug_a_pooled_send_that_expires_unmined_is_reported_as_failed_under_every_source() {
    let (node, adapter, second) = two_sources().await;
    let unsigned = adapter.build_tx(&pooled(&[1, SECOND_ID], 1_200_000)).await.unwrap();
    let signed = adapter.sign_tx(&unsigned, &[key(), second_key()]).unwrap();
    adapter.broadcast(&signed).await.unwrap();
    let tx = Transaction::read(signed.raw.as_bytes(), BranchId::Sprout).unwrap();
    let txid = signed.txid.value().to_owned();
    {
        let mut state = node.state.lock();
        state.transactions.insert(txid.clone(), document(&tx, None));
        state.history.insert(0, txid.clone());
        state.address_history.insert(second.clone(), vec![txid.clone()]);
    }
    let mut pending = Rows::new();
    sync_into(&mut pending, &adapter, &second, &[1, SECOND_ID]).await;
    assert!(pending.contains_key(&(SECOND_ID, txid.clone())), "both addresses list the send");
    {
        let mut state = node.state.lock();
        state.height += 60;
        state.history.remove(0);
        state.address_history.insert(second, Vec::new());
    }
    let events = FakeEventSink::new();
    adapter.sync(Deadline::NEVER, &events).await.unwrap();
    let ended: BTreeMap<i64, (TxOutcome, u128)> = events
        .records()
        .into_iter()
        .filter(|record| record.txid.value() == txid)
        .map(|record| (record.address_id, (record.outcome, record.amount.base_units())))
        .collect();
    assert_eq!(
        ended,
        BTreeMap::from([
            (1, (TxOutcome::Failed, 900_000)),
            (SECOND_ID, (TxOutcome::Failed, 300_000)),
        ]),
        "expected each address the expired send was recorded under to end as failed with what it \
         tried to pay, because one left unknown keeps the whole send pending in Activity"
    );
}

#[tokio::test]
async fn an_expired_pooled_send_is_reported_once_and_ends_when_a_pass_starts_at_its_second_source()
{
    for has_first_row in [true, false] {
        let (node, adapter, second) = two_sources().await;
        let request = pooled(&[1, SECOND_ID], 1_200_000);
        let unsigned = adapter.build_tx(&request).await.unwrap();
        let signed = adapter.sign_tx(&unsigned, &[key(), second_key()]).unwrap();
        adapter.broadcast(&signed).await.unwrap();
        if !has_first_row {
            // As an earlier release left it when it stopped between the two sources.
            let settled = CursorBytes::copied(br#"{"version":1,"pending":[]}"#);
            let scope = CursorScope::Address(1);
            node.cursors.reserve(scope, ReservationSlot::ZcashSends, settled).await.unwrap();
        }
        {
            let mut state = node.state.lock();
            state.height += 60;
            state.address_history.insert(second.clone(), Vec::new());
        }
        let adapter = node.adapter_over(Arc::<MemoryCursorStore>::clone(&node.cursors));
        let second = WatchedAddressBuilder::new(SECOND_ID, CHAIN, &second).build();
        adapter.set_watch_set(&[second, watched()]).await.unwrap();
        let events = FakeEventSink::new();
        for _ in 0..2 {
            adapter.sync(Deadline::NEVER, &events).await.unwrap();
        }
        let mut ended = events.detected();
        ended.retain(|record| record.txid == signed.txid);
        let ended: Vec<(i64, TxOutcome)> =
            ended.into_iter().map(|record| (record.address_id, record.outcome)).collect();
        let expected = if has_first_row { vec![(1, TxOutcome::Failed)] } else { Vec::new() };
        assert_eq!(ended, expected);
        adapter.build_tx(&request).await.expect("its coins are free");
    }
}
