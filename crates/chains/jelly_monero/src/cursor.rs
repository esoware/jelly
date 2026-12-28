use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;

use jelly_core::{CursorBytes, CursorScope, CursorStore};
use monero_wallet::WalletOutput;
use parking_lot::Mutex;
use tokio::sync::{Mutex as AsyncMutex, MutexGuard as AsyncMutexGuard};
use zeroize::Zeroizing;

use crate::error::MoneroError;
use crate::frame::{ByteCount, Reader, write_text};
use crate::params::{SCAN_STREAM, SENDS_SLOT};
use crate::pending::{InFlight, Sender, TerminalSend};
use crate::pool::Unmined;
use crate::state::{BlockRef, OwnedOutput, ScanState, Sends, Spend};
use crate::subaddress::Subaddress;
use crate::tx_key::TxKey;

const TARGET: &str = "jelly::monero::cursor";

const SCAN_MAGIC: &[u8; 8] = b"JLYXMRSC";
const SCAN_VERSION: u16 = 4;

/// Without the rescan height, the subaddresses that had a row, and the unmined transactions.
const SCAN_VERSION_WITHOUT_ROWS: u16 = 3;

/// Version 2 has no flag but `IS_SPENT`, and otherwise the layout of version 3.
const OLDEST_SCAN_VERSION: u16 = 2;

const SENDS_MAGIC: &[u8; 8] = b"JLYXMRIF";
const SENDS_VERSION: u16 = 3;

/// Without the height a send was first offered to another node at, and without its key.
const SENDS_VERSION_WITHOUT_OFFERS: u16 = 2;

const SENDS_VERSION_WITHOUT_SENDERS: u16 = 1;

const IS_SPENT: u8 = 1;
const IS_SPEND_ORPHANED: u8 = 1 << 1;
const IS_REPORTED: u8 = 1 << 2;

// Both blobs are little endian. They're separate because the scan blob is progress,
// committed after the rows its pass emitted, and the sends blob is a reservation,
// durable before any signed bytes leave the process.
//
// Scan blob, after the eight-byte magic and the u16 version:
//
//   account public spend key (32), restore height (8), next height (8),
//   tip height (8), lookahead major (4), lookahead minor (4),
//   settled-through checkpoint (8), rescan flag (1), rescan height (8), or zeros,
//   account count (4), then per account that had a row: major (4), its last minor (4),
//   recent block count (4), then per block: height (8), block id (32),
//   output count (4), then per output: length-prefixed (4) WalletOutput bytes,
//     height (8), on-chain timestamp (8), key image (32), flags (1), then when
//     spent the transaction id (32) and height (8), and when reported the address
//     id (8),
//   unmined transaction count (4), then per transaction: transaction id (32), height a
//     pool last held it at (8), row count (4) and address ids (8) each, count (4) of the
//     key images it spends and 32 bytes each, count (4) of the coins it pays, then per
//     coin: key image (32), amount (8).
//
// Sends blob, after its own magic and version:
//
//   account public spend key (32), in-flight count (4), then per send:
//     transaction id (32), send height (8), height another node was first offered it
//     at (8), or zero, amount (8), subaddress major (4) and minor (4),
//     key-image count (4) and 32 bytes each, transaction key (32), or zeros, recipient
//     length (2) and its utf-8 bytes, ring endpoint length (2) and its utf-8 bytes,
//     signed transaction length (4) and its bytes.
//   terminal count (4), then per terminal send: transaction id (32), checkpoint (8),
//     subaddress major (4) and minor (4), amount (8), failure flag (1), transaction
//     key (32), or zeros, recipient length (2) and its utf-8 bytes.
//   sender count (4), then per settled send: transaction id (32), subaddress major (4)
//     and minor (4), transaction key (32), or zeros.
//   ring count (4), then per ring: the spent output's key image (32), member
//     count (1), and each member's position on the blockchain (8), ascending.

const SCAN_HEADER_BYTES: usize = 91;
const LISTED_BYTES: usize = 8;
const BLOCK_REF_BYTES: usize = 40;
const OUTPUT_BOOKKEEPING_BYTES: usize = 49;
const UNMINED_FIXED_BYTES: usize = 52;
const SENDS_HEADER_BYTES: usize = 46;
const SEND_FIXED_BYTES: usize = 108;
const TERMINAL_FIXED_BYTES: usize = 91;
const SENDER_BYTES: usize = 72;
const RING_FIXED_BYTES: usize = 33;

/// Carries every output's key offset, so it's sized up front.
pub(crate) fn encode_scan(state: &ScanState) -> Vec<u8> {
    let mut size = SCAN_HEADER_BYTES
        + 4
        + state.listed().len() * LISTED_BYTES
        + 4
        + state.recent_blocks().count() * BLOCK_REF_BYTES
        + 4;
    for owned in state.outputs() {
        let mut counted = ByteCount::default();
        owned.output().write(&mut counted).expect("counting bytes cannot fail");
        let spend = owned.spend().map_or(0, |_| 40);
        let reported_to = owned.reported_to().map_or(0, |_| 8);
        size += 4 + counted.total() + OUTPUT_BOOKKEEPING_BYTES + spend + reported_to;
    }
    size += 4;
    for unmined in state.unmined().values() {
        size += UNMINED_FIXED_BYTES
            + unmined.address_ids.len() * 8
            + unmined.spends.len() * 32
            + unmined.pays.len() * 40;
    }

    let mut encoded = Vec::with_capacity(size);
    encoded.extend_from_slice(SCAN_MAGIC);
    encoded.extend_from_slice(&SCAN_VERSION.to_le_bytes());
    encoded.extend_from_slice(&state.public_spend());
    encoded.extend_from_slice(&state.restore_height().to_le_bytes());
    encoded.extend_from_slice(&state.next_height().to_le_bytes());
    encoded.extend_from_slice(&state.tip_height().to_le_bytes());
    let (major, minor) = state.lookahead();
    encoded.extend_from_slice(&major.to_le_bytes());
    encoded.extend_from_slice(&minor.to_le_bytes());
    encoded.extend_from_slice(&state.settled_through().to_le_bytes());
    encoded.push(u8::from(state.rescan_height().is_some()));
    encoded.extend_from_slice(&state.rescan_height().unwrap_or_default().to_le_bytes());

    let listed_count = persisted_count(state.listed().len());
    encoded.extend_from_slice(&listed_count.to_le_bytes());
    for (major, minor) in state.listed() {
        encoded.extend_from_slice(&major.to_le_bytes());
        encoded.extend_from_slice(&minor.to_le_bytes());
    }

    let recent_count = persisted_count(state.recent_blocks().count());
    encoded.extend_from_slice(&recent_count.to_le_bytes());
    for block in state.recent_blocks() {
        encoded.extend_from_slice(&block.height.to_le_bytes());
        encoded.extend_from_slice(&block.hash);
    }

    let output_count = persisted_count(state.outputs().len());
    encoded.extend_from_slice(&output_count.to_le_bytes());
    for owned in state.outputs() {
        let length_at = encoded.len();
        encoded.extend_from_slice(&[0; 4]);
        owned.output().write(&mut encoded).expect("writing to a Vec cannot fail");
        let length = persisted_count(encoded.len() - length_at - 4);
        encoded[length_at..length_at + 4].copy_from_slice(&length.to_le_bytes());
        encoded.extend_from_slice(&owned.height().to_le_bytes());
        encoded.extend_from_slice(&owned.timestamp_secs().to_le_bytes());
        encoded.extend_from_slice(&owned.key_image());
        let mut flags = 0;
        if let Some(spend) = owned.spend() {
            flags |= if spend.is_orphaned { IS_SPENT | IS_SPEND_ORPHANED } else { IS_SPENT };
        }
        if owned.reported_to().is_some() {
            flags |= IS_REPORTED;
        }
        encoded.push(flags);
        if let Some(spend) = owned.spend() {
            encoded.extend_from_slice(&spend.txid);
            encoded.extend_from_slice(&spend.height.to_le_bytes());
        }
        if let Some(address_id) = owned.reported_to() {
            encoded.extend_from_slice(&address_id.to_le_bytes());
        }
    }

    encoded.extend_from_slice(&persisted_count(state.unmined().len()).to_le_bytes());
    for (txid, unmined) in state.unmined() {
        encoded.extend_from_slice(txid);
        encoded.extend_from_slice(&unmined.seen_at_height.to_le_bytes());
        encoded.extend_from_slice(&persisted_count(unmined.address_ids.len()).to_le_bytes());
        for address_id in &unmined.address_ids {
            encoded.extend_from_slice(&address_id.to_le_bytes());
        }
        encoded.extend_from_slice(&persisted_count(unmined.spends.len()).to_le_bytes());
        for image in &unmined.spends {
            encoded.extend_from_slice(image);
        }
        encoded.extend_from_slice(&persisted_count(unmined.pays.len()).to_le_bytes());
        for (image, amount_piconero) in &unmined.pays {
            encoded.extend_from_slice(image);
            encoded.extend_from_slice(&amount_piconero.to_le_bytes());
        }
    }

    encoded
}

fn encode_sends(public_spend: [u8; 32], sends: &Sends) -> Vec<u8> {
    let in_flight_bytes: usize = sends
        .in_flight()
        .map(|send| {
            SEND_FIXED_BYTES
                + send.key_images.len() * 32
                + send.recipient.len()
                + send.endpoint.len()
                + send.raw.len()
        })
        .sum();
    let terminal_bytes: usize =
        sends.terminal().iter().map(|send| TERMINAL_FIXED_BYTES + send.recipient.len()).sum();
    let ring_bytes: usize =
        sends.rings().values().map(|positions| RING_FIXED_BYTES + positions.len() * 8).sum();
    let sender_bytes = sends.senders().len() * SENDER_BYTES;
    let size = SENDS_HEADER_BYTES
        + in_flight_bytes
        + 4
        + terminal_bytes
        + 4
        + sender_bytes
        + 4
        + ring_bytes;
    let mut encoded = Vec::with_capacity(size);
    encoded.extend_from_slice(SENDS_MAGIC);
    encoded.extend_from_slice(&SENDS_VERSION.to_le_bytes());
    encoded.extend_from_slice(&public_spend);
    let send_count = persisted_count(sends.in_flight_count());
    encoded.extend_from_slice(&send_count.to_le_bytes());
    for send in sends.in_flight() {
        encoded.extend_from_slice(&send.txid);
        encoded.extend_from_slice(&send.sent_at_height.to_le_bytes());
        encoded.extend_from_slice(&send.offered_at_height.unwrap_or_default().to_le_bytes());
        encoded.extend_from_slice(&send.amount_piconero.to_le_bytes());
        encoded.extend_from_slice(&send.subaddress.major.to_le_bytes());
        encoded.extend_from_slice(&send.subaddress.minor.to_le_bytes());
        let image_count = persisted_count(send.key_images.len());
        encoded.extend_from_slice(&image_count.to_le_bytes());
        for image in &send.key_images {
            encoded.extend_from_slice(image);
        }
        persist_tx_key(&mut encoded, send.tx_key.as_ref());
        persist_text(&mut encoded, &send.recipient);
        persist_text(&mut encoded, &send.endpoint);
        let raw_length = persisted_count(send.raw.len());
        encoded.extend_from_slice(&raw_length.to_le_bytes());
        encoded.extend_from_slice(&send.raw);
    }
    encoded.extend_from_slice(&persisted_count(sends.terminal().len()).to_le_bytes());
    for send in sends.terminal() {
        encoded.extend_from_slice(&send.txid);
        encoded.extend_from_slice(&send.checkpoint.to_le_bytes());
        encoded.extend_from_slice(&send.subaddress.major.to_le_bytes());
        encoded.extend_from_slice(&send.subaddress.minor.to_le_bytes());
        encoded.extend_from_slice(&send.amount_piconero.to_le_bytes());
        encoded.push(u8::from(send.is_failed));
        persist_tx_key(&mut encoded, send.tx_key.as_ref());
        persist_text(&mut encoded, &send.recipient);
    }
    encoded.extend_from_slice(&persisted_count(sends.senders().len()).to_le_bytes());
    for (txid, sender) in sends.senders() {
        encoded.extend_from_slice(txid);
        encoded.extend_from_slice(&sender.subaddress.major.to_le_bytes());
        encoded.extend_from_slice(&sender.subaddress.minor.to_le_bytes());
        persist_tx_key(&mut encoded, sender.tx_key.as_ref());
    }
    encoded.extend_from_slice(&persisted_count(sends.rings().len()).to_le_bytes());
    for (key_image, positions) in sends.rings() {
        encoded.extend_from_slice(key_image);
        let count = u8::try_from(positions.len()).expect("a ring has at most 16 members");
        encoded.push(count);
        for position in positions {
            encoded.extend_from_slice(&position.to_le_bytes());
        }
    }
    encoded
}

pub(crate) fn decode_scan(blob: &[u8], public_spend: [u8; 32]) -> Result<ScanState, MoneroError> {
    let mut reader = Reader::new(blob, ends_early);
    if reader.take(SCAN_MAGIC.len())? != SCAN_MAGIC.as_slice() {
        return Err(MoneroError::Blob { what: "it is not monero scan state" });
    }
    let version = reader.u16()?;
    if !(OLDEST_SCAN_VERSION..=SCAN_VERSION).contains(&version) {
        return Err(MoneroError::Blob { what: "it was written by another version" });
    }
    if reader.array32()? != public_spend {
        return Err(MoneroError::Blob { what: "it belongs to a different monero account" });
    }
    let restore_height = reader.u64()?;
    let next_height = reader.u64()?;
    let tip_height = reader.u64()?;
    let lookahead = (reader.u32()?, reader.u32()?);
    let settled_through = reader.u64()?;

    let mut state = ScanState::new(public_spend, restore_height, lookahead);
    state.settle_through(settled_through);
    state.advance_to(next_height);
    state.set_tip_height(tip_height);
    if version > SCAN_VERSION_WITHOUT_ROWS {
        let is_rescanning = reader.u8()? != 0;
        let rescan_height = reader.u64()?;
        if is_rescanning {
            state.rescan_from(rescan_height);
        }
        for _ in 0..reader.u32()? {
            state.note_listed(Subaddress::new(reader.u32()?, reader.u32()?));
        }
    }

    let recent_count = reader.u32()?;
    let mut recent_blocks = VecDeque::new();
    for _ in 0..recent_count {
        let height = reader.u64()?;
        let hash = reader.array32()?;
        recent_blocks.push_back(BlockRef { height, hash });
    }

    let output_count = reader.u32()?;
    let mut outputs = Vec::new();
    for _ in 0..output_count {
        let length = reader.u32()? as usize;
        let mut frame = reader.take(length)?;
        let output = WalletOutput::read(&mut frame)
            .map_err(|_| MoneroError::Blob { what: "an output does not decode" })?;
        if !frame.is_empty() {
            return Err(MoneroError::Blob { what: "an output frame has trailing bytes" });
        }
        let height = reader.u64()?;
        let timestamp_secs = reader.u64()?;
        let key_image = reader.array32()?;
        let flags = reader.u8()?;
        let spend = if flags & IS_SPENT == 0 {
            None
        } else {
            Some(Spend {
                txid: reader.array32()?,
                height: reader.u64()?,
                is_orphaned: flags & IS_SPEND_ORPHANED != 0,
            })
        };
        let reported_to =
            if flags & IS_REPORTED == 0 { None } else { Some(reader.u64()?.cast_signed()) };
        outputs.push(
            OwnedOutput::new(output, height, timestamp_secs, key_image, spend)
                .with_reported_to(reported_to),
        );
    }

    if version > SCAN_VERSION_WITHOUT_ROWS {
        for _ in 0..reader.u32()? {
            let txid = reader.array32()?;
            let seen_at_height = reader.u64()?;
            let mut address_ids = BTreeSet::new();
            for _ in 0..reader.u32()? {
                address_ids.insert(reader.u64()?.cast_signed());
            }
            let mut spends = BTreeSet::new();
            for _ in 0..reader.u32()? {
                spends.insert(reader.array32()?);
            }
            let mut pays = BTreeMap::new();
            for _ in 0..reader.u32()? {
                pays.insert(reader.array32()?, reader.u64()?);
            }
            state.note_unmined(txid, Unmined { seen_at_height, address_ids, spends, pays });
        }
    }

    if !reader.is_empty() {
        return Err(MoneroError::Blob { what: "it has trailing bytes" });
    }
    state
        .with_scanned(recent_blocks, outputs)
        .ok_or(MoneroError::Blob { what: "it names the same output twice" })
}

fn decode_sends(blob: &[u8], public_spend: [u8; 32]) -> Result<Sends, MoneroError> {
    let mut reader = Reader::new(blob, ends_early);
    if reader.take(SENDS_MAGIC.len())? != SENDS_MAGIC.as_slice() {
        return Err(MoneroError::Blob { what: "it is not monero sends in flight" });
    }
    let version = reader.u16()?;
    if !(SENDS_VERSION_WITHOUT_SENDERS..=SENDS_VERSION).contains(&version) {
        return Err(MoneroError::Blob { what: "it was written by another version" });
    }
    if reader.array32()? != public_spend {
        return Err(MoneroError::Blob { what: "it belongs to a different monero account" });
    }
    let read_tx_key = |reader: &mut Reader<'_>| {
        if version > SENDS_VERSION_WITHOUT_OFFERS {
            reader.array32().map(|bytes| TxKey::from_stored(&Zeroizing::new(bytes)))
        } else {
            Ok(None)
        }
    };
    // Grown rather than sized, so a damaged count can't allocate more than the blob holds.
    let mut in_flight = Vec::new();
    for _ in 0..reader.u32()? {
        let txid = reader.array32()?;
        let sent_at_height = reader.u64()?;
        let offered_at_height = if version > SENDS_VERSION_WITHOUT_OFFERS {
            Some(reader.u64()?).filter(|&height| height > 0)
        } else {
            None
        };
        let amount_piconero = reader.u64()?;
        let subaddress = Subaddress::new(reader.u32()?, reader.u32()?);
        let mut key_images = Vec::new();
        for _ in 0..reader.u32()? {
            key_images.push(reader.array32()?);
        }
        let tx_key = read_tx_key(&mut reader)?;
        let recipient = reader.text(MoneroError::Blob { what: "a recipient is not text" })?;
        let endpoint = reader.text(MoneroError::Blob { what: "a ring endpoint is not text" })?;
        let raw_length = reader.u32()? as usize;
        let raw = reader.take(raw_length)?.to_vec();
        in_flight.push(InFlight {
            txid,
            key_images,
            raw,
            sent_at_height,
            amount_piconero,
            recipient,
            subaddress,
            tx_key,
            endpoint,
            offered_at_height,
        });
    }
    let mut terminal = Vec::new();
    for _ in 0..reader.u32()? {
        let txid = reader.array32()?;
        let checkpoint = reader.u64()?;
        let subaddress = Subaddress::new(reader.u32()?, reader.u32()?);
        let amount_piconero = reader.u64()?;
        let is_failed = match reader.u8()? {
            0 => false,
            1 => true,
            _ => return Err(MoneroError::Blob { what: "a terminal outcome is invalid" }),
        };
        let tx_key = read_tx_key(&mut reader)?;
        let recipient = reader.text(MoneroError::Blob { what: "a recipient is not text" })?;
        if checkpoint == 0 {
            return Err(MoneroError::Blob { what: "a terminal checkpoint is invalid" });
        }
        terminal.push(TerminalSend {
            txid,
            subaddress,
            amount_piconero,
            recipient,
            tx_key,
            checkpoint,
            is_failed,
        });
    }
    let mut senders = BTreeMap::new();
    if version != SENDS_VERSION_WITHOUT_SENDERS {
        for _ in 0..reader.u32()? {
            let txid = reader.array32()?;
            let subaddress = Subaddress::new(reader.u32()?, reader.u32()?);
            let tx_key = read_tx_key(&mut reader)?;
            senders.insert(txid, Sender { subaddress, tx_key });
        }
    }
    let mut rings = BTreeMap::new();
    for _ in 0..reader.u32()? {
        let key_image = reader.array32()?;
        let member_count = reader.u8()?;
        let mut positions = Vec::with_capacity(usize::from(member_count));
        for _ in 0..member_count {
            positions.push(reader.u64()?);
        }
        if positions.is_empty() || !positions.is_sorted_by(|before, after| before < after) {
            return Err(MoneroError::Blob { what: "a ring is not in ascending order" });
        }
        if rings.insert(key_image, positions).is_some() {
            return Err(MoneroError::Blob { what: "it names one ring twice" });
        }
    }
    if !reader.is_empty() {
        return Err(MoneroError::Blob { what: "it has trailing bytes" });
    }
    Ok(Sends::new(in_flight, terminal, senders, rings))
}

/// Both blobs hold secrets, so the cursor store keeps them in the vault.
#[derive(Debug)]
pub(crate) struct Blobs {
    cursors: Arc<dyn CursorStore>,
    /// Each write encodes the whole set, so overlapping writes could land out of order
    /// and drop a send.
    writing_sends: AsyncMutex<()>,
}

#[derive(Debug)]
pub(crate) struct SendsWriter<'a> {
    cursors: &'a dyn CursorStore,
    _serialized: AsyncMutexGuard<'a, ()>,
}

impl SendsWriter<'_> {
    /// Nothing may be broadcast until this returns `Ok`.
    pub(crate) async fn write(&self, state: &Mutex<ScanState>) -> Result<(), MoneroError> {
        let blob = {
            let state = state.lock();
            encode_sends(state.public_spend(), state.sends())
        };
        self.cursors
            .reserve(CursorScope::Wallet, SENDS_SLOT, CursorBytes::new(blob))
            .await
            .map_err(MoneroError::Cursor)
    }
}

impl Blobs {
    pub(crate) fn new(cursors: Arc<dyn CursorStore>) -> Self {
        Self { cursors, writing_sends: AsyncMutex::new(()) }
    }

    /// An unreadable sends blob fails the restore, so no adapter spends without its
    /// reservations. An unreadable scan blob only costs a rescan.
    pub(crate) async fn restore(
        &self,
        public_spend: [u8; 32],
        restore_height: u64,
        lookahead: (u32, u32),
    ) -> Result<ScanState, MoneroError> {
        let mut state = self.restore_scan(public_spend, restore_height, lookahead).await?;
        let held = self
            .cursors
            .load_reservation(CursorScope::Wallet, SENDS_SLOT)
            .await
            .map_err(MoneroError::Cursor)?;
        if let Some(blob) = held {
            state.restore_sends(blob.with_bytes(|bytes| decode_sends(bytes, public_spend))?);
        }
        Ok(state)
    }

    pub(crate) async fn restore_scan(
        &self,
        public_spend: [u8; 32],
        restore_height: u64,
        lookahead: (u32, u32),
    ) -> Result<ScanState, MoneroError> {
        let fresh = || ScanState::new(public_spend, restore_height, lookahead);
        let stored = self
            .cursors
            .load_scan(CursorScope::Wallet, SCAN_STREAM)
            .await
            .map_err(MoneroError::Cursor)?;
        let decoded = stored.map(|blob| blob.with_bytes(|bytes| decode_scan(bytes, public_spend)));
        let mut state = match decoded {
            None => fresh(),
            Some(Ok(state)) => state,
            Some(Err(error)) => {
                tracing::warn!(
                    target: TARGET,
                    %error,
                    "discarding the monero scan state; rescanning from the birthday"
                );
                fresh()
            }
        };
        state.set_restore_height(restore_height);
        state.cover(lookahead);
        Ok(state)
    }

    /// `advance` makes it durable only after the rows its pass emitted.
    pub(crate) async fn write_scan(&self, state: &Mutex<ScanState>) -> Result<(), MoneroError> {
        let blob = encode_scan(&state.lock());
        self.cursors
            .advance(CursorScope::Wallet, SCAN_STREAM, CursorBytes::new(blob))
            .await
            .map_err(MoneroError::Cursor)
    }

    pub(crate) async fn sends_writer(&self) -> SendsWriter<'_> {
        SendsWriter { cursors: self.cursors.as_ref(), _serialized: self.writing_sends.lock().await }
    }

    pub(crate) async fn write_sends(&self, state: &Mutex<ScanState>) -> Result<(), MoneroError> {
        self.sends_writer().await.write(state).await
    }
}

fn persisted_count(value: usize) -> u32 {
    u32::try_from(value).expect("no wallet holds four billion of anything")
}

/// An address, or a ring endpoint, which an unsigned payload has already carried.
fn persist_text(encoded: &mut Vec<u8>, text: &str) {
    write_text(encoded, text, ends_early()).expect("the text is short");
}

fn persist_tx_key(encoded: &mut Vec<u8>, key: Option<&TxKey>) {
    match key {
        Some(key) => key.with_bytes(|bytes| encoded.extend_from_slice(bytes)),
        None => encoded.extend_from_slice(&[0; 32]),
    }
}

const fn ends_early() -> MoneroError {
    MoneroError::Blob { what: "it ends early" }
}

#[cfg(test)]
mod tests {
    use serde::Deserialize;

    use super::*;
    use crate::fixtures::{PUBLIC_SPEND, recorded_outputs};

    fn tx_key(fill: u8) -> TxKey {
        TxKey::from_stored(&Zeroizing::new([fill; 32])).expect("a key that isn't zero")
    }

    fn state() -> ScanState {
        let mut state = ScanState::new(PUBLIC_SPEND, 2_400_000, (3, 7));
        state.advance_to(2_400_500);
        state.set_tip_height(2_400_499);
        state.settle_through(5);
        state.rescan_from(2_400_100);
        state.note_listed(Subaddress::new(0, 4));
        state.note_listed(Subaddress::new(2, 1));
        state.note_unmined(
            [0xef; 32],
            Unmined {
                seen_at_height: 2_400_498,
                address_ids: BTreeSet::from([4, 9]),
                spends: BTreeSet::from([[5; 32]]),
                pays: BTreeMap::from([([6; 32], 77), ([7; 32], 1)]),
            },
        );
        state.sends_mut().track(InFlight {
            txid: [0xde; 32],
            key_images: Vec::new(),
            raw: Vec::new(),
            sent_at_height: 2_400_480,
            amount_piconero: 600,
            recipient: "4BBB".to_owned(),
            subaddress: Subaddress::new(0, 3),
            tx_key: Some(tx_key(0x5e)),
            endpoint: "https://node.invalid:18081".to_owned(),
            offered_at_height: None,
        });
        state.retire_failed(&[0xde; 32]);
        state.note_block(BlockRef { height: 2_400_498, hash: [0xa1; 32] });
        state.note_block(BlockRef { height: 2_400_499, hash: [0xa2; 32] });
        state.sends_mut().track(InFlight {
            txid: [0xcd; 32],
            key_images: vec![[1; 32], [2; 32]],
            raw: vec![9u8; 64],
            sent_at_height: 2_400_490,
            amount_piconero: 12_345,
            recipient: "4AAA".to_owned(),
            subaddress: Subaddress::new(1, 2),
            tx_key: Some(tx_key(0x5f)),
            endpoint: "https://node.invalid:18081".to_owned(),
            offered_at_height: Some(2_400_495),
        });
        state.sends_mut().remember_rings(BTreeMap::from([
            ([1; 32], (0..16).map(|member| member * 1_000 + 7).collect()),
            ([3; 32], vec![5, 6, 9]),
        ]));
        state
    }

    fn damaged(
        blob: &[u8],
        magic_refusal: &'static str,
    ) -> Vec<(String, Vec<u8>, [u8; 32], &'static str)> {
        let mut wrong_magic = blob.to_vec();
        wrong_magic[0] = b'X';
        let mut wrong_version = blob.to_vec();
        wrong_version[8] = 9;
        let mut trailing = blob.to_vec();
        trailing.push(0);
        let mut cases = vec![
            ("wrong magic".to_owned(), wrong_magic, PUBLIC_SPEND, magic_refusal),
            (
                "wrong version".to_owned(),
                wrong_version,
                PUBLIC_SPEND,
                "it was written by another version",
            ),
            (
                "another account".to_owned(),
                blob.to_vec(),
                [0x22; 32],
                "it belongs to a different monero account",
            ),
            ("trailing bytes".to_owned(), trailing, PUBLIC_SPEND, "it has trailing bytes"),
            ("empty".to_owned(), Vec::new(), PUBLIC_SPEND, "it ends early"),
        ];
        for truncate_at in [8, 12, 40, 60, 90] {
            let short = blob[..truncate_at.min(blob.len())].to_vec();
            cases.push((
                format!("truncated at {truncate_at}"),
                short,
                PUBLIC_SPEND,
                "it ends early",
            ));
        }
        cases
    }

    fn assert_refused<T>(decoded: Result<T, MoneroError>, expected: &str, case: &str) {
        match decoded {
            Err(MoneroError::Blob { what }) => assert_eq!(what, expected, "{case}"),
            Err(other) => panic!("{case}: expected a refusal, got {other:?}"),
            Ok(_) => panic!("{case}: expected a refusal, got a decoded blob"),
        }
    }

    #[derive(Deserialize)]
    struct ReleasedBlobs {
        scan: String,
        sends: String,
    }

    /// The scan and the sends as release 0.5.0 wrote them.
    fn released_blobs() -> (Vec<u8>, Vec<u8>) {
        let released: ReleasedBlobs =
            serde_json::from_str(include_str!("../tests/fixtures/released_blobs.json"))
                .expect("the fixture parses");
        (hex::decode(released.scan).expect("hex"), hex::decode(released.sends).expect("hex"))
    }

    /// The library calls `WalletOutput::write` no format of the Monero protocol, so an upgrade
    /// could change it.
    #[test]
    fn the_blobs_release_0_5_0_wrote_hold_what_it_put_in_them() {
        let (scan, sends) = released_blobs();
        let state = decode_scan(&scan, PUBLIC_SPEND).expect("it restores");
        assert_eq!(
            (state.restore_height(), state.next_height(), state.tip_height()),
            (2, 301, 300)
        );
        assert_eq!((state.lookahead(), state.settled_through()), ((10, 200), 4));
        assert_eq!((state.rescan_height(), state.listed().len()), (None, 0));
        assert_eq!(
            state.recent_blocks().copied().collect::<Vec<_>>(),
            [(299, 0xa1), (300, 0xa2)].map(|(height, byte)| BlockRef { height, hash: [byte; 32] })
        );
        let held: Vec<_> = state
            .outputs()
            .iter()
            .map(|owned| {
                let output = owned.output();
                (
                    owned.amount(),
                    owned.height(),
                    output.index_on_blockchain(),
                    hex::encode(<[u8; 32]>::from(output.key_offset())),
                    hex::encode(owned.key_image()),
                    owned.reported_to(),
                    owned.spend(),
                )
            })
            .collect();
        let spend = Spend { txid: [0xbb; 32], height: 200, is_orphaned: false };
        let kept = "fe51a1dcc83e81db686160e0abbb5b28677c8457acc9cab72ecced97d6386a38";
        assert_eq!(
            held,
            [
                (
                    10_000,
                    5,
                    0,
                    "f1d21a76ea0bb228fbc5f0dece0597a8ffb59de7a04b29f70b7c0310446ea905".to_owned(),
                    "da3ba1e62f49409f85b6edef45443ba46ae860d8a93ed698f8edddef25dcfa0d".to_owned(),
                    Some(7),
                    Some(spend),
                ),
                (
                    10_000,
                    5,
                    1,
                    "c5189738c1cb40e68d464f1a1848a85f6ab2c09652a31849213dc0fefd212806".to_owned(),
                    kept.to_owned(),
                    Some(7),
                    None,
                ),
            ]
        );

        let sends = decode_sends(&sends, PUBLIC_SPEND).expect("it restores");
        let image = <[u8; 32]>::try_from(hex::decode(kept).expect("hex")).expect("a key image");
        let in_flight: Vec<_> = sends.in_flight().cloned().collect();
        assert_eq!(
            in_flight,
            [InFlight {
                txid: [0xcd; 32],
                key_images: vec![image],
                raw: vec![9; 64],
                sent_at_height: 290,
                amount_piconero: 12_345,
                recipient: "4AAA".to_owned(),
                subaddress: Subaddress::new(0, 2),
                tx_key: None,
                endpoint: "https://user:secret@node.invalid:18081".to_owned(),
                offered_at_height: None,
            }]
        );
        assert_eq!(
            sends.terminal(),
            [TerminalSend {
                txid: [0xc2; 32],
                subaddress: Subaddress::new(0, 4),
                amount_piconero: 600,
                recipient: "4BBB".to_owned(),
                tx_key: None,
                checkpoint: 6,
                is_failed: true,
            }]
        );
        assert_eq!(sends.sent_from(&[0xc1; 32]), Some(Subaddress::new(0, 3)));
        assert_eq!(sends.tx_key(&[0xc1; 32]), None, "that release kept none");
        let ring: Vec<u64> = (0..16).map(|member| member * 1_000 + 7).collect();
        assert_eq!(*sends.rings(), BTreeMap::from([(image, ring)]));
    }

    #[test]
    fn the_scan_and_sends_blobs_round_trip_byte_for_byte() {
        let state = state();
        let blob = encode_scan(&state);
        let mut restored = decode_scan(&blob, PUBLIC_SPEND).expect("it restores");
        assert_eq!(restored.restore_height(), state.restore_height());
        assert_eq!(restored.next_height(), state.next_height());
        assert_eq!(restored.tip_height(), state.tip_height());
        assert_eq!(restored.settled_through(), state.settled_through());
        assert_eq!(restored.lookahead(), (3, 7));
        assert_eq!(restored.rescan_height(), Some(2_400_100));
        assert_eq!(*restored.listed(), BTreeMap::from([(0, 4), (2, 1)]));
        assert_eq!(restored.recent_blocks().count(), 2);
        assert!(restored.unmined() == state.unmined());
        assert_eq!(restored.unmined().len(), 1);
        assert_eq!(encode_scan(&restored), blob);

        assert_eq!(restored.sends().in_flight_count(), 0);
        let sends = encode_sends(PUBLIC_SPEND, state.sends());
        restored.restore_sends(decode_sends(&sends, PUBLIC_SPEND).expect("it restores"));
        assert_eq!(restored.sends().terminal(), state.sends().terminal());
        assert_eq!(restored.sends().rings(), state.sends().rings());
        assert_eq!(restored.sends().in_flight_count(), 1);
        assert_eq!(restored.sends().in_flight().next(), state.sends().in_flight().next());
        assert_eq!(
            encode_sends(PUBLIC_SPEND, restored.sends()),
            encode_sends(PUBLIC_SPEND, state.sends())
        );
    }

    #[test]
    fn both_blobs_are_written_into_a_buffer_of_their_final_size() {
        let mut state = state();
        let outputs = recorded_outputs();
        assert!(!outputs.is_empty(), "the fixture pays its account");
        for owned in outputs {
            state.record_output(owned);
        }
        let blob = encode_scan(&state);
        assert_eq!(blob.capacity(), blob.len());
        let restored = decode_scan(&blob, PUBLIC_SPEND).expect("it restores");
        assert_eq!(restored.outputs().len(), state.outputs().len());
        assert_eq!(encode_scan(&restored), blob);

        let sends = encode_sends(PUBLIC_SPEND, state.sends());
        assert_eq!(sends.capacity(), sends.len());
    }

    #[test]
    fn an_orphaned_spend_a_reported_address_and_a_settled_sender_outlive_a_restart() {
        let mut state = state();
        let owned = recorded_outputs().swap_remove(0).with_reported_to(Some(7));
        let image = owned.key_image();
        state.record_output(owned);
        state.mark_spent(&image, [8; 32], 2_400_499);
        state.rewind_to(2_400_499);
        let blob = encode_scan(&state);
        let restored = decode_scan(&blob, PUBLIC_SPEND).expect("it restores");
        assert!(restored.outputs()[0].spend().is_some_and(|spend| spend.is_orphaned));
        assert_eq!(restored.outputs()[0].reported_to(), Some(7));

        let mut acknowledged = ScanState::new(PUBLIC_SPEND, 0, (1, 1));
        acknowledged.settle_through(u64::MAX);
        assert!(state.replace_scan(acknowledged));
        let blob = encode_sends(PUBLIC_SPEND, state.sends());
        let sends = decode_sends(&blob, PUBLIC_SPEND).expect("it restores");
        assert!(sends.terminal().is_empty());
        assert_eq!(sends.sent_from(&[0xde; 32]), Some(Subaddress::new(0, 3)));
        assert_eq!(sends.tx_key(&[0xde; 32]), Some(&tx_key(0x5e)));
        assert_eq!(sends.tx_key(&[0xcd; 32]), Some(&tx_key(0x5f)), "one still in flight");
    }

    #[test]
    fn blobs_an_earlier_release_wrote_still_read() {
        let mut state = state();
        for owned in recorded_outputs() {
            state.record_output(owned);
        }
        let mut scan = encode_scan(&state);
        scan[8..10].copy_from_slice(&2u16.to_le_bytes());
        let rows_at = 82;
        scan.drain(rows_at..rows_at + 9 + 4 + state.listed().len() * LISTED_BYTES);
        let unmined_bytes = 4 + UNMINED_FIXED_BYTES + 2 * 8 + 32 + 2 * 40;
        scan.truncate(scan.len() - unmined_bytes);
        let restored = decode_scan(&scan, PUBLIC_SPEND).expect("it restores");
        assert_eq!(restored.outputs().len(), state.outputs().len());

        // Version 1 of the sends has no senders, and otherwise the layout of version 2.
        let mut sends = released_blobs().1;
        let newer = decode_sends(&sends, PUBLIC_SPEND).expect("it restores");
        assert_eq!(newer.senders().len(), 1);
        sends[8..10].copy_from_slice(&1u16.to_le_bytes());
        let one_ring_bytes = 4 + RING_FIXED_BYTES + 16 * 8;
        let sender_bytes = 32 + 4 + 4;
        let sender_count_at = sends.len() - one_ring_bytes - sender_bytes - 4;
        sends.drain(sender_count_at..sender_count_at + 4 + sender_bytes);
        let older = decode_sends(&sends, PUBLIC_SPEND).expect("it restores");
        assert!(older.senders().is_empty());
        assert_eq!(older.rings(), newer.rings());
        assert_eq!(older.terminal(), newer.terminal());
        assert!(older.in_flight().eq(newer.in_flight()));
    }

    #[test]
    fn a_sends_blob_is_refused_on_magic_version_account_or_trailing_bytes() {
        let blob = encode_sends(PUBLIC_SPEND, state().sends());
        assert_eq!(decode_sends(&blob, PUBLIC_SPEND).expect("it restores").in_flight_count(), 1);
        for (case, damaged, public_spend, expected) in
            damaged(&blob, "it is not monero sends in flight")
        {
            assert_refused(decode_sends(&damaged, public_spend), expected, &case);
        }
        let scan = encode_scan(&state());
        assert_refused(
            decode_sends(&scan, PUBLIC_SPEND),
            "it is not monero sends in flight",
            "a scan blob",
        );
        assert_refused(
            decode_scan(&blob, PUBLIC_SPEND),
            "it is not monero scan state",
            "a sends blob",
        );
    }

    #[test]
    fn counts_in_a_sends_blob_cannot_allocate_more_than_the_blob_holds() {
        let blob = encode_sends(PUBLIC_SPEND, state().sends());
        for count_at in [42, 110] {
            let mut damaged = blob.clone();
            damaged[count_at..count_at + 4].copy_from_slice(&u32::MAX.to_le_bytes());
            assert_refused(
                decode_sends(&damaged, PUBLIC_SPEND),
                "it ends early",
                "an oversized count",
            );
        }
    }

    #[test]
    fn a_scan_blob_is_refused_on_magic_version_account_or_trailing_bytes() {
        let blob = encode_scan(&state());
        for (case, damaged, public_spend, expected) in damaged(&blob, "it is not monero scan state")
        {
            assert_refused(decode_scan(&damaged, public_spend), expected, &case);
        }
        assert_refused(decode_scan(b"{}", PUBLIC_SPEND), "it ends early", "two bytes of json");
    }

    #[test]
    fn an_empty_state_round_trips_through_both_blobs() {
        let state = ScanState::new(PUBLIC_SPEND, 0, (1, 1));
        let blob = encode_scan(&state);
        let restored = decode_scan(&blob, PUBLIC_SPEND).expect("it restores");
        assert_eq!(restored.outputs().len(), 0);
        assert_eq!(restored.sends().in_flight_count(), 0);

        let encoded = encode_sends(PUBLIC_SPEND, state.sends());
        let sends = decode_sends(&encoded, PUBLIC_SPEND).expect("it restores");
        assert_eq!(sends.in_flight_count(), 0);
        assert!(sends.terminal().is_empty());
        assert!(sends.rings().is_empty());
    }

    #[test]
    fn a_ring_out_of_order_or_named_twice_is_refused() {
        let mut state = ScanState::new(PUBLIC_SPEND, 0, (1, 1));
        state.sends_mut().remember_rings(BTreeMap::from([([1; 32], vec![4, 9])]));
        let blob = encode_sends(PUBLIC_SPEND, state.sends());
        let mut swapped = blob;
        let members = swapped.len() - 16;
        swapped[members..].copy_from_slice(&[9, 0, 0, 0, 0, 0, 0, 0, 4, 0, 0, 0, 0, 0, 0, 0]);
        assert_refused(
            decode_sends(&swapped, PUBLIC_SPEND),
            "a ring is not in ascending order",
            "descending members",
        );

        state.sends_mut().remember_rings(BTreeMap::from([([2; 32], vec![4, 9])]));
        let mut twice = encode_sends(PUBLIC_SPEND, state.sends());
        let second = twice.len() - (16 + 1 + 32);
        twice[second..second + 32].copy_from_slice(&[1; 32]);
        assert_refused(decode_sends(&twice, PUBLIC_SPEND), "it names one ring twice", "a twin");
    }
}
