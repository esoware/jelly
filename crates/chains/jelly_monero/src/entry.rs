use std::ops::RangeInclusive;

use jelly_core::{
    AddressError, Amount, ChainEntry, ChainSpec, CustomFee, FeeLevel, ImportedAccount, KeyError,
    KeyKind, KeyMaterial, PaymentRequest, ScriptKind, SecretText, Transport, check_requestable,
};
use zeroize::Zeroizing;

use crate::account::MoneroAccount;
use crate::address;
use crate::params::{self, CHAIN, FEE_RATE_UNIT};
use crate::seed;

pub const SPEC: ChainSpec = ChainSpec {
    chain: CHAIN,
    slip44: 128,
    key_kind: KeyKind::MoneroSpend,
    default_path: "m/44'/128'/{index}'",
    search_paths: &[],
    script_kinds: &[],
    default_script: None,
    settled_confirmations: 10,
    poll_secs: 10,
    review_secs: 300,
    fee_rate_unit: Some(FEE_RATE_UNIT),
    fee_levels: &FeeLevel::ALL,
    custom_fee: Some(CustomFee::Rate),
    // About $2.
    high_fee: Amount::from_base_units(3_400_000_000),
    can_pin_nonce: false,
    can_carry_data: false,
    uri_scheme: "monero",
    address_family: CHAIN,
    address_prefixes: &["4", "8"],
    explorer_tx_url: Some("https://xmrchain.net/tx/{txid}"),
    explorer_address_url: None,
    transports: &[Transport::MoneroRpc],
    can_bump_fee: false,
    can_cancel: false,
    can_sign_messages: false,
    can_reread_history: false,
    can_delete_account: false,
    has_destination_tags: false,
    has_comments: false,
    has_payment_links: true,
    has_subaddresses: true,
    has_tokens: false,
    needs_account_key: true,
};

pub const ENTRY: &dyn ChainEntry = &MoneroEntry;

#[derive(Debug)]
struct MoneroEntry;

impl ChainEntry for MoneroEntry {
    fn spec(&self) -> &'static ChainSpec {
        &SPEC
    }

    fn default_endpoints(&self) -> &'static str {
        include_str!("../endpoints.json")
    }

    fn payment_request(&self, value: &str) -> Result<PaymentRequest, AddressError> {
        address::request(value)
    }

    fn payment_link(&self, address: &str, amount: Amount) -> Result<String, AddressError> {
        check_requestable(CHAIN, amount, Amount::ZERO, Amount::from(u64::MAX))?;
        Ok(format!("monero:{address}?tx_amount={}", amount.format(CHAIN.native_decimals())))
    }

    fn address(&self, key: &KeyMaterial, _script: Option<ScriptKind>) -> Result<String, KeyError> {
        Ok(MoneroAccount::try_from(key)?.address(0, 0))
    }

    /// The account's seed words are its one export.
    fn export_key(&self, _key: &KeyMaterial) -> Result<Zeroizing<String>, KeyError> {
        Err(KeyError::Internal { context: "a monero address has no key of its own" })
    }

    fn subaddress(
        &self,
        account: &KeyMaterial,
        major: u32,
        minor: u32,
    ) -> Result<String, KeyError> {
        Ok(MoneroAccount::try_from(account)?.address(major, minor))
    }

    fn import_account(
        &self,
        words: &str,
        passphrase: Option<&SecretText>,
    ) -> Result<ImportedAccount, KeyError> {
        seed::import(words, passphrase)
    }

    fn account_seed_words(&self, account: &KeyMaterial) -> Result<Zeroizing<String>, KeyError> {
        Ok(MoneroAccount::try_from(account)?.to_seed_words())
    }

    fn account_view_key(&self, account: &KeyMaterial) -> Result<Zeroizing<String>, KeyError> {
        Ok(MoneroAccount::try_from(account)?.view_key_hex())
    }

    fn height_range_at(&self, unix_secs: i64) -> Option<RangeInclusive<u64>> {
        Some(params::height_range_at(unix_secs))
    }
}
