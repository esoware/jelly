use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use jelly_core::{
    BookedPayment, CursorBytes, CursorScope, CursorStore, RawTx, ReservationSlot, ScanAdvance,
    ScanStream, SendBook, SignedTx, TxId,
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
    fn encode(sent: &[(&Self, &SignedTx)]) -> CursorBytes {
        let pending = sent.first().map(|&(payment, signed)| StoredSend {
            payment: payment.clone(),
            hash: signed.txid.value().to_owned(),
            blob: hex::encode_upper(signed.raw.as_bytes()),
        });
        let bytes = serde_json::to_vec(&Sends { version: SENDS_VERSION, pending })
            .expect("a send serializes");
        CursorBytes::new(bytes)
    }

    fn decode(_address_id: i64, payload: &[u8]) -> Result<Vec<(Self, SignedTx)>, String> {
        let wire: Sends = serde_json::from_slice(payload).map_err(|error| error.to_string())?;
        if wire.version != SENDS_VERSION {
            return Err(format!("version {} is not supported", wire.version));
        }
        let Some(StoredSend { payment, hash, blob }) = wire.pending else {
            return Ok(Vec::new());
        };
        let raw = hex::decode(&blob).map_err(|error| error.to_string())?;
        if sign::txid(&raw) != hash {
            return Err(String::from("it does not match its hash"));
        }
        let signed = SignedTx { raw: RawTx::from_bytes(raw), txid: TxId::new(CHAIN, hash) };
        Ok(vec![(payment, signed)])
    }
}

#[derive(Debug)]
pub(crate) struct States {
    pub(crate) sends: SendBook<Payment>,
    cursors: Arc<dyn CursorStore>,
    passes: AtomicUsize,
    balance_ledgers: Mutex<BTreeMap<i64, NewestLedger>>,
    /// How far this run read histories whose start no server keeps.
    pub(crate) recent: Mutex<BTreeMap<i64, Cursor>>,
    /// The ledger that held no such account, once the history was read through it.
    pub(crate) absent: Mutex<BTreeMap<i64, u32>>,
    /// The last pass got further into a history and left some of it to the next.
    pub(crate) is_behind: AtomicBool,
}

impl States {
    pub(crate) fn new(cursors: Arc<dyn CursorStore>) -> Self {
        Self {
            sends: SendBook::new(Arc::clone(&cursors)),
            cursors,
            passes: AtomicUsize::new(0),
            balance_ledgers: Mutex::default(),
            recent: Mutex::default(),
            absent: Mutex::default(),
            is_behind: AtomicBool::new(false),
        }
    }

    /// Each pass starts one address further on, so one that runs out of time doesn't always leave
    /// out the same ones.
    pub(crate) fn begin_pass(&self) -> usize {
        self.passes.fetch_add(1, Ordering::Relaxed)
    }

    pub(crate) async fn cursors(
        &self,
        address_ids: impl Iterator<Item = i64> + Send,
    ) -> Result<BTreeMap<i64, Cursor>, XrpError> {
        let scopes: Vec<CursorScope> = address_ids.map(CursorScope::Address).collect();
        let stored = self.cursors.load_scans(&scopes, &[ScanStream::XrpTransactions]).await?;
        let mut cursors = BTreeMap::new();
        for ScanAdvance { scope, cursor, .. } in stored {
            let Some(address_id) = scope.address_id() else { continue };
            match cursor.with_bytes(Cursor::decode) {
                Ok(cursor) => {
                    cursors.insert(address_id, cursor);
                }
                Err(error) => tracing::warn!(
                    target: TARGET,
                    address_id,
                    %error,
                    "this address is walked again"
                ),
            }
        }
        Ok(cursors)
    }

    pub(crate) async fn advance(&self, address_id: i64, cursor: &Cursor) -> Result<(), XrpError> {
        let scope = CursorScope::Address(address_id);
        self.cursors.advance(scope, ScanStream::XrpTransactions, cursor.encode()).await?;
        Ok(())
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
