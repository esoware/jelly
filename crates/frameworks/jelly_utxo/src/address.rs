use std::fmt;

use bitcoin::bech32::primitives::decode::SegwitHrpstringError;
use bitcoin::bech32::{Fe32, Hrp, segwit};
use bitcoin::{Script, ScriptBuf, WitnessProgram, WitnessVersion};
use jelly_core::{AddressError, ChainId};

use crate::legacy::{Base58Versions, Legacy, decode_base58};
use crate::params::AddressRefusal;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedAddress {
    pub canonical: String,
    pub script: ScriptBuf,
}

pub trait AddressCodec: Send + Sync + fmt::Debug {
    /// Every external address, watch rows and recipients alike, passes through here.
    fn parse(&self, value: &str) -> Result<ParsedAddress, AddressError>;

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

impl AddressCodec for UtxoCodec {
    /// Tries bech32 first because it names the network, so another network's address
    /// reports as one instead of as a bad base58 checksum.
    fn parse(&self, value: &str) -> Result<ParsedAddress, AddressError> {
        let chain = self.chain;
        let trimmed = value.trim();
        if trimmed.is_empty() {
            return Err(AddressError::Empty { chain });
        }
        // Before any decoding, which can fail with an error that hides what the address is.
        let is_refused = |refusal: &&AddressRefusal| {
            let start = trimmed.get(..refusal.prefix.len());
            start.is_some_and(|start| start.eq_ignore_ascii_case(refusal.prefix))
        };
        if let Some(refusal) = self.refusals.iter().find(is_refused) {
            return Err(AddressError::Refused { message: refusal.message });
        }
        match segwit::decode(trimmed) {
            Ok((parsed_hrp, version, program)) => {
                self.parse_segwit(trimmed, parsed_hrp, version, &program)
            }
            Err(error) => {
                if let Some(hrp) = self.segwit_hrp
                    && let Some(error) = segwit_error(chain, hrp, trimmed, &error.0)
                {
                    return Err(error);
                }
                self.parse_base58(trimmed)
            }
        }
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

    /// Relies on the decoder having applied every BIP-173 and BIP-350 rule.
    fn parse_segwit(
        &self,
        value: &str,
        parsed_hrp: Hrp,
        version: Fe32,
        program: &[u8],
    ) -> Result<ParsedAddress, AddressError> {
        let chain = self.chain;
        if self.hrp() != Some(parsed_hrp) {
            return Err(AddressError::WrongNetwork { chain });
        }
        let witness_program = WitnessVersion::try_from(version)
            .ok()
            .and_then(|witness_version| WitnessProgram::new(witness_version, program).ok())
            .ok_or(AddressError::WrongLength { chain })?;
        Ok(ParsedAddress {
            canonical: value.to_ascii_lowercase(),
            script: ScriptBuf::new_witness_program(&witness_program),
        })
    }

    fn parse_base58(&self, value: &str) -> Result<ParsedAddress, AddressError> {
        let legacy = self.base58.read(self.chain, &decode_base58(self.chain, value)?)?;
        Ok(ParsedAddress { canonical: value.to_owned(), script: legacy.script_pubkey() })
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
            if rest.len() == 1 {
                AddressError::WrongLength { chain }
            } else {
                AddressError::Malformed { chain }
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
            let error = BITCOIN.codec.parse(&value).unwrap_err();
            assert_eq!(error, AddressError::WrongLength { chain: ChainId::Bitcoin });
            assert_eq!(
                error.to_string(),
                "The Bitcoin address has an invalid length. Check the address."
            );
        }
    }
}
