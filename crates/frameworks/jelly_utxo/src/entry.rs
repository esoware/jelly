use std::fmt;

use jelly_core::{
    AccountKeyFormat, Address, AddressError, ChainEntry, ChainSpec, ImportedKey, KeyError, KeyKind,
    KeyMaterial, ScriptKind, SecretText, payment_uri,
};
use jelly_keypair::Secp256k1Key;
use zeroize::Zeroizing;

use crate::legacy::is_legacy;
use crate::message;
use crate::params::UtxoParams;
use crate::script::UtxoScript;
use crate::wif::WifFormat;

/// SLIP-132 registers both for Bitcoin and Litecoin.
const ZPUB_VERSION: [u8; 4] = [0x04, 0xb2, 0x47, 0x46];
const YPUB_VERSION: [u8; 4] = [0x04, 0x9d, 0x7c, 0xb2];

pub struct UtxoEntry {
    pub spec: &'static ChainSpec,
    pub params: &'static UtxoParams,
    pub wif: WifFormat,
    /// The version bytes other wallets give the account key of P2PKH addresses.
    pub xpub_version: [u8; 4],
    /// The URI scheme is also the address prefix, as in `CashAddr`.
    pub is_scheme_prefix: bool,
    pub default_endpoints: &'static str,
}

// Leaves out the shipped endpoints so their URLs never reach a log.
impl fmt::Debug for UtxoEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UtxoEntry").field("chain", &self.spec.chain).finish_non_exhaustive()
    }
}

impl ChainEntry for UtxoEntry {
    fn spec(&self) -> &'static ChainSpec {
        self.spec
    }

    fn default_endpoints(&self) -> &'static str {
        self.default_endpoints
    }

    /// A legacy address has no prefix of its own, so it's read without the scheme.
    fn validate_address(&self, value: &str) -> Result<Address, AddressError> {
        let trimmed = value.trim();
        let target = request_target(self.spec, trimmed)?;
        if self.is_scheme_prefix && !is_legacy(target) {
            return self.params.codec.validate(with_scheme(trimmed, target));
        }
        self.params.codec.validate(target)
    }

    fn script_pubkey(&self, address: &str) -> Option<Vec<u8>> {
        self.params.codec.script_pubkey(address)
    }

    fn address_of(&self, script_pubkey: &[u8]) -> Option<String> {
        self.params.codec.address_of(script_pubkey)
    }

    fn address(&self, key: &KeyMaterial, script: Option<ScriptKind>) -> Result<String, KeyError> {
        let resolved = self
            .spec
            .resolve_script(None, script)?
            .expect("a utxo chain spec names its script kinds");
        let pubkey = self.secp256k1_key(key)?.public_compressed();
        self.params.key_address(resolved, &pubkey)
    }

    fn account_key_format(&self, script: Option<ScriptKind>) -> AccountKeyFormat {
        match script.and_then(UtxoScript::of) {
            Some(UtxoScript::P2wpkh) => AccountKeyFormat::Xpub { version: ZPUB_VERSION },
            Some(UtxoScript::P2shP2wpkh) => AccountKeyFormat::Xpub { version: YPUB_VERSION },
            Some(UtxoScript::P2tr) => AccountKeyFormat::TaprootDescriptor,
            Some(UtxoScript::P2pkh) | None => AccountKeyFormat::Xpub { version: self.xpub_version },
        }
    }

    fn recognize_key(&self, input: &str) -> Option<&'static str> {
        self.wif.recognize(input)
    }

    fn import_key(
        &self,
        input: &str,
        _password: Option<&SecretText>,
    ) -> Result<ImportedKey, KeyError> {
        self.wif.import(input)
    }

    fn export_key(&self, key: &KeyMaterial) -> Result<Zeroizing<String>, KeyError> {
        Ok(self.wif.export(&self.secp256k1_key(key)?))
    }

    fn sign_message(
        &self,
        key: &KeyMaterial,
        script: Option<ScriptKind>,
        text: &str,
    ) -> Result<String, KeyError> {
        let resolved = script
            .and_then(UtxoScript::of)
            .ok_or(KeyError::NoMessages { chain: self.spec.chain })?;
        message::sign(self.params.message_magic, &self.secp256k1_key(key)?, resolved, text)
    }
}

impl UtxoEntry {
    fn secp256k1_key(&self, key: &KeyMaterial) -> Result<Secp256k1Key, KeyError> {
        if key.kind() != KeyKind::Secp256k1 {
            return Err(KeyError::WrongKeyKind { chain: self.spec.chain });
        }
        Secp256k1Key::try_from(key)
    }
}

/// BIP-321 voids a request with a `req-` parameter the client doesn't understand, and ignores the
/// case of parameter names, since a QR code often holds the whole request in upper case.
fn request_target<'a>(spec: &ChainSpec, value: &'a str) -> Result<&'a str, AddressError> {
    let Some(uri) = payment_uri(spec.uri_scheme, value) else {
        return Ok(value);
    };
    let chain = spec.chain;
    if uri.params().any(|(name, _)| name.to_ascii_lowercase().starts_with("req-")) {
        return Err(AddressError::UnsupportedRequest { chain });
    }
    // A request with only a lightning invoice has no address at all.
    if uri.target.is_empty() {
        return Err(AddressError::UnsupportedRequest { chain });
    }
    Ok(uri.target)
}

/// Keeps the scheme so an error position counts from where the user's text does.
fn with_scheme<'a>(trimmed: &'a str, target: &'a str) -> &'a str {
    let address = trimmed.split_once('?').map_or(trimmed, |(address, _)| address);
    match address.split_once(':') {
        Some((_, payload)) if payload == target => address,
        Some(_) | None => target,
    }
}
