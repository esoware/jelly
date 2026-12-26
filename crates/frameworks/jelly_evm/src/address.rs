use alloy::primitives::Address as EvmAddress;
use jelly_core::{Address, AddressCodec, AddressError, ChainId};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EvmCodec {
    chain: ChainId,
}

impl EvmCodec {
    pub const fn new(chain: ChainId) -> Self {
        Self { chain }
    }
}

impl AddressCodec for EvmCodec {
    fn validate(&self, value: &str) -> Result<Address, AddressError> {
        let address = parse(self.chain, value)?;
        Ok(Address::assume_canonical(self.chain, address.to_checksum(None)))
    }
}

/// Accepts single-case input without a checksum, as other wallets do, which alloy's
/// `parse_checksummed` would refuse.
pub(crate) fn parse(chain: ChainId, value: &str) -> Result<EvmAddress, AddressError> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(AddressError::Empty { chain });
    }
    let body = trimmed.strip_prefix("0x").or_else(|| trimmed.strip_prefix("0X")).unwrap_or(trimmed);
    if body.len() != 40 {
        return Err(AddressError::WrongLength { chain });
    }
    if let Some(offset) = body.bytes().position(|byte| !byte.is_ascii_hexdigit()) {
        let position = trimmed.len() - body.len() + offset;
        return Err(AddressError::Malformed { chain, position });
    }
    let address: EvmAddress = body.parse().expect("forty hex digits are an address");
    let is_mixed_case = body.bytes().any(|byte| byte.is_ascii_uppercase())
        && body.bytes().any(|byte| byte.is_ascii_lowercase());
    if is_mixed_case && &address.to_checksum_buffer(None).as_str()[2..] != body {
        return Err(AddressError::Checksum { chain });
    }
    Ok(address)
}
