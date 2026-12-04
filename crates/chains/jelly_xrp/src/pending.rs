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
    Signed(SignedBlob),
    Sent(SignedBlob),
}

#[derive(Debug, Clone)]
pub(crate) struct SignedBlob {
    pub(crate) hash: String,
    pub(crate) blob: String,
}

impl From<&SignedTx> for SignedBlob {
    fn from(tx: &SignedTx) -> Self {
        Self { hash: tx.txid.value().to_owned(), blob: hex::encode_upper(tx.raw.as_bytes()) }
    }
}

impl Pending {
    pub(crate) const fn signed(&self) -> Option<&SignedBlob> {
        match &self.stage {
            Stage::Built => None,
            Stage::Signed(signed) | Stage::Sent(signed) => Some(signed),
        }
    }

    pub(crate) const fn is_sent(&self) -> bool {
        matches!(self.stage, Stage::Sent(_))
    }
}
