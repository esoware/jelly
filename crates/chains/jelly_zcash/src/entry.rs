use jelly_core::{
    AddressError, Amount, ChainEntry, ChainSpec, CustomFee, FeeLevel, ImportedKey, KeyError,
    KeyKind, KeyMaterial, PaymentRequest, ScriptKind, SearchPath, SecretText, Transport,
    check_requestable, payment_uri,
};
use jelly_keypair::{
    HEX_KEY_FORMAT, Secp256k1Key, decode_secret_hex, is_secret_hex, wif_decode, wif_encode,
    wif_version,
};
use zeroize::Zeroizing;

use crate::address::{self, pubkey_address};
use crate::config::{CHAIN, DUST_ZAT};
use zcash_protocol::value::MAX_MONEY;

/// zcashd kept Bitcoin's WIF version byte.
const WIF_VERSION: u8 = 0x80;

const WIF_FORMAT: &str = "Bitcoin WIF key";

pub const SPEC: ChainSpec = ChainSpec {
    chain: CHAIN,
    slip44: 133,
    key_kind: KeyKind::Secp256k1,
    default_path: "m/44'/133'/0'/0/{index}",
    search_paths: &[SearchPath::new(
        "m/44'/133'/{account}'/{scope}/{index}",
        Some(ScriptKind::P2pkh),
    )],
    script_kinds: &[ScriptKind::P2pkh],
    default_script: Some(ScriptKind::P2pkh),
    // ZIP 315 waits ten blocks before trusting funds someone else sent.
    settled_confirmations: 10,
    poll_secs: 30,
    review_secs: 300,
    fee_rate_unit: None,
    fee_levels: &[FeeLevel::Normal],
    custom_fee: Some(CustomFee::Total),
    // About $2.
    high_fee: Amount::from_base_units(160_000),
    can_pin_nonce: false,
    can_carry_data: false,
    uri_scheme: "zcash",
    address_family: CHAIN,
    address_prefixes: &["t1", "t3"],
    explorer_tx_url: Some("https://blockbook.zec.zelcore.io/tx/{txid}"),
    explorer_address_url: Some("https://blockbook.zec.zelcore.io/address/{address}"),
    transports: &[Transport::Blockbook],
    can_bump_fee: false,
    can_cancel: false,
    can_sign_messages: false,
    can_reread_history: false,
    can_delete_account: false,
    has_destination_tags: false,
    has_comments: false,
    has_payment_links: true,
    has_subaddresses: false,
    has_tokens: false,
    needs_account_key: false,
};

pub const ENTRY: &dyn ChainEntry = &ZcashEntry;

#[derive(Debug)]
struct ZcashEntry;

impl ChainEntry for ZcashEntry {
    fn spec(&self) -> &'static ChainSpec {
        &SPEC
    }

    fn default_endpoints(&self) -> &'static str {
        include_str!("../endpoints.json")
    }

    /// ZIP 321 lets a URI name its payee in an `address` parameter instead of the path, and numbers
    /// the parameters of any payment after the first. Only a shielded payee can receive a memo.
    fn payment_request(&self, value: &str) -> Result<PaymentRequest, AddressError> {
        let Some(uri) = payment_uri(SPEC.uri_scheme, value) else {
            return Ok(PaymentRequest::to(address::validate(value.trim())?.into_value()));
        };
        let unsupported = AddressError::UnsupportedRequest { chain: CHAIN };
        uri.check(CHAIN)?;
        if uri.params().any(|(name, _)| name.contains('.')) || uri.param("memo").is_some() {
            return Err(unsupported);
        }
        let target = match (uri.target, uri.param("address")) {
            ("", Some(address)) => address.trim(),
            (target, None) => target,
            (_, Some(_)) => return Err(unsupported),
        };
        if target.is_empty() {
            return Err(unsupported);
        }
        let address = address::validate(target)?.into_value();
        let amount = uri.coins("amount", CHAIN)?;
        if amount.is_some_and(|amount| amount > Amount::from(MAX_MONEY)) {
            return Err(AddressError::RequestedAmount { chain: CHAIN });
        }
        Ok(PaymentRequest::to(address).of_coin(amount))
    }

    fn payment_link(&self, address: &str, amount: Amount) -> Result<String, AddressError> {
        check_requestable(CHAIN, amount, Amount::from(DUST_ZAT), Amount::from(MAX_MONEY))?;
        Ok(format!("zcash:{address}?amount={}", amount.format(CHAIN.native_decimals())))
    }

    fn script_pubkey(&self, address: &str) -> Option<Vec<u8>> {
        address::script_pubkey(address)
    }

    fn address_of(&self, script_pubkey: &[u8]) -> Option<String> {
        address::address_of(script_pubkey)
    }

    fn address(&self, key: &KeyMaterial, script: Option<ScriptKind>) -> Result<String, KeyError> {
        match script {
            Some(ScriptKind::P2pkh) => {
                pubkey_address(&Secp256k1Key::try_from(key)?.public_compressed())
            }
            Some(
                script @ (ScriptKind::P2tr
                | ScriptKind::P2wpkh
                | ScriptKind::P2shP2wpkh
                | ScriptKind::TonV5r1
                | ScriptKind::TonV4r2
                | ScriptKind::TonTelegram
                | ScriptKind::TonV3r2
                | ScriptKind::TonV3r1),
            ) => Err(KeyError::ScriptUnsupported { chain: CHAIN, script }),
            None => Err(KeyError::internal("script kind unresolved")),
        }
    }

    fn recognize_key(&self, input: &str) -> Option<&'static str> {
        if is_secret_hex(input) {
            return Some(HEX_KEY_FORMAT);
        }
        (wif_version(input) == Some(WIF_VERSION)).then_some(WIF_FORMAT)
    }

    fn import_key(
        &self,
        input: &str,
        _password: Option<&SecretText>,
    ) -> Result<ImportedKey, KeyError> {
        let key = if let Some(secret) = decode_secret_hex(input) {
            Secp256k1Key::from_secret_bytes(&secret)?
        } else {
            let wif = wif_decode(input)?;
            if wif.version != WIF_VERSION {
                return Err(KeyError::UnknownFormat);
            }
            // Addresses derive from the compressed key, but an uncompressed WIF's funds sit
            // at the uncompressed key's address.
            if !wif.is_compressed {
                return Err(KeyError::UncompressedKey);
            }
            wif.key
        };
        Ok(ImportedKey { material: key.key_material(), named_script: None })
    }

    fn export_key(&self, key: &KeyMaterial) -> Result<Zeroizing<String>, KeyError> {
        Ok(Secp256k1Key::try_from(key)?.with_secret_bytes(|secret| wif_encode(secret, WIF_VERSION)))
    }
}
