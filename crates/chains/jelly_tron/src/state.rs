//! Cursors and sends persist as separate blobs, so a scan write can't overwrite a concurrent send.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use jelly_core::{
    BookedPayment, CursorBytes, CursorScope, CursorStore, RawTx, ReservationSlot, ScanStream,
    SendBook, SignedTx, TxId,
};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

use crate::config::CHAIN;
use crate::cursor::{INDEXER_LAG_MILLIS, Stream, StreamCursor};
use crate::error::TronError;
use crate::pending::Tracked;
use crate::token::TokenTable;

const TARGET: &str = "jelly::tron::state";

const SCAN_STREAM: ScanStream = ScanStream::TronTransfers;

/// Version 1 walked from the newest row down and passed over a call that only burned TRX, so its
/// histories are read again.
const SCAN_VERSION: u8 = 2;
const SENDS_VERSION: u8 = 1;

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StreamCursors {
    version: u8,
    native: StreamCursor,
    token: StreamCursor,
    internal: StreamCursor,
    /// Asset keys of the tokens the user added whose transfers the cursors cover. A key names the
    /// scale, and a token added again at another one is a new asset with no records.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    custom_tokens: Vec<String>,
}

impl Default for StreamCursors {
    fn default() -> Self {
        Self {
            version: SCAN_VERSION,
            native: StreamCursor::default(),
            token: StreamCursor::default(),
            internal: StreamCursor::default(),
            custom_tokens: Vec::new(),
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct SendsWire<P> {
    version: u8,
    pending: Vec<P>,
}

impl BookedPayment for Tracked {
    const SLOT: ReservationSlot = ReservationSlot::TronSends;

    fn encode(sent: &[(&Self, &SignedTx)]) -> CursorBytes {
        let pending = sent.iter().map(|&(payment, _)| payment).collect();
        let bytes = serde_json::to_vec(&SendsWire { version: SENDS_VERSION, pending })
            .expect("the sends in flight always serialize");
        CursorBytes::new(bytes)
    }

    fn decode(_address_id: i64, payload: &[u8]) -> Result<Vec<(Self, SignedTx)>, String> {
        let wire: SendsWire<Self> =
            serde_json::from_slice(payload).map_err(|error| error.to_string())?;
        if wire.version != SENDS_VERSION {
            return Err(format!("version {} is not supported", wire.version));
        }
        let signed = |payment: Self| {
            let raw = hex::decode(&payment.raw).map_err(|error| error.to_string())?;
            let txid = TxId::new(CHAIN, &payment.txid);
            Ok((payment, SignedTx { raw: RawTx::from_bytes(raw), txid }))
        };
        wire.pending.into_iter().map(signed).collect()
    }
}

impl StreamCursors {
    fn encode(&self) -> Vec<u8> {
        serde_json::to_vec(self).expect("the history cursors always serialize")
    }

    fn decode(bytes: &[u8]) -> Option<Self> {
        serde_json::from_slice::<Self>(bytes).ok().filter(|stored| stored.version == SCAN_VERSION)
    }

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
        if self.custom_tokens == custom_tokens {
            return false;
        }
        let is_added = custom_tokens.iter().any(|token| !self.custom_tokens.contains(token));
        let is_removed = self.custom_tokens.iter().any(|token| !custom_tokens.contains(token));
        if is_added {
            self.token = StreamCursor::default();
        }
        if is_added || is_removed {
            self.native = StreamCursor::default();
            self.custom_tokens = custom_tokens.to_vec();
        }
        is_added || is_removed
    }

    const fn is_complete(&self) -> bool {
        self.native.is_complete && self.token.is_complete && self.internal.is_complete
    }
}

#[derive(Debug)]
pub(crate) struct States {
    pub(crate) sends: SendBook<Tracked>,
    /// Counts on by one for each pass, or to where the last one ran out of time, so the same
    /// addresses aren't always left out.
    pub(crate) next_balance: AtomicUsize,
    pub(crate) next_history: AtomicUsize,
    /// Whether the last pass got further in a history and left more of it for the next one.
    pub(crate) is_behind: AtomicBool,
    cursors: Arc<dyn CursorStore>,
    streams: Mutex<BTreeMap<i64, StreamCursors>>,
    custom_tokens: Vec<String>,
    claimed_millis: Mutex<BTreeSet<i64>>,
}

impl States {
    pub(crate) fn new(cursors: Arc<dyn CursorStore>, tokens: &TokenTable) -> Self {
        Self {
            sends: SendBook::new(Arc::clone(&cursors)),
            next_balance: AtomicUsize::new(0),
            next_history: AtomicUsize::new(0),
            is_behind: AtomicBool::new(false),
            cursors,
            streams: Mutex::default(),
            custom_tokens: tokens.custom_keys(),
            claimed_millis: Mutex::default(),
        }
    }

    /// Reloads every cursor, so history whose events were dropped before commit is walked again.
    pub(crate) async fn load(&self, address_ids: &[i64]) -> Result<(), TronError> {
        let scopes: Vec<CursorScope> =
            address_ids.iter().copied().map(CursorScope::Address).collect();
        let scans =
            self.cursors.load_scans(&scopes, &[SCAN_STREAM]).await.map_err(TronError::Cursor)?;
        let scans: HashMap<CursorScope, CursorBytes> =
            scans.into_iter().map(|row| (row.scope, row.cursor)).collect();
        let mut covered_ids = Vec::new();
        for &address_id in address_ids {
            let mut streams = StreamCursors::default();
            if let Some(cursor) = scans.get(&CursorScope::Address(address_id)) {
                if let Some(stored) = cursor.with_bytes(StreamCursors::decode) {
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

    /// `tip_millis` is the time of the head the walk read up to.
    pub(crate) fn set_cursor(
        &self,
        address_id: i64,
        stream: Stream,
        cursor: StreamCursor,
        tip_millis: i64,
    ) {
        let mut streams = self.streams.lock();
        let held = streams.entry(address_id).or_default().get_mut(stream);
        // Or passes would spin on an indexer that refuses them, or on a lag that holds more rows than
        // a pass reads.
        let has_gone_on = cursor.from_millis > held.from_millis
            && cursor.from_millis < Some(tip_millis.saturating_sub(INDEXER_LAG_MILLIS));
        if has_gone_on && !cursor.is_complete {
            self.is_behind.store(true, Ordering::Release);
        }
        *held = cursor;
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

    pub(crate) fn retain(&self, address_ids: &[i64]) {
        self.sends.retain(address_ids);
        self.streams.lock().retain(|id, _| address_ids.contains(id));
    }

    /// Durable once the transaction carrying this pass's rows commits, not when this returns.
    pub(crate) async fn persist_scan(&self, address_id: i64) -> Result<(), TronError> {
        let Some(bytes) = self.streams.lock().get(&address_id).map(StreamCursors::encode) else {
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
    use jelly_core::{CustomToken, HeldSend, SendStage, test_util::MemoryCursorStore};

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

    #[tokio::test]
    async fn a_send_version_0_5_0_stored_is_read_and_an_unreadable_one_blocks_every_send() {
        const STORED: &str = r#"{"version":1,"pending":[{"txid":"aa","addressId":7,"owner":"TOwner",
            "recipient":"TPeer","asset":{"kind":"native","value":"tron"},"amount":"1000",
            "expirationMs":1000000,"raw":"0a00","sent":true}]}"#;
        assert_eq!(Tracked::decode(7, STORED.as_bytes()), Ok(vec![adopted("aa", 7)]));

        for bytes in
            ["not json", r#"{"version":99,"pending":[]}"#, r#"{"version":1,"pending":[{}]}"#]
        {
            let (states, store) = states();
            let bytes = CursorBytes::copied(bytes.as_bytes());
            store.reserve(CursorScope::Address(7), Tracked::SLOT, bytes).await.unwrap();
            assert!(states.sends.load(&[7]).await.is_err());
            assert!(states.sends.ensure_readable().is_err());
        }
    }

    #[tokio::test]
    async fn a_scan_version_0_5_0_walked_downward_starts_over() {
        let custom = CustomToken::new(CHAIN, "TXDk8mbtRbXeYuMNS83CfKPaYYT8XWv9Hz", 18).unwrap();
        let tokens = TokenTable::new(&[custom]);
        let [key] = tokens.custom_keys().try_into().unwrap();
        let downward = r#"{"newest":"aa","newestMs":7,"resume":null,"backfill":"Fp1/9",
            "complete":true}"#;
        let upward = r#"{"fromMs":7,"complete":true}"#;
        let known =
            StreamCursor { from_millis: Some(7), is_complete: true, ..StreamCursor::default() };
        for (version, stored, read, advances) in [
            (1, downward, StreamCursor::default(), 2),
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
    async fn the_stream_cursors_and_a_sent_send_round_trip_through_the_store() {
        let (states, store) = states();
        states.load(&[7]).await.expect("a first load");
        let native = StreamCursor { from_millis: Some(9), ..StreamCursor::default() };
        states.set_cursor(7, Stream::Native, native.clone(), 0);
        let token = StreamCursor { is_complete: true, ..StreamCursor::default() };
        states.set_cursor(7, Stream::Token, token.clone(), 0);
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
        states.set_cursor(7, Stream::Native, finished.clone(), 0);
        assert!(!states.is_complete(7));
        states.set_cursor(7, Stream::Token, finished.clone(), 0);
        assert!(!states.is_complete(7), "the internal transfers are still unread");
        states.set_cursor(7, Stream::Internal, finished, 0);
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
            before.set_cursor(7, stream, walked.clone(), 0);
        }
        before.persist_scan(7).await.unwrap();

        let with_token = states(&[added]);
        with_token.load(&[7]).await.unwrap();
        assert_eq!(with_token.cursor(7, Stream::Native), StreamCursor::default());
        assert_eq!(with_token.cursor(7, Stream::Token), StreamCursor::default());
        assert_eq!(with_token.cursor(7, Stream::Internal), walked, "it lists no tokens");
        for stream in Stream::ALL {
            with_token.set_cursor(7, stream, walked.clone(), 0);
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
                states.set_cursor(7, stream, walked.clone(), 0);
            }
            states.persist_scan(7).await.unwrap();
        }
    }
}
