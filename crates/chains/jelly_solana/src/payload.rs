//! The message is carried as the exact signing preimage rather than rebuilt, because a
//! recompiled message could differ by a byte and the signature would cover something the
//! user never saw.

use jelly_core::{AssetId, UnsignedTx};
use solana_message::VersionedMessage;
use solana_pubkey::Pubkey;

use crate::error::SolanaError;

#[derive(Debug)]
pub(crate) struct SolanaPayload {
    expiry_height: u64,
    amount: u64,
    charge_lamports: u64,
    asset: AssetId,
    recipient: String,
    payer: Pubkey,
    message: VersionedMessage,
    message_bytes: Vec<u8>,
}

impl SolanaPayload {
    /// `payer` must be the compiled message's first account key.
    pub(crate) fn new(
        message: VersionedMessage,
        payer: Pubkey,
        expiry_height: u64,
        asset: AssetId,
        amount: u64,
        charge_lamports: u64,
        recipient: String,
    ) -> Self {
        let message_bytes = message.serialize();
        Self {
            expiry_height,
            amount,
            charge_lamports,
            asset,
            recipient,
            payer,
            message,
            message_bytes,
        }
    }

    /// The one that `build_tx` made.
    pub(crate) fn of(tx: &UnsignedTx) -> Result<&Self, SolanaError> {
        tx.payload.read().ok_or(SolanaError::Payload)
    }

    pub(crate) const fn expiry_height(&self) -> u64 {
        self.expiry_height
    }

    pub(crate) const fn amount(&self) -> u64 {
        self.amount
    }

    /// The fee, and the rent of an account it opens.
    pub(crate) const fn charge_lamports(&self) -> u64 {
        self.charge_lamports
    }

    pub(crate) const fn asset(&self) -> AssetId {
        self.asset
    }

    pub(crate) fn recipient(&self) -> &str {
        &self.recipient
    }

    pub(crate) const fn message(&self) -> &VersionedMessage {
        &self.message
    }

    pub(crate) fn message_bytes(&self) -> &[u8] {
        &self.message_bytes
    }

    pub(crate) const fn payer(&self) -> Pubkey {
        self.payer
    }

    pub(crate) fn signatures_required(&self) -> u8 {
        self.message.header().num_required_signatures
    }
}
