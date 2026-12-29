use bitcoin::consensus::encode::{deserialize_partial, serialize};
use bitcoin::{OutPoint, Transaction, TxOut, Txid};
use jelly_core::{
    BookedPayment, ChainId, CursorBytes, RawTx, ReservationSlot, SignedTx, TxDirection, TxId,
};

use crate::cursor::CursorPending;
use crate::error::UtxoError;
use crate::original::Original;

/// A payment of the wallet, by its own copy of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SentTx {
    pub(crate) chain: ChainId,
    /// The one its row in the activity belongs to.
    pub(crate) address_id: i64,
    pub(crate) tx: Transaction,
    /// In input order.
    pub(crate) prevouts: Vec<TxOut>,
}

/// On disk, one after the other in Bitcoin's own encoding: the chain, the address id, the
/// transaction, and the outputs it spends.
type Stored = (String, u64, Transaction, Vec<TxOut>);

impl SentTx {
    pub(crate) fn txid(&self) -> Txid {
        self.tx.compute_txid()
    }

    pub(crate) fn spends(&self) -> Vec<OutPoint> {
        self.tx.input.iter().map(|txin| txin.previous_output).collect()
    }

    pub(crate) fn signed(&self) -> SignedTx {
        SignedTx {
            raw: RawTx::from_bytes(serialize(&self.tx)),
            txid: TxId::new(self.chain, self.txid().to_string()),
        }
    }

    pub(crate) fn original(&self) -> Result<Original, UtxoError> {
        Original::over(self.tx.clone(), self.prevouts.clone())
    }

    /// The direction has to match what a pass records for the same send.
    pub(crate) fn pending(&self) -> CursorPending {
        let is_transfer = self.prevouts.first().is_some_and(|spent| {
            self.tx.output.iter().all(|txout| txout.script_pubkey == spent.script_pubkey)
        });
        CursorPending {
            txid: self.txid(),
            direction: if is_transfer { TxDirection::SelfTransfer } else { TxDirection::Outgoing },
            spends: self.spends(),
            fee: self.original().ok().map(|original| original.fee()),
            height: None,
            unlisted_since: None,
        }
    }
}

impl BookedPayment for SentTx {
    const SLOT: ReservationSlot = ReservationSlot::UtxoSends;

    fn encode(sent: &[(Self, SignedTx)]) -> CursorBytes {
        let stored = sent.iter().flat_map(|(payment, _)| {
            let Self { chain, address_id, tx, prevouts } = payment.clone();
            let stored: Stored =
                (chain.as_str().to_owned(), address_id.cast_unsigned(), tx, prevouts);
            serialize(&stored)
        });
        CursorBytes::new(stored.collect())
    }

    fn decode(_address_id: i64, mut payload: &[u8]) -> Result<Vec<(Self, SignedTx)>, String> {
        let mut sent = Vec::new();
        while !payload.is_empty() {
            let ((chain, address_id, tx, prevouts), read) =
                deserialize_partial::<Stored>(payload).map_err(|error| error.to_string())?;
            payload = &payload[read..];
            let chain = ChainId::parse(&chain).ok_or("its chain is unknown")?;
            let payment = Self { chain, address_id: address_id.cast_signed(), tx, prevouts };
            sent.push((payment.clone(), payment.signed()));
        }
        Ok(sent)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::{tx_paying, tx_spending, units};

    #[test]
    fn stored_payments_come_back_whole_and_a_cut_one_is_refused() {
        let funding = tx_paying(&[(vec![0x51].into(), 70_000)]);
        let sent = |address_id, to: u8| {
            let payment = SentTx {
                chain: ChainId::Litecoin,
                address_id,
                tx: tx_spending(&funding, 0, &[(vec![to].into(), 50_000)]),
                prevouts: funding.output.clone(),
            };
            (payment.clone(), payment.signed())
        };
        let both = [sent(7, 0x52), sent(8, 0x51)];
        let stored = SentTx::encode(&both).with_bytes(<[u8]>::to_vec);
        assert_eq!(SentTx::decode(7, &stored).unwrap(), both);
        SentTx::decode(7, &stored[..stored.len() - 1]).unwrap_err();

        let [paid, moved] = both.map(|(payment, _)| payment.pending());
        assert_eq!((paid.direction, paid.fee), (TxDirection::Outgoing, Some(units(20_000))));
        assert_eq!(moved.direction, TxDirection::SelfTransfer);
    }
}
