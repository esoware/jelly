use jelly_core::{Amount, CursorBytes, TokenId};
use serde::{Deserialize, Serialize};
use tonlib_core::types::TonAddress;

use crate::client::Position;
use crate::error::TonError;
use crate::history::{JettonWallet, Returns};

const SCAN_VERSION: u8 = 2;

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Walk {
    latest_lt: u64,
    head_lt: u64,
    stop_lt: u64,
    next: Option<Position>,
}

impl Walk {
    pub(crate) fn begin(&mut self, head: &Position, floor: Option<u64>) {
        if self.next.is_some() {
            return;
        }
        self.stop_lt = floor.map_or(self.latest_lt, |floor| self.latest_lt.min(floor));
        self.head_lt = head.lt;
        if self.head_lt > self.stop_lt {
            self.next = Some(head.clone());
        }
    }

    pub(crate) const fn take_next(&mut self) -> Option<Position> {
        self.next.take()
    }

    pub(crate) const fn stop_lt(&self) -> u64 {
        self.stop_lt
    }

    pub(crate) const fn mark_read(&mut self, previous: Position) {
        if previous.lt <= self.stop_lt {
            self.latest_lt = self.head_lt;
        } else {
            self.next = Some(previous);
        }
    }

    pub(crate) const fn is_at(&self, head_lt: u64) -> bool {
        self.next.is_none() && self.latest_lt >= head_lt
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct JettonCursor {
    pub(crate) token: TokenId,
    wallet: String,
    is_confirmed: bool,
    balance: Amount,
    balance_lt: u64,
    walk: Walk,
}

impl JettonCursor {
    pub(crate) fn named(token: TokenId, wallet: &TonAddress) -> Self {
        Self {
            token,
            wallet: wallet.to_hex(),
            is_confirmed: false,
            balance: Amount::ZERO,
            balance_lt: 0,
            walk: Walk::default(),
        }
    }

    pub(crate) fn address(&self) -> Result<TonAddress, TonError> {
        TonAddress::from_hex_str(&self.wallet)
            .map_err(|_| TonError::Internal("a stored jetton wallet does not parse"))
    }

    pub(crate) fn jetton_wallet(&self) -> Result<JettonWallet, TonError> {
        Ok(JettonWallet { token: self.token, address: self.address()? })
    }

    pub(crate) const fn balance(&self) -> Amount {
        self.balance
    }

    pub(crate) const fn is_confirmed_at(&self, head_lt: u64) -> bool {
        self.is_confirmed && self.balance_lt == head_lt
    }

    pub(crate) const fn confirm(&mut self, balance: Amount, head_lt: u64) {
        self.is_confirmed = true;
        self.balance = balance;
        self.balance_lt = head_lt;
    }

    pub(crate) const fn empty(&mut self, head_lt: u64) {
        self.balance = Amount::ZERO;
        self.balance_lt = head_lt;
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum Stream {
    Wallet,
    Jetton(usize),
}

/// Stored per address, so the field names are a disk format.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Cursor {
    version: u8,
    wallet: Walk,
    pub(crate) jettons: Vec<JettonCursor>,
    pub(crate) returns: Returns,
}

impl Default for Cursor {
    fn default() -> Self {
        Self {
            version: SCAN_VERSION,
            wallet: Walk::default(),
            jettons: Vec::new(),
            returns: Returns::default(),
        }
    }
}

impl Cursor {
    pub(crate) fn decode(bytes: &[u8]) -> Result<Self, TonError> {
        let cursor: Self = serde_json::from_slice(bytes)
            .map_err(|_| TonError::Internal("stored ton history is unreadable"))?;
        if cursor.version != SCAN_VERSION {
            return Err(TonError::Internal("stored ton history has an unsupported format"));
        }
        Ok(cursor)
    }

    pub(crate) fn encode(&self) -> CursorBytes {
        CursorBytes::new(serde_json::to_vec(self).expect("a cursor serializes"))
    }

    pub(crate) fn jetton_wallets(&self) -> Result<Vec<JettonWallet>, TonError> {
        self.jettons.iter().map(JettonCursor::jetton_wallet).collect()
    }

    pub(crate) fn walk_mut(&mut self, stream: Stream) -> &mut Walk {
        match stream {
            Stream::Wallet => &mut self.wallet,
            Stream::Jetton(index) => &mut self.jettons[index].walk,
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    #[test]
    fn a_cursor_round_trips_and_one_of_another_or_no_version_is_refused() {
        let bytes = Cursor::default().encode().with_bytes(<[u8]>::to_vec);
        let mut wire: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(serde_json::to_vec(&Cursor::decode(&bytes).unwrap()).unwrap(), bytes);
        wire["version"] = json!(SCAN_VERSION + 1);
        Cursor::decode(&serde_json::to_vec(&wire).unwrap()).unwrap_err();
        wire.as_object_mut().unwrap().remove("version");
        Cursor::decode(&serde_json::to_vec(&wire).unwrap()).unwrap_err();
    }

    #[test]
    fn a_walk_starts_once_and_reaches_back_to_a_pending_floor() {
        let head = Position { lt: 900, hash: [1; 32] };
        let mut walk = Walk { latest_lt: 500, ..Walk::default() };
        walk.begin(&head, Some(300));
        assert_eq!((walk.stop_lt, walk.head_lt, walk.next.clone()), (300, 900, Some(head.clone())));
        walk.begin(&Position { lt: 950, hash: [2; 32] }, None);
        assert_eq!(walk.head_lt, 900, "a walk in progress keeps its head");
        let mut idle = Walk { latest_lt: 900, ..Walk::default() };
        idle.begin(&head, None);
        assert!(idle.is_at(900));
    }
}
