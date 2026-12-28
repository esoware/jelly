use jelly_core::{
    Address, AddressError, Amount, ChainEntry, ChainSpec, ImportedKey, KeyError, KeyKind,
    KeyMaterial, PaymentRequest, ScriptKind, SearchPath, SecretText, Transport, payment_uri,
};
use jelly_keypair::{Secp256k1Key, export_web3_key, import_web3_key, recognize_web3_key};
use zeroize::Zeroizing;

use crate::address::{self, Body};
use crate::config::CHAIN;

pub const SPEC: ChainSpec = ChainSpec {
    chain: CHAIN,
    slip44: 195,
    key_kind: KeyKind::Secp256k1,
    default_path: "m/44'/195'/0'/0/{index}",
    search_paths: &[
        SearchPath::new("m/44'/195'/0'/0/{index}", None),
        // Ledger's accounts.
        SearchPath::new("m/44'/195'/{index}'/0/0", None),
    ],
    script_kinds: &[],
    default_script: None,
    // Solidified once 19 of the 27 super representatives confirm it, about 57 seconds.
    settled_confirmations: 19,
    poll_secs: 12,
    review_secs: 300,
    fee_rate_unit: None,
    fee_levels: &[],
    custom_fee: None,
    // Above the 6.5 to 13.4 TRX a USDT transfer burns without staked energy.
    high_fee: Amount::from_base_units(15_000_000),
    can_pin_nonce: false,
    can_carry_data: false,
    uri_scheme: "tron",
    address_family: CHAIN,
    address_prefixes: &["T"],
    explorer_tx_url: Some("https://tronscan.org/#/transaction/{txid}"),
    explorer_address_url: Some("https://tronscan.org/#/address/{address}"),
    transports: &[Transport::TronHttp],
    can_bump_fee: false,
    can_cancel: false,
    can_sign_messages: false,
    can_reread_history: true,
    can_delete_account: false,
    has_destination_tags: false,
    has_comments: false,
    has_payment_links: false,
    has_subaddresses: false,
    has_tokens: true,
    needs_account_key: false,
};

pub const ENTRY: &dyn ChainEntry = &TronEntry;

#[derive(Debug)]
struct TronEntry;

impl ChainEntry for TronEntry {
    fn spec(&self) -> &'static ChainSpec {
        &SPEC
    }

    fn default_endpoints(&self) -> &'static str {
        include_str!("../endpoints.json")
    }

    fn payment_request(&self, value: &str) -> Result<PaymentRequest, AddressError> {
        let Some(uri) = payment_uri(SPEC.uri_scheme, value) else {
            return Ok(PaymentRequest::to(address::validate(value.trim())?.into_value()));
        };
        uri.check(CHAIN)?;
        // Another name can stand for a token, which an ignored one would turn into TRX.
        if uri.params().any(|(name, _)| !name.eq_ignore_ascii_case("amount")) {
            return Err(AddressError::UnsupportedRequest { chain: CHAIN });
        }
        let address = address::validate(uri.target)?.into_value();
        Ok(PaymentRequest::to(address).of_coin(uri.coins("amount", CHAIN)?))
    }

    fn token_contract(&self, value: &str) -> Result<String, AddressError> {
        address::validate(value).map(Address::into_value)
    }

    fn address(&self, key: &KeyMaterial, _script: Option<ScriptKind>) -> Result<String, KeyError> {
        if key.kind() != KeyKind::Secp256k1 {
            return Err(KeyError::WrongKeyKind { chain: CHAIN });
        }
        Ok(Body::from_key(&Secp256k1Key::try_from(key)?).to_string())
    }

    fn recognize_key(&self, input: &str) -> Option<&'static str> {
        recognize_web3_key(input)
    }

    fn import_key(
        &self,
        input: &str,
        password: Option<&SecretText>,
    ) -> Result<ImportedKey, KeyError> {
        import_web3_key(input, password)
    }

    fn export_key(&self, key: &KeyMaterial) -> Result<Zeroizing<String>, KeyError> {
        export_web3_key(key, CHAIN)
    }
}
