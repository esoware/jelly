//! Cursors and sends persist as separate blobs, so a scan write can't overwrite a concurrent send.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};

use jelly_core::{CoreError, CursorBytes, CursorScope, CursorStore, ReservationSlot, ScanStream};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex as AsyncMutex;

use crate::cursor::{Stream, StreamCursor};
use crate::error::TronError;
use crate::pending::Tracked;
use crate::token::TokenTable;
use crate::watched::Watched;

const TARGET: &str = "jelly::tron::state";

const SCAN_STREAM: ScanStream = ScanStream::TronTransfers;

const SENDS_SLOT: ReservationSlot = ReservationSlot::TronSends;

const SCAN_VERSION: u8 = 2;
/// Its native stream passed over a call that only burned TRX.
const TRANSFERS_ONLY_SCAN_VERSION: u8 = 1;
const SENDS_VERSION: u8 = 1;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct AddressState {
    streams: StreamCursors,
    pending: Vec<Tracked>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct StreamCursors {
    native: StreamCursor,
    token: StreamCursor,
    internal: StreamCursor,
    /// Asset keys of the tokens the user added whose transfers the cursors cover. A key names the
    /// scale, and a token added again at another one is a new asset with no records.
    custom_tokens: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ScanWire {
    version: u8,
    native: StreamCursor,
    token: StreamCursor,
    internal: StreamCursor,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    custom_tokens: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SendsWire {
    version: u8,
    pending: Vec<Tracked>,
}

impl ScanWire {
    fn encode(streams: &StreamCursors) -> Vec<u8> {
        let wire = Self {
            version: SCAN_VERSION,
            native: streams.native.clone(),
            token: streams.token.clone(),
            internal: streams.internal.clone(),
            custom_tokens: streams.custom_tokens.clone(),
        };
        serde_json::to_vec(&wire).expect("the history cursors always serialize")
    }

    fn decode(bytes: &[u8]) -> Option<StreamCursors> {
        let wire: Self = serde_json::from_slice(bytes).ok()?;
        let native = match wire.version {
            SCAN_VERSION => wire.native,
            TRANSFERS_ONLY_SCAN_VERSION => StreamCursor::default(),
            _ => return None,
        };
        Some(StreamCursors {
            native,
            token: wire.token,
            internal: wire.internal,
            custom_tokens: wire.custom_tokens,
        })
    }
}

impl SendsWire {
    /// Writes `sending` as sent before its in-memory flag is set.
    fn encode(pending: &[Tracked], sending: Option<&str>) -> Vec<u8> {
        let wire = Self {
            version: SENDS_VERSION,
            pending: pending
                .iter()
                .filter(|entry| entry.is_sent || Some(entry.txid.as_str()) == sending)
                .map(|entry| Tracked { is_sent: true, ..entry.clone() })
                .collect(),
        };
        serde_json::to_vec(&wire).expect("the sends in flight always serialize")
    }

    fn decode(bytes: &[u8]) -> Option<Vec<Tracked>> {
        let wire: Self = serde_json::from_slice(bytes).ok()?;
        (wire.version == SENDS_VERSION).then_some(wire.pending)
    }
}

impl StreamCursors {
    const fn get(&self, stream: Stream) -> &StreamCursor {
        match stream {
            Stream::Native => &self.native,
            Stream::Token => &self.token,
            Stream::Internal => &self.internal,
        }
    }

    const fn get_mut(&mut self, stream: Stream) -> &mut StreamCursor {
        match stream {
            Stream::Native => &mut self.native,
            Stream::Token => &mut self.token,
            Stream::Internal => &mut self.internal,
        }
    }

    /// Reads the streams that list token transfers again when `custom_tokens` holds one the
    /// earlier reads passed over. Returns whether the tokens changed.
    ///
    /// A removed token took the fees of its transfers off the TRX rows, and only the native stream
    /// lists those.
    fn cover(&mut self, custom_tokens: &[String]) -> bool {
        let is_added = custom_tokens.iter().any(|token| !self.custom_tokens.contains(token));
        let is_removed = self.custom_tokens.iter().any(|token| !custom_tokens.contains(token));
        if is_added || is_removed {
            self.native = StreamCursor::default();
        }
        if is_added {
            self.token = StreamCursor::default();
        }
        self.custom_tokens = custom_tokens.to_vec();
        is_added || is_removed
    }

    const fn is_complete(&self) -> bool {
        self.native.is_read_through()
            && self.token.is_read_through()
            && self.internal.is_read_through()
    }
}

/// The address the next pass goes on with, by ID.
#[derive(Debug, Default)]
pub(crate) struct Turn(AtomicI64);

impl Turn {
    pub(crate) fn pass_to(&self, next: &Watched) {
        self.0.store(next.address_id, Ordering::Relaxed);
    }

    /// Every index of `watched` once, from the address whose turn it is.
    pub(crate) fn order(&self, watched: &[Watched]) -> impl Iterator<Item = usize> + use<> {
        let next_id = self.0.load(Ordering::Relaxed);
        let first = watched.iter().position(|entry| entry.address_id == next_id);
        let first = first.unwrap_or_default();
        (first..watched.len()).chain(0..first)
    }
}

#[derive(Debug)]
pub(crate) struct States {
    cursors: Arc<dyn CursorStore>,
    addresses: Mutex<BTreeMap<i64, AddressState>>,
    custom_tokens: Vec<String>,
    claimed_millis: Mutex<BTreeSet<i64>>,
    /// Outlasts the entries, which go once they settle or leave the watch set.
    sent_txids: Mutex<BTreeSet<String>>,
    pub(crate) balance_turn: Turn,
    pub(crate) history_turn: Turn,
    /// Held from composing a send blob through writing it, so writes land in order.
    write: AsyncMutex<()>,
    is_blocked: AtomicBool,
}

impl States {
    pub(crate) fn new(cursors: Arc<dyn CursorStore>, tokens: &TokenTable) -> Self {
        Self {
            cursors,
            addresses: Mutex::new(BTreeMap::new()),
            custom_tokens: tokens.custom_keys(),
            claimed_millis: Mutex::new(BTreeSet::new()),
            sent_txids: Mutex::new(BTreeSet::new()),
            balance_turn: Turn::default(),
            history_turn: Turn::default(),
            write: AsyncMutex::new(()),
            is_blocked: AtomicBool::new(false),
        }
    }

    pub(crate) fn ensure_readable(&self) -> Result<(), TronError> {
        if self.is_blocked.load(Ordering::Acquire) {
            return Err(unreadable_sends());
        }
        Ok(())
    }

    /// Reloads every cursor, so history whose events were dropped before commit is walked again.
    pub(crate) async fn load(&self, address_ids: &[i64]) -> Result<(), TronError> {
        let _writing = self.write.lock().await;
        self.ensure_readable()?;
        let missing: Vec<CursorScope> = {
            let addresses = self.addresses.lock();
            address_ids
                .iter()
                .copied()
                .filter(|id| !addresses.contains_key(id))
                .map(CursorScope::Address)
                .collect()
        };
        let scopes: Vec<CursorScope> =
            address_ids.iter().copied().map(CursorScope::Address).collect();
        let scans =
            self.cursors.load_scans(&scopes, &[SCAN_STREAM]).await.map_err(TronError::Cursor)?;
        let sends = self
            .cursors
            .load_reservations(&missing, &[SENDS_SLOT])
            .await
            .map_err(TronError::Cursor)?;
        let mut loaded = BTreeMap::new();
        let mut covered_ids = Vec::new();
        for &address_id in address_ids {
            let scope = CursorScope::Address(address_id);
            let mut state = AddressState::default();
            if let Some(row) = scans.iter().find(|row| row.scope == scope) {
                if let Some(streams) = row.cursor.with_bytes(ScanWire::decode) {
                    state.streams = streams;
                } else {
                    tracing::warn!(
                        target: TARGET,
                        address_id,
                        "the stored tron cursors are unreadable; this address is walked again"
                    );
                }
            }
            if state.streams.cover(&self.custom_tokens) {
                covered_ids.push(address_id);
            }
            if let Some(row) = sends.iter().find(|row| row.scope == scope) {
                if let Some(pending) = row.payload.with_bytes(SendsWire::decode).filter(|entries| {
                    entries.iter().all(|entry| entry.address_id == address_id && entry.is_sent)
                }) {
                    state.pending = pending;
                } else {
                    self.is_blocked.store(true, Ordering::Release);
                    return Err(unreadable_sends());
                }
            }
            loaded.insert(address_id, state);
        }
        {
            let mut addresses = self.addresses.lock();
            for (address_id, state) in loaded {
                match addresses.entry(address_id) {
                    Entry::Occupied(mut held) => held.get_mut().streams = state.streams,
                    Entry::Vacant(slot) => {
                        slot.insert(state);
                    }
                }
            }
        }
        // Before any row goes out, so a pass cut short still says which tokens it read with.
        for address_id in covered_ids {
            self.persist_scan(address_id).await?;
        }
        Ok(())
    }

    pub(crate) fn cursor(&self, address_id: i64, stream: Stream) -> StreamCursor {
        self.addresses
            .lock()
            .get(&address_id)
            .map_or_default(|state| state.streams.get(stream).clone())
    }

    pub(crate) fn is_complete(&self, address_id: i64) -> bool {
        self.addresses.lock().get(&address_id).is_some_and(|state| state.streams.is_complete())
    }

    pub(crate) fn set_cursor(&self, address_id: i64, stream: Stream, cursor: StreamCursor) {
        *self.addresses.lock().entry(address_id).or_default().streams.get_mut(stream) = cursor;
    }

    pub(crate) fn pending(&self) -> Vec<Tracked> {
        self.addresses.lock().values().flat_map(|state| state.pending.iter().cloned()).collect()
    }

    pub(crate) fn pending_count(&self) -> usize {
        self.addresses.lock().values().map(|state| state.pending.len()).sum()
    }

    /// Two payments alike in everything but this would have one id, and the network would take the
    /// second for the first.
    ///
    /// java-tron never judges the field. It is never past the reference block's, since the end of a
    /// send's window is counted from that block.
    pub(crate) fn claim_timestamp(&self, reference_millis: i64) -> i64 {
        let stored: Vec<i64> = self
            .addresses
            .lock()
            .values()
            .flat_map(|state| &state.pending)
            .filter_map(|held| Some(held.header().ok()?.timestamp_millis))
            .collect();
        let mut claimed = self.claimed_millis.lock();
        claimed.extend(stored);
        let mut timestamp_millis = reference_millis;
        while !claimed.insert(timestamp_millis) {
            timestamp_millis -= 1;
        }
        timestamp_millis
    }

    /// Keeps an earlier entry's marks, so re-signing never undoes a durable record.
    pub(crate) fn track(&self, mut entry: Tracked) {
        let mut addresses = self.addresses.lock();
        let state = addresses.entry(entry.address_id).or_default();
        if let Some(held) = state.pending.iter().find(|held| held.txid == entry.txid) {
            entry.is_sent |= held.is_sent;
            entry.is_reoffered |= held.is_reoffered;
            entry.height = held.height;
        }
        state.pending.retain(|held| held.txid != entry.txid);
        state.pending.push(entry);
    }

    pub(crate) async fn mark_sent(&self, txid: &str) -> Result<(), TronError> {
        let _writing = self.write.lock().await;
        self.ensure_readable()?;
        let found = self
            .addresses
            .lock()
            .iter()
            .find(|(_, state)| state.pending.iter().any(|held| held.txid == txid))
            .map(|(id, state)| (*id, SendsWire::encode(&state.pending, Some(txid))));
        let (address_id, bytes) = found.ok_or(TronError::Untracked)?;
        self.cursors
            .reserve(CursorScope::Address(address_id), SENDS_SLOT, CursorBytes::new(bytes))
            .await
            .map_err(TronError::Cursor)?;
        self.sent_txids.lock().insert(txid.to_owned());
        if let Some(state) = self.addresses.lock().get_mut(&address_id) {
            for held in state.pending.iter_mut().filter(|held| held.txid == txid) {
                held.is_reoffered |= held.is_sent;
                held.is_sent = true;
            }
        }
        Ok(())
    }

    pub(crate) fn is_followed(&self, txid: &str) -> bool {
        let addresses = self.addresses.lock();
        let mut pending = addresses.values().flat_map(|state| &state.pending);
        pending.any(|held| held.is_sent && held.txid == txid)
    }

    /// Whether an earlier send can still take from the balance the head reports.
    pub(crate) fn has_open_send(&self, address_id: i64, head_millis: i64) -> bool {
        self.addresses.lock().get(&address_id).is_some_and(|state| {
            state.pending.iter().any(|held| {
                held.is_sent && held.height.is_none() && held.expiration_millis > head_millis
            })
        })
    }

    pub(crate) fn has_sent(&self, txid: &str) -> bool {
        self.sent_txids.lock().contains(txid)
            || self.pending().iter().any(|held| held.is_sent && held.txid == txid)
    }

    pub(crate) fn begin_resend(&self, txid: &str) -> bool {
        let mut addresses = self.addresses.lock();
        let mut pending = addresses.values_mut().flat_map(|state| &mut state.pending);
        let Some(held) = pending.find(|held| held.txid == txid) else {
            return false;
        };
        held.is_reoffered = true;
        true
    }

    pub(crate) fn set_height(&self, txid: &str, height: Option<u64>) -> Option<i64> {
        let mut addresses = self.addresses.lock();
        let mut pending = addresses.values_mut().flat_map(|state| &mut state.pending);
        let held = pending.find(|held| held.txid == txid && held.height != height)?;
        held.height = height;
        Some(held.address_id)
    }

    /// Stores before forgetting, because a refused write can mean that the last row of the send was
    /// lost, and only a send still followed is reported again.
    pub(crate) async fn finish(&self, txid: &str) -> Result<(), TronError> {
        let _writing = self.write.lock().await;
        self.ensure_readable()?;
        let composed = self.addresses.lock().iter().find_map(|(id, state)| {
            let mut left = state.pending.clone();
            left.retain(|held| held.txid != txid);
            (left.len() < state.pending.len()).then(|| (*id, SendsWire::encode(&left, None)))
        });
        let Some((address_id, bytes)) = composed else { return Ok(()) };
        self.cursors
            .reserve(CursorScope::Address(address_id), SENDS_SLOT, CursorBytes::new(bytes))
            .await
            .map_err(TronError::Cursor)?;
        self.take_where(|held| held.txid == txid);
        Ok(())
    }

    /// A send the store still names goes out again after a restart, so it stays if the write fails.
    pub(crate) async fn forget_refused(&self, txid: &str) -> Result<bool, TronError> {
        let Some(entry) = self.take_where(|held| held.txid == txid && !held.is_reoffered) else {
            return Ok(false);
        };
        if let Err(error) = self.persist_sends(entry.address_id).await {
            self.track(entry);
            return Err(error);
        }
        self.sent_txids.lock().remove(txid);
        Ok(true)
    }

    fn take_where(&self, is_taken: impl Fn(&Tracked) -> bool) -> Option<Tracked> {
        let mut addresses = self.addresses.lock();
        addresses.values_mut().find_map(|state| {
            let index = state.pending.iter().position(&is_taken)?;
            Some(state.pending.remove(index))
        })
    }

    pub(crate) fn forget_unsent(&self, txid: &str) {
        for state in self.addresses.lock().values_mut() {
            state.pending.retain(|held| held.is_sent || held.txid != txid);
        }
    }

    pub(crate) fn retain(&self, address_ids: &[i64]) {
        self.addresses.lock().retain(|id, _| address_ids.contains(id));
    }

    /// Durable once the transaction carrying this pass's rows commits, not when this returns.
    pub(crate) async fn persist_scan(&self, address_id: i64) -> Result<(), TronError> {
        let Some(bytes) =
            self.addresses.lock().get(&address_id).map(|state| ScanWire::encode(&state.streams))
        else {
            return Ok(());
        };
        self.cursors
            .advance(CursorScope::Address(address_id), SCAN_STREAM, CursorBytes::new(bytes))
            .await
            .map_err(TronError::Cursor)
    }

    /// Durable when this returns.
    pub(crate) async fn persist_sends(&self, address_id: i64) -> Result<(), TronError> {
        let _writing = self.write.lock().await;
        self.ensure_readable()?;
        let Some(bytes) = self
            .addresses
            .lock()
            .get(&address_id)
            .map(|state| SendsWire::encode(&state.pending, None))
        else {
            return Ok(());
        };
        self.cursors
            .reserve(CursorScope::Address(address_id), SENDS_SLOT, CursorBytes::new(bytes))
            .await
            .map_err(TronError::Cursor)
    }
}

const fn unreadable_sends() -> TronError {
    TronError::Cursor(CoreError::internal_without_source("stored tron reservations are unreadable"))
}

#[cfg(test)]
mod tests {
    use jelly_core::{CustomToken, test_util::MemoryCursorStore};

    use super::*;
    use crate::config::CHAIN;
    use crate::cursor::Position;
    use crate::fixtures::tracked;

    fn states() -> (States, Arc<MemoryCursorStore>) {
        let store = Arc::new(MemoryCursorStore::new());
        (States::new(Arc::<MemoryCursorStore>::clone(&store), &TokenTable::new(&[])), store)
    }

    #[tokio::test]
    async fn the_stream_cursors_and_a_sent_send_round_trip_through_the_store() {
        let (states, store) = states();
        states.load(&[7]).await.expect("a first load");
        let mut native = StreamCursor::default();
        native.advance_forward("aa", Some(9), 1_786_585_806_000);
        states.set_cursor(7, Stream::Native, native.clone());
        let mut token = StreamCursor::default();
        token.advance_backfill(Some(Position::from("Fp1".to_owned())), 1);
        states.set_cursor(7, Stream::Token, token.clone());
        states.track(Tracked { is_sent: true, ..tracked("one", 7) });
        states.persist_scan(7).await.expect("progress is recorded");
        states.persist_sends(7).await.expect("the send is recorded");
        assert_eq!(store.reserve_count(), 1);
        assert_eq!(store.advance_count(), 1);

        let fresh = States::new(store, &TokenTable::new(&[]));
        fresh.load(&[7]).await.expect("a load");
        assert_eq!(fresh.cursor(7, Stream::Native), native);
        assert_eq!(fresh.cursor(7, Stream::Token), token);
        assert_eq!(fresh.pending().len(), 1);
        assert_eq!(fresh.pending_count(), 1);
    }

    /// Written by version 0.5.0.
    #[tokio::test]
    async fn a_scan_that_passed_over_burned_trx_reads_only_the_native_stream_again() {
        const STREAM: &str = r#"{"newest":"aa","newestMs":7,"resume":null,"backfill":"Fp1/9",
            "complete":true}"#;
        let custom = CustomToken::new(CHAIN, "TXDk8mbtRbXeYuMNS83CfKPaYYT8XWv9Hz", 18).unwrap();
        let store = Arc::new(MemoryCursorStore::new());
        let tokens = TokenTable::new(&[custom]);
        let [key] = tokens.custom_keys().try_into().unwrap();
        let stored = |version: u8| {
            format!(
                r#"{{"version":{version},"native":{STREAM},"token":{STREAM},"internal":{STREAM},
                    "customTokens":["{key}"]}}"#
            )
        };
        let known: StreamCursor = serde_json::from_str(STREAM).unwrap();
        for (version, native, other) in [
            (1, StreamCursor::default(), known.clone()),
            (2, known.clone(), known.clone()),
            (3, StreamCursor::default(), StreamCursor::default()),
        ] {
            let bytes = CursorBytes::copied(stored(version).as_bytes());
            store.advance(CursorScope::Address(7), SCAN_STREAM, bytes).await.unwrap();
            let states = States::new(Arc::<MemoryCursorStore>::clone(&store), &tokens);
            states.load(&[7]).await.unwrap();
            assert_eq!(states.cursor(7, Stream::Native), native, "version {version}");
            assert_eq!(states.cursor(7, Stream::Token), other, "version {version}");
            assert_eq!(states.cursor(7, Stream::Internal), other, "version {version}");
            assert_eq!(states.is_complete(7), version == 2);
        }
    }

    #[tokio::test]
    async fn a_build_that_was_never_sent_is_not_written_out() {
        let (states, store) = states();
        states.load(&[7]).await.expect("a load");
        states.track(tracked("unsent", 7));
        states.persist_sends(7).await.expect("the send blob is written");

        let fresh = States::new(store, &TokenTable::new(&[]));
        fresh.load(&[7]).await.expect("a load");
        assert_eq!(fresh.pending_count(), 0);
    }

    #[tokio::test]
    async fn unreadable_reservations_block_repeated_loads_and_every_send_write() {
        for bytes in [
            b"not json".as_slice(),
            br#"{"version":99,"pending":[]}"#,
            br#"{"version":1,"pending":[{}]}"#,
        ] {
            let store = Arc::new(MemoryCursorStore::new());
            store
                .reserve(CursorScope::Address(7), SENDS_SLOT, CursorBytes::copied(bytes))
                .await
                .unwrap();
            let states =
                States::new(Arc::<MemoryCursorStore>::clone(&store), &TokenTable::new(&[]));
            let (first, second) = tokio::join!(states.load(&[1, 7]), states.load(&[1, 7]));
            assert!(first.is_err());
            assert!(second.is_err());
            assert!(states.addresses.lock().is_empty());
            states.retain(&[]);
            states.track(tracked("new", 7));
            assert!(states.ensure_readable().is_err());
            states.mark_sent("new").await.unwrap_err();
            assert!(states.persist_sends(7).await.is_err());
            assert!(states.load(&[7]).await.is_err());
            assert!(
                store
                    .load_reservation(CursorScope::Address(7), SENDS_SLOT)
                    .await
                    .unwrap()
                    .unwrap()
                    .with_bytes(|stored| stored == bytes)
            );
            assert_eq!(store.reserve_count(), 1);
        }
    }

    #[tokio::test]
    async fn an_unreadable_scan_preserves_the_current_reservations() {
        let (states, store) = states();
        states.load(&[7]).await.unwrap();
        states.track(Tracked { is_sent: true, ..tracked("held", 7) });
        states.persist_sends(7).await.unwrap();
        store
            .advance(CursorScope::Address(7), SCAN_STREAM, CursorBytes::copied(b"not json"))
            .await
            .unwrap();
        states.load(&[7]).await.unwrap();
        assert_eq!(states.pending_count(), 1);
        let fresh = States::new(store, &TokenTable::new(&[]));
        fresh.load(&[7]).await.unwrap();
        assert_eq!(fresh.cursor(7, Stream::Native), StreamCursor::default());
        assert_eq!(fresh.pending_count(), 1);
        assert!(fresh.pending().iter().all(|entry| entry.is_sent));
    }

    #[tokio::test]
    async fn a_send_is_marked_sent_forgotten_and_found_by_id() {
        let (states, _) = states();
        states.track(tracked("one", 7));
        states.track(tracked("two", 9));
        assert_eq!(states.pending_count(), 2);
        states.mark_sent("one").await.expect("it is written");
        assert!(states.pending().iter().any(|entry| entry.txid == "one" && entry.is_sent));
        assert!(matches!(states.mark_sent("missing").await, Err(TronError::Untracked)));

        states.finish("one").await.unwrap();
        states.finish("one").await.expect("it is already gone");
        assert_eq!(states.pending_count(), 1);
    }

    #[test]
    fn an_abandoned_build_is_forgotten_and_a_sent_one_is_kept() {
        let (states, _) = states();
        states.track(tracked("unsent", 7));
        states.track(Tracked { is_sent: true, ..tracked("sent", 7) });
        states.forget_unsent("sent");
        assert_eq!(states.pending_count(), 2, "a sent transaction stays");
        states.forget_unsent("unsent");
        assert_eq!(
            states.pending().into_iter().map(|entry| entry.txid).collect::<Vec<_>>(),
            vec![String::from("sent")]
        );
    }

    #[tokio::test]
    async fn resigning_a_sent_txid_preserves_its_durable_tracking() {
        let (states, store) = states();
        states.track(tracked("one", 7));
        states.mark_sent("one").await.unwrap();

        states.track(tracked("one", 7));
        states.forget_unsent("one");
        states.persist_sends(7).await.unwrap();

        assert_eq!(states.pending(), vec![Tracked { is_sent: true, ..tracked("one", 7) }]);
        let fresh = States::new(store, &TokenTable::new(&[]));
        fresh.load(&[7]).await.unwrap();
        assert_eq!(
            fresh.pending(),
            vec![Tracked { is_sent: true, ..tracked("one", 7) }],
            "signing identical bytes again must not erase an already-sent reservation"
        );
    }

    #[tokio::test]
    async fn persisting_an_address_that_is_not_held_writes_nothing() {
        let (states, store) = states();
        states.persist_scan(7).await.expect("nothing to write");
        states.persist_sends(7).await.expect("nothing to write");
        assert!(store.is_empty());
    }

    #[test]
    fn an_address_is_complete_only_when_every_stream_is() {
        let (states, _) = states();
        assert!(!states.is_complete(7));
        let mut finished = StreamCursor::default();
        finished.finish_backfill();
        states.set_cursor(7, Stream::Native, finished.clone());
        assert!(!states.is_complete(7));
        states.set_cursor(7, Stream::Token, finished.clone());
        assert!(!states.is_complete(7), "the internal transfers are still unread");
        states.set_cursor(7, Stream::Internal, finished);
        assert!(states.is_complete(7));
    }

    #[tokio::test]
    async fn a_change_of_tokens_is_recorded_by_the_load_and_only_once() {
        let store = Arc::new(MemoryCursorStore::new());
        let added = CustomToken::new(CHAIN, "TXDk8mbtRbXeYuMNS83CfKPaYYT8XWv9Hz", 18).unwrap();
        for (custom, advances) in
            [(&[][..], 0), (&[added], 1), (&[added], 1), (&[], 2), (&[], 2), (&[added], 3)]
        {
            let states =
                States::new(Arc::<MemoryCursorStore>::clone(&store), &TokenTable::new(custom));
            states.load(&[7]).await.unwrap();
            assert_eq!(store.advance_count(), advances, "{custom:?}");
        }
    }

    #[tokio::test]
    async fn a_token_added_later_walks_the_token_streams_again_and_a_removed_one_the_native_one() {
        let store = Arc::new(MemoryCursorStore::new());
        let added = CustomToken::new(CHAIN, "TXDk8mbtRbXeYuMNS83CfKPaYYT8XWv9Hz", 18).unwrap();
        let states = |custom: &[CustomToken]| {
            States::new(Arc::<MemoryCursorStore>::clone(&store), &TokenTable::new(custom))
        };
        let walked = StreamCursor {
            newest: Some(String::from("aa")),
            is_complete: true,
            ..StreamCursor::default()
        };
        let before = states(&[]);
        before.load(&[7]).await.unwrap();
        for stream in Stream::ALL {
            before.set_cursor(7, stream, walked.clone());
        }
        before.persist_scan(7).await.unwrap();

        let with_token = states(&[added]);
        with_token.load(&[7]).await.unwrap();
        assert_eq!(with_token.cursor(7, Stream::Native), StreamCursor::default());
        assert_eq!(with_token.cursor(7, Stream::Token), StreamCursor::default());
        assert_eq!(with_token.cursor(7, Stream::Internal), walked, "it lists no tokens");
        for stream in Stream::ALL {
            with_token.set_cursor(7, stream, walked.clone());
        }
        with_token.persist_scan(7).await.unwrap();

        let rescaled = CustomToken::new(CHAIN, added.contract(), 6).unwrap();
        for (custom, unread) in [
            (&[added][..], &[][..]),
            (&[], &[Stream::Native]),
            (&[added], &[Stream::Native, Stream::Token]),
            (&[rescaled], &[Stream::Native, Stream::Token]),
        ] {
            let states = states(custom);
            states.load(&[7]).await.unwrap();
            for stream in Stream::ALL {
                let is_unread = states.cursor(7, stream) == StreamCursor::default();
                assert_eq!(is_unread, unread.contains(&stream), "{custom:?} {stream:?}");
                states.set_cursor(7, stream, walked.clone());
            }
            states.persist_scan(7).await.unwrap();
        }
    }
}
