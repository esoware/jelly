use jelly_core::UnsignedTx;

use crate::payload::TronPayload;

/// The EIP-155 example key, whose published address is [`OWNER`] in TRON's encoding.
pub const OWNER_KEY: [u8; 32] = [0x46; 32];
pub const OWNER: &str = "TQLCsShbQNXMTVCjprY64qZmEA4rBarpQp";

/// The account `account_active.json` was recorded for.
pub const RECIPIENT: &str = "TWd4WrZ9wn84f5x1hZhL4DHvk738ns5jwb";

pub const USDT: &str = "TR7NHqjeKQxGTCi8q8ZY4pL8otSzgjLj6t";

/// Owner and recipient of recorded mainnet transaction a46244ab. The owner is also the account
/// `native_page1.json` was recorded for.
pub const TRX_OWNER: &str = "TR5NMmWJ9UJvut6hBmrre4Gz28Ez4C1XPK";
pub const TRX_RECIPIENT: &str = "TWJahByCov123LXX6bR2QBsUsh147SP144";
pub const TRX_OWNER_HEX: &str = "41a5b43182dad15ff0b707d829ffa67b1af6719483";
pub const TRX_RECIPIENT_HEX: &str = "41df0c86c531205eb7a4e27d9589ba7188dfb32f08";

pub fn account_resource(free_used: u64, staked_limit: u64, energy_limit: u64) -> String {
    format!(
        r#"{{"freeNetLimit":600,"freeNetUsed":{free_used},"NetLimit":{staked_limit},
            "EnergyLimit":{energy_limit},"TotalNetLimit":43200000000,
            "TotalEnergyLimit":180000000000}}"#
    )
}

/// The bytes that a signature will cover.
pub fn raw_data_hex(unsigned: &UnsignedTx) -> String {
    hex::encode(TronPayload::of(unsigned).expect("a payment this crate built").raw_data())
}
