use std::fmt;
use std::ops::RangeInclusive;

use zeroize::Zeroizing;

use crate::address::{Address, AddressError};
use crate::amount::Amount;
use crate::cursor::CursorBytes;
use crate::error::KeyError;
use crate::request::{PaymentRequest, RequestedAsset};
use crate::script::ScriptKind;
use crate::secret::{KeyMaterial, SecretText};
use crate::spec::ChainSpec;

#[derive(Debug)]
pub struct ImportedKey {
    pub material: KeyMaterial,
    /// Set when the encoding names one, as Electrum's `p2wpkh:` prefix does.
    pub named_script: Option<ScriptKind>,
}

#[derive(Debug)]
pub struct ImportedAccount {
    pub key: KeyMaterial,
    /// Set when the words carry one.
    pub birthday_unix_secs: Option<i64>,
}

/// How other wallets read the public key of an account.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountKeyFormat {
    /// SLIP-132 gives each address type a version of its own. Most wallets read BIP-32's as P2PKH.
    Xpub { version: [u8; 4] },
    /// SLIP-132 has none for taproot.
    TaprootDescriptor,
}

impl AccountKeyFormat {
    pub const BIP32: Self = Self::Xpub { version: [0x04, 0x88, 0xb2, 0x1e] };
}

/// No network access.
pub trait ChainEntry: Send + Sync + fmt::Debug {
    fn spec(&self) -> &'static ChainSpec;

    /// The contents of the chain's `endpoints.json`.
    fn default_endpoints(&self) -> &'static str;

    /// Override where wallets write more than one scheme.
    fn reads_scheme(&self, scheme: &str) -> bool {
        scheme.eq_ignore_ascii_case(self.spec().uri_scheme)
    }

    /// Accepts a bare address or a payment link, and refuses a link that asks for something Jelly
    /// can't do.
    fn payment_request(&self, value: &str) -> Result<PaymentRequest, AddressError>;

    /// The link that [`Self::payment_request`] reads as `amount` of the coin for `address`, on a chain
    /// with [`ChainSpec::has_payment_links`]. Refuses an amount that no payment can have.
    fn payment_link(&self, _address: &str, _amount: Amount) -> Result<String, AddressError> {
        Err(AddressError::UnsupportedRequest { chain: self.spec().chain })
    }

    fn validate_address(&self, value: &str) -> Result<Address, AddressError> {
        let chain = self.spec().chain;
        let request = self.payment_request(value)?;
        if matches!(request.asset, Some(RequestedAsset::Token { .. })) {
            return Err(AddressError::UnsupportedRequest { chain });
        }
        Ok(Address::assume_canonical(chain, request.address))
    }

    /// The form of `address` that carries `tag`, on a chain that has one.
    fn tagged_address(&self, _address: &str, _tag: u32) -> Option<String> {
        None
    }

    /// The output script that pays `address`, on a chain that has them.
    fn script_pubkey(&self, _address: &str) -> Option<Vec<u8>> {
        None
    }

    /// How history spells the address that `script_pubkey` pays.
    fn address_of(&self, _script_pubkey: &[u8]) -> Option<String> {
        None
    }

    /// How history spells `address`, which can be a form of it that no server lists.
    fn listed_spelling(&self, address: &str) -> String {
        let Ok(address) = self.validate_address(address).map(Address::into_value) else {
            return address.to_owned();
        };
        let listed = self.script_pubkey(&address).and_then(|script| self.address_of(&script));
        listed.unwrap_or(address)
    }

    /// The one spelling of a token's contract. Refuses one that is the native coin.
    fn token_contract(&self, _value: &str) -> Result<String, AddressError> {
        Err(AddressError::NoTokens { chain: self.spec().chain })
    }

    /// `script` comes resolved through [`ChainSpec::resolve_script`], so it's `Some` exactly
    /// for a chain with script flavors.
    fn address(&self, key: &KeyMaterial, script: Option<ScriptKind>) -> Result<String, KeyError>;

    /// For the account of an address of type `script`.
    fn account_key_format(&self, _script: Option<ScriptKind>) -> AccountKeyFormat {
        AccountKeyFormat::BIP32
    }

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

    /// Reads the seed words of the chain's own wallets. Every passphrase opens an account, so a
    /// mistyped one opens another.
    fn import_account(
        &self,
        _words: &str,
        _passphrase: Option<&SecretText>,
    ) -> Result<ImportedAccount, KeyError> {
        Err(KeyError::NoSeedWords { chain: self.spec().chain })
    }

    fn account_seed_words(&self, _account: &KeyMaterial) -> Result<Zeroizing<String>, KeyError> {
        Err(KeyError::NoSeedWords { chain: self.spec().chain })
    }

    /// Shows every payment into the account and spends none.
    fn account_view_key(&self, _account: &KeyMaterial) -> Result<Zeroizing<String>, KeyError> {
        Err(KeyError::NoViewKey { chain: self.spec().chain })
    }

    /// Signs `text` behind the prefix that keeps it from being a transaction. It takes no bytes and
    /// reads no hex, since a hash passed off as a message can be a payment. `script` comes resolved
    /// as in [`Self::address`].
    fn sign_message(
        &self,
        _key: &KeyMaterial,
        _script: Option<ScriptKind>,
        _text: &str,
    ) -> Result<String, KeyError> {
        Err(KeyError::NoMessages { chain: self.spec().chain })
    }

    /// The scan cursor to read the history again with, where passes need more of the old one than
    /// how far it got. `None` keeps nothing.
    fn rewind_scan(&self, _cursor: &CursorBytes) -> Option<CursorBytes> {
        None
    }

    /// What the chain's height can have been at a time. Its start is a safe restore height for a
    /// wallet first used then. Override where a scan has to start somewhere.
    fn height_range_at(&self, _unix_secs: i64) -> Option<RangeInclusive<u64>> {
        None
    }
}
