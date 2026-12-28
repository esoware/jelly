use std::sync::Arc;

use bitcoin::consensus::encode::{deserialize_partial, serialize};
use bitcoin::{Transaction, TxOut, Txid};
use jelly_core::{
    Amount, AssetId, BookedPayment, ChainId, CursorBytes, RawTx, ReservationSlot, SignedTx,
    TxDirection, TxId, TxOutcome, TxRecord, TxSource,
};

use crate::cursor::CursorPending;
use crate::pass::Decoded;
use crate::prevout::PrevoutMap;
use crate::utxo::to_u64;

const SENDS_VERSION: u32 = 1;

const OUTGOING: u8 = 0;
const SELF_TRANSFER: u8 = 1;

/// A payment of the wallet, by its own copy of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SentTx {
    pub(crate) chain: ChainId,
    /// The one its row in the activity belongs to.
    pub(crate) address_id: i64,
    /// With every output it spends.
    pub(crate) decoded: Arc<Decoded>,
    /// As a pass records it.
    pub(crate) direction: TxDirection,
    /// `None` for an output that has no address.
    pub(crate) to: Option<String>,
    pub(crate) amount: Amount,
}

/// On disk, in Bitcoin's own encoding, after a version and a count in little-endian `u32`s.
///
/// The chain, the transaction, the outputs it spends in input order, the address id, the direction,
/// the recipient or nothing, and the amount.
type Stored = (String, Transaction, Vec<TxOut>, u64, u8, String, u64);

impl SentTx {
    pub(crate) fn txid(&self) -> Txid {
        self.decoded.tx.compute_txid()
    }

    fn fee(&self) -> Option<Amount> {
        self.decoded.prevouts.fee_of(&self.decoded.tx)
    }

    pub(crate) fn signed(&self) -> SignedTx {
        SignedTx {
            raw: RawTx::from_bytes(serialize(&self.decoded.tx)),
            txid: TxId::new(self.chain, self.txid().to_string()),
        }
    }

    pub(crate) fn pending(&self) -> CursorPending {
        CursorPending {
            txid: self.txid(),
            direction: self.direction,
            spends: self.decoded.tx.input.iter().map(|txin| txin.previous_output).collect(),
            fee: self.fee(),
            height: None,
            block: None,
            unlisted: None,
            is_checked: true,
            is_given_up: false,
        }
    }

    /// For one that no server lists, and that the engine may not have recorded when it was sent.
    pub(crate) fn record(&self) -> TxRecord {
        let txid = TxId::new(self.chain, self.txid().to_string());
        let asset = AssetId::Native(self.chain);
        let mut record =
            TxRecord::builder(asset, self.address_id, txid, self.direction, self.amount)
                .outcome(TxOutcome::Unknown)
                .source(TxSource::Broadcast);
        if let Some(to) = &self.to {
            record = record.counterparty(to);
        }
        if let Some(fee) = self.fee() {
            record = record.fee(fee);
        }
        record.build()
    }

    /// Whether signing `unsigned` made it.
    pub(crate) fn is_of(&self, unsigned: &Transaction) -> bool {
        let spends = |tx: &Transaction| -> Vec<_> {
            tx.input.iter().map(|txin| (txin.previous_output, txin.sequence)).collect()
        };
        let tx = &self.decoded.tx;
        tx.output == unsigned.output && spends(tx) == spends(unsigned)
    }
}

impl BookedPayment for SentTx {
    const SLOT: ReservationSlot = ReservationSlot::UtxoSends;

    fn encode(sent: &[(Self, SignedTx)]) -> CursorBytes {
        let count = u32::try_from(sent.len()).expect("an address has under 2^32 sends");
        let mut encoded = [SENDS_VERSION, count].map(u32::to_le_bytes).concat();
        for (payment, _) in sent {
            let Decoded { ref tx, ref prevouts } = *payment.decoded;
            let spent = tx.input.iter().filter_map(|txin| prevouts.get(txin.previous_output));
            let direction = if payment.direction == TxDirection::SelfTransfer {
                SELF_TRANSFER
            } else {
                OUTGOING
            };
            let stored: Stored = (
                payment.chain.as_str().to_owned(),
                tx.clone(),
                spent.cloned().collect(),
                payment.address_id.cast_unsigned(),
                direction,
                payment.to.clone().unwrap_or_default(),
                to_u64(payment.amount).expect("an amount is one output's value"),
            );
            encoded.extend(serialize(&stored));
        }
        CursorBytes::new(encoded)
    }

    fn decode(_address_id: i64, payload: &[u8]) -> Result<Vec<(Self, SignedTx)>, String> {
        const TRUNCATED: &str = "it is cut short";
        let (version, payload) = payload.split_first_chunk().ok_or(TRUNCATED)?;
        let version = u32::from_le_bytes(*version);
        if version != SENDS_VERSION {
            return Err(format!("version {version} is not supported"));
        }
        let (count, mut payload) = payload.split_first_chunk().ok_or(TRUNCATED)?;
        let mut sent = Vec::new();
        for _ in 0..u32::from_le_bytes(*count) {
            let (stored, read) =
                deserialize_partial::<Stored>(payload).map_err(|error| error.to_string())?;
            payload = &payload[read..];
            let (chain, tx, spent, address_id, direction, to, amount) = stored;
            let direction = match direction {
                OUTGOING => TxDirection::Outgoing,
                SELF_TRANSFER => TxDirection::SelfTransfer,
                _ => return Err(format!("{direction} is no direction")),
            };
            if spent.len() != tx.input.len() {
                return Err(String::from("it doesn't hold what the payment spends"));
            }
            let spends = tx.input.iter().map(|txin| txin.previous_output);
            let payment = Self {
                chain: ChainId::parse(&chain).ok_or("its chain is unknown")?,
                address_id: address_id.cast_signed(),
                decoded: Arc::new(Decoded::new(tx.clone(), &PrevoutMap::of(spends.zip(spent)))),
                direction,
                to: (!to.is_empty()).then_some(to),
                amount: Amount::from(amount),
            };
            if payment.fee().is_none() {
                return Err(String::from("the payment spends more than it holds"));
            }
            let signed = payment.signed();
            sent.push((payment, signed));
        }
        if payload.is_empty() { Ok(sent) } else { Err(String::from("something follows it")) }
    }
}

#[cfg(test)]
mod tests {
    use bitcoin::OutPoint;

    use super::*;
    use crate::test_util::{fixture_txid, tx_paying, tx_spending_each, units};

    const STORED: &str = "0100000001000000086c697465636f696e02000000020559961dd3da31fa482b1fe5c6596b29\
        96eebc8271fb32605a8af513f1ce2e140200000000fdffffff0559961dd3da31fa482b1fe5c6\
        596b2996eebc8271fb32605a8af513f1ce2e140000000000fdffffff01a08601000000000001\
        54000000000250c30000000000000153701101000000000001510700000000000000000d6c74\
        6331726563697069656e74a086010000000000";

    fn sent() -> SentTx {
        let funding = tx_paying(&[
            (vec![0x51].into(), 70_000),
            (vec![0x52].into(), 1),
            (vec![0x53].into(), 50_000),
        ]);
        let coin = |vout| OutPoint { txid: funding.compute_txid(), vout };
        let tx = tx_spending_each(&[coin(2), coin(0)], &[(vec![0x54].into(), 100_000)]);
        SentTx {
            chain: ChainId::Litecoin,
            address_id: 7,
            decoded: Arc::new(Decoded::new(tx, &PrevoutMap::index([&funding]))),
            direction: TxDirection::Outgoing,
            to: Some("ltc1recipient".to_owned()),
            amount: units(100_000),
        }
    }

    fn encoded(sent: &[SentTx]) -> Vec<u8> {
        let sent: Vec<_> = sent.iter().map(|payment| (payment.clone(), payment.signed())).collect();
        SentTx::encode(&sent).with_bytes(<[u8]>::to_vec)
    }

    #[test]
    fn a_stored_payment_comes_back_whole_and_its_layout_stays() {
        let to_itself =
            SentTx { address_id: 9, direction: TxDirection::SelfTransfer, to: None, ..sent() };
        let both = [sent(), to_itself];
        let read = SentTx::decode(7, &encoded(&both)).unwrap();
        let payments: Vec<SentTx> = read.iter().map(|(payment, _)| payment.clone()).collect();
        assert_eq!(payments, both);
        assert!(read.iter().all(|(payment, signed)| payment.signed() == *signed));
        assert_eq!(payments[0].pending().fee, Some(units(20_000)));
        assert_eq!(SentTx::decode(7, &encoded(&[])).unwrap(), []);
        assert_eq!(hex::encode(encoded(&[sent()])), STORED);
    }

    #[test]
    fn a_damaged_payload_is_refused() {
        let whole = encoded(&[sent()]);
        for cut in 0..whole.len() {
            SentTx::decode(7, &whole[..cut]).unwrap_err();
        }
        SentTx::decode(7, &[whole.as_slice(), &[0]].concat()).unwrap_err();
        let newer = [&[2, 0, 0, 0], &whole[4..]].concat();
        SentTx::decode(7, &newer).unwrap_err();

        let spent = |txouts: Vec<TxOut>| {
            let sent = sent();
            let spends = sent.decoded.tx.input.iter().map(|txin| txin.previous_output);
            let prevouts = PrevoutMap::of(spends.zip(txouts));
            let decoded = Arc::new(Decoded { tx: sent.decoded.tx.clone(), prevouts });
            SentTx { decoded, ..sent }
        };
        let txout = |value| TxOut {
            value: bitcoin::Amount::from_sat(value),
            script_pubkey: vec![0x51].into(),
        };
        SentTx::decode(7, &encoded(&[spent(vec![txout(200_000)])])).unwrap_err();
        SentTx::decode(7, &encoded(&[spent(vec![txout(1), txout(1)])])).unwrap_err();
        SentTx::decode(7, &encoded(&[spent(vec![txout(1), txout(200_000)])])).unwrap();
    }

    #[test]
    fn a_payment_knows_the_build_it_was_signed_from() {
        let sent = sent();
        let mut unsigned = sent.decoded.tx.clone();
        for txin in &mut unsigned.input {
            txin.witness.clear();
        }
        assert!(sent.is_of(&unsigned));
        unsigned.input[0].previous_output.txid = fixture_txid(1);
        assert!(!sent.is_of(&unsigned));
    }
}
