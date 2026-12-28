use bitcoin::absolute::LockTime;
use bitcoin::consensus::{Decodable as _, deserialize};
use bitcoin::transaction::Version;
use bitcoin::{Transaction, TxIn, TxOut, Witness};

const SEGWIT_MARKER: u8 = 0x00;
const WITNESS_FLAG: u8 = 0x01;
const MWEB_FLAG: u8 = 0x08;
const EMPTY_MWEB_BODY: u8 = 0x00;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServedTx {
    pub tx: Transaction,
    /// Litecoin's MWEB integrating transaction. Outputs after the first are peg-outs,
    /// unspendable until `PEGOUT_MATURITY` blocks deep.
    pub is_hogex: bool,
}

/// Needs no chain flag, since no other chain sets flag bit 0x08 and the caller's txid
/// check binds whatever decodes.
pub(crate) fn tx_from_bytes(bytes: &[u8]) -> Option<ServedTx> {
    if let Ok(tx) = deserialize::<Transaction>(bytes) {
        return Some(ServedTx { tx, is_hogex: false });
    }
    decode_mweb(bytes)
}

/// Litecoin's MWEB serialization sets bit 0x08 of the segwit flag and puts an optional MWEB body,
/// one zero byte when absent, between the witnesses and the lock time.
///
/// At its default `-rpcserialversion`, Litecoin Core serves every `HogEx` this way, and with a body
/// every peg-in that waits in the mempool. The txid covers neither the bit nor the body, so the
/// body goes unread.
fn decode_mweb(bytes: &[u8]) -> Option<ServedTx> {
    let mut reader = bytes;
    let version = Version::consensus_decode_from_finite_reader(&mut reader).ok()?;
    let Some((&[SEGWIT_MARKER, flag], rest)) = reader.split_first_chunk::<2>() else {
        return None;
    };
    if flag & MWEB_FLAG == 0 || flag & !(MWEB_FLAG | WITNESS_FLAG) != 0 {
        return None;
    }
    reader = rest;
    let mut input = Vec::<TxIn>::consensus_decode_from_finite_reader(&mut reader).ok()?;
    let output = Vec::<TxOut>::consensus_decode_from_finite_reader(&mut reader).ok()?;
    if flag & WITNESS_FLAG != 0 {
        for txin in &mut input {
            txin.witness = Witness::consensus_decode_from_finite_reader(&mut reader).ok()?;
        }
    }
    let (body, lock_time) = reader.split_last_chunk::<4>()?;
    if body.is_empty() {
        return None;
    }
    let lock_time = LockTime::from_consensus(u32::from_le_bytes(*lock_time));
    let tx = Transaction { version, lock_time, input, output };
    Some(ServedTx { tx, is_hogex: body == [EMPTY_MWEB_BODY] })
}
