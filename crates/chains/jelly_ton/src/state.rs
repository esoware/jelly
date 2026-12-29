use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use jelly_core::{
    AssetId, BookedPayment, CursorBytes, CursorScope, CursorStore, CustomToken, HeldSend, RawTx,
    ReservationSlot, ScanStream, SendBook, SendStage, SignedTx, Token, TxId,
};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

use crate::config::CHAIN;
use crate::cursor::{Cursor, Seen};
use crate::error::TonError;
use crate::history::JettonWallet;
use crate::jetton::LISTED;
use crate::payload::Payment;
use crate::sign;

const TARGET: &str = "jelly::ton::state";
const SENDS_VERSION: u8 = 1;

/// Stored in the `ton.sends` reservation, so the field names are a disk format.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredSend {
    payment: Payment,
    hash: String,
    boc: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Sends {
    version: u8,
    #[serde(deserialize_with = "Option::deserialize")]
    pending: Option<StoredSend>,
}

impl BookedPayment for Payment {
    const SLOT: ReservationSlot = ReservationSlot::TonSends;

    /// An address has one payment on its way at a time.
    fn encode(sent: &[(Self, SignedTx)]) -> CursorBytes {
        let pending = sent.first().map(|(payment, signed)| StoredSend {
            payment: payment.clone(),
            hash: signed.txid.value().to_owned(),
            boc: STANDARD.encode(signed.raw.as_bytes()),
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
        let Some(StoredSend { payment, hash, boc }) = wire.pending else {
            return Ok(Vec::new());
        };
        payment.validate().map_err(|error| error.to_string())?;
        let raw = STANDARD.decode(boc).map_err(|error| error.to_string())?;
        let signed = SignedTx { raw: RawTx::from_bytes(raw), txid: TxId::new(CHAIN, hash) };
        sign::verify_stored(&payment, &signed).map_err(|error| error.to_string())?;
        Ok(vec![(payment, signed)])
    }
}

#[derive(Debug)]
pub(crate) struct States {
    pub(crate) sends: SendBook<Payment>,
    cursors: Arc<dyn CursorStore>,
    custom: Vec<CustomToken>,
    /// The engine takes a read of the stored cursor for the start of a pass, so a payment reads this
    /// once there is one.
    known: Mutex<BTreeMap<i64, (Seen, Vec<JettonWallet>)>>,
    /// The added jettons whose decimals a payment has compared.
    pub(crate) checked: Mutex<BTreeSet<Token>>,
    /// How often each history was read, so those a pass left out go first in the next.
    pub(crate) turns: Mutex<BTreeMap<i64, usize>>,
    /// Whether the last pass to reach each address read all of it.
    read: Mutex<BTreeMap<i64, bool>>,
    asked: Mutex<BTreeSet<(i64, Token)>>,
}

impl States {
    pub(crate) fn new(cursors: Arc<dyn CursorStore>, custom: Vec<CustomToken>) -> Self {
        Self {
            sends: SendBook::new(Arc::clone(&cursors)),
            cursors,
            custom,
            known: Mutex::default(),
            checked: Mutex::default(),
            turns: Mutex::default(),
            read: Mutex::default(),
            asked: Mutex::default(),
        }
    }

    pub(crate) fn next_turn(&self, address_id: i64) -> usize {
        let mut turns = self.turns.lock();
        let turn = turns.entry(address_id).or_default();
        *turn += 1;
        *turn
    }

    pub(crate) fn mark_read(&self, address_id: i64, is_read: bool) {
        self.read.lock().insert(address_id, is_read);
    }

    pub(crate) fn is_read(&self, address_id: i64) -> bool {
        self.read.lock().get(&address_id).copied().unwrap_or(false)
    }

    pub(crate) fn ask_once(&self, address_id: i64, token: Token) -> bool {
        self.asked.lock().insert((address_id, token))
    }

    pub(crate) fn ask_again(&self, address_id: i64, token: Token) {
        self.asked.lock().remove(&(address_id, token));
    }

    pub(crate) fn tokens(&self) -> impl Iterator<Item = Token> {
        let listed = LISTED.into_iter().map(Token::Listed);
        listed.chain(self.custom.iter().copied().map(Token::Custom))
    }

    pub(crate) fn jetton_of(&self, asset: AssetId) -> Result<Option<Token>, TonError> {
        match asset {
            AssetId::Native(CHAIN) => Ok(None),
            AssetId::Token(token) if self.tokens().any(|carried| carried == token) => {
                Ok(Some(token))
            }
            AssetId::Native(_) | AssetId::Token(_) => {
                Err(TonError::Invalid("Choose an asset on TON."))
            }
        }
    }

    pub(crate) async fn known(
        &self,
        address_id: i64,
    ) -> Result<(Seen, Vec<JettonWallet>), TonError> {
        if !self.known.lock().contains_key(&address_id) {
            self.cursor(address_id).await?;
        }
        Ok(self.known.lock().get(&address_id).cloned().unwrap_or_default())
    }

    pub(crate) async fn cursor(&self, address_id: i64) -> Result<Cursor, TonError> {
        let stored = self
            .cursors
            .load_scan(CursorScope::Address(address_id), ScanStream::TonTransactions)
            .await?;
        let mut cursor = match stored.map(|stored| stored.with_bytes(Cursor::decode)) {
            Some(Ok(cursor)) => cursor,
            Some(Err(error)) => {
                tracing::warn!(target: TARGET, address_id, %error, "this address is walked again");
                Cursor::default()
            }
            None => Cursor::default(),
        };
        cursor.keep(&self.custom);
        let known = (cursor.seen(), cursor.jetton_wallets()?);
        self.known.lock().entry(address_id).or_insert(known);
        Ok(cursor)
    }

    pub(crate) async fn advance(&self, address_id: i64, cursor: &Cursor) -> Result<(), TonError> {
        self.known.lock().insert(address_id, (cursor.seen(), cursor.jetton_wallets()?));
        let scope = CursorScope::Address(address_id);
        self.cursors.advance(scope, ScanStream::TonTransactions, cursor.encode()).await?;
        Ok(())
    }

    pub(crate) fn sent(&self, address_id: i64) -> Option<(Payment, TxId)> {
        match self.sends.at(address_id).pop()? {
            HeldSend { payment, stage: SendStage::Sent(signed) } => Some((payment, signed.txid)),
            HeldSend { stage: SendStage::Built | SendStage::Signed(_), .. } => None,
        }
    }
}
