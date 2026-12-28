use std::collections::{BTreeMap, BTreeSet};
use std::slice::from_ref;
use std::sync::Arc;
use std::sync::atomic::AtomicI64;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use jelly_core::{
    AssetId, BookedPayment, CursorBytes, CursorScope, CursorStore, CustomToken, HeldSend, RawTx,
    ReservationSlot, ScanStream, SendBook, SendStage, SignedTx, Token, TxId,
};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tonlib_core::types::TonAddress;

use crate::config::CHAIN;
use crate::cursor::{Cursor, Known};
use crate::error::TonError;
use crate::jetton::LISTED;
use crate::payload::Payment;
use crate::sign;
use crate::watched::Watched;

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

    /// A wallet has one payment on its way at a time.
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
        payment.validate_stored().map_err(|error| error.to_string())?;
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
    /// What the last pass stored of each address. The engine takes a read of the stored cursor as
    /// the start of a pass, so a payment reads this instead.
    known: Mutex<BTreeMap<i64, Known>>,
    /// Where the next pass goes on with the balances, and with the histories.
    pub(crate) next_balance: AtomicI64,
    pub(crate) next_history: AtomicI64,
    turns: Mutex<BTreeMap<i64, usize>>,
    /// Whether the last pass to reach each address read all of it.
    read: Mutex<BTreeMap<i64, bool>>,
    asked: Mutex<BTreeSet<(i64, Token)>>,
    /// Jettons whose master still answered the decimals they were added with.
    checked: Mutex<BTreeSet<CustomToken>>,
    /// Jetton wallets this run found never deployed.
    idle: Mutex<BTreeSet<(i64, String)>>,
}

impl States {
    pub(crate) fn new(cursors: Arc<dyn CursorStore>, custom: Vec<CustomToken>) -> Self {
        Self {
            sends: SendBook::new(Arc::clone(&cursors)),
            cursors,
            custom,
            known: Mutex::default(),
            next_balance: AtomicI64::new(0),
            next_history: AtomicI64::new(0),
            turns: Mutex::default(),
            read: Mutex::default(),
            asked: Mutex::default(),
            checked: Mutex::default(),
            idle: Mutex::default(),
        }
    }

    pub(crate) fn next_turn(&self, address_id: i64) -> usize {
        let mut turns = self.turns.lock();
        let turn = turns.entry(address_id).or_default();
        *turn = turn.wrapping_add(1);
        turn.wrapping_sub(1)
    }

    pub(crate) fn mark_read(&self, address_id: i64, is_read: bool) {
        self.read.lock().insert(address_id, is_read);
    }

    pub(crate) fn is_read(&self, address_id: i64) -> bool {
        self.read.lock().get(&address_id).copied().unwrap_or_default()
    }

    pub(crate) fn ask_once(&self, address_id: i64, token: Token) -> bool {
        self.asked.lock().insert((address_id, token))
    }

    pub(crate) fn ask_again(&self, address_id: i64, token: Token) {
        self.asked.lock().remove(&(address_id, token));
    }

    pub(crate) fn mark_checked(&self, token: CustomToken) {
        self.checked.lock().insert(token);
    }

    pub(crate) fn is_checked(&self, token: CustomToken) -> bool {
        self.checked.lock().contains(&token)
    }

    pub(crate) fn mark_idle(&self, address_id: i64, wallet: &TonAddress) {
        self.idle.lock().insert((address_id, wallet.to_hex()));
    }

    pub(crate) fn is_idle(&self, address_id: i64, wallet: &str) -> bool {
        self.idle.lock().contains(&(address_id, wallet.to_owned()))
    }

    pub(crate) fn wake(&self, address_id: i64, wallet: &TonAddress) {
        self.idle.lock().remove(&(address_id, wallet.to_hex()));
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

    pub(crate) async fn cursors(
        &self,
        watched: &[Watched],
    ) -> Result<BTreeMap<i64, Cursor>, TonError> {
        let scopes: Vec<CursorScope> =
            watched.iter().map(|entry| CursorScope::Address(entry.address_id)).collect();
        let stored = self.cursors.load_scans(&scopes, &[ScanStream::TonTransactions]).await?;
        let mut stored: BTreeMap<CursorScope, CursorBytes> =
            stored.into_iter().map(|row| (row.scope, row.cursor)).collect();
        let mut cursors = BTreeMap::new();
        for Watched { address_id, .. } in watched {
            let bytes = stored.remove(&CursorScope::Address(*address_id));
            let mut cursor = match bytes.map(|bytes| bytes.with_bytes(Cursor::decode)) {
                Some(Ok(cursor)) => cursor,
                Some(Err(error)) => {
                    tracing::warn!(target: TARGET, address_id, %error, "this address is walked again");
                    Cursor::default()
                }
                None => Cursor::default(),
            };
            cursor.keep(&self.custom);
            self.known.lock().insert(*address_id, cursor.known());
            cursors.insert(*address_id, cursor);
        }
        Ok(cursors)
    }

    pub(crate) async fn known(&self, source: &Watched) -> Result<Known, TonError> {
        let known = self.known.lock().get(&source.address_id).cloned();
        if let Some(known) = known {
            return Ok(known);
        }
        let mut cursors = self.cursors(from_ref(source)).await?;
        Ok(cursors.remove(&source.address_id).unwrap_or_default().known())
    }

    pub(crate) async fn advance(&self, address_id: i64, cursor: &Cursor) -> Result<(), TonError> {
        self.known.lock().insert(address_id, cursor.known());
        let scope = CursorScope::Address(address_id);
        self.cursors.advance(scope, ScanStream::TonTransactions, cursor.encode()).await?;
        Ok(())
    }

    fn sent(&self, address_id: i64) -> Option<(Payment, SignedTx)> {
        let HeldSend { payment, stage } = self.sends.at(address_id).pop()?;
        match stage {
            SendStage::Sent(signed) => Some((payment, signed)),
            SendStage::Built | SendStage::Signed(_) => None,
        }
    }

    /// The walk reaches back to this lt to see the sent payment settle.
    pub(crate) fn sent_floor(&self, address_id: i64) -> Option<u64> {
        self.sent(address_id).map(|(payment, _)| payment.before_lt)
    }

    pub(crate) fn sent_as(&self, address_id: i64, txid: &str) -> Option<(Payment, TxId)> {
        let (payment, signed) = self.sent(address_id)?;
        (signed.txid.value() == txid).then_some((payment, signed.txid))
    }
}
