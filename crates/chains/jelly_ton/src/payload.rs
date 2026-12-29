use jelly_core::{Amount, AssetId, Clock, Token, UnsignedTx};
use serde::{Deserialize, Serialize};
use tonlib_core::types::TonAddress;

use crate::address::TonDestination;
use crate::config::CHAIN;
use crate::error::TonError;
use crate::wallet::{Version, ton_wallet};

const INVALID_PAYMENT: TonError =
    TonError::Invalid("The TON payment is not valid. Build it again.");

/// Stored in the `ton.sends` reservation, so the field names are a disk format.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Payment {
    pub(crate) from: String,
    /// A Gram recipient's form carries the bounce flag the payment uses. A jetton transfer names
    /// the owner, in the form the user wrote.
    pub(crate) to: String,
    pub(crate) pubkey: [u8; 32],
    pub(crate) version: Version,
    pub(crate) fee_nanogram: u64,
    pub(crate) seqno: u32,
    pub(crate) before_lt: u64,
    pub(crate) valid_until: u32,
    pub(crate) is_deploy: bool,
    pub(crate) is_max: bool,
    pub(crate) transfer: Transfer,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Transfer {
    Native {
        amount_nanogram: u64,
        is_bounceable: bool,
        comment: Option<String>,
    },
    /// `wallet` is the sender's own jetton wallet.
    Jetton {
        token: Token,
        wallet: String,
        amount: Amount,
        query_id: u64,
        attached_nanogram: u64,
        comment: Option<String>,
    },
}

impl Payment {
    pub(crate) const fn asset(&self) -> AssetId {
        match self.transfer {
            Transfer::Native { .. } => AssetId::Native(CHAIN),
            Transfer::Jetton { token, .. } => AssetId::Token(token),
        }
    }

    pub(crate) fn amount(&self) -> Amount {
        match self.transfer {
            Transfer::Native { amount_nanogram, .. } => Amount::from(amount_nanogram),
            Transfer::Jetton { amount, .. } => amount,
        }
    }

    pub(crate) const fn cost_nanogram(&self) -> u64 {
        match self.transfer {
            Transfer::Native { .. } => self.fee_nanogram,
            Transfer::Jetton { attached_nanogram, .. } => self.fee_nanogram + attached_nanogram,
        }
    }

    pub(crate) fn comment(&self) -> Option<&str> {
        match self.transfer {
            Transfer::Native { ref comment, .. } | Transfer::Jetton { ref comment, .. } => {
                comment.as_deref()
            }
        }
    }

    pub(crate) fn ensure_unexpired(&self, clock: &dyn Clock) -> Result<(), TonError> {
        if clock.now_secs()? >= i64::from(self.valid_until) {
            return Err(TonError::Expired);
        }
        Ok(())
    }

    /// Another release can have sent a stored one, so no limit that can change is checked.
    pub(crate) fn validate(&self) -> Result<(), TonError> {
        let wallet = ton_wallet(&self.pubkey, self.version);
        let from = TonDestination::parse(&self.from).map_err(|_| INVALID_PAYMENT)?;
        let to = TonDestination::parse(&self.to).map_err(|_| INVALID_PAYMENT)?;
        if wallet.address != from.address
            || from.address == to.address
            || self.fee_nanogram == 0
            || self.valid_until == 0
            || (self.is_deploy && self.seqno != 0)
        {
            return Err(INVALID_PAYMENT);
        }
        match self.transfer {
            Transfer::Native { amount_nanogram, is_bounceable, .. } => {
                if to.is_bounceable != Some(is_bounceable) || amount_nanogram == 0 {
                    return Err(INVALID_PAYMENT);
                }
            }
            Transfer::Jetton { token, ref wallet, amount, .. } => {
                if token.chain() != CHAIN
                    || amount.is_zero()
                    || TonAddress::from_hex_str(wallet).is_err()
                {
                    return Err(INVALID_PAYMENT);
                }
            }
        }
        Ok(())
    }

    pub(crate) fn of(tx: &UnsignedTx) -> Result<&Self, TonError> {
        tx.payload.read().ok_or(INVALID_PAYMENT)
    }
}
