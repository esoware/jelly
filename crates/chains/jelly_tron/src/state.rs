//! Cursors and sends persist as separate blobs, so a scan write can't overwrite a concurrent send.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use jelly_core::{
    BookedPayment, ControlWatch, CursorBytes, CursorScope, CursorStore, CustomToken, RawTx,
    ReservationSlot, ScanStream, SendBook, SignedTx, TxId,
};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

use crate::config::CHAIN;
use crate::cursor::{Stream, StreamCursor};
use crate::error::TronError;
use crate::pending::Tracked;
use crate::token::TokenTable;
use crate::watched::Watched;

const TARGET: &str = "jelly::tron::state";

const SCAN_STREAM: ScanStream = ScanStream::TronTransfers;

const SCAN_VERSION: u8 = 2;
/// Walked from the newest row down, and passed over a call that only burned TRX.
const DOWNWARD_SCAN_VERSION: u8 = 1;
const SENDS_VERSION: u8 = 1;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StreamCursors {
    native: StreamCursor,
    token: StreamCursor,
    internal: StreamCursor,
    /// Asset keys of the tokens the user added whose transfers the cursors cover. A key names the
    /// scale, and a token added again at another one is a new asset with no records.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    custom_tokens: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct ScanWire<'a> {
    version: u8,
    #[serde(flatten)]
    streams: Cow<'a, StreamCursors>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SendsWire {
    version: u8,
    pending: Vec<StoredSend>,
}

/// Only what is sent is stored.
#[derive(Debug, Serialize, Deserialize)]
struct StoredSend {
    #[serde(flatten)]
    payment: Tracked,
    #[serde(rename = "sent")]
    is_sent: bool,
}

impl ScanWire<'_> {
    fn encode(streams: &StreamCursors) -> Vec<u8> {
        let wire = ScanWire { version: SCAN_VERSION, streams: Cow::Borrowed(streams) };
        serde_json::to_vec(&wire).expect("the history cursors always serialize")
    }

    fn decode(bytes: &[u8]) -> Option<StreamCursors> {
        let ScanWire { version, streams } = serde_json::from_slice(bytes).ok()?;
        let streams = streams.into_owned();
        match version {
            SCAN_VERSION => Some(streams),
            DOWNWARD_SCAN_VERSION => Some(StreamCursors {
                custom_tokens: streams.custom_tokens,
                ..StreamCursors::default()
            }),
            _ => None,
        }
    }
}

impl BookedPayment for Tracked {
    const SLOT: ReservationSlot = ReservationSlot::TronSends;

    fn encode(sent: &[(Self, SignedTx)]) -> CursorBytes {
        let stored = |(payment, _): &(Self, SignedTx)| StoredSend {
            payment: payment.clone(),
            is_sent: true,
        };
        let pending = sent.iter().map(stored).collect();
        let bytes = serde_json::to_vec(&SendsWire { version: SENDS_VERSION, pending })
            .expect("the sends in flight always serialize");
        CursorBytes::new(bytes)
    }

    fn decode(address_id: i64, payload: &[u8]) -> Result<Vec<(Self, SignedTx)>, String> {
        let wire: SendsWire = serde_json::from_slice(payload).map_err(|error| error.to_string())?;
        if wire.version != SENDS_VERSION {
            return Err(format!("version {} is not supported", wire.version));
        }
        let signed = |StoredSend { payment, is_sent }: StoredSend| {
            if payment.address_id != address_id || !is_sent {
                return Err(String::from("it was not sent from this address"));
            }
            let raw = hex::decode(&payment.raw).map_err(|error| error.to_string())?;
            let txid = TxId::new(CHAIN, &payment.txid);
            Ok((payment, SignedTx { raw: RawTx::from_bytes(raw), txid }))
        };
        wire.pending.into_iter().map(signed).collect()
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
        self.native.is_complete && self.token.is_complete && self.internal.is_complete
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
    pub(crate) sends: SendBook<Tracked>,
    pub(crate) control: ControlWatch,
    cursors: Arc<dyn CursorStore>,
    streams: Mutex<BTreeMap<i64, StreamCursors>>,
    custom_tokens: Vec<String>,
    claimed_millis: Mutex<BTreeSet<i64>>,
    /// Tokens whose contract still answered the decimals they were added with.
    checked: Mutex<BTreeSet<CustomToken>>,
    pub(crate) balance_turn: Turn,
    pub(crate) history_turn: Turn,
}

impl States {
    pub(crate) fn new(cursors: Arc<dyn CursorStore>, tokens: &TokenTable) -> Self {
        Self {
            sends: SendBook::new(Arc::clone(&cursors)),
            control: ControlWatch::new(CHAIN),
            cursors,
            streams: Mutex::default(),
            custom_tokens: tokens.custom_keys(),
            claimed_millis: Mutex::default(),
            checked: Mutex::default(),
            balance_turn: Turn::default(),
            history_turn: Turn::default(),
        }
    }

    pub(crate) fn mark_checked(&self, token: CustomToken) {
        self.checked.lock().insert(token);
    }

    pub(crate) fn is_checked(&self, token: CustomToken) -> bool {
        self.checked.lock().contains(&token)
    }

    /// Reloads every cursor, so history whose events were dropped before commit is walked again.
    pub(crate) async fn load(&self, address_ids: &[i64]) -> Result<(), TronError> {
        let scopes: Vec<CursorScope> =
            address_ids.iter().copied().map(CursorScope::Address).collect();
        let scans =
            self.cursors.load_scans(&scopes, &[SCAN_STREAM]).await.map_err(TronError::Cursor)?;
        let mut covered_ids = Vec::new();
        for &address_id in address_ids {
            let scope = CursorScope::Address(address_id);
            let mut streams = StreamCursors::default();
            if let Some(row) = scans.iter().find(|row| row.scope == scope) {
                if let Some(stored) = row.cursor.with_bytes(ScanWire::decode) {
                    streams = stored;
                } else {
                    tracing::warn!(
                        target: TARGET,
                        address_id,
                        "the stored tron cursors are unreadable; this address is walked again"
                    );
                }
            }
            if streams.cover(&self.custom_tokens) {
                covered_ids.push(address_id);
            }
            self.streams.lock().insert(address_id, streams);
        }
        // Before any row goes out, so a pass cut short still says which tokens it read with.
        for address_id in covered_ids {
            self.persist_scan(address_id).await?;
        }
        Ok(())
    }

    pub(crate) fn cursor(&self, address_id: i64, stream: Stream) -> StreamCursor {
        self.streams.lock().get(&address_id).map_or_default(|streams| streams.get(stream).clone())
    }

    pub(crate) fn is_complete(&self, address_id: i64) -> bool {
        self.streams.lock().get(&address_id).is_some_and(StreamCursors::is_complete)
    }

    pub(crate) fn set_cursor(&self, address_id: i64, stream: Stream, cursor: StreamCursor) {
        *self.streams.lock().entry(address_id).or_default().get_mut(stream) = cursor;
    }

    /// Two payments alike in everything but this would have one id, and the network would take the
    /// second for the first.
    ///
    /// java-tron never judges the field. It is never past the reference block's, since the end of a
    /// send's window is counted from that block.
    pub(crate) fn claim_timestamp(&self, reference_millis: i64) -> i64 {
        let held = self.sends.all();
        let held = held.iter().filter_map(|send| send.payment.header().ok());
        let mut claimed = self.claimed_millis.lock();
        claimed.extend(held.map(|header| header.timestamp_millis));
        let mut timestamp_millis = reference_millis;
        while !claimed.insert(timestamp_millis) {
            timestamp_millis -= 1;
        }
        timestamp_millis
    }

    /// Whether an earlier send can still take from the balance the head reports.
    pub(crate) fn has_open_send(&self, address_id: i64, head_millis: i64) -> bool {
        self.sends.at(address_id).iter().filter(|send| send.is_sent()).any(|send| {
            send.payment.height.is_none() && send.payment.expiration_millis > head_millis
        })
    }

    pub(crate) fn retain(&self, address_ids: &[i64]) {
        self.sends.retain(address_ids);
        self.streams.lock().retain(|id, _| address_ids.contains(id));
    }

    /// Durable once the transaction carrying this pass's rows commits, not when this returns.
    pub(crate) async fn persist_scan(&self, address_id: i64) -> Result<(), TronError> {
        let Some(bytes) = self.streams.lock().get(&address_id).map(ScanWire::encode) else {
            return Ok(());
        };
        self.cursors
            .advance(CursorScope::Address(address_id), SCAN_STREAM, CursorBytes::new(bytes))
            .await
            .map_err(TronError::Cursor)
    }
}

#[cfg(test)]
mod tests {
    use jelly_core::{HeldSend, SendStage, test_util::MemoryCursorStore};
    use serde_json::Value;

    use super::*;
    use crate::fixtures::tracked;

    fn states() -> (States, Arc<MemoryCursorStore>) {
        let store = Arc::new(MemoryCursorStore::new());
        (States::new(Arc::<MemoryCursorStore>::clone(&store), &TokenTable::new(&[])), store)
    }

    fn adopted(txid: &str, address_id: i64) -> (Tracked, SignedTx) {
        let send = tracked(txid, address_id);
        let raw = RawTx::from_bytes(hex::decode(&send.raw).unwrap());
        (send, SignedTx { raw, txid: TxId::new(CHAIN, txid) })
    }

    /// Written by version 0.5.0.
    const STORED_SEND: &str = r#"{"version":1,"pending":[{"txid":"aa","addressId":7,"owner":"TOwner",
            "recipient":"TPeer","asset":{"kind":"native","value":"tron"},"amount":"1000",
            "expirationMs":1000000,"raw":"0a00","sent":true}]}"#;

    #[tokio::test]
    async fn a_stored_send_is_read_and_a_damaged_one_blocks_every_send() {
        for (bytes, is_read) in [
            (STORED_SEND.to_owned(), true),
            (STORED_SEND.replace("0a00", "0g00"), false),
            (STORED_SEND.replace(r#""addressId":7"#, r#""addressId":8"#), false),
            (STORED_SEND.replace(r#""sent":true"#, r#""sent":false"#), false),
            (STORED_SEND.replace(r#""version":1"#, r#""version":99"#), false),
            (r#"{"version":1,"pending":[{}]}"#.to_owned(), false),
            ("not json".to_owned(), false),
        ] {
            let (states, store) = states();
            let bytes = CursorBytes::copied(bytes.as_bytes());
            let scope = CursorScope::Address(7);
            store.reserve(scope, ReservationSlot::TronSends, bytes).await.unwrap();
            assert_eq!(states.sends.load(&[7]).await.is_ok(), is_read);
            assert_eq!(states.sends.ensure_readable().is_ok(), is_read);
            let held = states.sends.all();
            assert_eq!(held.len(), usize::from(is_read));
            assert!(held.iter().all(|send| send.payment == tracked("aa", 7)));
        }
        let read = Tracked::decode(7, STORED_SEND.as_bytes()).unwrap();
        let written = Tracked::encode(&read).with_bytes(<[u8]>::to_vec);
        let written: Value = serde_json::from_slice(&written).unwrap();
        assert_eq!(written, serde_json::from_str::<Value>(STORED_SEND).unwrap());
    }

    #[tokio::test]
    async fn the_stream_cursors_and_a_sent_send_round_trip_through_the_store() {
        let (states, store) = states();
        states.load(&[7]).await.expect("a first load");
        let native = StreamCursor { from_millis: Some(9), ..StreamCursor::default() };
        states.set_cursor(7, Stream::Native, native.clone());
        let token = StreamCursor { is_complete: true, ..StreamCursor::default() };
        states.set_cursor(7, Stream::Token, token.clone());
        let (send, signed) = adopted("one", 7);
        states.sends.adopt(vec![7], send.clone(), signed.clone()).await.unwrap();
        states.persist_scan(7).await.expect("progress is recorded");
        assert_eq!(store.reserve_count(), 1);
        assert_eq!(store.advance_count(), 1);

        let fresh = States::new(store, &TokenTable::new(&[]));
        fresh.load(&[7]).await.expect("a load");
        fresh.sends.load(&[7]).await.expect("the send is read");
        assert_eq!(fresh.cursor(7, Stream::Native), native);
        assert_eq!(fresh.cursor(7, Stream::Token), token);
        let stage = SendStage::Sent(signed);
        assert_eq!(fresh.sends.all(), [HeldSend { payment: send, stage }]);
    }

    #[tokio::test]
    async fn a_scan_version_0_5_0_walked_downward_starts_over_and_keeps_its_tokens() {
        let custom = CustomToken::new(CHAIN, "TXDk8mbtRbXeYuMNS83CfKPaYYT8XWv9Hz", 18).unwrap();
        let tokens = TokenTable::new(&[custom]);
        let [key] = tokens.custom_keys().try_into().unwrap();
        let downward = r#"{"newest":"aa","newestMs":7,"resume":null,"backfill":"Fp1/9",
            "complete":true}"#;
        let upward = r#"{"fromMs":7,"complete":true}"#;
        let known =
            StreamCursor { from_millis: Some(7), is_complete: true, ..StreamCursor::default() };
        for (version, stored, read, advances) in [
            (1, downward, StreamCursor::default(), 1),
            (2, upward, known, 1),
            (3, upward, StreamCursor::default(), 2),
        ] {
            let store = Arc::new(MemoryCursorStore::new());
            let bytes = format!(
                r#"{{"version":{version},"native":{stored},"token":{stored},"internal":{stored},
                    "customTokens":["{key}"]}}"#
            );
            let bytes = CursorBytes::copied(bytes.as_bytes());
            store.advance(CursorScope::Address(7), SCAN_STREAM, bytes).await.unwrap();
            let states = States::new(Arc::<MemoryCursorStore>::clone(&store), &tokens);
            states.load(&[7]).await.unwrap();
            for stream in Stream::ALL {
                assert_eq!(states.cursor(7, stream), read, "version {version}");
            }
            assert_eq!(states.is_complete(7), version == 2);
            assert_eq!(store.advance_count(), advances, "an unread version forgets the tokens");
        }
    }

    #[tokio::test]
    async fn persisting_an_address_that_is_not_held_writes_nothing() {
        let (states, store) = states();
        states.persist_scan(7).await.expect("nothing to write");
        assert!(store.is_empty());
    }

    #[test]
    fn an_address_is_complete_only_when_every_stream_is() {
        let (states, _) = states();
        assert!(!states.is_complete(7));
        let finished = StreamCursor { is_complete: true, ..StreamCursor::default() };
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
        let walked =
            StreamCursor { from_millis: Some(7), is_complete: true, ..StreamCursor::default() };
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
