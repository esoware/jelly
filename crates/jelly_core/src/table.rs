use std::fmt;

use crate::address::{Address, AddressError};
use crate::amount::Amount;
use crate::chain::ChainId;
use crate::entry::{ChainEntry, ImportedKey};
use crate::error::KeyError;
use crate::request::PaymentRequest;
use crate::secret::SecretText;
use crate::spec::ChainSpec;
use crate::token::is_invisible;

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
        self.entry(chain)
            .validate_address(trimmed)
            .map_err(|error| self.explain_address(chain, trimmed, error))
    }

    /// Asks for `amount` of the coin. `address` can be in any spelling.
    pub fn payment_link(
        &self,
        chain: ChainId,
        address: &str,
        amount: Amount,
    ) -> Result<String, KeyError> {
        let address = self.validate_address(chain, address)?;
        Ok(self.entry(chain).payment_link(address.value(), amount)?)
    }

    pub fn payment_request(&self, chain: ChainId, value: &str) -> Result<PaymentRequest, KeyError> {
        let trimmed = self.refuse_foreign_scheme(chain, value)?;
        self.entry(chain)
            .payment_request(trimmed)
            .map_err(|error| self.explain_address(chain, trimmed, error))
    }

    pub fn token_contract(&self, chain: ChainId, value: &str) -> Result<String, KeyError> {
        let trimmed = trim_pasted(value);
        self.entry(chain).token_contract(trimmed).map_err(|error| {
            self.explain(chain, trimmed, error, |entry| entry.token_contract(trimmed).is_ok())
        })
    }

    fn explain_address(&self, chain: ChainId, value: &str, error: AddressError) -> KeyError {
        self.explain(chain, value, error, |entry| entry.validate_address(value).is_ok())
    }

    /// Asks the other chains only after `chain` refused the text, since some share a format.
    fn explain(
        &self,
        chain: ChainId,
        value: &str,
        error: AddressError,
        is_accepted_by: impl Fn(&dyn ChainEntry) -> bool,
    ) -> KeyError {
        match error {
            AddressError::Malformed { .. }
            | AddressError::Invalid { .. }
            | AddressError::Checksum { .. }
            | AddressError::WrongLength { .. }
            | AddressError::WrongNetwork { .. } => {}
            AddressError::Empty { .. }
            | AddressError::OtherChain { .. }
            | AddressError::Name
            | AddressError::Refused { .. }
            | AddressError::NoTokens { .. }
            | AddressError::UnsupportedRequest { .. }
            | AddressError::RequestedAmount { .. }
            | AddressError::AmountOutOfRange { .. }
            | AddressError::Shielded => return KeyError::Address(error),
        }
        if value.contains('.') && !value.contains([':', '/', '?']) {
            return KeyError::Address(AddressError::Name);
        }
        let mut accepting = self.entries.iter().filter(|entry| is_accepted_by(**entry));
        KeyError::Address(accepting.next().map_or(error, |entry| AddressError::OtherChain {
            found: entry.spec().chain,
            is_shared: accepting.next().is_some(),
            chain,
        }))
    }

    fn refuse_foreign_scheme<'a>(
        &self,
        chain: ChainId,
        value: &'a str,
    ) -> Result<&'a str, KeyError> {
        let trimmed = trim_pasted(value);
        if let Some((scheme, _)) = trimmed.split_once(':')
            && !self.entry(chain).reads_scheme(scheme)
            && self.entries.iter().any(|entry| entry.reads_scheme(scheme))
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

/// Text copied from a chat or a right-to-left page can carry marks that draw nothing.
fn trim_pasted(value: &str) -> &str {
    value.trim_matches(|c: char| c.is_whitespace() || is_invisible(c))
}
