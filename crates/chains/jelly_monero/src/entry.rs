use std::ops::RangeInclusive;

use jelly_core::{
    AddressError, Amount, ChainEntry, ChainSpec, CustomFee, FeeLevel, KeyError, KeyKind,
    KeyMaterial, PaymentRequest, ScriptKind, Transport, check_requestable,
};
use zeroize::Zeroizing;

use crate::account::MoneroAccount;
use crate::address;
use crate::params::{CHAIN, FEE_RATE_UNIT};

pub const SPEC: ChainSpec = ChainSpec {
    chain: CHAIN,
    slip44: 128,
    key_kind: KeyKind::MoneroSpend,
    default_path: "m/44'/128'/{index}'",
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
    explorer_tx_url: Some("https://xmrchain.net/tx/{txid}"),
    explorer_address_url: None,
    transports: &[Transport::MoneroRpc],
    can_bump_fee: false,
    can_cancel: false,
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

/// Two days, for a clock set wrong.
const BIRTH_MARGIN_BLOCKS: u64 = 2 * 720;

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

    fn account_seed_words(&self, account: &KeyMaterial) -> Result<Zeroizing<String>, KeyError> {
        Ok(MoneroAccount::try_from(account)?.to_seed_words())
    }

    /// Leaves 90 days on each side for a clock set wrong.
    fn height_range_at(&self, unix_secs: i64) -> Option<RangeInclusive<u64>> {
        const MARGIN_BLOCKS: i64 = 90 * 720;
        let likely = likely_height_at(unix_secs);
        let height = |blocks: i64| u64::try_from(blocks).unwrap_or_default();
        Some(height(likely - MARGIN_BLOCKS)..=height(likely + MARGIN_BLOCKS))
    }
}

/// wallet2's `get_approximate_blockchain_height`.
const fn likely_height_at(unix_secs: i64) -> i64 {
    // Counts from the hard fork of August 2022, at block 2,689,608.
    unix_secs.saturating_sub(1_656_629_118) / 120 + 2_689_608 - 33_600
}

/// The newest block a scan may start at for a phrase generated then.
pub(crate) fn newest_start(generated_at_unix_secs: i64) -> u64 {
    let likely = u64::try_from(likely_height_at(generated_at_unix_secs)).unwrap_or_default();
    likely.saturating_sub(BIRTH_MARGIN_BLOCKS)
}

/// Also counts back from the tip, since the estimate gains about 450 blocks a year on the chain.
/// `None` if the clock was set back, which leaves the time of the phrase in doubt.
pub(crate) fn start_height(
    generated_at_unix_secs: i64,
    now_unix_secs: i64,
    tip: u64,
) -> Option<u64> {
    let age_secs = u64::try_from(now_unix_secs.saturating_sub(generated_at_unix_secs)).ok()?;
    let born_at = tip.saturating_sub(age_secs / 120);
    Some(born_at.saturating_sub(BIRTH_MARGIN_BLOCKS).min(newest_start(generated_at_unix_secs)))
}
