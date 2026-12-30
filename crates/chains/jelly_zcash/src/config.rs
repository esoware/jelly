use jelly_core::ChainId;
use serde_json::Value;
use zcash_protocol::consensus::{BlockHeight, BranchId, MAIN_NETWORK, default_tx_expiry_delta};

use crate::error::ZcashError;

pub(crate) const CHAIN: ChainId = ChainId::Zcash;
// About 150 bytes per P2PKH input keeps a payment under zcashd's 100,000-byte standard
// limit.
pub(crate) const MAX_INPUTS: usize = 600;
// Bitcoin's P2PKH dust value, about ten times zcashd's 54 zatoshis, so a node stricter
// than zcashd still relays the output.
pub(crate) const DUST_ZAT: u64 = 546;

pub(crate) fn is_mainnet_status(status: &Value) -> bool {
    status.pointer("/blockbook/coin").and_then(Value::as_str) == Some("Zcash")
        && status.pointer("/backend/chain").and_then(Value::as_str) == Some("main")
}

pub(crate) fn branch_at(height: u32) -> BranchId {
    BranchId::for_height(&MAIN_NETWORK, BlockHeight::from_u32(height))
}

pub(crate) fn expiry_at(target_height: u32) -> Result<u32, ZcashError> {
    let branch = branch_at(target_height);
    let end = branch.height_bounds(&MAIN_NETWORK).and_then(|(_, end)| end);
    let expiry =
        target_height.checked_add(default_tx_expiry_delta(branch)).ok_or(ZcashError::Protocol)?;
    // A transaction is valid only in the branch it was signed for, so expiry stops before
    // the next network upgrade, as zcashd's does.
    Ok(end.map_or(expiry, |end| expiry.min(u32::from(end) - 1)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_payment_can_be_mined_for_fifty_minutes_but_not_past_the_next_upgrade() {
        // NU6.3 starts at 3428143 and NU7, with three times as many blocks, at 3543405.
        for (target_height, expiry_blocks) in
            [(3_428_142, 0), (3_543_364, 40), (3_543_365, 39), (3_543_405, 120)]
        {
            let expiry_height = expiry_at(target_height).unwrap();
            assert_eq!(expiry_height, target_height + expiry_blocks, "{target_height}");
        }
    }
}
