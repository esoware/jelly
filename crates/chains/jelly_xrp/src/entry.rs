use bitcoin::secp256k1::{Scalar, SecretKey};
use bs58::Alphabet;
use jelly_core::{
    Address, AddressError, Amount, ChainEntry, ChainSpec, CustomFee, FeeLevel, ImportedKey,
    KeyError, KeyKind, KeyMaterial, PaymentRequest, ScriptKind, SecretText, Transport,
};
use jelly_keypair::{
    HEX_KEY_FORMAT, Secp256k1Key, decode_secret_hex, encode_secret_hex, is_secret_hex,
};
use zeroize::Zeroizing;

use crate::address::{self, pubkey_address};
use crate::config::CHAIN;
use crate::sign::sha512_half;

pub const SPEC: ChainSpec = ChainSpec {
    chain: CHAIN,
    slip44: 144,
    key_kind: KeyKind::Secp256k1,
    default_path: "m/44'/144'/0'/0/{index}",
    script_kinds: &[],
    default_script: None,
    settled_confirmations: 1,
    poll_secs: 4,
    review_secs: 40,
    fee_rate_unit: None,
    fee_levels: &[FeeLevel::Normal],
    custom_fee: Some(CustomFee::Total),
    // About $2. Only an account deletion, which pays the owner reserve, can reach it.
    high_fee: Amount::from_base_units(1_500_000),
    can_pin_nonce: false,
    can_carry_data: false,
    uri_scheme: "xrpl",
    explorer_tx_url: Some("https://livenet.xrpl.org/transactions/{txid}"),
    explorer_address_url: Some("https://livenet.xrpl.org/accounts/{address}"),
    transports: &[Transport::HttpJsonrpc],
    can_bump_fee: false,
    can_cancel: false,
    can_reread_history: true,
    can_delete_account: true,
    has_destination_tags: true,
    has_comments: false,
    has_payment_links: false,
    has_subaddresses: false,
    // An account can hold an issued currency only after a transaction that locks up reserve.
    has_tokens: false,
    needs_account_key: false,
};

pub const ENTRY: &dyn ChainEntry = &XrpEntry;

/// `ripple-keypairs` writes `00` before a secp256k1 key.
fn bare_hex(input: &str) -> &str {
    let input = input.trim();
    input.strip_prefix("00").filter(|key| key.len() == 64).unwrap_or(input)
}

fn is_family_seed(input: &str) -> bool {
    let input = input.trim();
    input.starts_with('s')
        && (27..=31).contains(&input.len())
        && input.bytes().all(|byte| byte.is_ascii_alphanumeric())
}

/// The first account as `ripple-keypairs` derives it, the root key plus one from its public key. Its
/// counters stay 0, since a hash that is no key has odds of 2^-127.
fn family_seed_key(input: &str) -> Result<Zeroizing<[u8; 32]>, KeyError> {
    let bytes = bs58::decode(input.trim())
        .with_alphabet(Alphabet::RIPPLE)
        .with_check(None)
        .into_vec()
        .map(Zeroizing::new)
        .map_err(|_| KeyError::SecretChecksum)?;
    let seed = match bytes.as_slice() {
        [0x21, seed @ ..] if seed.len() == 16 => seed,
        [0x01, 0xe1, 0x4b, ..] => return Err(KeyError::Ed25519Unsupported { chain: CHAIN }),
        _ => return Err(KeyError::UnknownFormat),
    };
    let root = Zeroizing::new(sha512_half(seed, &[0; 4]));
    let root_pubkey = Secp256k1Key::from_secret_bytes(&root)?.public_compressed();
    let mut key = Scalar::from_be_bytes(sha512_half(&root_pubkey, &[0; 8]))
        .ok()
        .and_then(|account| SecretKey::from_slice(root.as_slice()).ok()?.add_tweak(&account).ok())
        .ok_or(KeyError::Derivation)?;
    let secret = Zeroizing::new(key.secret_bytes());
    key.non_secure_erase();
    Ok(secret)
}

#[derive(Debug)]
struct XrpEntry;

impl ChainEntry for XrpEntry {
    fn spec(&self) -> &'static ChainSpec {
        &SPEC
    }

    fn default_endpoints(&self) -> &'static str {
        include_str!("../endpoints.json")
    }

    fn reads_scheme(&self, scheme: &str) -> bool {
        // Wallets wrote `ripple:` before `xrpl:`.
        [SPEC.uri_scheme, "ripple"].iter().any(|own| scheme.eq_ignore_ascii_case(own))
    }

    fn payment_request(&self, value: &str) -> Result<PaymentRequest, AddressError> {
        address::request(value)
    }

    /// Keeps a tag, in an X-address.
    fn validate_address(&self, value: &str) -> Result<Address, AddressError> {
        address::validate(value)
    }

    fn tagged_address(&self, address: &str, tag: u32) -> Option<String> {
        address::validate(&format!("{address}?dt={tag}")).ok().map(Address::into_value)
    }

    fn address(&self, key: &KeyMaterial, _script: Option<ScriptKind>) -> Result<String, KeyError> {
        Ok(pubkey_address(&Secp256k1Key::try_from(key)?.public_compressed()))
    }

    fn recognize_key(&self, input: &str) -> Option<&'static str> {
        if is_secret_hex(bare_hex(input)) {
            return Some(HEX_KEY_FORMAT);
        }
        is_family_seed(input).then_some("XRP family seed")
    }

    fn import_key(
        &self,
        input: &str,
        _password: Option<&SecretText>,
    ) -> Result<ImportedKey, KeyError> {
        if let Some(("ED" | "ed", key)) = input.trim().split_at_checked(2)
            && is_secret_hex(key)
        {
            return Err(KeyError::Ed25519Unsupported { chain: CHAIN });
        }
        let secret = if is_family_seed(input) {
            family_seed_key(input)?
        } else {
            decode_secret_hex(bare_hex(input)).ok_or(KeyError::UnknownFormat)?
        };
        let material = Secp256k1Key::from_secret_bytes(&secret)?.key_material();
        Ok(ImportedKey { material, named_script: None })
    }

    fn export_key(&self, key: &KeyMaterial) -> Result<Zeroizing<String>, KeyError> {
        Ok(Secp256k1Key::try_from(key)?.with_secret_bytes(encode_secret_hex))
    }
}
