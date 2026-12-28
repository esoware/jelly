use jelly_core::UnsignedTx;
use monero_wallet::send::SignableTransaction;

use crate::error::MoneroError;
use crate::subaddress::Subaddress;
use crate::tx_key::TxKey;

/// No `Debug`, because the signable transaction carries the account's view key.
pub(crate) struct UnsignedPayload {
    pub signable: SignableTransaction,
    pub tx_key: TxKey,
    pub public_spend: [u8; 32],
    /// The height the rings were chosen against.
    pub build_height: u64,
    pub subaddress: Subaddress,
    pub endpoint: String,
}

impl UnsignedPayload {
    /// The one that `build_tx` made.
    pub(crate) fn of(tx: &UnsignedTx) -> Result<&Self, MoneroError> {
        tx.payload.read().ok_or(MoneroError::Payload)
    }
}
