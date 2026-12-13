use base64::{Engine as _, engine::general_purpose::STANDARD};
use jelly_core::SignedTx;

use crate::payload::Payment;

#[derive(Debug, Clone)]
pub(crate) struct Pending {
    pub(crate) payment: Payment,
    pub(crate) stage: Stage,
}

#[derive(Debug, Clone)]
pub(crate) enum Stage {
    Built,
    Signed(SignedBoc),
    Sent(SignedBoc),
}

#[derive(Debug, Clone)]
pub(crate) struct SignedBoc {
    pub(crate) hash: String,
    pub(crate) boc: String,
}

impl From<&SignedTx> for SignedBoc {
    fn from(tx: &SignedTx) -> Self {
        Self { hash: tx.txid.value().to_owned(), boc: STANDARD.encode(tx.raw.as_bytes()) }
    }
}

impl Pending {
    pub(crate) const fn signed(&self) -> Option<&SignedBoc> {
        match &self.stage {
            Stage::Built => None,
            Stage::Signed(signed) | Stage::Sent(signed) => Some(signed),
        }
    }

    pub(crate) const fn is_sent(&self) -> bool {
        matches!(self.stage, Stage::Sent(_))
    }
}
