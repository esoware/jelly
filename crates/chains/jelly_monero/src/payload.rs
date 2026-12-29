use monero_wallet::send::SignableTransaction;

use crate::subaddress::Subaddress;

/// No `Debug`, because the signable transaction carries the account's view key.
pub(crate) struct UnsignedPayload {
    pub signable: SignableTransaction,
    pub public_spend: [u8; 32],
    /// The height the rings were chosen against.
    pub build_height: u64,
    pub subaddress: Subaddress,
    pub endpoint: String,
}
