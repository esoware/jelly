use std::ops::RangeInclusive;

use jelly_core::{
    Address, AddressCodec, AddressError, Amount, ChainEntry, ChainSpec, CustomFee, FeeLevel,
    KeyError, KeyKind, KeyMaterial, ScriptKind, Transport,
};
use zeroize::Zeroizing;

use crate::address::{CODEC, request_target};
use crate::keys::MoneroKeys;
use crate::params::{self, CHAIN, FEE_RATE_UNIT};

pub const SPEC: ChainSpec = ChainSpec {
    chain: CHAIN,
    slip44: 128,
    key_kind: KeyKind::MoneroSpend,
    default_path: "m/44'/128'/{index}'",
    script_kinds: &[],
    default_script: None,
    settled_confirmations: 10,
    poll_secs: 2,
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
    can_track_sends: true,
    can_delete_account: false,
    has_destination_tags: false,
    has_comments: false,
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

    fn codec(&self) -> &'static dyn AddressCodec {
        CODEC
    }

    fn default_endpoints(&self) -> &'static str {
        include_str!("../endpoints.json")
    }

    fn validate_address(&self, value: &str) -> Result<Address, AddressError> {
        CODEC.validate(request_target(value)?)
    }

    fn address(&self, key: &KeyMaterial, _script: Option<ScriptKind>) -> Result<String, KeyError> {
        Ok(MoneroKeys::try_from(key)?.address(0, 0))
    }

    fn export_key(&self, key: &KeyMaterial) -> Result<Zeroizing<String>, KeyError> {
        Ok(MoneroKeys::try_from(key)?.spend_secret_hex())
    }

    fn subaddress(
        &self,
        account: &KeyMaterial,
        major: u32,
        minor: u32,
    ) -> Result<String, KeyError> {
        Ok(MoneroKeys::try_from(account)?.address(major, minor))
    }

    fn subaddress_key(
        &self,
        account: &KeyMaterial,
        major: u32,
        minor: u32,
    ) -> Result<KeyMaterial, KeyError> {
        Ok(MoneroKeys::try_from(account)?.key_material_at(major, minor))
    }

    fn account_seed_words(&self, account: &KeyMaterial) -> Result<Zeroizing<String>, KeyError> {
        Ok(MoneroKeys::try_from(account)?.to_seed_words())
    }

    fn height_range_at(&self, unix_secs: i64) -> Option<RangeInclusive<u64>> {
        Some(params::height_range_at(unix_secs))
    }
}
