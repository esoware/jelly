use std::borrow::Borrow;
use std::collections::HashSet;

use bitcoin::hashes::Hash as _;
use bitcoin::script::Instruction;
use bitcoin::secp256k1::{Message, XOnlyPublicKey};
use bitcoin::sighash::{EcdsaSighashType, Prevouts, SighashCache, TapSighashType};
use bitcoin::{
    CompressedPublicKey, OutPoint, Script, ScriptBuf, Transaction, TxIn, TxOut, Txid, Weight,
    ecdsa, taproot,
};
use jelly_core::{Amount, FeeRate};
use jelly_keypair::verification_context;

use crate::error::UtxoError;
use crate::fee;
use crate::prevout::PrevoutMap;
use crate::script::{SpendableScript, UtxoScript, script_kind_of};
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
        let txids: Vec<Txid> = funding.iter().map(Transaction::compute_txid).collect();
        let known = PrevoutMap::index(txids.iter().zip(funding));
        let prevout = |(index, txin): (usize, &TxIn)| {
            known.get(txin.previous_output).cloned().ok_or(UtxoError::MissingPrevout { index })
        };
        let prevouts = tx.input.iter().enumerate().map(prevout).collect::<Result<_, _>>()?;
        Self::over(tx, prevouts)
    }

    /// `prevouts` in input order.
    pub(crate) fn over(tx: Transaction, prevouts: Vec<TxOut>) -> Result<Self, UtxoError> {
        let txid = tx.compute_txid();
        // No node takes one that names a coin twice, and its value would count twice here.
        let spent: HashSet<OutPoint> = tx.input.iter().map(|txin| txin.previous_output).collect();
        if spent.len() < tx.input.len() {
            return Err(UtxoError::OriginalOverspends { txid });
        }
        let mut inputs = Vec::with_capacity(tx.input.len());
        for (txin, txout) in tx.input.iter().zip(&prevouts) {
            if let Ok(script) = SpendableScript::new(txout.script_pubkey.clone()) {
                let outpoint = txin.previous_output;
                inputs.push(Utxo::new(outpoint, value_of(txout), script, None, Origin::Ordinary));
            }
        }

        let fee = sum(prevouts.iter().map(value_of))
            .checked_sub(sum(tx.output.iter().map(value_of)))
            .ok_or(UtxoError::OriginalOverspends { txid })?;
        let weight = tx.weight();
        Ok(Self { txid, tx, prevouts, inputs, fee, weight, rate: fee::rate_for(fee, weight) })
    }

    /// Whether the key behind every own input signed for all of it. A server can make up a
    /// transaction that spends the wallet's coins and pays somebody else, or pad one to weigh more.
    pub(crate) fn is_signed(&self, is_own: impl Fn(&Script) -> bool) -> bool {
        let signed = signatures(&self.tx, &self.prevouts);
        let mut spent = signed.iter().zip(&self.prevouts);
        spent.all(|(covers_all, txout)| *covers_all == Some(true) || !is_own(&txout.script_pubkey))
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

/// By input, whether the key behind it signed, and if so, whether for all of `tx`.
///
/// `prevouts` in input order. Bitcoin Cash's signatures don't count.
pub(crate) fn signatures<T: Borrow<TxOut>>(tx: &Transaction, prevouts: &[T]) -> Vec<Option<bool>> {
    let mut cache = SighashCache::new(tx);
    (0..).zip(&tx.input).map(|(index, txin)| signature(&mut cache, index, txin, prevouts)).collect()
}

fn signature<T: Borrow<TxOut>>(
    cache: &mut SighashCache<&Transaction>,
    index: usize,
    txin: &TxIn,
    prevouts: &[T],
) -> Option<bool> {
    let TxOut { value, script_pubkey: ref script } = *prevouts[index].borrow();
    let kind = script_kind_of(script)?;
    let pushes = txin.script_sig.instructions().map(|part| match part {
        Ok(Instruction::PushBytes(push)) => Some(push.as_bytes()),
        Ok(Instruction::Op(_)) | Err(_) => None,
    });
    let pushes: Vec<&[u8]> = pushes.collect::<Option<_>>()?;
    let witness: Vec<&[u8]> = txin.witness.iter().collect();
    // The signature leaves the other part out, so a server could pad it, and fees follow the size.
    let (parts, other) =
        if kind == UtxoScript::P2pkh { (pushes, witness) } else { (witness, pushes) };
    if kind == UtxoScript::P2tr {
        let ([signature], []) = (parts.as_slice(), other.as_slice()) else { return None };
        // BIP-341 refuses a type byte of zero.
        if signature.len() == 65 && signature[64] == 0 {
            return None;
        }
        let taproot::Signature { signature, sighash_type } =
            taproot::Signature::from_slice(signature).ok()?;
        let digest = cache
            .taproot_key_spend_signature_hash(index, &Prevouts::All(prevouts), sighash_type)
            .ok()?;
        let message = Message::from_digest(digest.to_byte_array());
        let key = XOnlyPublicKey::from_slice(&script.as_bytes()[2..]).ok()?;
        verification_context().verify_schnorr(&signature, &message, &key).ok()?;
        return Some(matches!(sighash_type, TapSighashType::Default | TapSighashType::All));
    }
    let [signature, key] = *parts.as_slice() else { return None };
    let signature = ecdsa::Signature::from_slice(signature).ok()?;
    let sighash_type = signature.sighash_type;
    let key = CompressedPublicKey::from_slice(key).ok()?;
    // Anyone can sign with a key of their own.
    if kind.script_pubkey(&key) != *script {
        return None;
    }
    let program = ScriptBuf::new_p2wpkh(&key.wpubkey_hash());
    let redeem_script = (kind == UtxoScript::P2shP2wpkh).then_some(program.as_bytes());
    if other != redeem_script.as_slice() {
        return None;
    }
    let digest = if kind == UtxoScript::P2pkh {
        cache.legacy_signature_hash(index, script, sighash_type.to_u32()).ok()?.to_byte_array()
    } else {
        cache.p2wpkh_signature_hash(index, &program, value, sighash_type).ok()?.to_byte_array()
    };
    key.verify(verification_context(), &Message::from_digest(digest), &signature).ok()?;
    Some(sighash_type == EcdsaSighashType::All)
}

#[cfg(test)]
mod tests {
    use bitcoin::consensus::deserialize;
    use bitcoin::key::TapTweak as _;
    use bitcoin::opcodes::all::OP_NOP;
    use bitcoin::script::PushBytes;
    use bitcoin::secp256k1::{Keypair, SecretKey};
    use bitcoin::{PublicKey, Sequence, WScriptHash, Witness};
    use jelly_keypair::signing_context;
    use serde::Deserialize;

    use super::*;
    use crate::fixtures::{BITCOIN, DOGECOIN, ONE_PER_VB, bitcoin_scene, sent_original};
    use crate::test_util::{
        TestKey, signed_by, test_key, tx_paying, tx_spending, tx_spending_each, units,
    };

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

    #[test]
    fn bug_an_original_that_names_a_coin_twice_never_counts_it_twice() {
        let scene = bitcoin_scene();
        let funding = tx_paying(&[(scene.ours.script_pubkey(), FUNDED_SAT)]);
        let coin = OutPoint { txid: funding.compute_txid(), vout: 0 };
        let outputs = [(scene.theirs.script_pubkey(), PAID_SAT)];
        let original = Original::new(tx_spending_each(&[coin, coin], &outputs), &[funding]);
        assert!(
            matches!(original, Err(UtxoError::OriginalOverspends { .. })),
            "no node takes it, and it claims to pay {:?}",
            original.map(|original| original.fee())
        );
    }

    fn ours(kind: UtxoScript) -> TestKey {
        test_key(&BITCOIN, kind.into(), 1)
    }

    fn outputs() -> [(ScriptBuf, u64); 2] {
        let theirs = test_key(&BITCOIN, UtxoScript::P2wpkh.into(), 2).script_pubkey();
        [(theirs.clone(), 60_000), (theirs, 30_000)]
    }

    fn redirected(tx: &Transaction) -> Transaction {
        let mut forged = tx.clone();
        forged.output[0].script_pubkey = ScriptBuf::new_op_return([1u8]);
        forged
    }

    /// Puts what `key` signs into input `index`, whichever key the output it spends pays.
    fn sign_as(
        tx: &mut Transaction,
        index: usize,
        key: &TestKey,
        prevouts: &[TxOut],
        sighash_type: EcdsaSighashType,
    ) {
        let secret =
            key.material().with_bytes(|secret| SecretKey::from_slice(secret).expect("a scalar"));
        let keypair = Keypair::from_secret_key(signing_context(), &secret);
        let public = CompressedPublicKey(keypair.public_key());
        let program = ScriptBuf::new_p2wpkh(&public.wpubkey_hash());
        let unsigned = tx.clone();
        let mut cache = SighashCache::new(&unsigned);
        let TxOut { value, script_pubkey: ref script } = prevouts[index];
        let kind = SpendableScript::new(script.clone()).unwrap().kind();
        let sign = |digest: [u8; 32]| ecdsa::Signature {
            signature: signing_context().sign_ecdsa(&Message::from_digest(digest), &secret),
            sighash_type,
        };
        let txin = &mut tx.input[index];
        match kind {
            UtxoScript::P2tr => {
                let sighash_type = TapSighashType::from(sighash_type);
                let digest = cache
                    .taproot_key_spend_signature_hash(index, &Prevouts::All(prevouts), sighash_type)
                    .unwrap();
                let tweaked = keypair.tap_tweak(verification_context(), None).to_keypair();
                let message = Message::from_digest(digest.to_byte_array());
                let signature = signing_context().sign_schnorr_no_aux_rand(&message, &tweaked);
                txin.witness =
                    Witness::p2tr_key_spend(&taproot::Signature { signature, sighash_type });
            }
            UtxoScript::P2wpkh | UtxoScript::P2shP2wpkh => {
                let digest =
                    cache.p2wpkh_signature_hash(index, &program, value, sighash_type).unwrap();
                txin.witness = Witness::p2wpkh(&sign(digest.to_byte_array()), &public.0);
                if kind == UtxoScript::P2shP2wpkh {
                    let redeem = <&PushBytes>::try_from(program.as_bytes()).unwrap();
                    txin.script_sig = ScriptBuf::builder().push_slice(redeem).into_script();
                }
            }
            UtxoScript::P2pkh => {
                let digest =
                    cache.legacy_signature_hash(index, script, sighash_type.to_u32()).unwrap();
                txin.script_sig = ScriptBuf::builder()
                    .push_slice(sign(digest.to_byte_array()).serialize())
                    .push_key(&PublicKey::from(public))
                    .into_script();
            }
        }
    }

    #[test]
    fn a_spend_jelly_signed_passes_and_any_change_to_it_fails() {
        for kind in UtxoScript::ALL {
            let ours = ours(kind);
            let funding = tx_paying(&[(ours.script_pubkey(), FUNDED_SAT)]);
            let unsigned = tx_spending(&funding, 0, &outputs());
            let signed = signed_by(&BITCOIN, &[&ours], &[&funding], unsigned.clone());
            let altered = |alter: &dyn Fn(&mut Transaction)| {
                let mut tx = signed.clone();
                alter(&mut tx);
                tx
            };
            let script = signed.input[0].script_sig.to_bytes();
            let with_script = |bytes: Vec<u8>| {
                altered(&|tx| tx.input[0].script_sig = ScriptBuf::from(bytes.clone()))
            };
            let mut damaged = vec![
                ("another recipient", redirected(&signed)),
                ("another amount", altered(&|tx| tx.output[1].value += bitcoin::Amount::ONE_SAT)),
                ("another sequence", altered(&|tx| tx.input[0].sequence = Sequence::MAX)),
                ("no witness or script", unsigned),
                ("a padded witness", altered(&|tx| tx.input[0].witness.push([0; 100]))),
                ("an empty witness item", altered(&|tx| tx.input[0].witness.push([]))),
                ("an annex", altered(&|tx| tx.input[0].witness.push([0x50, 1]))),
                ("another opcode", with_script([&script[..], &[OP_NOP.to_u8()]].concat())),
                ("an earlier push", with_script([&[1, 1], &script[..]].concat())),
            ];
            for position in 0..script.len() {
                let mut flipped = script.clone();
                flipped[position] ^= 1;
                damaged.push(("a flipped script bit", with_script(flipped)));
            }
            let items = signed.input[0].witness.to_vec();
            for (item, bytes) in items.iter().enumerate() {
                for position in 0..bytes.len() {
                    let mut flipped = items.clone();
                    flipped[item][position] ^= 1;
                    let witness = Witness::from_slice(&flipped);
                    damaged.push((
                        "a flipped witness bit",
                        altered(&|tx| tx.input[0].witness = witness.clone()),
                    ));
                }
            }
            assert_eq!(signatures(&signed, &funding.output), [Some(true)], "{kind:?}");
            for (damage, tx) in &damaged {
                assert_ne!(signatures(tx, &funding.output), [Some(true)], "{kind:?}: {damage}");
            }
        }
    }

    #[test]
    fn a_dogecoin_spend_passes_and_a_redirected_one_fails() {
        let ours = test_key(&DOGECOIN, UtxoScript::P2pkh.into(), 1);
        let funding = tx_paying(&[(ours.script_pubkey(), FUNDED_SAT)]);
        let unsigned = tx_spending(&funding, 0, &outputs());
        let tx = signed_by(&DOGECOIN, &[&ours], &[&funding], unsigned);
        assert_eq!(signatures(&tx, &funding.output), [Some(true)]);
        assert_eq!(signatures(&redirected(&tx), &funding.output), [None]);
    }

    #[test]
    fn a_signature_only_counts_from_the_key_the_spent_script_pays() {
        for kind in UtxoScript::ALL {
            let ours = ours(kind);
            let attacker = test_key(&BITCOIN, kind.into(), 66);
            let funding = tx_paying(&[(ours.script_pubkey(), FUNDED_SAT)]);
            let mut tx = tx_spending(&funding, 0, &outputs());
            for (key, expected) in [(&attacker, None), (&ours, Some(true))] {
                sign_as(&mut tx, 0, key, &funding.output, EcdsaSighashType::All);
                assert_eq!(signatures(&tx, &funding.output), [expected], "{kind:?}");
            }
        }
    }

    #[test]
    fn only_a_signature_over_every_output_backs_a_replacement() {
        for kind in UtxoScript::ALL {
            let ours = ours(kind);
            let funding = tx_paying(&[(ours.script_pubkey(), FUNDED_SAT)]);
            for sighash_type in [
                EcdsaSighashType::All,
                EcdsaSighashType::None,
                EcdsaSighashType::Single,
                EcdsaSighashType::AllPlusAnyoneCanPay,
                EcdsaSighashType::NonePlusAnyoneCanPay,
                EcdsaSighashType::SinglePlusAnyoneCanPay,
            ] {
                let mut tx = tx_spending(&funding, 0, &outputs());
                sign_as(&mut tx, 0, &ours, &funding.output, sighash_type);
                let is_whole = sighash_type == EcdsaSighashType::All;
                let signed = signatures(&tx, &funding.output);
                assert_eq!(signed, [Some(is_whole)], "{kind:?} {sighash_type}");

                let has_free_outputs = matches!(
                    sighash_type,
                    EcdsaSighashType::None | EcdsaSighashType::NonePlusAnyoneCanPay
                );
                let forged = signatures(&redirected(&tx), &funding.output);
                assert_eq!(forged, [has_free_outputs.then_some(false)], "{kind:?} {sighash_type}");
            }
        }
    }

    #[test]
    fn a_taproot_signature_that_names_the_default_sighash_type_is_refused() {
        let ours = ours(UtxoScript::P2tr);
        let funding = tx_paying(&[(ours.script_pubkey(), FUNDED_SAT)]);
        let unsigned = tx_spending(&funding, 0, &outputs());
        let mut named = signed_by(&BITCOIN, &[&ours], &[&funding], unsigned);
        let signature = [named.input[0].witness.nth(0).unwrap(), &[0]].concat();
        named.input[0].witness = Witness::from_slice(&[signature]);
        let signed = signatures(&named, &funding.output);
        assert_eq!(signed, [None], "BIP-341 refuses a zero sighash byte");
    }

    /// The stranger's script is one Jelly can't spend, and its witness is never judged.
    #[test]
    fn an_input_beside_a_strangers_is_judged_by_its_own_signature() {
        let stranger = ScriptBuf::new_p2wsh(&WScriptHash::hash(&[0x51]));
        for kind in UtxoScript::ALL {
            let ours = ours(kind);
            let foreign_funding =
                tx_paying(&[(stranger.clone(), FUNDED_SAT), (stranger.clone(), FUNDED_SAT)]);
            let own_funding = tx_paying(&[(ours.script_pubkey(), FUNDED_SAT)]);
            let funding = [&foreign_funding, &own_funding];
            let spent = funding.map(|tx| OutPoint { txid: tx.compute_txid(), vout: 0 });
            let prevouts = funding.map(|tx| tx.output[0].clone());
            for sighash_type in [EcdsaSighashType::All, EcdsaSighashType::AllPlusAnyoneCanPay] {
                let mut tx = tx_spending_each(&spent, &outputs());
                tx.input[0].witness = Witness::from_slice(&[[0x51]]);
                sign_as(&mut tx, 1, &ours, &prevouts, sighash_type);
                let is_whole = sighash_type == EcdsaSighashType::All;
                assert_eq!(signatures(&tx, &prevouts), [None, Some(is_whole)], "{kind:?}");
                assert_eq!(signatures(&redirected(&tx), &prevouts), [None, None], "{kind:?}");
            }
        }
    }

    const ELECTRUM: &str = include_str!("../tests/vectors/electrum_mixed_inputs.json");

    #[derive(Deserialize)]
    struct Signed {
        txid: String,
        tx: String,
        spent: Vec<SpentOutput>,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct SpentOutput {
        value: u64,
        script_pubkey: String,
    }

    #[test]
    fn what_electrum_signed_passes_and_binds_the_same_values_and_scripts() {
        let vector: Signed = serde_json::from_str(ELECTRUM).unwrap();
        let tx: Transaction = deserialize(&hex::decode(&vector.tx).unwrap()).unwrap();
        assert_eq!(tx.compute_txid().to_string(), vector.txid);
        let spent: Vec<TxOut> = vector
            .spent
            .iter()
            .map(|output| TxOut {
                value: bitcoin::Amount::from_sat(output.value),
                script_pubkey: ScriptBuf::from(hex::decode(&output.script_pubkey).unwrap()),
            })
            .collect();
        assert_eq!(signatures(&tx, &spent), [Some(true); 3]);
        for (index, kind) in
            [UtxoScript::P2wpkh, UtxoScript::P2shP2wpkh, UtxoScript::P2pkh].iter().enumerate()
        {
            let script = SpendableScript::new(spent[index].script_pubkey.clone()).unwrap();
            assert_eq!(script.kind(), *kind);
            let mut revalued = spent.clone();
            revalued[index].value += bitcoin::Amount::ONE_SAT;
            let is_unbound = *kind == UtxoScript::P2pkh;
            let expected = is_unbound.then_some(true);
            assert_eq!(signatures(&tx, &revalued)[index], expected, "{kind:?}");
            let mut readdressed = spent.clone();
            let mut bytes = readdressed[index].script_pubkey.to_bytes();
            bytes[10] ^= 1;
            readdressed[index].script_pubkey = ScriptBuf::from(bytes);
            assert_eq!(signatures(&tx, &readdressed)[index], None, "{kind:?}");
        }
    }
}
