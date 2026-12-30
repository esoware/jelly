use jelly_core::{AssetId, UnsignedTx};
use solana_message::VersionedMessage;
use solana_pubkey::Pubkey;

use crate::error::SolanaError;

#[derive(Debug)]
pub(crate) struct SolanaPayload {
    /// The exact signing preimage. A recompiled message could differ by a byte, and the signature
    /// would cover something the user never saw.
    pub(crate) message_bytes: Vec<u8>,
    pub(crate) message: VersionedMessage,
    /// The message's first account key.
    pub(crate) payer: Pubkey,
    pub(crate) expiry_height: u64,
    pub(crate) asset: AssetId,
    pub(crate) amount: u64,
    pub(crate) recipient: String,
}

impl SolanaPayload {
    /// The one that `build_tx` made.
    pub(crate) fn of(tx: &UnsignedTx) -> Result<&Self, SolanaError> {
        tx.payload.read().ok_or(SolanaError::Payload)
    }
}
