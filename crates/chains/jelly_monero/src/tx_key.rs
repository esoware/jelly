use std::fmt;

use monero_wallet::OutputWithDecoys;
use monero_wallet::send::TransactionKeys;
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

/// What wallet2 calls `tx_key`. It proves what one transaction paid an address and spends nothing.
#[derive(Clone, PartialEq, Eq, Zeroize, ZeroizeOnDrop)]
pub(crate) struct TxKey([u8; 32]);

impl fmt::Debug for TxKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("TxKey(<redacted>)")
    }
}

impl TxKey {
    /// For the transaction that spends `inputs`. The library gives a transaction additional keys
    /// only for a subaddress among three outputs or more, or without the view key of its change,
    /// and a send here has two outputs and that key.
    pub(crate) fn derive(
        outgoing_view_key: &Zeroizing<[u8; 32]>,
        inputs: &[OutputWithDecoys],
    ) -> Self {
        let spent = inputs.iter().map(|input| (input.key(), input.commitment().commit())).collect();
        let key = TransactionKeys::new(outgoing_view_key, spent).next().expect("they never end");
        Self(<[u8; 32]>::from(*key))
    }

    /// No transaction has the key zero, so that stands for none.
    pub(crate) fn from_stored(bytes: &Zeroizing<[u8; 32]>) -> Option<Self> {
        (**bytes != [0; 32]).then(|| Self(**bytes))
    }

    pub(crate) fn with_bytes<R>(&self, read: impl FnOnce(&[u8; 32]) -> R) -> R {
        read(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_never_prints_itself() {
        let key = TxKey::from_stored(&Zeroizing::new([0xab; 32])).expect("a key");
        assert_eq!(format!("{key:?}"), "TxKey(<redacted>)");
        key.with_bytes(|bytes| assert_eq!(bytes, &[0xab; 32]));
        assert_eq!(TxKey::from_stored(&Zeroizing::new([0; 32])), None);
    }
}
