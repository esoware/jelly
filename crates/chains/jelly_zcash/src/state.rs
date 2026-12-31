use std::collections::BTreeMap;
use std::sync::Arc;

use jelly_core::{
    BookedPayment, CursorBytes, CursorScope, CursorStore, RawTx, ReservationSlot, ScanStream,
    SendBook, SignedTx, TxId,
};
use serde::{Deserialize, Serialize};

use crate::config::CHAIN;
use crate::cursor::Cursor;
use crate::error::ZcashError;
use crate::payload::Payment;
use crate::sign;
use crate::watched::Watched;

const SENDS_VERSION: u8 = 1;

/// Stored in the `zcash.sends` reservation, so field names are a disk format.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredSend {
    payment: Payment,
    txid: String,
    raw_hex: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Sends {
    version: u8,
    pending: Vec<StoredSend>,
}

impl BookedPayment for Payment {
    const SLOT: ReservationSlot = ReservationSlot::ZcashSends;

    fn encode(sent: &[(&Self, &SignedTx)]) -> CursorBytes {
        let pending = sent.iter().map(|&(payment, signed)| StoredSend {
            payment: payment.clone(),
            txid: signed.txid.value().to_owned(),
            raw_hex: hex::encode(signed.raw.as_bytes()),
        });
        let sends = Sends { version: SENDS_VERSION, pending: pending.collect() };
        CursorBytes::new(serde_json::to_vec(&sends).expect("stored sends serialize"))
    }

    fn decode(address_id: i64, payload: &[u8]) -> Result<Vec<(Self, SignedTx)>, String> {
        let wire: Sends = serde_json::from_slice(payload).map_err(|error| error.to_string())?;
        if wire.version != SENDS_VERSION {
            return Err(format!("version {} is not supported", wire.version));
        }
        let mut sent = Vec::with_capacity(wire.pending.len());
        for StoredSend { payment, txid, raw_hex } in wire.pending {
            if !payment.sources.iter().any(|source| source.address_id == address_id) {
                return Err(String::from("it belongs to another address"));
            }
            let raw = hex::decode(raw_hex).map_err(|error| error.to_string())?;
            let tx = sign::decode(&raw).map_err(|error| error.to_string())?;
            if !sign::matches_payment(&tx, &payment) || tx.txid().to_string() != txid {
                return Err(String::from("it does not match its transaction"));
            }
            let signed = SignedTx { raw: RawTx::from_bytes(raw), txid: TxId::new(CHAIN, txid) };
            sent.push((payment, signed));
        }
        Ok(sent)
    }
}

#[derive(Debug)]
pub(crate) struct States {
    pub(crate) sends: SendBook<Payment>,
    cursors: Arc<dyn CursorStore>,
}

impl States {
    pub(crate) fn new(cursors: Arc<dyn CursorStore>) -> Self {
        Self { sends: SendBook::new(Arc::clone(&cursors)), cursors }
    }

    /// An unreadable history is read again from its start.
    pub(crate) async fn cursors(
        &self,
        watched: &[Watched],
    ) -> Result<BTreeMap<i64, Cursor>, ZcashError> {
        let scopes: Vec<CursorScope> =
            watched.iter().map(|entry| CursorScope::Address(entry.address_id)).collect();
        let stored = self.cursors.load_scans(&scopes, &[ScanStream::ZcashTransactions]).await?;
        let readable = stored.into_iter().filter_map(|row| {
            Some((row.scope.address_id()?, row.cursor.with_bytes(Cursor::decode).ok()?))
        });
        Ok(readable.collect())
    }

    pub(crate) async fn advance(&self, address_id: i64, cursor: &Cursor) -> Result<(), ZcashError> {
        let scope = CursorScope::Address(address_id);
        self.cursors.advance(scope, ScanStream::ZcashTransactions, cursor.encode()).await?;
        Ok(())
    }
}
