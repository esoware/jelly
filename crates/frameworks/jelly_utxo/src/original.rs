use bitcoin::hashes::Hash as _;
use bitcoin::script::Instruction;
use bitcoin::secp256k1::{Message, XOnlyPublicKey};
use bitcoin::sighash::{EcdsaSighashType, Prevouts, SighashCache, TapSighashType};
use bitcoin::{
    CompressedPublicKey, OutPoint, ScriptBuf, Transaction, TxIn, TxOut, Txid, Weight, ecdsa,
    taproot,
};
use jelly_core::{Amount, FeeRate};
use jelly_keypair::verification_context;

use crate::error::UtxoError;
use crate::fee;
use crate::prevout::PrevoutMap;
use crate::script::{SpendableScript, UtxoScript};
use crate::utxo::{Origin, Utxo, sum, value_of};

#[derive(Debug, Clone)]
pub(crate) struct Original {
    txid: Txid,
    tx: Transaction,
    /// In input order.
    prevouts: Vec<TxOut>,
    /// Leaves out any input whose script Jelly can't spend.
    inputs: Vec<Utxo>,
    fee: Amount,
    weight: Weight,
    rate: FeeRate,
}

impl Original {
    /// Inputs get no height, since BIP-125 rule 2 only constrains inputs a replacement
    /// adds, and `Origin::Ordinary`, since the mempool already accepted `tx` spending them.
    pub(crate) fn new(tx: Transaction, funding: &[Transaction]) -> Result<Self, UtxoError> {
        let known = PrevoutMap::index(funding);
        let prevout = |(index, txin): (usize, &TxIn)| {
            known.get(txin.previous_output).cloned().ok_or(UtxoError::MissingPrevout { index })
        };
        let prevouts = tx.input.iter().enumerate().map(prevout).collect::<Result<_, _>>()?;
        Self::over(tx, prevouts)
    }

    /// `prevouts` in input order.
    pub(crate) fn over(tx: Transaction, prevouts: Vec<TxOut>) -> Result<Self, UtxoError> {
        let mut inputs = Vec::with_capacity(tx.input.len());
        for (txin, txout) in tx.input.iter().zip(&prevouts) {
            if let Ok(script) = SpendableScript::new(txout.script_pubkey.clone()) {
                let outpoint = txin.previous_output;
                inputs.push(Utxo::new(outpoint, value_of(txout), script, None, Origin::Ordinary));
            }
        }

        let txid = tx.compute_txid();
        let fee = sum(prevouts.iter().map(value_of))
            .checked_sub(sum(tx.output.iter().map(value_of)))
            .ok_or(UtxoError::OriginalOverspends { txid })?;
        let weight = tx.weight();
        Ok(Self { txid, tx, prevouts, inputs, fee, weight, rate: fee::rate_for(fee, weight) })
    }

    /// Whether the key behind every input signed for all of it. A server can make up a transaction
    /// that spends the wallet's coins and pays somebody else.
    pub(crate) fn is_signed(&self) -> bool {
        let mut cache = SighashCache::new(&self.tx);
        (0..self.tx.input.len()).all(|index| self.check_input(&mut cache, index).is_some())
    }

    fn check_input(&self, cache: &mut SighashCache<&Transaction>, index: usize) -> Option<()> {
        let (txin, prevout) = (&self.tx.input[index], &self.prevouts[index]);
        let script = &prevout.script_pubkey;
        let kind = SpendableScript::new(script.clone()).ok()?.kind();
        if kind == UtxoScript::P2tr {
            let taproot::Signature { signature, sighash_type } =
                taproot::Signature::from_slice(txin.witness.nth(0)?).ok()?;
            if !matches!(sighash_type, TapSighashType::Default | TapSighashType::All) {
                return None;
            }
            let prevouts = Prevouts::All(&self.prevouts);
            let digest =
                cache.taproot_key_spend_signature_hash(index, &prevouts, sighash_type).ok()?;
            let message = Message::from_digest(digest.to_byte_array());
            let key = XOnlyPublicKey::from_slice(&script.as_bytes()[2..]).ok()?;
            return verification_context().verify_schnorr(&signature, &message, &key).ok();
        }
        let parts: Vec<&[u8]> = if kind == UtxoScript::P2pkh {
            let pushes = txin.script_sig.instructions().filter_map(|part| match part {
                Ok(Instruction::PushBytes(push)) => Some(push.as_bytes()),
                Ok(Instruction::Op(_)) | Err(_) => None,
            });
            pushes.collect()
        } else {
            txin.witness.iter().collect()
        };
        let [signature, key] = *parts.as_slice() else { return None };
        let signature = ecdsa::Signature::from_slice(signature).ok()?;
        let key = CompressedPublicKey::from_slice(key).ok()?;
        // Anyone can sign with a key of their own.
        if signature.sighash_type != EcdsaSighashType::All || kind.script_pubkey(&key) != *script {
            return None;
        }
        let digest = if kind == UtxoScript::P2pkh {
            let sighash_type = EcdsaSighashType::All.to_u32();
            cache.legacy_signature_hash(index, script, sighash_type).ok()?.to_byte_array()
        } else {
            let program = ScriptBuf::new_p2wpkh(&key.wpubkey_hash());
            let (value, sighash_type) = (prevout.value, EcdsaSighashType::All);
            cache.p2wpkh_signature_hash(index, &program, value, sighash_type).ok()?.to_byte_array()
        };
        key.verify(verification_context(), &Message::from_digest(digest), &signature).ok()
    }

    pub(crate) const fn txid(&self) -> Txid {
        self.txid
    }

    pub(crate) const fn tx(&self) -> &Transaction {
        &self.tx
    }

    pub(crate) fn prevouts(&self) -> &[TxOut] {
        &self.prevouts
    }

    pub(crate) fn inputs(&self) -> &[Utxo] {
        &self.inputs
    }

    pub(crate) const fn fee(&self) -> Amount {
        self.fee
    }

    pub(crate) const fn weight(&self) -> Weight {
        self.weight
    }

    pub(crate) const fn rate(&self) -> FeeRate {
        self.rate
    }

    pub(crate) fn is_replaceable(&self) -> bool {
        self.tx.input.iter().any(|txin| txin.sequence.is_rbf())
    }

    pub(crate) fn spends(&self) -> Vec<OutPoint> {
        self.tx.input.iter().map(|txin| txin.previous_output).collect()
    }

    pub(crate) fn evicted_fee(&self, descendant_fee: Amount) -> Amount {
        sum([self.fee, descendant_fee])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::{ONE_PER_VB, bitcoin_scene, sent_original};
    use crate::test_util::units;

    const FUNDED_SAT: u64 = 500_000;
    const PAID_SAT: u64 = 100_000;

    #[test]
    fn an_original_carries_the_fee_and_rate_it_actually_paid() {
        let scene = bitcoin_scene();
        let original = sent_original(&scene, Some(PAID_SAT), ONE_PER_VB, FUNDED_SAT);
        assert_eq!(original.inputs().len(), 1);
        assert_eq!(original.inputs()[0].value(), units(FUNDED_SAT));
        assert!(original.is_replaceable());
        assert_eq!(original.fee(), units(141));
        assert_eq!(original.rate(), ONE_PER_VB);
    }

    #[test]
    fn an_original_whose_funding_is_missing_is_refused() {
        let scene = bitcoin_scene();
        let original = sent_original(&scene, Some(PAID_SAT), ONE_PER_VB, FUNDED_SAT);
        assert!(matches!(
            Original::new(original.tx().clone(), &[]),
            Err(UtxoError::MissingPrevout { index: 0 })
        ));
    }
}
