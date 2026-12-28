//! An input of the kinds Jelly spends holds one signature and at most one key. Comparing it with
//! the exact bytes those make needs no script interpreter and leaves no room for padding.

use bitcoin::hashes::Hash as _;
use bitcoin::script::{Instruction, PushBytes};
use bitcoin::secp256k1::{Message, XOnlyPublicKey};
use bitcoin::sighash::{Prevouts, SighashCache, TapSighashType};
use bitcoin::{
    CompressedPublicKey, PublicKey, Script, ScriptBuf, Transaction, TxOut, Witness, ecdsa, taproot,
};
use jelly_keypair::verification_context;

use crate::prevout::PrevoutMap;
use crate::script::{SpendableScript, UtxoScript};

/// What a signature has to commit to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Commitment {
    /// Every input and output, as Jelly's own signatures do.
    Whole,
    /// Whatever its sighash type says. Another wallet on the same seed can use any of them.
    Any,
}

/// Whether the key behind each of `own_scripts` that `tx` spends signed for it.
///
/// False for a taproot signature that commits to an output `prevouts` lacks. Doesn't know the
/// signatures of Bitcoin Cash.
pub(crate) fn is_signed(
    tx: &Transaction,
    prevouts: &PrevoutMap,
    own_scripts: &[&Script],
    commitment: Commitment,
) -> bool {
    let spent: Vec<Option<&TxOut>> =
        tx.input.iter().map(|txin| prevouts.get(txin.previous_output)).collect();
    let all: Option<Vec<&TxOut>> = spent.iter().copied().collect();
    let mut cache = SighashCache::new(tx);
    // Stops at the first bad one, since a legacy digest hashes the whole transaction.
    spent.iter().enumerate().all(|(index, txout)| {
        let Some(txout) = txout.filter(|txout| own_scripts.contains(&&*txout.script_pubkey)) else {
            return true;
        };
        let prevouts = all.as_deref().map_or(Prevouts::One(index, txout), Prevouts::All);
        match signed_type(&mut cache, tx, index, txout, &prevouts) {
            Some(TapSighashType::Default | TapSighashType::All) => true,
            Some(_) => commitment == Commitment::Any,
            None => false,
        }
    })
}

/// Whether another server can have a better copy, since the txid doesn't cover the witness that signs
/// for one of `own_scripts`.
pub(crate) fn is_signed_by_witness(
    tx: &Transaction,
    prevouts: &PrevoutMap,
    own_scripts: &[&Script],
) -> bool {
    let spent = tx.input.iter().filter_map(|txin| prevouts.get(txin.previous_output));
    let mut spent = spent.map(|txout| txout.script_pubkey.as_script());
    spent.any(|script| own_scripts.contains(&script) && !script.is_p2pkh())
}

/// The sighash type of the signature, when the key that `spent` pays made it.
fn signed_type(
    cache: &mut SighashCache<&Transaction>,
    tx: &Transaction,
    index: usize,
    spent: &TxOut,
    prevouts: &Prevouts<'_, &TxOut>,
) -> Option<TapSighashType> {
    let txin = &tx.input[index];
    let kind = SpendableScript::new(spent.script_pubkey.clone()).ok()?.kind();
    let (signature, key, digest, is_exact) = match kind {
        UtxoScript::P2tr => {
            let signature = taproot::Signature::from_slice(txin.witness.nth(0)?).ok()?;
            let sighash_type = signature.sighash_type;
            let digest =
                cache.taproot_key_spend_signature_hash(index, prevouts, sighash_type).ok()?;
            let message = Message::from_digest(digest.to_byte_array());
            let output_key =
                XOnlyPublicKey::from_slice(&spent.script_pubkey.as_bytes()[2..]).ok()?;
            let is_exact =
                txin.script_sig.is_empty() && txin.witness == Witness::p2tr_key_spend(&signature);
            let is_valid = is_exact
                && verification_context()
                    .verify_schnorr(&signature.signature, &message, &output_key)
                    .is_ok();
            return is_valid.then_some(sighash_type);
        }
        UtxoScript::P2wpkh | UtxoScript::P2shP2wpkh => {
            let (signature, key) = signature_and_key(txin.witness.iter())?;
            let program = ScriptBuf::new_p2wpkh(&key.wpubkey_hash());
            let digest = cache
                .p2wpkh_signature_hash(index, &program, spent.value, signature.sighash_type)
                .ok()?;
            let script_sig = if kind == UtxoScript::P2shP2wpkh {
                let redeem = <&PushBytes>::try_from(program.as_bytes()).ok()?;
                ScriptBuf::builder().push_slice(redeem).into_script()
            } else {
                ScriptBuf::new()
            };
            let is_exact = txin.script_sig == script_sig
                && txin.witness == Witness::p2wpkh(&signature, &key.0);
            (signature, key, digest.to_byte_array(), is_exact)
        }
        UtxoScript::P2pkh => {
            let pushes =
                txin.script_sig.instructions().map_while(|instruction| match instruction {
                    Ok(Instruction::PushBytes(push)) => Some(push.as_bytes()),
                    Ok(Instruction::Op(_)) | Err(_) => None,
                });
            let (signature, key) = signature_and_key(pushes)?;
            let digest = cache
                .legacy_signature_hash(index, &spent.script_pubkey, signature.sighash_type.to_u32())
                .ok()?;
            let script_sig = ScriptBuf::builder()
                .push_slice(signature.serialize())
                .push_key(&PublicKey::from(key))
                .into_script();
            let is_exact = txin.script_sig == script_sig && txin.witness.is_empty();
            (signature, key, digest.to_byte_array(), is_exact)
        }
    };
    // Anyone can make a valid signature with a key of their own.
    let is_bound = kind.script_pubkey(&key) == spent.script_pubkey;
    let is_valid = is_exact
        && is_bound
        && key.verify(verification_context(), &Message::from_digest(digest), &signature).is_ok();
    is_valid.then(|| signature.sighash_type.into())
}

fn signature_and_key<'a>(
    mut parts: impl Iterator<Item = &'a [u8]>,
) -> Option<(ecdsa::Signature, CompressedPublicKey)> {
    let signature = ecdsa::Signature::from_slice(parts.next()?).ok()?;
    let key = CompressedPublicKey::from_slice(parts.next()?).ok()?;
    Some((signature, key))
}

#[cfg(test)]
mod tests {
    use bitcoin::consensus::deserialize;
    use bitcoin::key::TapTweak as _;
    use bitcoin::opcodes::all::OP_NOP;
    use bitcoin::secp256k1::{Keypair, SecretKey};
    use bitcoin::sighash::EcdsaSighashType;
    use bitcoin::{OutPoint, WScriptHash};
    use jelly_keypair::signing_context;
    use serde::Deserialize;

    use super::*;
    use crate::fixtures::{BITCOIN, DOGECOIN};
    use crate::test_util::{
        TestKey, signed_by, test_key, tx_paying, tx_spending, tx_spending_each,
    };

    const FUNDED_SAT: u64 = 100_000;
    const BOTH: [Commitment; 2] = [Commitment::Whole, Commitment::Any];

    const SIGHASH_TYPES: [EcdsaSighashType; 6] = [
        EcdsaSighashType::All,
        EcdsaSighashType::None,
        EcdsaSighashType::Single,
        EcdsaSighashType::AllPlusAnyoneCanPay,
        EcdsaSighashType::NonePlusAnyoneCanPay,
        EcdsaSighashType::SinglePlusAnyoneCanPay,
    ];

    fn ours(kind: UtxoScript) -> TestKey {
        test_key(&BITCOIN, kind.into(), 1)
    }

    fn theirs() -> ScriptBuf {
        test_key(&BITCOIN, UtxoScript::P2wpkh.into(), 2).script_pubkey()
    }

    fn outputs() -> [(ScriptBuf, u64); 2] {
        [(theirs(), 60_000), (theirs(), 30_000)]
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
        let kind = SpendableScript::new(prevouts[index].script_pubkey.clone()).unwrap().kind();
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
                let value = prevouts[index].value;
                let digest =
                    cache.p2wpkh_signature_hash(index, &program, value, sighash_type).unwrap();
                txin.witness = Witness::p2wpkh(&sign(digest.to_byte_array()), &public.0);
                if kind == UtxoScript::P2shP2wpkh {
                    let redeem = <&PushBytes>::try_from(program.as_bytes()).unwrap();
                    txin.script_sig = ScriptBuf::builder().push_slice(redeem).into_script();
                }
            }
            UtxoScript::P2pkh => {
                let code = &prevouts[index].script_pubkey;
                let digest =
                    cache.legacy_signature_hash(index, code, sighash_type.to_u32()).unwrap();
                txin.script_sig = ScriptBuf::builder()
                    .push_slice(sign(digest.to_byte_array()).serialize())
                    .push_key(&PublicKey::from(public))
                    .into_script();
            }
        }
    }

    struct Spend {
        tx: Transaction,
        prevouts: PrevoutMap,
        own_script: ScriptBuf,
    }

    impl Spend {
        fn by_jelly(kind: UtxoScript) -> Self {
            let ours = ours(kind);
            let funding = tx_paying(&[(ours.script_pubkey(), FUNDED_SAT)]);
            let unsigned = tx_spending(&funding, 0, &outputs());
            Self {
                tx: signed_by(&BITCOIN, &[&ours], &[&funding], unsigned),
                prevouts: PrevoutMap::index([&funding]),
                own_script: ours.script_pubkey(),
            }
        }

        fn is_signed(&self, tx: &Transaction, commitment: Commitment) -> bool {
            is_signed(tx, &self.prevouts, &[&self.own_script], commitment)
        }
    }

    #[test]
    fn a_spend_jelly_signed_passes_and_any_change_to_it_fails() {
        for kind in UtxoScript::ALL {
            let spend = Spend::by_jelly(kind);
            let txin = &spend.tx.input[0];
            let altered = |alter: &dyn Fn(&mut Transaction)| {
                let mut tx = spend.tx.clone();
                alter(&mut tx);
                tx
            };
            let mut damaged = vec![
                ("another recipient", redirected(&spend.tx)),
                ("another amount", altered(&|tx| tx.output[1].value += bitcoin::Amount::ONE_SAT)),
                ("another sequence", altered(&|tx| tx.input[0].sequence = bitcoin::Sequence::MAX)),
                (
                    "no witness or script",
                    altered(&|tx| {
                        tx.input[0].witness = Witness::new();
                        tx.input[0].script_sig = ScriptBuf::new();
                    }),
                ),
                ("a padded witness", altered(&|tx| tx.input[0].witness.push([0; 100]))),
                ("an empty witness item", altered(&|tx| tx.input[0].witness.push([]))),
                ("an annex", altered(&|tx| tx.input[0].witness.push([0x50, 1]))),
                (
                    "another opcode",
                    altered(&|tx| {
                        tx.input[0].script_sig = ScriptBuf::from(
                            [txin.script_sig.as_bytes(), &[OP_NOP.to_u8()]].concat(),
                        );
                    }),
                ),
                (
                    "an earlier push",
                    altered(&|tx| {
                        tx.input[0].script_sig =
                            ScriptBuf::from([&[1, 1], txin.script_sig.as_bytes()].concat());
                    }),
                ),
            ];
            for position in 0..txin.script_sig.len() {
                damaged.push((
                    "a flipped script bit",
                    altered(&|tx| {
                        let mut bytes = txin.script_sig.to_bytes();
                        bytes[position] ^= 1;
                        tx.input[0].script_sig = ScriptBuf::from(bytes);
                    }),
                ));
            }
            let items = txin.witness.to_vec();
            for (item, bytes) in items.iter().enumerate() {
                for position in 0..bytes.len() {
                    let mut flipped = items.clone();
                    flipped[item][position] ^= 1;
                    damaged.push((
                        "a flipped witness bit",
                        altered(&|tx| {
                            tx.input[0].witness = Witness::from_slice(&flipped);
                        }),
                    ));
                }
            }
            for commitment in BOTH {
                assert!(spend.is_signed(&spend.tx, commitment), "{kind:?} {commitment:?}");
                for (damage, tx) in &damaged {
                    assert!(!spend.is_signed(tx, commitment), "{kind:?} {commitment:?}: {damage}");
                }
            }
        }
    }

    #[test]
    fn a_dogecoin_spend_passes_and_a_redirected_one_fails() {
        let ours = test_key(&DOGECOIN, UtxoScript::P2pkh.into(), 1);
        let funding = tx_paying(&[(ours.script_pubkey(), FUNDED_SAT)]);
        let unsigned = tx_spending(&funding, 0, &outputs());
        let tx = signed_by(&DOGECOIN, &[&ours], &[&funding], unsigned);
        let prevouts = PrevoutMap::index([&funding]);
        for commitment in BOTH {
            assert!(is_signed(&tx, &prevouts, &[&ours.script_pubkey()], commitment));
            let forged = redirected(&tx);
            assert!(!is_signed(&forged, &prevouts, &[&ours.script_pubkey()], commitment));
        }
    }

    #[test]
    fn a_signature_only_counts_from_the_key_the_spent_script_pays() {
        for kind in UtxoScript::ALL {
            let ours = ours(kind);
            let attacker = test_key(&BITCOIN, kind.into(), 66);
            let funding = tx_paying(&[(ours.script_pubkey(), FUNDED_SAT)]);
            let prevouts = PrevoutMap::index([&funding]);
            let mut tx = tx_spending(&funding, 0, &outputs());
            for commitment in BOTH {
                for (key, should_pass) in [(&attacker, false), (&ours, true)] {
                    sign_as(&mut tx, 0, key, &funding.output, EcdsaSighashType::All);
                    assert_eq!(
                        is_signed(&tx, &prevouts, &[&ours.script_pubkey()], commitment),
                        should_pass,
                        "{kind:?} {commitment:?}: the key beside a signature proves nothing alone"
                    );
                }
            }
        }
    }

    #[test]
    fn only_a_signature_over_every_output_backs_a_replacement() {
        for kind in UtxoScript::ALL {
            let ours = ours(kind);
            let funding = tx_paying(&[(ours.script_pubkey(), FUNDED_SAT)]);
            let prevouts = PrevoutMap::index([&funding]);
            for sighash_type in SIGHASH_TYPES {
                let mut tx = tx_spending(&funding, 0, &outputs());
                sign_as(&mut tx, 0, &ours, &funding.output, sighash_type);
                let check = |tx: &Transaction, commitment| {
                    is_signed(tx, &prevouts, &[&ours.script_pubkey()], commitment)
                };
                let is_whole = sighash_type == EcdsaSighashType::All;
                assert!(check(&tx, Commitment::Any), "{kind:?} {sighash_type}");
                assert_eq!(check(&tx, Commitment::Whole), is_whole, "{kind:?} {sighash_type}");

                let has_free_outputs = matches!(
                    sighash_type,
                    EcdsaSighashType::None | EcdsaSighashType::NonePlusAnyoneCanPay
                );
                let forged = redirected(&tx);
                assert_eq!(check(&forged, Commitment::Any), has_free_outputs, "{sighash_type}");
                assert!(!check(&forged, Commitment::Whole), "{kind:?} {sighash_type}");
            }
        }
    }

    #[test]
    fn a_taproot_signature_that_names_the_default_sighash_type_is_refused() {
        let spend = Spend::by_jelly(UtxoScript::P2tr);
        let mut named = spend.tx.clone();
        let mut signature = named.input[0].witness.nth(0).unwrap().to_vec();
        signature.push(0);
        named.input[0].witness = Witness::from_slice(&[signature]);
        for commitment in BOTH {
            assert!(!spend.is_signed(&named, commitment), "BIP-341 refuses a zero sighash byte");
        }
    }

    /// The stranger's script is one Jelly can't spend, and its witness is never judged.
    #[test]
    fn an_input_beside_a_strangers_is_judged_by_its_own_signature() {
        let stranger = ScriptBuf::new_p2wsh(&WScriptHash::hash(&[0x51]));
        for kind in UtxoScript::ALL {
            let ours = ours(kind);
            let own_funding = tx_paying(&[(ours.script_pubkey(), FUNDED_SAT)]);
            let foreign_funding =
                tx_paying(&[(stranger.clone(), FUNDED_SAT), (stranger.clone(), FUNDED_SAT)]);
            let spent = [&foreign_funding, &own_funding]
                .map(|tx| OutPoint { txid: tx.compute_txid(), vout: 0 });
            let spent_outputs = [&foreign_funding, &own_funding].map(|tx| tx.output[0].clone());
            for sighash_type in [EcdsaSighashType::All, EcdsaSighashType::AllPlusAnyoneCanPay] {
                let mut tx = tx_spending_each(&spent, &outputs());
                tx.input[0].witness = Witness::from_slice(&[[0x51]]);
                sign_as(&mut tx, 1, &ours, &spent_outputs, sighash_type);
                let check = |tx: &Transaction, prevouts: &PrevoutMap| {
                    is_signed(tx, prevouts, &[&ours.script_pubkey()], Commitment::Any)
                };

                let known = PrevoutMap::index([&foreign_funding, &own_funding]);
                assert!(check(&tx, &known), "{kind:?} {sighash_type}");
                assert!(!check(&redirected(&tx), &known), "{kind:?} {sighash_type}");

                let is_judgeable =
                    kind != UtxoScript::P2tr || sighash_type != EcdsaSighashType::All;
                let unserved = PrevoutMap::index([&own_funding]);
                assert_eq!(
                    check(&tx, &unserved),
                    is_judgeable,
                    "{kind:?} {sighash_type}: only taproot commits to the stranger's output"
                );
                assert!(!check(&redirected(&tx), &unserved), "{kind:?} {sighash_type}");
            }
        }
    }

    #[test]
    fn a_transaction_that_spends_nothing_of_ours_is_never_judged() {
        let spend = Spend::by_jelly(UtxoScript::P2wpkh);
        let forged = redirected(&spend.tx);
        for commitment in BOTH {
            assert!(is_signed(&forged, &spend.prevouts, &[&theirs()], commitment));
            assert!(is_signed(&forged, &PrevoutMap::default(), &[&spend.own_script], commitment));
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
        let kinds: Vec<UtxoScript> = spent
            .iter()
            .map(|txout| SpendableScript::new(txout.script_pubkey.clone()).unwrap().kind())
            .collect();
        assert_eq!(kinds, [UtxoScript::P2wpkh, UtxoScript::P2shP2wpkh, UtxoScript::P2pkh]);

        let outpoints = tx.input.iter().map(|txin| txin.previous_output);
        let check = |spent: &[TxOut], index: usize| {
            let prevouts = PrevoutMap::of(outpoints.clone().zip(spent.iter().cloned()));
            let own_script = &spent[index].script_pubkey;
            is_signed(&tx, &prevouts, &[own_script.as_script()], Commitment::Whole)
        };
        for (index, kind) in kinds.iter().enumerate() {
            assert!(check(&spent, index), "{kind:?}");
            let mut revalued = spent.clone();
            revalued[index].value += bitcoin::Amount::ONE_SAT;
            assert_eq!(check(&revalued, index), *kind == UtxoScript::P2pkh, "{kind:?}");
            let mut readdressed = spent.clone();
            let mut bytes = readdressed[index].script_pubkey.to_bytes();
            bytes[10] ^= 1;
            readdressed[index].script_pubkey = ScriptBuf::from(bytes);
            assert!(!check(&readdressed, index), "{kind:?}");
        }
    }

    #[test]
    fn only_a_signature_in_a_witness_can_be_damaged() {
        for (kind, expected) in [
            (UtxoScript::P2tr, true),
            (UtxoScript::P2wpkh, true),
            (UtxoScript::P2shP2wpkh, true),
            (UtxoScript::P2pkh, false),
        ] {
            let key = ours(kind);
            let funding = tx_paying(&[(key.script_pubkey(), FUNDED_SAT), (theirs(), FUNDED_SAT)]);
            let prevouts = PrevoutMap::index([&funding]);
            let script = key.script_pubkey();
            let is_by_witness = |vout| {
                let tx = tx_spending(&funding, vout, &outputs());
                is_signed_by_witness(&tx, &prevouts, &[&script])
            };
            assert_eq!(is_by_witness(0), expected, "{kind:?}");
            assert!(!is_by_witness(1), "{kind:?}: a stranger signs for that one");
        }
    }
}
