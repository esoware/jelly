use std::fmt;

use alloy::primitives::Address as EvmAddress;
use jelly_core::{
    AddressError, Amount, ChainEntry, ChainId, ChainSpec, CursorBytes, ImportedKey, KeyError,
    KeyMaterial, PaymentRequest, PaymentUri, RequestedAsset, ScriptKind, SecretText, payment_uri,
};
use jelly_keypair::{Secp256k1Key, export_web3_key, import_web3_key, recognize_web3_key};
use zeroize::Zeroizing;

use crate::cursor::ScanCursor;
use crate::params::EvmParams;
use crate::{abi, address};

pub struct EvmEntry {
    pub spec: &'static ChainSpec,
    pub params: &'static EvmParams,
    pub default_endpoints: &'static str,
}

// Leaves out the endpoints so their URLs never reach a log.
impl fmt::Debug for EvmEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EvmEntry").field("chain", &self.spec.chain).finish_non_exhaustive()
    }
}

impl ChainEntry for EvmEntry {
    fn spec(&self) -> &'static ChainSpec {
        self.spec
    }

    fn default_endpoints(&self) -> &'static str {
        self.default_endpoints
    }

    fn payment_request(&self, value: &str) -> Result<PaymentRequest, AddressError> {
        let chain = self.params.chain;
        let Some(uri) = payment_uri(self.spec.uri_scheme, value) else {
            return Ok(PaymentRequest::to(payee(chain, value)?));
        };
        uri.check(chain)?;
        let (target, function) = request_target(self.params, &uri)?;
        let amount = |name| uri.param(name).map(|text| units_of(text, chain)).transpose();
        match (function, uri.param("address")) {
            (None, _) if !target.is_empty() => {
                Ok(PaymentRequest::to(payee(chain, target)?).of_coin(amount("value")?))
            }
            // The call moves tokens of the contract, and its `address` is who gets them.
            (Some("transfer"), Some(recipient)) if uri.param("value").is_none() => {
                Ok(PaymentRequest {
                    asset: Some(RequestedAsset::Token { contract: self.token_contract(target)? }),
                    amount: amount("uint256")?,
                    ..PaymentRequest::to(payee(chain, recipient)?)
                })
            }
            _ => Err(AddressError::UnsupportedRequest { chain }),
        }
    }

    /// One this build can't read stops every pass, so it's replaced too.
    fn rewind_scan(&self, cursor: &CursorBytes) -> Option<CursorBytes> {
        let mut cursor = cursor.with_bytes(ScanCursor::decode).unwrap_or_default();
        cursor.rewind();
        Some(CursorBytes::new(cursor.encode()))
    }

    fn token_contract(&self, value: &str) -> Result<String, AddressError> {
        let contract = address::parse(self.params.chain, value)?;
        // Search indexes, Bor, and the OP Stack keep the native coin at these, and as a token it
        // would count twice.
        let is_native = contract.is_zero()
            || (self.params.has_native_transfer_logs && contract == abi::BOR_NATIVE_TOKEN)
            || (self.params.has_l1_data_fee && contract == abi::LEGACY_ETH);
        if is_native {
            return Err(AddressError::Invalid { chain: self.params.chain });
        }
        Ok(contract.to_checksum(None))
    }

    fn address(&self, key: &KeyMaterial, _script: Option<ScriptKind>) -> Result<String, KeyError> {
        Ok(EvmAddress::from(Secp256k1Key::try_from(key)?.keccak_address()).to_checksum(None))
    }

    fn recognize_key(&self, input: &str) -> Option<&'static str> {
        recognize_web3_key(input)
    }

    fn import_key(
        &self,
        input: &str,
        password: Option<&SecretText>,
    ) -> Result<ImportedKey, KeyError> {
        import_web3_key(input, password)
    }

    fn export_key(&self, key: &KeyMaterial) -> Result<Zeroizing<String>, KeyError> {
        export_web3_key(key)
    }
}

/// Refuses the zero address, which explorers name as the sender of every minted token, so it gets
/// copied by mistake.
fn payee(chain: ChainId, value: &str) -> Result<String, AddressError> {
    let address = address::parse(chain, value)?;
    if address.is_zero() {
        return Err(AddressError::Invalid { chain });
    }
    Ok(address.to_checksum(None))
}

/// EIP-681 numbers are in base units and can have a fraction and an exponent, as in `2.014e18`.
fn units_of(text: &str, chain: ChainId) -> Result<Amount, AddressError> {
    let (number, exponent) = text.split_once(['e', 'E']).unwrap_or((text, "0"));
    // `Amount` counts the zeros at the end of a fraction as precision.
    let number = if number.contains('.') && number.ends_with('0') {
        let shortest = number.trim_end_matches('0');
        shortest.strip_suffix('.').unwrap_or(shortest)
    } else {
        number
    };
    let amount = exponent.parse().ok().and_then(|exponent| Amount::parse(number, exponent).ok());
    amount.filter(|amount| !amount.is_zero()).ok_or(AddressError::RequestedAmount { chain })
}

/// The address that an EIP-681 request names, and the function it calls there.
fn request_target<'a>(
    params: &EvmParams,
    uri: &PaymentUri<'a>,
) -> Result<(&'a str, Option<&'a str>), AddressError> {
    let chain = params.chain;
    let target = uri.target.strip_prefix("pay-").unwrap_or(uri.target);
    let (target, function) = match target.split_once('/') {
        Some((target, function)) => (target, Some(function)),
        None => (target, None),
    };
    let address = match target.split_once('@') {
        Some((address, id)) => {
            if chain_id_of(id) != Some(params.chain_id) {
                return Err(AddressError::WrongNetwork { chain });
            }
            address
        }
        None => target,
    };
    Ok((address.trim(), function))
}

/// EIP-681 writes the chain id in decimal, and some wallets write it in hex.
fn chain_id_of(text: &str) -> Option<u64> {
    match text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
        Some(hex) => u64::from_str_radix(hex, 16).ok(),
        None => text.parse().ok(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eip_681_chain_ids_read_in_decimal_or_hex() {
        assert_eq!(chain_id_of("56"), Some(56));
        assert_eq!(chain_id_of("0x38"), Some(56));
        assert_eq!(chain_id_of("0X38"), Some(56));
        assert_eq!(chain_id_of("bsc"), None);
        assert_eq!(chain_id_of(""), None);
    }
}
