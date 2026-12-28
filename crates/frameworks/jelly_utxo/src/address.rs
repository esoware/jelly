use std::fmt;

use bitcoin::bech32::primitives::decode::SegwitHrpstringError;
use bitcoin::bech32::{Fe32, Hrp, segwit};
use bitcoin::{Script, ScriptBuf, WitnessProgram, WitnessVersion};
use jelly_core::{Address, AddressError, ChainId};

use crate::legacy::{Base58Versions, Legacy, decode_base58};

#[derive(Debug, Clone, Copy)]
pub struct AddressRefusal {
    /// Lowercase. Matching ignores case, since bech32 permits an all-uppercase spelling.
    pub prefix: &'static str,
    /// Copy the interface renders verbatim.
    pub message: &'static str,
}

/// Goes before any decoding, which can fail with an error that hides what the address is.
pub fn check_refusals(refusals: &[AddressRefusal], trimmed: &str) -> Result<(), AddressError> {
    let lowered = trimmed.to_ascii_lowercase();
    match refusals.iter().find(|refusal| lowered.starts_with(refusal.prefix)) {
        Some(refusal) => Err(AddressError::Refused { message: refusal.message }),
        None => Ok(()),
    }
}

pub trait AddressCodec: Send + Sync + fmt::Debug {
    /// Returns the canonical form.
    fn validate(&self, value: &str) -> Result<Address, AddressError>;

    fn script_pubkey(&self, value: &str) -> Option<Vec<u8>>;

    fn address_of(&self, script_pubkey: &[u8]) -> Option<String>;
}

#[derive(Debug)]
pub struct UtxoCodec {
    pub chain: ChainId,
    pub refusals: &'static [AddressRefusal],
    /// `None` on a chain without segwit, which reads every segwit address as another
    /// network's.
    pub segwit_hrp: Option<&'static str>,
    pub base58: Base58Versions,
}

struct Parsed {
    canonical: String,
    script: ScriptBuf,
}

impl AddressCodec for UtxoCodec {
    fn validate(&self, value: &str) -> Result<Address, AddressError> {
        Ok(Address::assume_canonical(self.chain, self.parse(value)?.canonical))
    }

    fn script_pubkey(&self, value: &str) -> Option<Vec<u8>> {
        Some(self.parse(value).ok()?.script.into_bytes())
    }

    /// Renders every witness version, so a preview never hides a recipient it can
    /// spell.
    fn address_of(&self, script_pubkey: &[u8]) -> Option<String> {
        let script = Script::from_bytes(script_pubkey);
        if let Some(version) = script.witness_version() {
            return segwit::encode(self.hrp()?, Fe32::from(version), &script_pubkey[2..]).ok();
        }
        Legacy::of(script).map(|legacy| self.base58.encode(legacy))
    }
}

impl UtxoCodec {
    fn hrp(&self) -> Option<Hrp> {
        self.segwit_hrp.map(Hrp::parse_unchecked)
    }

    /// Tries bech32 first because it names the network, so another network's address
    /// reports as one instead of as a bad base58 checksum.
    fn parse(&self, value: &str) -> Result<Parsed, AddressError> {
        let chain = self.chain;
        let trimmed = value.trim();
        if trimmed.is_empty() {
            return Err(AddressError::Empty { chain });
        }
        check_refusals(self.refusals, trimmed)?;
        match segwit::decode(trimmed) {
            Ok((parsed_hrp, version, program)) => {
                self.parse_segwit(trimmed, parsed_hrp, version, &program)
            }
            Err(error) => {
                match self.segwit_hrp.and_then(|hrp| segwit_error(chain, hrp, trimmed, &error.0)) {
                    Some(error) => Err(error),
                    None => self.parse_base58(trimmed),
                }
            }
        }
    }

    /// Relies on the decoder having applied every BIP-173 and BIP-350 rule.
    fn parse_segwit(
        &self,
        value: &str,
        parsed_hrp: Hrp,
        version: Fe32,
        program: &[u8],
    ) -> Result<Parsed, AddressError> {
        let chain = self.chain;
        if self.hrp() != Some(parsed_hrp) {
            return Err(AddressError::WrongNetwork { chain });
        }
        let witness_program = WitnessVersion::try_from(version)
            .ok()
            .and_then(|witness_version| WitnessProgram::new(witness_version, program).ok())
            .ok_or(AddressError::WrongLength { chain })?;
        Ok(Parsed {
            canonical: value.to_ascii_lowercase(),
            script: ScriptBuf::new_witness_program(&witness_program),
        })
    }

    fn parse_base58(&self, value: &str) -> Result<Parsed, AddressError> {
        let legacy = self.base58.read(self.chain, &decode_base58(self.chain, value)?)?;
        Ok(Parsed { canonical: value.to_owned(), script: legacy.script_pubkey() })
    }
}

/// No base58 address on a segwit chain starts with the chain's `hrp` and separator, so
/// such a string gets a segwit error instead of a base58 one.
fn segwit_error(
    chain: ChainId,
    hrp: &str,
    value: &str,
    error: &SegwitHrpstringError,
) -> Option<AddressError> {
    Some(match *error {
        SegwitHrpstringError::Unchecked(_) => {
            let (prefix, rest) = value.split_at_checked(hrp.len())?;
            if !prefix.eq_ignore_ascii_case(hrp) || !rest.starts_with('1') {
                return None;
            }
            // The decoder fails unchecked on a character outside the alphabet, a case
            // change, or nothing after the separator.
            let mut is_first_letter_upper = None;
            let broken = value.char_indices().find_map(|(position, character)| {
                let is_upper = character.is_ascii_uppercase();
                let is_case_change = character.is_ascii_alphabetic()
                    && *is_first_letter_upper.get_or_insert(is_upper) != is_upper;
                let is_outside_alphabet =
                    position > hrp.len() && Fe32::from_char(character).is_err();
                (is_case_change || is_outside_alphabet).then_some(position)
            });
            match broken {
                Some(position) => AddressError::Malformed { chain, position },
                None => AddressError::WrongLength { chain },
            }
        }
        SegwitHrpstringError::TooLong(_) => AddressError::WrongLength { chain },
        SegwitHrpstringError::NoData
        | SegwitHrpstringError::InvalidWitnessVersion(_)
        | SegwitHrpstringError::Padding(_)
        | SegwitHrpstringError::WitnessLength(_)
        | SegwitHrpstringError::Checksum(_)
        | _ => AddressError::Checksum { chain },
    })
}

#[cfg(test)]
mod tests {
    use bitcoin::base58;

    use super::*;
    use crate::fixtures::BITCOIN;

    #[test]
    fn length_errors_do_not_confuse_text_and_payload_sizes() {
        for value in [base58::encode_check(&[0; 22]), "2".repeat(51)] {
            let error = BITCOIN.codec.validate(&value).unwrap_err();
            assert_eq!(error, AddressError::WrongLength { chain: ChainId::Bitcoin });
            assert_eq!(
                error.to_string(),
                "The Bitcoin address has an invalid length. Check the address."
            );
        }
    }
}
