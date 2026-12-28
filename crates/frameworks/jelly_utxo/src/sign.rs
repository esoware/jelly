use bitcoin::consensus::{Encodable as _, serialize};
use bitcoin::hashes::{Hash as _, HashEngine as _, sha256d};
use bitcoin::key::TapTweak as _;
use bitcoin::script::{PushBytes, PushBytesBuf};
use bitcoin::secp256k1::{Keypair, Message, SecretKey};
use bitcoin::sighash::{EcdsaSighashType, Prevouts, SighashCache, TapSighashType};
use bitcoin::{
    CompressedPublicKey, PublicKey, Script, ScriptBuf, Transaction, TxOut, Txid, Witness, ecdsa,
    io, taproot,
};
use jelly_core::{KeyKind, KeyMaterial, random_bytes};
use jelly_keypair::{signing_context, verification_context};

use crate::error::UtxoError;
use crate::params::UtxoParams;
use crate::payload::UtxoPayload;
use crate::script::{SpendableScript, UtxoScript};

const SIGHASH_ALL: u32 = 0x01;
const SIGHASH_FORKID: u32 = 0x40;
const SIGHASH_ALL_FORKID: u32 = SIGHASH_ALL | SIGHASH_FORKID;

/// Bytes and txid come out together, so nothing can serialize a different transaction
/// than the one signed.
#[derive(Debug, Clone)]
pub(crate) struct Signed {
    pub(crate) raw: Vec<u8>,
    pub(crate) txid: Txid,
}

/// `keys` holds one key per payload source, in the same order.
pub(crate) fn sign_tx(
    params: &UtxoParams,
    payload: &UtxoPayload,
    keys: &[KeyMaterial],
) -> Result<Signed, UtxoError> {
    let sources = &payload.intent().sources;
    if keys.len() != sources.len() {
        return Err(UtxoError::WrongKey);
    }
    if keys.iter().any(|key| key.kind() != KeyKind::Secp256k1) {
        return Err(UtxoError::signing("the key is not a secp256k1 scalar"));
    }
    let scripts: Vec<SpendableScript> =
        sources.iter().map(|source| params.spendable_script(source)).collect::<Result<_, _>>()?;
    let owned: Vec<Vec<usize>> = scripts
        .iter()
        .map(|own| {
            payload
                .inputs()
                .iter()
                .enumerate()
                .filter(|(_, input)| input.script == *own)
                .map(|(index, _)| index)
                .collect()
        })
        .collect();
    let covered: usize = owned.iter().map(Vec::len).sum();
    if covered != payload.inputs().len() {
        return Err(UtxoError::payload(
            "an input spends from an address the payload does not name",
        ));
    }

    let prevouts = payload.prevouts();
    let mut signing = SigningTx::new(payload.unsigned_tx(), &prevouts);
    for (((source, own), ours), key) in sources.iter().zip(&scripts).zip(&owned).zip(keys) {
        let signer = Signer { source, own, ours };
        key.with_bytes(|secret| sign_with(params, &signer, secret, &mut signing))?;
    }
    let raw = serialize(&signing.signed);
    let txid = signing.signed.compute_txid();
    Ok(Signed { raw, txid })
}

struct Signer<'a> {
    source: &'a str,
    own: &'a SpendableScript,
    ours: &'a [usize],
}

fn sign_with(
    params: &UtxoParams,
    signer: &Signer<'_>,
    secret: &[u8],
    signing: &mut SigningTx<'_>,
) -> Result<(), UtxoError> {
    let mut key = SecretKey::from_slice(secret)
        .map_err(|_| UtxoError::signing("the key is not a valid secp256k1 scalar"))?;
    let mut keypair = Keypair::from_secret_key(signing_context(), &key);
    // The keypair holds its own copy of the scalar. `fill` wipes each copy it derives,
    // and the keypair is wiped below on every path out of `Signer::sign`.
    key.non_secure_erase();

    let outcome = signer.sign(params, &keypair, signing);
    keypair.non_secure_erase();
    outcome
}

impl Signer<'_> {
    fn sign(
        &self,
        params: &UtxoParams,
        keypair: &Keypair,
        signing: &mut SigningTx<'_>,
    ) -> Result<(), UtxoError> {
        let compressed = keypair.public_key().serialize();
        if params.key_address(self.own.kind().into(), &compressed)? != self.source {
            return Err(UtxoError::WrongKey);
        }
        signing.fill(
            self.own.kind(),
            params.has_fork_id,
            self.ours,
            self.own.script_pubkey(),
            keypair,
        )
    }
}

/// Signatures go into a copy, because the sighash cache borrows the unsigned
/// transaction.
struct SigningTx<'a> {
    unsigned: &'a Transaction,
    prevouts: &'a [TxOut],
    signed: Transaction,
}

impl<'a> SigningTx<'a> {
    fn new(unsigned: &'a Transaction, prevouts: &'a [TxOut]) -> Self {
        Self { unsigned, prevouts, signed: unsigned.clone() }
    }

    fn fill(
        &mut self,
        kind: UtxoScript,
        has_fork_id: bool,
        ours: &[usize],
        own_script_pubkey: &Script,
        keypair: &Keypair,
    ) -> Result<(), UtxoError> {
        let tx = self.unsigned;
        let prevouts = self.prevouts;
        let mut cache = SighashCache::new(tx);
        let public = PublicKey::new(keypair.public_key());
        let compressed = CompressedPublicKey(keypair.public_key());

        for &index in ours {
            let value = prevouts[index].value;
            let input = &mut self.signed.input[index];
            match kind {
                UtxoScript::P2tr => {
                    let sighash = cache
                        .taproot_key_spend_signature_hash(
                            index,
                            &Prevouts::All(prevouts),
                            TapSighashType::Default,
                        )
                        .map_err(|_| UtxoError::signing("the bip-341 sighash failed"))?;
                    let auxiliary = random_bytes::<32>()
                        .map_err(|_| UtxoError::signing("secure random bytes are unavailable"))?;
                    let mut tweaked = keypair.tap_tweak(verification_context(), None).to_keypair();
                    let signature = signing_context().sign_schnorr_with_aux_rand(
                        &Message::from_digest(sighash.to_byte_array()),
                        &tweaked,
                        &auxiliary,
                    );
                    tweaked.non_secure_erase();
                    input.witness = Witness::p2tr_key_spend(&taproot::Signature {
                        signature,
                        sighash_type: TapSighashType::Default,
                    });
                }
                UtxoScript::P2wpkh => {
                    let signature =
                        segwit_v0(&mut cache, index, own_script_pubkey, value, keypair)?;
                    input.witness = Witness::p2wpkh(&signature, &public.inner);
                }
                UtxoScript::P2shP2wpkh => {
                    // The sighash takes the `OP_0 <keyhash>` redeem script, not the P2SH
                    // output.
                    let redeem = ScriptBuf::new_p2wpkh(&compressed.wpubkey_hash());
                    let signature =
                        segwit_v0(&mut cache, index, redeem.as_script(), value, keypair)?;
                    input.witness = Witness::p2wpkh(&signature, &public.inner);
                    let push: &PushBytes =
                        redeem.as_bytes().try_into().expect("a 22-byte redeem script is pushable");
                    input.script_sig = ScriptBuf::builder().push_slice(push).into_script();
                }
                UtxoScript::P2pkh => {
                    let (digest, sighash_type) = if has_fork_id {
                        let digest =
                            fork_id_digest(tx, index, own_script_pubkey, value, SIGHASH_ALL_FORKID);
                        (digest, SIGHASH_ALL_FORKID)
                    } else {
                        let sighash = cache
                            .legacy_signature_hash(index, own_script_pubkey, SIGHASH_ALL)
                            .map_err(|_| UtxoError::signing("the legacy sighash failed"))?;
                        (sighash.to_byte_array(), SIGHASH_ALL)
                    };
                    let mut secret = keypair.secret_key();
                    let signed =
                        signing_context().sign_ecdsa(&Message::from_digest(digest), &secret);
                    secret.non_secure_erase();
                    let mut encoded = signed.serialize_der().to_vec();
                    encoded.push(sighash_type.to_le_bytes()[0]);
                    let signature = PushBytesBuf::try_from(encoded)
                        .expect("a signature is short enough to push");
                    input.script_sig =
                        ScriptBuf::builder().push_slice(signature).push_key(&public).into_script();
                }
            }
        }
        Ok(())
    }
}

/// BIP-143 over a legacy input, committing to all of `sighash_type`.
///
/// Only `SIGHASH_ALL` is built, so every input, sequence, and output is hashed. The
/// spent output carries no token prefix, because a coin with tokens is never spent.
fn fork_id_digest(
    tx: &Transaction,
    index: usize,
    script_code: &Script,
    value: bitcoin::Amount,
    sighash_type: u32,
) -> [u8; 32] {
    let txin = &tx.input[index];
    let encode = || -> Result<[u8; 32], io::Error> {
        let mut prevouts = sha256d::Hash::engine();
        let mut sequences = sha256d::Hash::engine();
        for input in &tx.input {
            input.previous_output.consensus_encode(&mut prevouts)?;
            input.sequence.consensus_encode(&mut sequences)?;
        }
        let mut outputs = sha256d::Hash::engine();
        for output in &tx.output {
            output.consensus_encode(&mut outputs)?;
        }
        let mut preimage = sha256d::Hash::engine();
        tx.version.consensus_encode(&mut preimage)?;
        preimage.input(sha256d::Hash::from_engine(prevouts).as_byte_array());
        preimage.input(sha256d::Hash::from_engine(sequences).as_byte_array());
        txin.previous_output.consensus_encode(&mut preimage)?;
        script_code.consensus_encode(&mut preimage)?;
        value.consensus_encode(&mut preimage)?;
        txin.sequence.consensus_encode(&mut preimage)?;
        preimage.input(sha256d::Hash::from_engine(outputs).as_byte_array());
        tx.lock_time.consensus_encode(&mut preimage)?;
        sighash_type.consensus_encode(&mut preimage)?;
        Ok(sha256d::Hash::from_engine(preimage).to_byte_array())
    };
    encode().expect("a hash engine never fails to write")
}

/// `secp256k1` signs with RFC 6979 nonces and low S, so this is deterministic.
fn segwit_v0(
    cache: &mut SighashCache<&Transaction>,
    index: usize,
    script_code: &Script,
    value: bitcoin::Amount,
    keypair: &Keypair,
) -> Result<ecdsa::Signature, UtxoError> {
    let sighash = cache
        .p2wpkh_signature_hash(index, script_code, value, EcdsaSighashType::All)
        .map_err(|_| UtxoError::signing("the bip-143 sighash failed"))?;
    let mut secret = keypair.secret_key();
    let signature =
        signing_context().sign_ecdsa(&Message::from_digest(sighash.to_byte_array()), &secret);
    secret.non_secure_erase();
    Ok(ecdsa::Signature::sighash_all(signature))
}

#[cfg(test)]
mod tests {
    use bitcoin::Amount as BtcAmount;
    use bitcoin::consensus::deserialize;
    use bitcoin::secp256k1::{Parity, XOnlyPublicKey, ecdsa as ecdsa_sig, schnorr};
    use jelly_core::{FeeRate, ScriptKind, test_util::key_material};
    use serde::Deserialize;

    use super::*;
    use crate::build::{BuildRequest, Source, build_tx};
    use crate::fee::fee_for;
    use crate::fixtures::{
        BITCOIN, BITCOIN_CASH, DOGECOIN, LITECOIN, ONE_PER_VB, bitcoin_scene, confirmed, scene,
    };
    use crate::prevout::PrevoutMap;
    use crate::test_util::{TestKey, test_key};
    use crate::utxo::Utxo;
    use crate::verify::{Commitment, is_signed};

    fn transaction(signed: &Signed) -> Transaction {
        deserialize(&signed.raw).expect("a signed transaction decodes")
    }

    #[test]
    fn only_a_spend_with_an_empty_script_signature_keeps_its_identity() {
        for kind in UtxoScript::ALL.map(ScriptKind::from) {
            let scene = scene(&BITCOIN, kind);
            let built = scene.build(Some(100_000), ONE_PER_VB, &scene.coins(&[500_000])).unwrap();
            let unsigned = built.payload.unsigned_txid();
            let signed = sign_tx(&scene.params, &built.payload, &[scene.ours.material()]).unwrap();
            let is_stable = matches!(kind, ScriptKind::P2tr | ScriptKind::P2wpkh);
            assert_eq!(signed.txid == unsigned, is_stable, "{kind:?}");
        }
    }

    #[test]
    fn taproot_signatures_use_fresh_randomness_without_changing_the_txid() {
        let scene = scene(&BITCOIN, ScriptKind::P2tr);
        let built =
            scene.build(Some(600_000), ONE_PER_VB, &scene.coins(&[500_000, 300_000])).unwrap();
        let first = sign_tx(&scene.params, &built.payload, &[scene.ours.material()]).unwrap();
        let second = sign_tx(&scene.params, &built.payload, &[scene.ours.material()]).unwrap();
        assert_ne!(first.raw, second.raw);
        assert_eq!(first.txid, second.txid);
        assert_eq!(first.txid, built.payload.unsigned_txid());

        let prevouts = built.payload.prevouts();
        let program = &scene.ours.script().script_pubkey().as_bytes()[2..34];
        let output_key = XOnlyPublicKey::from_slice(program).unwrap();
        let first_tx = transaction(&first);
        let second_tx = transaction(&second);
        assert_eq!(first_tx.input.len(), 2);
        let mut cache = SighashCache::new(built.payload.unsigned_tx());
        for (index, (first_input, second_input)) in
            first_tx.input.iter().zip(&second_tx.input).enumerate()
        {
            assert_ne!(first_input.witness, second_input.witness);
            let sighash = cache
                .taproot_key_spend_signature_hash(
                    index,
                    &Prevouts::All(&prevouts),
                    TapSighashType::Default,
                )
                .unwrap();
            for input in [first_input, second_input] {
                let signature =
                    schnorr::Signature::from_slice(input.witness.iter().next().unwrap()).unwrap();
                verification_context()
                    .verify_schnorr(
                        &signature,
                        &Message::from_digest(sighash.to_byte_array()),
                        &output_key,
                    )
                    .unwrap();
            }
        }
    }

    #[test]
    fn a_key_of_the_wrong_curve_is_refused() {
        let scene = bitcoin_scene();
        let built = scene.build(Some(100_000), ONE_PER_VB, &scene.coins(&[500_000])).unwrap();
        let ed25519 = key_material(KeyKind::Ed25519Seed, 7);
        assert!(matches!(
            sign_tx(&scene.params, &built.payload, &[ed25519]),
            Err(UtxoError::Signing { .. })
        ));
    }

    /// The key owns the declared source, so only the coverage check catches the input.
    #[test]
    fn an_input_no_source_owns_is_refused_rather_than_left_unsigned() {
        let scene = bitcoin_scene();
        let elsewhere = test_key(&BITCOIN, ScriptKind::P2wpkh, 9);
        let coins = scene.coins(&[500_000]);
        let request = BuildRequest {
            sources: vec![Source { address: elsewhere.address(), script: scene.ours.script() }],
            ..scene.request(Some(100_000), ONE_PER_VB, &coins)
        };
        let built = build_tx(&scene.params, &request).unwrap();
        assert_eq!(built.payload.intent().sources, [elsewhere.address()]);
        assert!(matches!(
            sign_tx(&scene.params, &built.payload, &[elsewhere.material()]),
            Err(UtxoError::Payload { .. })
        ));
    }

    fn mixed(kinds: &[ScriptKind], value: u64) -> (Vec<TestKey>, Vec<Utxo>) {
        let mut keys = Vec::new();
        let mut coins = Vec::new();
        for (seed, kind) in (1u8..).zip(kinds) {
            let key = test_key(&BITCOIN, *kind, seed);
            coins.push(confirmed(&key, seed, value));
            keys.push(key);
        }
        (keys, coins)
    }

    #[test]
    fn every_input_of_a_mixed_transaction_is_signed_by_its_own_address() {
        let scene = bitcoin_scene();
        let kinds =
            [ScriptKind::P2pkh, ScriptKind::P2shP2wpkh, ScriptKind::P2wpkh, ScriptKind::P2tr];
        let (keys, coins) = mixed(&kinds, 100_000);
        let sources: Vec<&TestKey> = keys.iter().collect();
        let built = scene.build_from(&sources, None, ONE_PER_VB, &coins).unwrap();
        assert_eq!(built.payload.inputs().len(), 4);
        assert_eq!(
            built.payload.intent().sources,
            keys.iter().map(|key| key.address().to_owned()).collect::<Vec<_>>()
        );
        let mut predicted: Vec<ScriptKind> =
            built.payload.inputs().iter().map(|input| input.script.kind().into()).collect();
        predicted.sort_by_key(|kind| kind.as_str());
        let mut expected = kinds.to_vec();
        expected.sort_by_key(|kind| kind.as_str());
        assert_eq!(predicted, expected);

        let materials: Vec<KeyMaterial> = keys.iter().map(TestKey::material).collect();
        let signed = sign_tx(&scene.params, &built.payload, &materials).unwrap();
        let tx = transaction(&signed);
        assert_eq!(signed.txid, tx.compute_txid());
        let prevouts = built.payload.prevouts();
        let unsigned = built.payload.unsigned_tx();
        for (index, input) in built.payload.inputs().iter().enumerate() {
            let key = keys.iter().find(|key| key.script() == &input.script).unwrap();
            let public = PublicKey::from_slice(key.pubkey()).unwrap();
            let txin = &tx.input[index];
            let mut cache = SighashCache::new(unsigned);
            match input.script.kind() {
                UtxoScript::P2tr => {
                    let digest = cache
                        .taproot_key_spend_signature_hash(
                            index,
                            &Prevouts::All(&prevouts),
                            TapSighashType::Default,
                        )
                        .unwrap();
                    let program = &input.script.script_pubkey().as_bytes()[2..34];
                    let signature =
                        schnorr::Signature::from_slice(txin.witness.iter().next().unwrap())
                            .unwrap();
                    verification_context()
                        .verify_schnorr(
                            &signature,
                            &Message::from_digest(digest.to_byte_array()),
                            &XOnlyPublicKey::from_slice(program).unwrap(),
                        )
                        .unwrap();
                }
                UtxoScript::P2wpkh | UtxoScript::P2shP2wpkh => {
                    let code =
                        ScriptBuf::new_p2wpkh(&CompressedPublicKey(public.inner).wpubkey_hash());
                    let digest = cache
                        .p2wpkh_signature_hash(
                            index,
                            &code,
                            prevouts[index].value,
                            EcdsaSighashType::All,
                        )
                        .unwrap();
                    let items: Vec<&[u8]> = txin.witness.iter().collect();
                    let signature = ecdsa::Signature::from_slice(items[0]).unwrap();
                    verification_context()
                        .verify_ecdsa(
                            &Message::from_digest(digest.to_byte_array()),
                            &signature.signature,
                            &public.inner,
                        )
                        .unwrap();
                    assert_eq!(items[1], key.pubkey());
                }
                UtxoScript::P2pkh => {
                    let digest = cache
                        .legacy_signature_hash(index, input.script.script_pubkey(), SIGHASH_ALL)
                        .unwrap();
                    let (signature, sighash_byte, pubkey) =
                        p2pkh_parts(&Transaction { input: vec![txin.clone()], ..tx.clone() });
                    assert_eq!(u32::from(sighash_byte), SIGHASH_ALL);
                    assert_eq!(pubkey, public);
                    verification_context()
                        .verify_ecdsa(
                            &Message::from_digest(digest.to_byte_array()),
                            &signature,
                            &public.inner,
                        )
                        .unwrap();
                }
            }
        }
    }

    #[test]
    fn the_keys_must_match_the_sources_one_for_one() {
        let scene = bitcoin_scene();
        let (keys, coins) = mixed(&[ScriptKind::P2wpkh, ScriptKind::P2tr], 100_000);
        let sources: Vec<&TestKey> = keys.iter().collect();
        let built = scene.build_from(&sources, None, ONE_PER_VB, &coins).unwrap();
        let swapped = [keys[1].material(), keys[0].material()];
        let missing = [keys[0].material()];
        let extra = [keys[0].material(), keys[1].material(), scene.theirs.material()];
        for wrong in [&swapped[..], &missing[..], &extra[..]] {
            assert!(matches!(
                sign_tx(&scene.params, &built.payload, wrong),
                Err(UtxoError::WrongKey)
            ));
        }
    }

    fn p2pkh_parts(tx: &Transaction) -> (ecdsa_sig::Signature, u8, PublicKey) {
        let script_sig = &tx.input[0].script_sig;
        let pushes: Vec<Vec<u8>> = script_sig
            .instructions()
            .map(|instruction| {
                instruction.unwrap().push_bytes().expect("a push").as_bytes().to_vec()
            })
            .collect();
        let [with_type, key] = pushes.as_slice() else { panic!("{pushes:?}") };
        let (&sighash_byte, der) = with_type.split_last().expect("a signature");
        (
            ecdsa_sig::Signature::from_der(der).unwrap(),
            sighash_byte,
            PublicKey::from_slice(key).unwrap(),
        )
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Spend {
        txid: String,
        tx: String,
        input: usize,
        value: u64,
        script_pubkey: String,
    }

    impl Spend {
        fn parts(&self) -> (Transaction, ScriptBuf, BtcAmount) {
            let tx: Transaction = deserialize(&hex::decode(&self.tx).unwrap()).unwrap();
            assert_eq!(tx.compute_txid().to_string(), self.txid);
            assert_eq!(self.input, 0);
            let script = ScriptBuf::from(hex::decode(&self.script_pubkey).unwrap());
            (tx, script, BtcAmount::from_sat(self.value))
        }
    }

    mod fork_id {
        use super::*;
        use crate::fixtures::bitcoin_cash_scene;

        const VECTORS: &str = include_str!("../tests/vectors/bitcoin_cash/sighash.json");

        #[derive(Deserialize)]
        struct File {
            digests: Vec<Vector>,
            mainnet: Spend,
        }

        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Vector {
            tx: String,
            script_code: String,
            input: usize,
            sighash_type: u32,
            digest: String,
        }

        fn file() -> File {
            serde_json::from_str(VECTORS).unwrap()
        }

        #[test]
        fn the_digest_matches_bitcoin_cash_nodes_vectors() {
            let cases = file().digests;
            assert_eq!(cases.len(), 11);
            for case in &cases {
                let tx: Transaction = deserialize(&hex::decode(&case.tx).unwrap()).unwrap();
                let script_code = ScriptBuf::from(hex::decode(&case.script_code).unwrap());
                let mut digest = fork_id_digest(
                    &tx,
                    case.input,
                    &script_code,
                    BtcAmount::ZERO,
                    case.sighash_type,
                );
                digest.reverse();
                assert_eq!(hex::encode(digest), case.digest, "{}", case.sighash_type);
            }
        }

        #[test]
        fn a_mainnet_signature_verifies_against_the_digest() {
            let (tx, script, value) = file().mainnet.parts();
            let (signature, sighash_byte, key) = p2pkh_parts(&tx);
            assert_eq!(sighash_byte, 0x41);
            let digest = fork_id_digest(&tx, 0, &script, value, SIGHASH_ALL_FORKID);
            verification_context()
                .verify_ecdsa(&Message::from_digest(digest), &signature, &key.inner)
                .unwrap();
        }

        #[test]
        fn a_bitcoin_cash_signature_is_replay_protected() {
            let scene = bitcoin_cash_scene();
            let coins = scene.coins(&[500_000, 300_000]);
            let built = scene.build(Some(600_000), ONE_PER_VB, &coins).unwrap();
            let signed = sign_tx(&scene.params, &built.payload, &[scene.ours.material()]).unwrap();
            let tx = transaction(&signed);
            assert_eq!(tx.input.len(), 2);
            let prevouts = built.payload.prevouts();
            let script = scene.ours.script().script_pubkey();
            let unsigned = built.payload.unsigned_tx();
            for (index, (input, prevout)) in tx.input.iter().zip(&prevouts).enumerate() {
                let (signature, sighash_byte, key) =
                    p2pkh_parts(&Transaction { input: vec![input.clone()], ..tx.clone() });
                assert_eq!(sighash_byte, 0x41, "SIGHASH_ALL with SIGHASH_FORKID");
                assert!(input.witness.is_empty());
                let digest = fork_id_digest(unsigned, index, script, prevout.value, 0x41);
                verification_context()
                    .verify_ecdsa(&Message::from_digest(digest), &signature, &key.inner)
                    .unwrap();
                let legacy = SighashCache::new(unsigned)
                    .legacy_signature_hash(index, script, SIGHASH_ALL)
                    .unwrap();
                assert!(
                    verification_context()
                        .verify_ecdsa(
                            &Message::from_digest(legacy.to_byte_array()),
                            &signature,
                            &key.inner
                        )
                        .is_err()
                );
            }
            assert_eq!(signed.txid, tx.compute_txid());
            assert_ne!(signed.txid, built.payload.unsigned_txid(), "a legacy spend's id moves");
        }
    }

    mod dogecoin {
        use super::*;

        #[test]
        fn a_dogecoin_spend_signs_with_the_legacy_digest() {
            let scene = scene(&DOGECOIN, ScriptKind::P2pkh);
            let built = scene
                .build(Some(5_000_000), DOGECOIN.min_tx_fee, &scene.coins(&[90_000_000]))
                .unwrap();
            let signed = sign_tx(&scene.params, &built.payload, &[scene.ours.material()]).unwrap();
            let tx = transaction(&signed);
            let (signature, sighash_byte, key) = p2pkh_parts(&tx);
            assert_eq!(u32::from(sighash_byte), SIGHASH_ALL);
            let script = scene.ours.script().script_pubkey();
            let digest = SighashCache::new(built.payload.unsigned_tx())
                .legacy_signature_hash(0, script, SIGHASH_ALL)
                .unwrap();
            verification_context()
                .verify_ecdsa(&Message::from_digest(digest.to_byte_array()), &signature, &key.inner)
                .unwrap();
        }
    }

    mod bip143 {
        use super::*;

        const BIP143: &str = include_str!("../tests/vectors/bip143.json");

        #[derive(Deserialize)]
        struct File {
            cases: Vec<Case>,
        }

        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Case {
            name: String,
            script_kind: String,
            unsigned_tx: String,
            input_index: usize,
            script_code: String,
            value: u64,
            private_key: String,
            public_key: String,
            sighash: String,
            signature: String,
        }

        #[test]
        fn the_published_segwit_v0_examples_sign_the_same_way() {
            let file: File = serde_json::from_str(BIP143).unwrap();
            assert_eq!(file.cases.len(), 2);
            for case in &file.cases {
                let secret =
                    SecretKey::from_slice(&hex::decode(&case.private_key).unwrap()).unwrap();
                let keypair = Keypair::from_secret_key(signing_context(), &secret);
                let kind = UtxoScript::of(ScriptKind::parse(&case.script_kind).unwrap()).unwrap();
                let tx: Transaction =
                    deserialize(&hex::decode(&case.unsigned_tx).unwrap()).unwrap();
                let script_code = ScriptBuf::from(hex::decode(&case.script_code).unwrap());
                let sighash = SighashCache::new(&tx)
                    .p2wpkh_signature_hash(
                        case.input_index,
                        &script_code,
                        BtcAmount::from_sat(case.value),
                        EcdsaSighashType::All,
                    )
                    .unwrap();
                assert_eq!(hex::encode(sighash.to_byte_array()), case.sighash, "{}", case.name);
                let prevouts: Vec<TxOut> = (0..tx.input.len())
                    .map(|index| TxOut {
                        value: BtcAmount::from_sat(if index == case.input_index {
                            case.value
                        } else {
                            0
                        }),
                        script_pubkey: script_code.clone(),
                    })
                    .collect();

                let mut signing = SigningTx::new(&tx, &prevouts);
                signing.fill(kind, false, &[case.input_index], &script_code, &keypair).unwrap();
                let items: Vec<String> = signing.signed.input[case.input_index]
                    .witness
                    .iter()
                    .map(hex::encode)
                    .collect();
                assert_eq!(
                    items,
                    vec![format!("{}01", case.signature), case.public_key.clone()],
                    "{}",
                    case.name
                );
            }
        }
    }

    mod bip341 {
        use super::*;

        const BIP341: &str = include_str!("../tests/vectors/bip341.json");

        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct File {
            output_with_no_tree: Output,
            unsigned_tx: String,
            prevouts: Vec<Prevout>,
            spends: Vec<KeyPathSpend>,
        }

        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Output {
            internal_key: String,
            script_pubkey: String,
        }

        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct KeyPathSpend {
            input: usize,
            private_key: String,
            merkle_root: Option<String>,
            sighash_type: u8,
            sighash: String,
            witness: String,
        }

        #[test]
        fn an_output_with_no_script_tree_is_the_published_one() {
            let file: File = serde_json::from_str(BIP341).unwrap();
            let internal_key = hex::decode(&file.output_with_no_tree.internal_key).unwrap();
            let internal_key = XOnlyPublicKey::from_slice(&internal_key).unwrap();
            let public = CompressedPublicKey(internal_key.public_key(Parity::Even));
            let script = UtxoScript::P2tr.script_pubkey(&public);
            assert_eq!(hex::encode(script.as_bytes()), file.output_with_no_tree.script_pubkey);
        }

        #[test]
        fn every_published_key_path_spend_passes_the_check_with_the_type_it_names() {
            let file: File = serde_json::from_str(BIP341).unwrap();
            assert_eq!(file.spends.len(), 7);
            let mut tx = transaction_of(&file.unsigned_tx);
            let prevouts: Vec<TxOut> = file.prevouts.iter().map(Prevout::tx_out).collect();
            for spend in &file.spends {
                let witness = hex::decode(&spend.witness).unwrap();
                tx.input[spend.input].witness = Witness::from_slice(&[witness]);
                let sighash_type = TapSighashType::from_consensus_u8(spend.sighash_type).unwrap();
                let sighash = SighashCache::new(&tx)
                    .taproot_key_spend_signature_hash(
                        spend.input,
                        &Prevouts::All(&prevouts),
                        sighash_type,
                    )
                    .unwrap();
                assert_eq!(hex::encode(sighash.to_byte_array()), spend.sighash);
                let is_whole =
                    matches!(sighash_type, TapSighashType::Default | TapSighashType::All);
                assert!(is_signed_at(&tx, &prevouts, spend.input, Commitment::Any));
                assert_eq!(
                    is_signed_at(&tx, &prevouts, spend.input, Commitment::Whole),
                    is_whole,
                    "{sighash_type}"
                );
            }
        }

        #[test]
        fn a_key_path_signature_over_nine_prevouts_passes_the_check() {
            let file: File = serde_json::from_str(BIP341).unwrap();
            let spend = file.spends.iter().find(|spend| spend.merkle_root.is_none()).unwrap();
            let tx = transaction_of(&file.unsigned_tx);
            let prevouts: Vec<TxOut> = file.prevouts.iter().map(Prevout::tx_out).collect();
            let signed = sign_inputs(&tx, &prevouts, false, &[(spend.input, &spend.private_key)]);
            assert!(is_signed_at(&signed, &prevouts, spend.input, Commitment::Whole));
        }
    }

    mod published {
        use super::*;

        const SIGNED: &str = include_str!("../tests/vectors/signed_transactions.json");

        #[derive(Deserialize)]
        struct File {
            transactions: Vec<Published>,
        }

        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Published {
            name: String,
            has_fork_id: bool,
            txid: String,
            tx: String,
            inputs: Vec<Input>,
        }

        #[derive(Deserialize)]
        struct Input {
            key: String,
            #[serde(flatten)]
            prevout: Prevout,
        }

        #[test]
        fn known_keys_sign_the_transactions_other_software_signed() {
            let file: File = serde_json::from_str(SIGNED).unwrap();
            assert_eq!(file.transactions.len(), 8);
            for case in &file.transactions {
                let published = transaction_of(&case.tx);
                assert_eq!(published.compute_txid().to_string(), case.txid, "{}", case.name);
                let mut unsigned = published.clone();
                for txin in &mut unsigned.input {
                    txin.script_sig = ScriptBuf::new();
                    txin.witness = Witness::new();
                }
                let prevouts: Vec<TxOut> =
                    case.inputs.iter().map(|input| input.prevout.tx_out()).collect();
                let keys: Vec<(usize, &String)> =
                    case.inputs.iter().map(|input| &input.key).enumerate().collect();
                let signed = sign_inputs(&unsigned, &prevouts, case.has_fork_id, &keys);
                assert_eq!(hex::encode(serialize(&signed)), case.tx, "{}", case.name);
                if !case.has_fork_id {
                    for index in 0..prevouts.len() {
                        assert!(
                            is_signed_at(&published, &prevouts, index, Commitment::Whole),
                            "{}",
                            case.name
                        );
                    }
                }
            }
        }
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Prevout {
        value: u64,
        script_pubkey: String,
    }

    impl Prevout {
        fn tx_out(&self) -> TxOut {
            TxOut {
                value: BtcAmount::from_sat(self.value),
                script_pubkey: ScriptBuf::from(
                    hex::decode(&self.script_pubkey).expect("a vector's script is hex"),
                ),
            }
        }
    }

    fn transaction_of(text: &str) -> Transaction {
        deserialize(&hex::decode(text).expect("a vector's transaction is hex"))
            .expect("a vector's transaction decodes")
    }

    /// Each key signs its own input, one call at a time.
    fn sign_inputs(
        unsigned: &Transaction,
        prevouts: &[TxOut],
        has_fork_id: bool,
        keys: &[(usize, &String)],
    ) -> Transaction {
        let mut signing = SigningTx::new(unsigned, prevouts);
        for &(index, key) in keys {
            let secret = SecretKey::from_slice(&hex::decode(key).expect("a vector's key is hex"))
                .expect("a vector's key is a scalar");
            let keypair = Keypair::from_secret_key(signing_context(), &secret);
            let script = SpendableScript::new(prevouts[index].script_pubkey.clone())
                .expect("a kind Jelly signs");
            signing
                .fill(script.kind(), has_fork_id, &[index], script.script_pubkey(), &keypair)
                .expect("the key signs");
        }
        signing.signed
    }

    fn is_signed_at(
        tx: &Transaction,
        prevouts: &[TxOut],
        index: usize,
        commitment: Commitment,
    ) -> bool {
        let outpoints = tx.input.iter().map(|txin| txin.previous_output);
        let known = PrevoutMap::of(outpoints.zip(prevouts.iter().cloned()));
        is_signed(tx, &known, &[&prevouts[index].script_pubkey], commitment)
    }

    /// A shorter signature than the longest one is the only reason to weigh less.
    fn assert_priced_on_enough_weight(payload: &UtxoPayload, signed: &Signed, rate: FeeRate) {
        let weight = transaction(signed).weight();
        let predicted = payload.predicted_weight();
        let slack = |kind| match kind {
            UtxoScript::P2tr => 0,
            UtxoScript::P2wpkh | UtxoScript::P2shP2wpkh => 5,
            UtxoScript::P2pkh => 20,
        };
        let most: u64 = payload.inputs().iter().map(|input| slack(input.script.kind())).sum();
        assert!(weight <= predicted, "{weight} is priced as {predicted}");
        assert!(predicted.to_wu() - weight.to_wu() <= most, "{weight} is priced as {predicted}");
        assert!(payload.fee() >= fee_for(rate, weight));
    }

    #[test]
    fn a_signed_transaction_never_outweighs_the_size_its_fee_was_charged_on() {
        for params in [&BITCOIN, &LITECOIN, &BITCOIN_CASH, &DOGECOIN] {
            let rate = params.min_relay_fee;
            for &kind in params.script_kinds {
                let scene = scene(params, kind);
                for count in [1, 2, 252, 253, 254, 600] {
                    let coins = scene.many_coins(count, |_| 1_000_000_000);
                    let built = scene.build(None, rate, &coins).unwrap();
                    let keys = [scene.ours.material()];
                    let signed = sign_tx(&scene.params, &built.payload, &keys).unwrap();
                    assert_priced_on_enough_weight(&built.payload, &signed, rate);
                }
            }
        }
    }

    #[test]
    fn signatures_of_every_length_fit_the_size_the_fee_was_charged_on() {
        let kinds = UtxoScript::ALL.map(ScriptKind::from);
        let (keys, coins) = mixed(&kinds, 100_000);
        let sources: Vec<&TestKey> = keys.iter().collect();
        let materials: Vec<KeyMaterial> = keys.iter().map(TestKey::material).collect();
        let pooled = bitcoin_scene();
        for step in 0..64 {
            let amount = 390_000 - step;
            let built = pooled.build_from(&sources, Some(amount), ONE_PER_VB, &coins).unwrap();
            assert_eq!(built.payload.inputs().len(), 4);
            let signed = sign_tx(&pooled.params, &built.payload, &materials).unwrap();
            assert_priced_on_enough_weight(&built.payload, &signed, ONE_PER_VB);
            for kind in kinds {
                let scene = scene(&BITCOIN, kind);
                let coins = scene.coins(&[500_000]);
                let built = scene.build(Some(amount), ONE_PER_VB, &coins).unwrap();
                let signed =
                    sign_tx(&scene.params, &built.payload, &[scene.ours.material()]).unwrap();
                assert_priced_on_enough_weight(&built.payload, &signed, ONE_PER_VB);
            }
        }
    }
}
