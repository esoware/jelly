use jelly_core::{
    AddressError, Amount, ChainEntry, ChainSpec, ImportedKey, KeyError, KeyKind, KeyMaterial,
    PaymentRequest, ScriptKind, SearchPath, SecretText, Transport, check_requestable, phrase_words,
};
use jelly_keypair::{
    Ed25519Key, HEX_KEY_FORMAT, decode_keypair_hex, decode_secret_hex, encode_secret_hex,
    is_secret_hex,
};
use zeroize::Zeroizing;

use crate::address::{TonDestination, master_address, non_bounceable};
use crate::config::CHAIN;
use crate::seed::{decode_ton_seed, is_ton_seed_shape};
use crate::wallet::{Version, wallet_address};

const TON_SEED: &str = "TON seed";

pub const SPEC: ChainSpec = ChainSpec {
    chain: CHAIN,
    slip44: 607,
    key_kind: KeyKind::Ed25519Seed,
    default_path: "m/44'/607'/{index}'",
    search_paths: &[
        SearchPath::new("m/44'/607'/{index}'", Some(ScriptKind::TonV5r1)),
        SearchPath::new("m/44'/607'/{index}'", Some(ScriptKind::TonV4r2)),
        SearchPath::new("m/44'/607'/{index}'", Some(ScriptKind::TonTelegram)),
        SearchPath::new("m/44'/607'/{index}'", Some(ScriptKind::TonV3r2)),
        SearchPath::new("m/44'/607'/{index}'", Some(ScriptKind::TonV3r1)),
    ],
    script_kinds: &[
        ScriptKind::TonV5r1,
        ScriptKind::TonV4r2,
        ScriptKind::TonTelegram,
        ScriptKind::TonV3r2,
        ScriptKind::TonV3r1,
    ],
    default_script: Some(ScriptKind::TonV5r1),
    settled_confirmations: 1,
    poll_secs: 4,
    review_secs: 120,
    fee_rate_unit: None,
    fee_levels: &[],
    custom_fee: None,
    // About $2.
    high_fee: Amount::from_base_units(1_600_000_000),
    can_pin_nonce: false,
    can_carry_data: false,
    uri_scheme: "ton",
    address_family: CHAIN,
    address_prefixes: &["UQ", "EQ", "Uf", "Ef"],
    explorer_tx_url: Some("https://tonviewer.com/transaction/{txid}"),
    explorer_address_url: Some("https://tonviewer.com/{address}"),
    transports: &[Transport::HttpJsonrpc],
    can_bump_fee: false,
    can_cancel: false,
    can_sign_messages: false,
    can_reread_history: true,
    can_delete_account: false,
    has_destination_tags: false,
    has_comments: true,
    has_payment_links: true,
    has_subaddresses: false,
    has_tokens: true,
    needs_account_key: false,
};

pub const ENTRY: &dyn ChainEntry = &TonEntry;

#[derive(Debug)]
struct TonEntry;

impl ChainEntry for TonEntry {
    fn spec(&self) -> &'static ChainSpec {
        &SPEC
    }

    fn default_endpoints(&self) -> &'static str {
        include_str!("../endpoints.json")
    }

    fn payment_request(&self, value: &str) -> Result<PaymentRequest, AddressError> {
        TonDestination::parse(value).map(TonDestination::request)
    }

    fn payment_link(&self, address: &str, amount: Amount) -> Result<String, AddressError> {
        check_requestable(CHAIN, amount, Amount::ZERO, Amount::from(u64::MAX))?;
        Ok(format!("ton://transfer/{address}?amount={amount}"))
    }

    fn listed_spelling(&self, address: &str) -> String {
        TonDestination::parse(address)
            .map_or_else(|_| address.to_owned(), |destination| non_bounceable(&destination.address))
    }

    fn token_contract(&self, value: &str) -> Result<String, AddressError> {
        master_address(value)
    }

    fn address(&self, key: &KeyMaterial, script: Option<ScriptKind>) -> Result<String, KeyError> {
        let script = script.ok_or(KeyError::internal("script kind unresolved"))?;
        let pubkey = Ed25519Key::try_from(key)?.public_bytes();
        Ok(wallet_address(&pubkey, Version::try_from(script)?))
    }

    fn recognize_key(&self, input: &str) -> Option<&'static str> {
        if is_ton_seed_shape(input) {
            Some(TON_SEED)
        } else if decode_keypair_hex(input).is_some() {
            Some("TON keypair")
        } else {
            is_secret_hex(input).then_some(HEX_KEY_FORMAT)
        }
    }

    fn import_key(
        &self,
        input: &str,
        password: Option<&SecretText>,
    ) -> Result<ImportedKey, KeyError> {
        let key = if phrase_words(input).nth(1).is_some() {
            Ed25519Key::from_seed_bytes(&*decode_ton_seed(input, password)?)
        } else if let Some(keypair) = decode_keypair_hex(input) {
            Ed25519Key::from_keypair_bytes(&keypair)?
        } else {
            let seed = decode_secret_hex(input).ok_or(KeyError::UnknownFormat)?;
            Ed25519Key::from_seed_bytes(&seed)
        };
        Ok(ImportedKey { material: key.key_material(), named_script: None })
    }

    fn export_key(&self, key: &KeyMaterial) -> Result<Zeroizing<String>, KeyError> {
        Ok(Ed25519Key::try_from(key)?.with_secret_bytes(encode_secret_hex))
    }
}
