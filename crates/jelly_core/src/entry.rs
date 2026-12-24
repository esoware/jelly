use std::fmt;

use zeroize::Zeroizing;

use crate::address::{Address, AddressCodec, AddressError};
use crate::error::KeyError;
use crate::script::ScriptKind;
use crate::secret::{KeyMaterial, SecretText};
use crate::spec::ChainSpec;
use crate::uri::payment_uri;

#[derive(Debug)]
pub struct ImportedKey {
    pub material: KeyMaterial,
    /// Set when the encoding names one, as Electrum's `p2wpkh:` prefix does.
    pub named_script: Option<ScriptKind>,
}

/// No network access.
pub trait ChainEntry: Send + Sync + fmt::Debug {
    fn spec(&self) -> &'static ChainSpec;

    fn codec(&self) -> &'static dyn AddressCodec;

    /// The contents of the chain's `endpoints.json`.
    fn default_endpoints(&self) -> &'static str;

    /// Whether `scheme` opens this chain's payment URIs. Override where wallets write more than
    /// one.
    fn reads_scheme(&self, scheme: &str) -> bool {
        scheme.eq_ignore_ascii_case(self.spec().uri_scheme)
    }

    /// Accepts a bare address or a payment URI, ignoring its parameters. Override to refuse a
    /// request that needs something Jelly can't send.
    fn validate_address(&self, value: &str) -> Result<Address, AddressError> {
        let target = payment_uri(self.spec().uri_scheme, value)
            .map_or_else(|| value.trim(), |uri| uri.target);
        self.codec().validate(target)
    }

    /// Override to keep the request as entered when the adapter must read it, such as a
    /// comment the recipient credits the payment by.
    fn payment_target(&self, value: &str) -> Result<String, AddressError> {
        self.validate_address(value).map(Address::into_value)
    }

    /// The address a contact keeps. Override to refuse a request whose payment needs more than
    /// that.
    fn contact_address(&self, value: &str) -> Result<Address, AddressError> {
        self.validate_address(value)
    }

    /// The one spelling of a token's contract. Called only where the spec has tokens. Override
    /// where a contract is spelled unlike a payee, or to refuse one that is the native coin.
    fn token_contract(&self, value: &str) -> Result<String, AddressError> {
        self.codec().validate(value).map(Address::into_value)
    }

    /// `script` comes resolved through [`ChainSpec::resolve_script`], so it's `Some` exactly
    /// for a chain with script flavors.
    fn address(&self, key: &KeyMaterial, script: Option<ScriptKind>) -> Result<String, KeyError>;

    /// Names the key format of `input` without decoding or decrypting a secret.
    fn recognize_key(&self, _input: &str) -> Option<&'static str> {
        None
    }

    /// An encrypted key without a password yields [`KeyError::PasswordRequired`], and an
    /// unknown encoding yields [`KeyError::UnknownFormat`].
    fn import_key(
        &self,
        _input: &str,
        _password: Option<&SecretText>,
    ) -> Result<ImportedKey, KeyError> {
        Err(KeyError::UnknownFormat)
    }

    fn export_key(&self, key: &KeyMaterial) -> Result<Zeroizing<String>, KeyError>;

    fn subaddress(
        &self,
        _account: &KeyMaterial,
        _major: u32,
        _minor: u32,
    ) -> Result<String, KeyError> {
        Err(KeyError::NoSubaddresses { chain: self.spec().chain })
    }

    fn subaddress_key(
        &self,
        _account: &KeyMaterial,
        _major: u32,
        _minor: u32,
    ) -> Result<KeyMaterial, KeyError> {
        Err(KeyError::NoSubaddresses { chain: self.spec().chain })
    }

    fn account_seed_words(&self, _account: &KeyMaterial) -> Result<Zeroizing<String>, KeyError> {
        Err(KeyError::NoSeedWords { chain: self.spec().chain })
    }
}
