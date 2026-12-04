use jelly_core::SignedTx;

use crate::payload::Payment;

/// A multi-source payment is held under each source, so every source's coins stay
/// reserved whichever state is read first.
#[derive(Debug, Clone)]
pub(crate) struct Pending {
    pub(crate) payment: Payment,
    pub(crate) stage: Stage,
}

/// Only `Sent` is stored.
#[derive(Debug, Clone)]
pub(crate) enum Stage {
    Built,
    Signed(SignedHex),
    Sent(SignedHex),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SignedHex {
    pub(crate) txid: String,
    pub(crate) raw_hex: String,
}

impl From<&SignedTx> for SignedHex {
    fn from(tx: &SignedTx) -> Self {
        Self { txid: tx.txid.value().to_owned(), raw_hex: hex::encode(tx.raw.as_bytes()) }
    }
}

impl Pending {
    pub(crate) const fn signed(&self) -> Option<&SignedHex> {
        match &self.stage {
            Stage::Built => None,
            Stage::Signed(signed) | Stage::Sent(signed) => Some(signed),
        }
    }

    pub(crate) const fn is_sent(&self) -> bool {
        matches!(self.stage, Stage::Sent(_))
    }
}
