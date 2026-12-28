use std::collections::BTreeMap;
use std::iter::once;

use bitcoin::absolute::LockTime;
use bitcoin::consensus::serialize;
use bitcoin::hashes::{Hash as _, sha256};
use bitcoin::transaction::Version;
use bitcoin::{OutPoint, ScriptBuf, Sequence, Transaction, TxIn, TxOut, Txid, Witness};
use jelly_core::{
    AddressError, Amount, ChainEntry, FeeRate, KeyError, KeyKind, KeyMaterial, PaymentRequest,
    ScriptKind, UnsignedTx, test_util::key_material_of,
};
use jelly_electrum::{
    Method,
    test_util::{ANYTHING_ELSE, Answer, FakeElectrum, script_hash},
};
use jelly_keypair::{Secp256k1Key, parse_path, purpose_of, test_util::key_at};
use serde::Deserialize;

use crate::adapter::UtxoAdapter;
use crate::cursor::SyncCursor;
use crate::error::UtxoError;
use crate::params::{Auction, FeeMarket, UtxoParams};
use crate::payload::{Intent, UtxoPayload};
use crate::prevout::PrevoutMap;
use crate::script::SpendableScript;
use crate::sign::sign_tx;
use crate::utxo::{Origin, Utxo, value_of};

pub const TIP: u32 = 800_000;

/// Below [`TIP`] by more than the confirmation watch depth.
pub const MINED_AT: u32 = 799_900;

pub const BLOCK_UNIX_SECONDS: u32 = 1_700_000_000;

pub fn units(value: u64) -> Amount {
    Amount::from(value)
}

pub const fn kwu(value: u64) -> FeeRate {
    FeeRate::from_sat_per_kwu(value)
}

pub fn auction(params: &UtxoParams) -> Auction {
    match params.fee_market {
        FeeMarket::Auction(auction) => auction,
        FeeMarket::Flat => panic!("{} has a flat fee market", params.chain),
    }
}

#[derive(Deserialize)]
struct Vectors {
    derived: Vec<Derived>,
    raw: Vec<Raw>,
    scripts: Vec<ScriptRow>,
    canonical: Vec<Canonical>,
    invalid: Vec<Invalid>,
    uris: Uris,
}

#[derive(Deserialize)]
struct Derived {
    path: String,
    script: Option<ScriptKind>,
    address: String,
}

#[derive(Deserialize)]
struct Raw {
    secret: String,
    script: Option<ScriptKind>,
    address: String,
}

#[derive(Deserialize)]
struct ScriptRow {
    address: String,
    script_pubkey: String,
}

#[derive(Deserialize)]
struct Canonical {
    input: String,
    output: String,
    why: String,
}

#[derive(Deserialize)]
struct Invalid {
    address: String,
    why: String,
}

#[derive(Deserialize)]
struct Uris {
    accepted: Vec<AcceptedUri>,
    unsupported: Vec<UnsupportedUri>,
}

#[derive(Deserialize)]
struct AcceptedUri {
    uri: String,
    address: String,
    amount: Option<Amount>,
}

#[derive(Deserialize)]
struct UnsupportedUri {
    uri: String,
    why: String,
}

/// `json` is a chain crate's `tests/vectors/addresses.json`.
pub fn assert_address_vectors(
    entry: &dyn ChainEntry,
    json: &str,
    derived_count: usize,
    script_count: usize,
) {
    let vectors: Vectors = serde_json::from_str(json).expect("the vectors parse");
    let chain = entry.spec().chain;

    assert_eq!(vectors.derived.len(), derived_count, "the derived rows");
    for row in &vectors.derived {
        let address = address_at(entry, &row.path, row.script).expect("a derived row derives");
        assert_eq!(address, row.address, "{}", row.path);
    }
    for row in &vectors.raw {
        let secret = hex::decode(&row.secret).expect("a raw key is hex");
        let key = key_material_of(KeyKind::Secp256k1, secret);
        let address = entry.address(&key, row.script).expect("a raw key has an address");
        assert_eq!(address, row.address, "the address of a raw key");
    }

    assert_eq!(vectors.scripts.len(), script_count, "the script rows");
    for ScriptRow { address, script_pubkey } in &vectors.scripts {
        let script = entry.script_pubkey(address).expect("a script row has a script");
        assert_eq!(hex::encode(script), *script_pubkey, "{address}");
        for spelling in [address.clone(), format!("  {address}  ")] {
            let validated = entry.validate_address(&spelling).expect("a script row validates");
            assert_eq!(validated.value(), address, "{spelling:?}");
            assert_eq!(validated.chain(), chain, "{spelling:?}");
        }
    }

    for Canonical { input, output, why } in &vectors.canonical {
        let validated = entry.validate_address(input).expect("a canonical row validates");
        assert_eq!(validated.value(), output, "{input:?}: {why}");
        let script = entry.script_pubkey(input).expect("the codec reads it too");
        assert_eq!(entry.script_pubkey(output), Some(script), "{input:?}: {why}");
    }
    for row in &vectors.invalid {
        assert!(entry.validate_address(&row.address).is_err(), "{}: {}", row.address, row.why);
        assert_eq!(entry.script_pubkey(&row.address), None, "{}: {}", row.address, row.why);
    }
    for blank in ["", "   "] {
        assert!(entry.validate_address(blank).is_err(), "{blank:?} is not an address");
    }
    for row in &vectors.uris.accepted {
        let paid = entry.validate_address(&row.uri).expect("an accepted request validates");
        assert_eq!(paid.value(), row.address, "{}", row.uri);
        let wanted = PaymentRequest::to(&row.address).of_coin(row.amount);
        assert_eq!(entry.payment_request(&row.uri), Ok(wanted), "{}", row.uri);
    }
    for row in &vectors.uris.unsupported {
        assert_eq!(
            entry.validate_address(&row.uri),
            Err(AddressError::UnsupportedRequest { chain }),
            "{}: {}",
            row.uri,
            row.why
        );
    }
}

pub fn address_at(
    entry: &dyn ChainEntry,
    text: &str,
    requested: Option<ScriptKind>,
) -> Result<String, KeyError> {
    let script = entry.spec().resolve_script(purpose_of(&parse_path(text)?), requested)?;
    entry.address(&key_at(text), script)
}

#[derive(Debug, Clone)]
pub struct TestKey {
    secret: [u8; 32],
    pubkey: [u8; 33],
    address: String,
    script: SpendableScript,
}

impl TestKey {
    pub const fn pubkey(&self) -> &[u8; 33] {
        &self.pubkey
    }

    pub const fn address(&self) -> &str {
        self.address.as_str()
    }

    pub fn material(&self) -> KeyMaterial {
        key_material_of(KeyKind::Secp256k1, self.secret.to_vec())
    }

    pub fn script_pubkey(&self) -> ScriptBuf {
        self.script.script_pubkey().to_owned()
    }
}

#[cfg(test)]
impl TestKey {
    pub(crate) const fn script(&self) -> &SpendableScript {
        &self.script
    }
}

pub fn test_key(params: &UtxoParams, kind: ScriptKind, seed: u8) -> TestKey {
    let mut secret = [1u8; 32];
    secret[31] = seed;
    let pubkey = Secp256k1Key::from_secret_bytes(&secret)
        .expect("every fixture seed makes a scalar")
        .public_compressed();
    let address = params.key_address(kind, &pubkey).expect("the chain derives the fixture's kind");
    let script = params.spendable_script(&address).expect("a derived address is spendable");
    TestKey { secret, pubkey, address, script }
}

pub fn tx_paying(outputs: &[(ScriptBuf, u64)]) -> Transaction {
    tx_spending_each(&[OutPoint { txid: fixture_txid(outputs.len()), vout: 0 }], outputs)
}

pub fn tx_spending(funding: &Transaction, vout: u32, outputs: &[(ScriptBuf, u64)]) -> Transaction {
    tx_spending_each(&[OutPoint { txid: funding.compute_txid(), vout }], outputs)
}

pub fn tx_spending_each(spent: &[OutPoint], outputs: &[(ScriptBuf, u64)]) -> Transaction {
    Transaction {
        version: Version::TWO,
        lock_time: LockTime::ZERO,
        input: spent
            .iter()
            .map(|outpoint| TxIn {
                previous_output: *outpoint,
                script_sig: ScriptBuf::new(),
                sequence: Sequence::ENABLE_RBF_NO_LOCKTIME,
                witness: Witness::new(),
            })
            .collect(),
        output: outputs
            .iter()
            .map(|(script_pubkey, value)| TxOut {
                value: bitcoin::Amount::from_sat(*value),
                script_pubkey: script_pubkey.clone(),
            })
            .collect(),
    }
}

/// `keys` have to own every output of `funding` that `tx` spends.
pub fn signed_by(
    params: &UtxoParams,
    keys: &[&TestKey],
    funding: &[&Transaction],
    tx: Transaction,
) -> Transaction {
    let prevouts = PrevoutMap::index(funding.iter().copied());
    let spent: Vec<Utxo> = tx
        .input
        .iter()
        .map(|txin| {
            let txout = prevouts.get(txin.previous_output).expect("the funding holds it");
            let script = SpendableScript::new(txout.script_pubkey.clone()).expect("a key owns it");
            Utxo::new(txin.previous_output, value_of(txout), script, None, Origin::Ordinary)
        })
        .collect();
    let intent = Intent {
        sources: keys.iter().map(|key| key.address().to_owned()).collect(),
        to: keys[0].address().to_owned(),
        donated: Amount::ZERO,
        replaces: None,
        pays_for: None,
    };
    let unlimited = UtxoParams { fee_ceiling: Amount::MAX, ..*params };
    let payload = UtxoPayload::assemble(&unlimited, tx, &spent, intent)
        .expect("the inputs cover the outputs");
    let materials: Vec<KeyMaterial> = keys.iter().map(|key| key.material()).collect();
    sign_tx(params, &payload, &materials).expect("the keys own every input")
}

/// `CashTokens` puts a prefix, here a category and an amount, before the locking script.
pub fn with_tokens(script: &ScriptBuf) -> ScriptBuf {
    let mut bytes = vec![0xef];
    bytes.extend_from_slice(&[0xbb; 32]);
    bytes.extend_from_slice(&[0x10, 0x01]);
    bytes.extend_from_slice(script.as_bytes());
    ScriptBuf::from(bytes)
}

pub(crate) fn fixture_txid(seed: usize) -> Txid {
    let mut bytes = [0u8; 32];
    bytes[0] = u8::try_from(seed % 251).expect("a remainder of 251 fits in a byte").max(1);
    bytes[1] = 0xab;
    Txid::from_byte_array(bytes)
}

/// Funding txid, output index, value, and height, which is zero while unconfirmed.
pub type ListedUnspent = (Txid, u32, u64, u32);

#[derive(Debug, Default)]
pub struct FakeChain {
    pub server: FakeElectrum,
}

impl FakeChain {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn tip(&self, height: u32, unix_seconds: u32) {
        self.server.always(
            Method::HeadersSubscribe,
            Answer::Result(format!(
                r#"{{"height":{height},"hex":"{}"}}"#,
                hex::encode(header_bytes(unix_seconds))
            )),
        );
    }

    /// At every height.
    pub fn header(&self, unix_seconds: u32) {
        self.server.always(
            Method::BlockHeader,
            Answer::Result(format!(r#""{}""#, hex::encode(header_bytes(unix_seconds)))),
        );
    }

    pub fn history(&self, entries: &[(Txid, i32)]) {
        self.server.always(Method::GetHistory, Answer::Result(history_json(entries)));
    }

    /// Any other script has none.
    pub fn histories(&self, by_script: &[(ScriptBuf, Vec<(Txid, i32)>)]) {
        let answers = by_script
            .iter()
            .map(|(script, entries)| (script_hash(script), history_json(entries)))
            .chain(once((ANYTHING_ELSE.to_owned(), history_json(&[]))))
            .collect();
        self.server.always(Method::GetHistory, Answer::Keyed(answers));
    }

    /// Announces the status of each history, which lets a client skip those it already read.
    pub fn statuses(&self, by_script: &[(ScriptBuf, Vec<(Txid, i32)>)]) {
        let status_of = |entries: &[(Txid, i32)]| {
            let listed: Vec<String> =
                entries.iter().map(|(txid, height)| format!("{txid}:{height}:")).collect();
            if listed.is_empty() {
                "null".to_owned()
            } else {
                format!("\"{}\"", sha256::Hash::hash(listed.concat().as_bytes()))
            }
        };
        let answers = by_script
            .iter()
            .map(|(script, entries)| (script_hash(script), status_of(entries)))
            .chain(once((ANYTHING_ELSE.to_owned(), status_of(&[]))))
            .collect();
        self.server.always(Method::ScripthashSubscribe, Answer::Keyed(answers));
    }

    pub fn unspent(&self, entries: &[ListedUnspent]) {
        self.server.always(Method::ListUnspent, Answer::Result(unspent_json(entries)));
    }

    pub fn unspents(&self, by_script: &[(ScriptBuf, Vec<ListedUnspent>)]) {
        let answers = by_script
            .iter()
            .map(|(script, entries)| (script_hash(script), unspent_json(entries)))
            .chain(once((ANYTHING_ELSE.to_owned(), unspent_json(&[]))))
            .collect();
        self.server.always(Method::ListUnspent, Answer::Keyed(answers));
    }

    /// Any other is one this server doesn't know.
    pub fn transactions(&self, txs: &[Transaction]) {
        let mut by_txid: BTreeMap<String, String> =
            txs.iter().map(|tx| (tx.compute_txid().to_string(), tx_json(tx))).collect();
        by_txid.insert(ANYTHING_ELSE.to_owned(), UNKNOWN_TX.to_owned());
        self.server.always(Method::GetTransaction, Answer::Keyed(by_txid));
    }

    /// Answers only the next batch, one transaction per element in request order.
    pub fn queue_transactions(&self, txs: &[Transaction]) {
        self.server.on(Method::GetTransaction, Answer::Each(txs.iter().map(tx_json).collect()));
    }
}

/// The fake writes this in place of a result, so it ends that field and adds the error.
pub const UNKNOWN_TX: &str = r#"null,"error":{"code":2,"message":"daemon error: No such mempool or blockchain transaction"}"#;

fn history_json(entries: &[(Txid, i32)]) -> String {
    let items: Vec<String> = entries
        .iter()
        .map(|(txid, height)| format!(r#"{{"tx_hash":"{txid}","height":{height}}}"#))
        .collect();
    format!("[{}]", items.join(","))
}

fn unspent_json(entries: &[ListedUnspent]) -> String {
    let items: Vec<String> = entries
        .iter()
        .map(|(txid, vout, value, height)| {
            format!(r#"{{"tx_hash":"{txid}","tx_pos":{vout},"value":{value},"height":{height}}}"#)
        })
        .collect();
    format!("[{}]", items.join(","))
}

fn tx_json(tx: &Transaction) -> String {
    format!(r#""{}""#, hex::encode(serialize(tx)))
}

fn header_bytes(unix_seconds: u32) -> Vec<u8> {
    let mut header = Vec::with_capacity(80);
    header.extend_from_slice(&2u32.to_le_bytes());
    header.extend_from_slice(&[0u8; 32]);
    header.extend_from_slice(&[0u8; 32]);
    header.extend_from_slice(&unix_seconds.to_le_bytes());
    header.extend_from_slice(&[0xff, 0xff, 0x00, 0x1d]);
    header.extend_from_slice(&0u32.to_le_bytes());
    header
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedPayload {
    pub tx: Transaction,
    pub sources: Vec<String>,
    pub to: String,
    pub fee: Amount,
    pub donated: Amount,
    pub replaces: Option<Txid>,
    pub pays_for: Option<Txid>,
    pub input_kinds: Vec<ScriptKind>,
}

pub fn decode_payload(tx: &UnsignedTx) -> DecodedPayload {
    let payload = UtxoPayload::of(tx).expect("a payment this crate built");
    let intent = payload.intent();
    DecodedPayload {
        tx: payload.unsigned_tx().clone(),
        sources: intent.sources.clone(),
        to: intent.to.clone(),
        fee: payload.fee(),
        donated: intent.donated,
        replaces: intent.replaces.map(|replaced| replaced.txid),
        pays_for: intent.pays_for,
        input_kinds: payload.inputs().iter().map(|input| input.script.kind().into()).collect(),
    }
}

pub fn claimed(adapter: &UtxoAdapter) -> Vec<OutPoint> {
    adapter.claims().claimed()
}

pub fn claim_owner(adapter: &UtxoAdapter, outpoint: OutPoint) -> Option<Txid> {
    adapter.claims().owner(outpoint)
}

pub fn spendable_kind(params: &UtxoParams, address: &str) -> Result<ScriptKind, UtxoError> {
    Ok(params.spendable_script(address)?.kind().into())
}

pub fn cursor_summary(bytes: &[u8]) -> Option<(Amount, usize)> {
    let cursor = SyncCursor::decode(bytes)?;
    Some((cursor.balance(), cursor.coins().len()))
}
