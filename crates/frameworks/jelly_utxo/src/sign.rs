use bitcoin::hashes::{Hash as _, sha256d};
use bitcoin::script::{Builder, PushBytesBuf};
use bitcoin::sighash::{EcdsaSighashType, Prevouts, SighashCache, TapSighashType};
use bitcoin::{CompressedPublicKey, Script, ScriptBuf, Transaction, TxIn, TxOut, Witness};
use jelly_core::KeyMaterial;
use jelly_keypair::Secp256k1Key;

use crate::error::UtxoError;
use crate::params::UtxoParams;
use crate::payload::UtxoPayload;
use crate::script::{SpendableScript, UtxoScript};

const SIGHASH_ALL: u32 = 0x01;
const SIGHASH_FORKID: u32 = 0x40;
const SIGHASH_ALL_FORKID: u32 = SIGHASH_ALL | SIGHASH_FORKID;

/// `keys` holds one key per payload source, in the same order.
pub(crate) fn sign_tx(
    params: &UtxoParams,
    payload: &UtxoPayload,
    keys: &[KeyMaterial],
) -> Result<Transaction, UtxoError> {
    let sources = &payload.intent().sources;
    if keys.len() != sources.len() {
        return Err(UtxoError::WrongKey);
    }
    let signers: Vec<Signer> = sources
        .iter()
        .zip(keys)
        .map(|(source, key)| Signer::new(params, source, key))
        .collect::<Result<_, _>>()?;

    let prevouts = payload.prevouts();
    let mut cache = SighashCache::new(payload.unsigned_tx());
    let mut signed = payload.unsigned_tx().clone();
    for (index, input) in payload.inputs().iter().enumerate() {
        let signer =
            signers.iter().find(|signer| signer.script == input.script).ok_or_else(|| {
                UtxoError::payload("an input spends from an address the payload does not name")
            })?;
        let txin = &mut signed.input[index];
        signer.sign(params.has_fork_id, &mut cache, index, &prevouts, txin)?;
    }
    Ok(signed)
}

struct Signer {
    script: SpendableScript,
    key: Secp256k1Key,
}

impl Signer {
    fn new(params: &UtxoParams, source: &str, key: &KeyMaterial) -> Result<Self, UtxoError> {
        let key = Secp256k1Key::try_from(key)
            .map_err(|_| UtxoError::signing("the key is not a secp256k1 scalar"))?;
        let script = params.spendable_script(source)?;
        if params.key_address(script.kind().into(), &key.public_compressed())? != source {
            return Err(UtxoError::WrongKey);
        }
        Ok(Self { script, key })
    }

    fn sign(
        &self,
        has_fork_id: bool,
        cache: &mut SighashCache<&Transaction>,
        index: usize,
        prevouts: &[TxOut],
        txin: &mut TxIn,
    ) -> Result<(), UtxoError> {
        let own = self.script.script_pubkey();
        let value = prevouts[index].value;
        match self.script.kind() {
            UtxoScript::P2tr => {
                let prevouts = Prevouts::All(prevouts);
                let sighash = cache
                    .taproot_key_spend_signature_hash(index, &prevouts, TapSighashType::Default)
                    .map_err(|_| UtxoError::signing("the bip-341 sighash failed"))?;
                let signature = self
                    .key
                    .sign_taproot_key_spend(sighash.as_byte_array())
                    .map_err(|_| UtxoError::signing("secure random bytes are unavailable"))?;
                // The default sighash type adds no byte.
                txin.witness = Witness::from_slice(&[signature]);
            }
            UtxoScript::P2wpkh => {
                txin.witness = self.segwit_v0(cache, index, own, value)?;
            }
            UtxoScript::P2shP2wpkh => {
                // The sighash takes the `OP_0 <keyhash>` redeem script, not the P2SH
                // output.
                let public_key = CompressedPublicKey::from_slice(&self.key.public_compressed())
                    .expect("a key's own point");
                let redeem = UtxoScript::P2wpkh.script_pubkey(&public_key);
                txin.witness = self.segwit_v0(cache, index, &redeem, value)?;
                txin.script_sig = pushes([redeem.into_bytes()]);
            }
            UtxoScript::P2pkh => {
                let (digest, sighash_type) = if has_fork_id {
                    let digest = fork_id_digest(cache, index, own, value, SIGHASH_ALL_FORKID)?;
                    (digest, SIGHASH_ALL_FORKID)
                } else {
                    let sighash = cache
                        .legacy_signature_hash(index, own, SIGHASH_ALL)
                        .map_err(|_| UtxoError::signing("the legacy sighash failed"))?;
                    (sighash.to_byte_array(), SIGHASH_ALL)
                };
                txin.script_sig = pushes(self.signature_and_key(&digest, sighash_type));
            }
        }
        Ok(())
    }

    fn segwit_v0(
        &self,
        cache: &mut SighashCache<&Transaction>,
        index: usize,
        script_code: &Script,
        value: bitcoin::Amount,
    ) -> Result<Witness, UtxoError> {
        let sighash = cache
            .p2wpkh_signature_hash(index, script_code, value, EcdsaSighashType::All)
            .map_err(|_| UtxoError::signing("the bip-143 sighash failed"))?;
        Ok(Witness::from_slice(&self.signature_and_key(sighash.as_byte_array(), SIGHASH_ALL)))
    }

    fn signature_and_key(&self, digest: &[u8; 32], sighash_type: u32) -> [Vec<u8>; 2] {
        let mut signature = self.key.sign_prehash_der(digest);
        signature.push(sighash_type.to_le_bytes()[0]);
        [signature, self.key.public_compressed().to_vec()]
    }
}

fn pushes<const N: usize>(items: [Vec<u8>; N]) -> ScriptBuf {
    items
        .into_iter()
        .fold(Builder::new(), |script, item| {
            script.push_slice(
                PushBytesBuf::try_from(item).expect("a signature, a key, and a hash are short"),
            )
        })
        .into_script()
}

/// BIP-143 over a legacy input, committing to all of `sighash_type`.
///
/// Only `SIGHASH_ALL` is built, so every input, sequence, and output is hashed. The
/// spent output carries no token prefix, because a coin with tokens is never spent.
fn fork_id_digest(
    cache: &mut SighashCache<&Transaction>,
    index: usize,
    script_code: &Script,
    value: bitcoin::Amount,
    sighash_type: u32,
) -> Result<[u8; 32], UtxoError> {
    let mut preimage = Vec::new();
    cache
        .segwit_v0_encode_signing_data_to(
            &mut preimage,
            index,
            script_code,
            value,
            EcdsaSighashType::All,
        )
        .map_err(|_| UtxoError::signing("the fork id sighash failed"))?;
    // `EcdsaSighashType` can't hold a fork id, and the type is the last field.
    let start = preimage.len() - 4;
    preimage[start..].copy_from_slice(&sighash_type.to_le_bytes());
    Ok(sha256d::Hash::hash(&preimage).to_byte_array())
}

#[cfg(test)]
mod tests {
    use bitcoin::consensus::deserialize;
    use bitcoin::secp256k1::{Message, XOnlyPublicKey, ecdsa as ecdsa_sig, schnorr};
    use bitcoin::{Amount as BtcAmount, PublicKey, ecdsa};
    use jelly_core::{KeyKind, ScriptKind, test_util::key_material};
    use jelly_keypair::verification_context;
    use serde::Deserialize;

    use super::*;
    use crate::build::{BuildRequest, Source, build_tx};
    use crate::fixtures::{BITCOIN, ONE_PER_VB, bitcoin_scene, confirmed, scene};
    use crate::test_util::{TestKey, test_key};
    use crate::utxo::Utxo;

    #[test]
    fn only_a_spend_with_an_empty_script_signature_keeps_its_identity() {
        for kind in UtxoScript::ALL.map(ScriptKind::from) {
            let scene = scene(&BITCOIN, kind);
            let built = scene.build(Some(100_000), ONE_PER_VB, &scene.coins(&[500_000])).unwrap();
            let unsigned = built.payload.unsigned_txid();
            let signed = sign_tx(&scene.params, &built.payload, &[scene.ours.material()]).unwrap();
            let is_stable = matches!(kind, ScriptKind::P2tr | ScriptKind::P2wpkh);
            assert_eq!(signed.compute_txid() == unsigned, is_stable, "{kind:?}");
        }
    }

    #[test]
    fn taproot_signatures_use_fresh_randomness_without_changing_the_txid() {
        let scene = scene(&BITCOIN, ScriptKind::P2tr);
        let built =
            scene.build(Some(600_000), ONE_PER_VB, &scene.coins(&[500_000, 300_000])).unwrap();
        let first_tx = sign_tx(&scene.params, &built.payload, &[scene.ours.material()]).unwrap();
        let second_tx = sign_tx(&scene.params, &built.payload, &[scene.ours.material()]).unwrap();
        assert_ne!(first_tx, second_tx);
        assert_eq!(first_tx.compute_txid(), second_tx.compute_txid());
        assert_eq!(first_tx.compute_txid(), built.payload.unsigned_txid());

        let prevouts = built.payload.prevouts();
        let program = &scene.ours.script().script_pubkey().as_bytes()[2..34];
        let output_key = XOnlyPublicKey::from_slice(program).unwrap();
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
        let tx = sign_tx(&scene.params, &built.payload, &materials).unwrap();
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
                    &mut SighashCache::new(&tx),
                    case.input,
                    &script_code,
                    BtcAmount::ZERO,
                    case.sighash_type,
                )
                .unwrap();
                digest.reverse();
                assert_eq!(hex::encode(digest), case.digest, "{}", case.sighash_type);
            }
        }

        #[test]
        fn a_mainnet_signature_verifies_against_the_digest() {
            let (tx, script, value) = file().mainnet.parts();
            let (signature, sighash_byte, key) = p2pkh_parts(&tx);
            assert_eq!(sighash_byte, 0x41);
            let mut cache = SighashCache::new(&tx);
            let digest = fork_id_digest(&mut cache, 0, &script, value, SIGHASH_ALL_FORKID).unwrap();
            verification_context()
                .verify_ecdsa(&Message::from_digest(digest), &signature, &key.inner)
                .unwrap();
        }

        #[test]
        fn a_bitcoin_cash_signature_is_replay_protected() {
            let scene = bitcoin_cash_scene();
            let coins = scene.coins(&[500_000, 300_000]);
            let built = scene.build(Some(600_000), ONE_PER_VB, &coins).unwrap();
            let tx = sign_tx(&scene.params, &built.payload, &[scene.ours.material()]).unwrap();
            assert_eq!(tx.input.len(), 2);
            let prevouts = built.payload.prevouts();
            let script = scene.ours.script().script_pubkey();
            let unsigned = built.payload.unsigned_tx();
            for (index, (input, prevout)) in tx.input.iter().zip(&prevouts).enumerate() {
                let (signature, sighash_byte, key) =
                    p2pkh_parts(&Transaction { input: vec![input.clone()], ..tx.clone() });
                assert_eq!(sighash_byte, 0x41, "SIGHASH_ALL with SIGHASH_FORKID");
                assert!(input.witness.is_empty());
                let mut cache = SighashCache::new(unsigned);
                let digest =
                    fork_id_digest(&mut cache, index, script, prevout.value, 0x41).unwrap();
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
            assert_ne!(
                tx.compute_txid(),
                built.payload.unsigned_txid(),
                "a legacy spend's id moves"
            );
        }
    }

    mod dogecoin {
        use super::*;
        use crate::fixtures::DOGECOIN;

        #[test]
        fn a_dogecoin_spend_signs_with_the_legacy_digest() {
            let scene = scene(&DOGECOIN, ScriptKind::P2pkh);
            let built = scene
                .build(Some(5_000_000), DOGECOIN.min_tx_fee, &scene.coins(&[90_000_000]))
                .unwrap();
            let tx = sign_tx(&scene.params, &built.payload, &[scene.ours.material()]).unwrap();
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
                let public_key =
                    CompressedPublicKey::from_slice(&hex::decode(&case.public_key).unwrap())
                        .unwrap();
                let spent = TxOut {
                    value: BtcAmount::from_sat(case.value),
                    script_pubkey: kind.script_pubkey(&public_key),
                };
                let prevouts = vec![spent; tx.input.len()];
                let signed = sign_input(&tx, &prevouts, case.input_index, &case.private_key);
                let items: Vec<String> =
                    signed.input[case.input_index].witness.iter().map(hex::encode).collect();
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
        struct File {
            cases: Vec<Case>,
        }

        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Case {
            name: String,
            private_key: String,
            internal_key: String,
            script_pubkey: String,
            unsigned_tx: String,
            input_index: usize,
            prevouts: Vec<Prevout>,
            signature: String,
        }

        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Prevout {
            value: u64,
            script_pubkey: String,
        }

        fn prevouts(case: &Case) -> Vec<TxOut> {
            case.prevouts
                .iter()
                .map(|prevout| TxOut {
                    value: BtcAmount::from_sat(prevout.value),
                    script_pubkey: ScriptBuf::from(
                        hex::decode(&prevout.script_pubkey).expect("a vector's script is hex"),
                    ),
                })
                .collect()
        }

        #[test]
        fn the_key_path_signature_and_vector_verify_against_the_same_digest() {
            let file: File = serde_json::from_str(BIP341).unwrap();
            assert_eq!(file.cases.len(), 1);
            for case in &file.cases {
                let public = secret_key(&case.private_key).public_compressed();
                assert_eq!(hex::encode(&public[1..]), case.internal_key, "{}", case.name);

                let tx: Transaction =
                    deserialize(&hex::decode(&case.unsigned_tx).unwrap()).unwrap();
                let prevouts = prevouts(case);
                let script_pubkey = ScriptBuf::from(hex::decode(&case.script_pubkey).unwrap());
                let signed = sign_input(&tx, &prevouts, case.input_index, &case.private_key);
                let witness = &signed.input[case.input_index].witness;
                assert_eq!(witness.len(), 1, "{}", case.name);
                let signature =
                    schnorr::Signature::from_slice(witness.iter().next().unwrap()).unwrap();
                let vector =
                    schnorr::Signature::from_slice(&hex::decode(&case.signature).unwrap()).unwrap();
                let output_key =
                    XOnlyPublicKey::from_slice(&script_pubkey.as_bytes()[2..34]).unwrap();
                let sighash = SighashCache::new(&tx)
                    .taproot_key_spend_signature_hash(
                        case.input_index,
                        &Prevouts::All(&prevouts),
                        TapSighashType::Default,
                    )
                    .unwrap();
                for signature in [signature, vector] {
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
    }

    fn secret_key(text: &str) -> Secp256k1Key {
        let mut secret = [0; 32];
        hex::decode_to_slice(text, &mut secret).expect("a vector's key is hex");
        Secp256k1Key::from_secret_bytes(&secret).expect("a vector's key is a scalar")
    }

    fn sign_input(tx: &Transaction, prevouts: &[TxOut], index: usize, key: &str) -> Transaction {
        let script = SpendableScript::new(prevouts[index].script_pubkey.clone()).unwrap();
        let mut signed = tx.clone();
        Signer { script, key: secret_key(key) }
            .sign(false, &mut SighashCache::new(tx), index, prevouts, &mut signed.input[index])
            .unwrap();
        signed
    }
}
