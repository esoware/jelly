use std::fmt;

use crate::address::{Address, AddressError};
use crate::chain::ChainId;
use crate::entry::{ChainEntry, ImportedKey};
use crate::error::KeyError;
use crate::secret::SecretText;
use crate::spec::ChainSpec;

pub struct ChainTable {
    entries: [&'static dyn ChainEntry; ChainId::COUNT],
}

impl fmt::Debug for ChainTable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChainTable").field("chains", &ChainId::ALL).finish()
    }
}

impl ChainTable {
    /// `entries` must be in [`ChainId::ALL`] order.
    pub fn new(entries: &[&'static dyn ChainEntry; ChainId::COUNT]) -> Self {
        for (chain, entry) in ChainId::ALL.into_iter().zip(entries) {
            assert_eq!(
                entry.spec().chain,
                chain,
                "the chain table entry for {chain} declares {}",
                entry.spec().chain
            );
        }
        Self { entries: *entries }
    }

    pub fn entry(&self, chain: ChainId) -> &'static dyn ChainEntry {
        // A discriminant is its index in `ALL`, and `new` checked each slot.
        self.entries[chain as usize]
    }

    pub fn spec(&self, chain: ChainId) -> &'static ChainSpec {
        self.entry(chain).spec()
    }

    pub fn entries(&self) -> &[&'static dyn ChainEntry] {
        &self.entries
    }

    /// Refuses another chain's payment URI as the wrong network, not a malformed address.
    pub fn validate_address(&self, chain: ChainId, value: &str) -> Result<Address, KeyError> {
        let trimmed = self.refuse_foreign_scheme(chain, value)?;
        Ok(self.entry(chain).validate_address(trimmed)?)
    }

    pub fn payment_target(&self, chain: ChainId, value: &str) -> Result<String, KeyError> {
        let trimmed = self.refuse_foreign_scheme(chain, value)?;
        Ok(self.entry(chain).payment_target(trimmed)?)
    }

    pub fn token_contract(&self, chain: ChainId, value: &str) -> Result<String, KeyError> {
        if !self.spec(chain).has_tokens {
            return Err(KeyError::Address(AddressError::NoTokens { chain }));
        }
        Ok(self.entry(chain).token_contract(value.trim())?)
    }

    fn refuse_foreign_scheme<'a>(
        &self,
        chain: ChainId,
        value: &'a str,
    ) -> Result<&'a str, KeyError> {
        let trimmed = value.trim();
        let own_scheme = self.spec(chain).uri_scheme;
        if let Some((scheme, _)) = trimmed.split_once(':')
            && !scheme.eq_ignore_ascii_case(own_scheme)
            && self.entries.iter().any(|entry| scheme.eq_ignore_ascii_case(entry.spec().uri_scheme))
        {
            return Err(KeyError::Address(AddressError::WrongNetwork { chain }));
        }
        Ok(trimmed)
    }

    pub fn import_key(
        &self,
        chain: ChainId,
        input: &str,
        password: Option<&SecretText>,
    ) -> Result<ImportedKey, KeyError> {
        match self.entry(chain).import_key(input, password) {
            Err(KeyError::UnknownFormat) => {}
            outcome => return outcome,
        }
        let claimed = self
            .entries
            .iter()
            .filter(|entry| entry.spec().chain != chain)
            .find_map(|entry| entry.recognize_key(input));
        match claimed {
            Some(format) => Err(KeyError::WrongChain { format, chain }),
            None => Err(KeyError::UnknownFormat),
        }
    }
}
