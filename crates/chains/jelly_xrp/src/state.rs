use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::AtomicI64;

use jelly_core::{
    BookedPayment, ControlWatch, CursorBytes, CursorScope, CursorStore, RawTx, ReservationSlot,
    ScanAdvance, ScanStream, SendBook, SignedTx, TxId,
};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

use crate::client::Ledger;
use crate::config::CHAIN;
use crate::cursor::Cursor;
use crate::error::XrpError;
use crate::node::NewestLedger;
use crate::payload::Payment;
use crate::sign;
use crate::watched::Watched;

const TARGET: &str = "jelly::xrp::state";
const SENDS_VERSION: u8 = 1;

/// Stored in the `xrp.sends` reservation, so the field names are a disk format.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredSend {
    payment: Payment,
    hash: String,
    blob: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Sends {
    version: u8,
    #[serde(deserialize_with = "Option::deserialize")]
    pending: Option<StoredSend>,
}

impl BookedPayment for Payment {
    const SLOT: ReservationSlot = ReservationSlot::XrpSends;

    /// An account has one payment on its way at a time.
    fn encode(sent: &[(Self, SignedTx)]) -> CursorBytes {
        let pending = sent.first().map(|(payment, signed)| StoredSend {
            payment: payment.clone(),
            hash: signed.txid.value().to_owned(),
            blob: hex::encode_upper(signed.raw.as_bytes()),
        });
        let bytes = serde_json::to_vec(&Sends { version: SENDS_VERSION, pending })
            .expect("a send serializes");
        CursorBytes::new(bytes)
    }

    fn decode(_address_id: i64, payload: &[u8]) -> Result<Vec<(Self, SignedTx)>, String> {
        const MISMATCH: &str = "it does not match its hash";
        let wire: Sends = serde_json::from_slice(payload).map_err(|error| error.to_string())?;
        if wire.version != SENDS_VERSION {
            return Err(format!("version {} is not supported", wire.version));
        }
        let Some(StoredSend { payment, hash, blob }) = wire.pending else {
            return Ok(Vec::new());
        };
        payment.validate().map_err(|error| error.to_string())?;
        let raw = hex::decode(&blob).map_err(|_| MISMATCH)?;
        if sign::txid(&raw) != hash {
            return Err(String::from(MISMATCH));
        }
        let signed = SignedTx { raw: RawTx::from_bytes(raw), txid: TxId::new(CHAIN, hash) };
        Ok(vec![(payment, signed)])
    }
}

#[derive(Debug)]
pub(crate) struct States {
    pub(crate) sends: SendBook<Payment>,
    pub(crate) control: ControlWatch,
    cursors: Arc<dyn CursorStore>,
    /// Where the next pass goes on with the balances, and with the histories.
    pub(crate) next_balance: AtomicI64,
    pub(crate) next_history: AtomicI64,
    balance_ledgers: Mutex<BTreeMap<i64, NewestLedger>>,
    /// How far this run read histories whose start no server keeps.
    recent: Mutex<BTreeMap<i64, Cursor>>,
}

impl States {
    pub(crate) fn new(cursors: Arc<dyn CursorStore>) -> Self {
        Self {
            sends: SendBook::new(Arc::clone(&cursors)),
            control: ControlWatch::new(CHAIN),
            cursors,
            next_balance: AtomicI64::new(0),
            next_history: AtomicI64::new(0),
            balance_ledgers: Mutex::default(),
            recent: Mutex::default(),
        }
    }

    pub(crate) async fn cursors(
        &self,
        watched: &[Watched],
    ) -> Result<BTreeMap<i64, Cursor>, XrpError> {
        let scopes: Vec<CursorScope> =
            watched.iter().map(|entry| CursorScope::Address(entry.address_id)).collect();
        let stored = self.cursors.load_scans(&scopes, &[ScanStream::XrpTransactions]).await?;
        let read = |row: ScanAdvance| {
            let address_id = row.scope.address_id()?;
            let cursor = row.cursor.with_bytes(Cursor::decode).unwrap_or_else(|error| {
                tracing::warn!(target: TARGET, address_id, %error, "this address is walked again");
                Cursor::default()
            });
            Some((address_id, cursor))
        };
        Ok(stored.into_iter().filter_map(read).collect())
    }

    pub(crate) async fn advance(&self, address_id: i64, cursor: &Cursor) -> Result<(), XrpError> {
        let scope = CursorScope::Address(address_id);
        self.cursors.advance(scope, ScanStream::XrpTransactions, cursor.encode()).await?;
        Ok(())
    }

    pub(crate) fn take_recent(&self, address_id: i64) -> Option<Cursor> {
        self.recent.lock().remove(&address_id)
    }

    pub(crate) fn keep_recent(&self, address_id: i64, cursor: Cursor) {
        self.recent.lock().insert(address_id, cursor);
    }

    pub(crate) fn admit_balance(
        &self,
        address_id: i64,
        ledger: &Ledger,
        now_unix_secs: i64,
    ) -> bool {
        self.balance_ledgers.lock().entry(address_id).or_default().admit(
            ledger.seq.into(),
            ledger.close_time,
            now_unix_secs,
        )
    }
}
