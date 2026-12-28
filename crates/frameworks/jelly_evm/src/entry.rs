use std::fmt;

use alloy::primitives::{Address as EvmAddress, eip191_hash_message, hex};
use jelly_core::{
    AddressError, Amount, ChainEntry, ChainId, ChainSpec, CursorBytes, ImportedKey, KeyError,
    KeyKind, KeyMaterial, PaymentRequest, PaymentUri, RequestedAsset, ScriptKind, SecretText,
    payment_uri, requested_units,
};
use jelly_keypair::{Secp256k1Key, export_web3_key, import_web3_key, recognize_web3_key};
use zeroize::Zeroizing;

use crate::abi;
use crate::address;
use crate::cursor::ScanCursor;
use crate::params::EvmParams;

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

    /// Refuses the zero address, which explorers name as the sender of every minted token, so it
    /// gets copied by mistake.
    fn payment_request(&self, value: &str) -> Result<PaymentRequest, AddressError> {
        let chain = self.params.chain;
        let Some(uri) = payment_uri(self.spec.uri_scheme, value) else {
            return Ok(PaymentRequest::to(payee(chain, value)?));
        };
        uri.check(chain)?;
        let (target, function) = request_target(self.params, &uri)?;
        let unsupported = AddressError::UnsupportedRequest { chain };
        let amount = |name| uri.param(name).map(|text| units_of(text, chain)).transpose();
        match function {
            None if target.is_empty() => Err(unsupported),
            None => Ok(PaymentRequest::to(payee(chain, target)?).of_coin(amount("value")?)),
            // The call moves tokens of the contract, and its `address` is who gets them.
            Some("transfer") if uri.param("value").is_none() => {
                let recipient = uri.param("address").map_or_default(str::trim);
                if recipient.is_empty() {
                    return Err(unsupported);
                }
                let contract = self.token_contract(target)?;
                Ok(PaymentRequest {
                    asset: Some(RequestedAsset::Token { contract }),
                    amount: amount("uint256")?,
                    ..PaymentRequest::to(payee(chain, recipient)?)
                })
            }
            Some(_) => Err(unsupported),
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
        Ok(EvmAddress::from(self.secp256k1_key(key)?.keccak_address()).to_checksum(None))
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
        export_web3_key(key, self.params.chain)
    }

    /// EIP-191, as `personal_sign` returns it.
    fn sign_message(
        &self,
        key: &KeyMaterial,
        _script: Option<ScriptKind>,
        text: &str,
    ) -> Result<String, KeyError> {
        let digest = eip191_hash_message(text);
        let [signature @ .., recovery_id] =
            self.secp256k1_key(key)?.sign_prehash_recoverable(&digest);
        Ok(format!("0x{}{:02x}", hex::encode(signature), recovery_id + 27))
    }
}

impl EvmEntry {
    fn secp256k1_key(&self, key: &KeyMaterial) -> Result<Secp256k1Key, KeyError> {
        if key.kind() != KeyKind::Secp256k1 {
            return Err(KeyError::WrongKeyKind { chain: self.params.chain });
        }
        Secp256k1Key::try_from(key)
    }
}

fn payee(chain: ChainId, value: &str) -> Result<String, AddressError> {
    let address = address::parse(chain, value)?;
    if address.is_zero() {
        return Err(AddressError::Invalid { chain });
    }
    Ok(address.to_checksum(None))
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

/// Of a `u128`.
const MAX_UNIT_DIGITS: usize = 39;

/// EIP-681 numbers are in base units and can have a fraction and an exponent, as in `2.014e18`.
fn units_of(text: &str, chain: ChainId) -> Result<Amount, AddressError> {
    let (number, exponent) = text.split_once(['e', 'E']).unwrap_or((text, "0"));
    let (whole, fraction) = number.split_once('.').unwrap_or((number, "0"));
    let zeros = exponent
        .parse::<usize>()
        .ok()
        .and_then(|exponent| exponent.checked_sub(fraction.trim_end_matches('0').len()))
        .filter(|zeros| *zeros <= MAX_UNIT_DIGITS && !fraction.is_empty() && !whole.is_empty())
        .ok_or(AddressError::RequestedAmount { chain })?;
    let digits = format!("{whole}{}{}", fraction.trim_end_matches('0'), "0".repeat(zeros));
    requested_units(&digits, chain)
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
