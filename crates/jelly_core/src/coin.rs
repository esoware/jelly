use crate::wire_enum;

macro_rules! coins {
    (
        $(#[$outer:meta])*
        pub enum Coin {
            $( $coin:ident => $wire:literal, $symbol:literal, $name:literal $(, $kind:ident)?; )+
        }
    ) => {
        wire_enum! {
            $(#[$outer])*
            pub enum Coin {
                $( $coin => $wire, )+
            }
        }

        impl Coin {
            pub const fn symbol(self) -> &'static str {
                match self {
                    $( Self::$coin => $symbol, )+
                }
            }

            pub const fn display_name(self) -> &'static str {
                match self {
                    $( Self::$coin => $name, )+
                }
            }

            pub const fn is_real_world_asset(self) -> bool {
                match self {
                    $( Self::$coin => is_real_world!($($kind)?), )+
                }
            }
        }
    };
}

macro_rules! is_real_world {
    () => {
        false
    };
    (real_world) => {
        true
    };
}

coins! {
    #[cfg_attr(feature = "ipc", derive(specta::Type))]
    /// The same on every chain that carries it, such as USDT on every network Tether issues
    /// it on.
    pub enum Coin {
        Btc => "btc", "BTC", "Bitcoin";
        Ltc => "ltc", "LTC", "Litecoin";
        Doge => "doge", "DOGE", "Dogecoin";
        Bch => "bch", "BCH", "Bitcoin Cash";
        Zec => "zec", "ZEC", "Zcash";
        Eth => "eth", "ETH", "Ethereum";
        Bnb => "bnb", "BNB", "BNB";
        Pol => "pol", "POL", "Polygon";
        Avax => "avax", "AVAX", "Avalanche";
        Sol => "sol", "SOL", "Solana";
        Trx => "trx", "TRX", "TRON";
        Xrp => "xrp", "XRP", "XRP";
        Gram => "gram", "GRAM", "Gram";
        Xmr => "xmr", "XMR", "Monero";
        Link => "link", "LINK", "Chainlink";
        Wbtc => "wbtc", "WBTC", "Wrapped Bitcoin";
        Weth => "weth", "WETH", "Wrapped Ether";
        Uni => "uni", "UNI", "Uniswap";
        Shib => "shib", "SHIB", "Shiba Inu";
        Ena => "ena", "ENA", "Ethena";
        Aave => "aave", "AAVE", "Aave";
        Ondo => "ondo", "ONDO", "Ondo";
        Pepe => "pepe", "PEPE", "Pepe";
        Arb => "arb", "ARB", "Arbitrum";
        Op => "op", "OP", "Optimism";
        Pump => "pump", "PUMP", "Pump.fun";
        Jup => "jup", "JUP", "Jupiter";
        Usdt => "usdt", "USDT", "Tether USD", real_world;
        Usdc => "usdc", "USDC", "USD Coin", real_world;
        Usds => "usds", "USDS", "USDS", real_world;
        Dai => "dai", "DAI", "Dai", real_world;
        Usdg => "usdg", "USDG", "Global Dollar", real_world;
        Pyusd => "pyusd", "PYUSD", "PayPal USD", real_world;
        Xaut => "xaut", "XAUT", "Tether Gold", real_world;
        Paxg => "paxg", "PAXG", "PAX Gold", real_world;
    }
}
