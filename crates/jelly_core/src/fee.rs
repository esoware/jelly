use serde::{Deserialize, Serialize};

use crate::amount::Amount;
use crate::wire_enum;

wire_enum! {
    #[cfg_attr(feature = "ipc", derive(specta::Type))]
    /// A speed, never a price. The chain reads each level's price from its market at build
    /// time.
    pub enum FeeLevel {
        Slow => "slow",
        Normal => "normal",
        Fast => "fast",
    }
}

impl FeeLevel {
    /// `prices` is in [`FeeLevel::ALL`] order.
    pub const fn pick<T: Copy>(self, prices: [T; 3]) -> T {
        let [slow, normal, fast] = prices;
        match self {
            Self::Slow => slow,
            Self::Normal => normal,
            Self::Fast => fast,
        }
    }
}

wire_enum! {
    #[cfg_attr(feature = "ipc", derive(specta::Type))]
    pub enum CustomFee {
        Rate => "rate",
        /// EIP-1559, carried by [`FeeSelection::Evm`].
        FeeCap => "fee_cap",
        /// Carried by [`FeeSelection::Evm`] with the cap and tip both at the gas price, for a
        /// network whose base fee is zero.
        GasPrice => "gas_price",
        /// Carried by [`FeeSelection::Solana`].
        PriorityFee => "priority_fee",
        Total => "total",
    }
}

/// Every chain takes a level, and a custom fee only in the shape its spec's `custom_fee` names.
#[cfg_attr(feature = "ipc", derive(specta::Type))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FeeSelection {
    /// A chain with a protocol-fixed fee pays it at every level.
    Level { level: FeeLevel },
    /// Decimal text in the chain's fee rate unit.
    Rate { rate: String },
    /// Integers in decimal. An absent field takes the normal level's value, and an absent gas
    /// limit is estimated.
    #[serde(rename_all = "camelCase")]
    Evm {
        gas_limit: Option<String>,
        max_fee_per_gas: Option<String>,
        max_priority_fee_per_gas: Option<String>,
    },
    /// The whole priority fee, spread over the measured compute units.
    #[serde(rename_all = "camelCase")]
    Solana { priority_fee_lamports: String },
    #[serde(rename_all = "camelCase")]
    Total { fee: Amount },
}

impl FeeSelection {
    pub const NORMAL: Self = Self::Level { level: FeeLevel::Normal };
}

#[cfg_attr(feature = "ipc", derive(specta::Type))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FeeQuote {
    pub fee: Amount,
    /// The quoted price with every market read filled in, as a start for a custom fee.
    pub custom: Option<FeeSelection>,
    /// Only for a send-max.
    pub max_amount: Option<Amount>,
    /// Slowest first. Empty when the fee is fixed or the market couldn't be read.
    pub levels: Vec<LevelFee>,
}

#[cfg_attr(feature = "ipc", derive(specta::Type))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LevelFee {
    pub level: FeeLevel,
    pub fee: Amount,
    /// How soon the source of the price expects it to confirm. `None` when it doesn't say, or when
    /// the levels cost the same.
    pub target_blocks: Option<u16>,
}
