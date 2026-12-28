use std::fmt;

use jelly_core::{
    AccountKeyFormat, AddressError, Amount, ChainEntry, ChainSpec, ImportedKey, KeyError, KeyKind,
    KeyMaterial, PaymentRequest, ScriptKind, SecretText, check_requestable, payment_uri,
};
use jelly_keypair::Secp256k1Key;
use zeroize::Zeroizing;

use crate::legacy::is_legacy;
use crate::message;
use crate::params::UtxoParams;
use crate::script::UtxoScript;
use crate::wif::WifFormat;
use bitcoin::ScriptBuf;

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
    fn payment_request(&self, value: &str) -> Result<PaymentRequest, AddressError> {
        let chain = self.spec.chain;
        let trimmed = value.trim();
        let uri = payment_uri(self.spec.uri_scheme, trimmed);
        let mut amount = None;
        if let Some(uri) = uri {
            uri.check(chain)?;
            // A request with only a lightning invoice has no address at all.
            if uri.target.is_empty() {
                return Err(AddressError::UnsupportedRequest { chain });
            }
            amount = uri.coins("amount", chain)?;
            if amount.is_some_and(|amount| amount > self.params.max_money) {
                return Err(AddressError::RequestedAmount { chain });
            }
        }
        let target = uri.map_or(trimmed, |uri| uri.target);
        let address = if self.is_scheme_prefix && !is_legacy(target) {
            self.params.codec.validate(with_scheme(trimmed, target))?
        } else {
            self.params.codec.validate(target)?
        };
        Ok(PaymentRequest::to(address.into_value()).of_coin(amount))
    }

    fn payment_link(&self, address: &str, amount: Amount) -> Result<String, AddressError> {
        let ChainSpec { chain, uri_scheme, .. } = *self.spec;
        let script = self.params.codec.script_pubkey(address);
        let script = ScriptBuf::from(script.ok_or(AddressError::Invalid { chain })?);
        let least = self.params.dust_threshold(&script);
        check_requestable(chain, amount, least, self.params.max_money)?;
        let scheme = format!("{uri_scheme}:");
        let target = address.strip_prefix(&scheme).unwrap_or(address);
        Ok(format!("{scheme}{target}?amount={}", amount.format(chain.native_decimals())))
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

/// Keeps the scheme so an error position counts from where the user's text does.
fn with_scheme<'a>(trimmed: &'a str, target: &'a str) -> &'a str {
    let address = trimmed.split_once('?').map_or(trimmed, |(address, _)| address);
    match address.split_once(':') {
        Some((_, payload)) if payload == target => address,
        Some(_) | None => target,
    }
}
