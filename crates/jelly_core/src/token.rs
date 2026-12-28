use std::fmt;
use std::str;

use async_trait::async_trait;
use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error as _};

use crate::chain::ChainId;
use crate::coin::Coin;
use crate::error::ChainError;
use crate::wire_enum;

macro_rules! tokens {
    (
        $(#[$outer:meta])*
        pub enum TokenId {
            $(
                $token:ident => $wire:literal, $coin:ident on $chain:ident, $decimals:literal,
                $contract:expr;
            )+
        }
    ) => {
        wire_enum! {
            $(#[$outer])*
            pub enum TokenId {
                $( $token => $wire, )+
            }
        }

        impl TokenId {
            const fn deployment(self) -> Deployment {
                match self {
                    $(
                        Self::$token => Deployment {
                            coin: Coin::$coin,
                            chain: ChainId::$chain,
                            decimals: $decimals,
                            contract: $contract,
                        },
                    )+
                }
            }
        }
    };
}

const LAYERZERO_ENA: &str = "0x58538e6A46E07434d7E7375Bc268D3cb839C0133";

const OP_STACK_WETH: &str = "0x4200000000000000000000000000000000000006";

struct Deployment {
    coin: Coin,
    chain: ChainId,
    decimals: u8,
    contract: &'static str,
}

tokens! {
    #[cfg_attr(feature = "ipc", derive(specta::Type))]
    /// The tokens Jelly recommends, listed in declaration order. Within a chain, other tokens
    /// come first, then dollar coins, then gold, each group by market cap.
    pub enum TokenId {
        // The coin is the one the token stands for, not its contract's symbol. Avalanche's `LINK.e`
        // is LINK, and BNB Smart Chain's `ETH` is WETH.
        LinkErc20 => "link_erc20", Link on Ethereum, 18, "0x514910771AF9Ca656af840dff83E8264EcF986CA";
        WbtcErc20 => "wbtc_erc20", Wbtc on Ethereum, 8, "0x2260FAC5E5542a773Aa44fBCfeDf7C193bc2C599";
        WethErc20 => "weth_erc20", Weth on Ethereum, 18, "0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2";
        UniErc20 => "uni_erc20", Uni on Ethereum, 18, "0x1f9840a85d5aF5bf1D1762F925BDADdC4201F984";
        ShibErc20 => "shib_erc20", Shib on Ethereum, 18, "0x95aD61b0a150d79219dCF64E1E6Cc01f0B64C4cE";
        EnaErc20 => "ena_erc20", Ena on Ethereum, 18, "0x57e114B691Db790C35207b2e685D4A43181e6061";
        AaveErc20 => "aave_erc20", Aave on Ethereum, 18, "0x7Fc66500c84A76Ad7e9c93437bFc5Ac33E2DDaE9";
        OndoErc20 => "ondo_erc20", Ondo on Ethereum, 18, "0xfAbA6f8e4a5E8Ab82F62fe7C39859FA577269BE3";
        PepeErc20 => "pepe_erc20", Pepe on Ethereum, 18, "0x6982508145454Ce325dDbE47a25d4ec3d2311933";
        ArbErc20 => "arb_erc20", Arb on Ethereum, 18, "0xB50721BCf8d664c30412Cfbc6cf7a15145234ad1";
        UsdtErc20 => "usdt_erc20", Usdt on Ethereum, 6, "0xdAC17F958D2ee523a2206206994597C13D831ec7";
        UsdcErc20 => "usdc_erc20", Usdc on Ethereum, 6, "0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48";
        UsdsErc20 => "usds_erc20", Usds on Ethereum, 18, "0xdC035D45d973E3EC169d2276DDab16f1e407384F";
        DaiErc20 => "dai_erc20", Dai on Ethereum, 18, "0x6B175474E89094C44Da98b954EedeAC495271d0F";
        UsdgErc20 => "usdg_erc20", Usdg on Ethereum, 6, "0xe343167631d89B6Ffc58B88d6b7fB0228795491D";
        PyusdErc20 => "pyusd_erc20", Pyusd on Ethereum, 6, "0x6c3ea9036406852006290770BEdFcAbA0e23A0e8";
        XautErc20 => "xaut_erc20", Xaut on Ethereum, 6, "0x68749665FF8D2d112Fa859AA293F07A622782F38";
        PaxgErc20 => "paxg_erc20", Paxg on Ethereum, 18, "0x45804880De22913dAFE09f4980848ECE6EcbAf78";

        // Issuer deployments, not the bridged USDC.e. LINK, WBTC, and WETH are the canonical
        // bridge's.
        LinkArbitrum => "link_arbitrum", Link on Arbitrum, 18, "0xf97f4df75117a78c1A5a0DBb814Af92458539FB4";
        WbtcArbitrum => "wbtc_arbitrum", Wbtc on Arbitrum, 8, "0x2f2a2543B76A4166549F7aaB2e75Bef0aefC5B0f";
        WethArbitrum => "weth_arbitrum", Weth on Arbitrum, 18, "0x82aF49447D8a07e3bd95BD0d56f35241523fBab1";
        EnaArbitrum => "ena_arbitrum", Ena on Arbitrum, 18, LAYERZERO_ENA;
        ArbArbitrum => "arb_arbitrum", Arb on Arbitrum, 18, "0x912CE59144191C1204E64559FE8253a0e49E6548";
        UsdtArbitrum => "usdt_arbitrum", Usdt on Arbitrum, 6, "0xFd086bC7CD5C481DCC9C85ebE478A1C0b69FCbb9";
        UsdcArbitrum => "usdc_arbitrum", Usdc on Arbitrum, 6, "0xaf88d065e77c8cC2239327C5EDb3A432268e5831";
        UsdsArbitrum => "usds_arbitrum", Usds on Arbitrum, 18, "0x6491c05A82219b8D1479057361ff1654749b876b";
        UsdgArbitrum => "usdg_arbitrum", Usdg on Arbitrum, 6, "0x004B506865409877C9fA29bfb1ebA929984B9bbC";
        PyusdArbitrum => "pyusd_arbitrum", Pyusd on Arbitrum, 6, "0x46850aD61C2B7d64d08c9C754F45254596696984";
        XautArbitrum => "xaut_arbitrum", Xaut on Arbitrum, 6, "0x40461291347e1eCbb09499F3371D3f17f10d7159";

        // Issuer deployments, not the bridged USDbC. WETH is the OP Stack predeploy.
        LinkBase => "link_base", Link on Base, 18, "0x88Fb150BDc53A65fe94Dea0c9BA0a6dAf8C6e196";
        WethBase => "weth_base", Weth on Base, 18, OP_STACK_WETH;
        EnaBase => "ena_base", Ena on Base, 18, LAYERZERO_ENA;
        UsdcBase => "usdc_base", Usdc on Base, 6, "0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913";
        UsdsBase => "usds_base", Usds on Base, 18, "0x820C137fa70C8691f0e44Dc420a5e53c168921Dc";

        // Issuer deployments, not the bridged USDC.e or the standard bridge's USDT. WETH is the OP
        // Stack predeploy. WBTC is the standard bridge's, not BitGo's LayerZero copy at
        // `0x0555E30da8f98308EdB960aa94C0Db47230d2B9c`, which few hold.
        LinkOptimism => "link_optimism", Link on Optimism, 18, "0x350a791Bfc2C21F9Ed5d10980Dad2e2638ffa7f6";
        WbtcOptimism => "wbtc_optimism", Wbtc on Optimism, 8, "0x68f180fcCe6836688e9084f035309E29Bf0A2095";
        WethOptimism => "weth_optimism", Weth on Optimism, 18, OP_STACK_WETH;
        EnaOptimism => "ena_optimism", Ena on Optimism, 18, LAYERZERO_ENA;
        OpOptimism => "op_optimism", Op on Optimism, 18, "0x4200000000000000000000000000000000000042";
        UsdtOptimism => "usdt_optimism", Usdt on Optimism, 6, "0x01bFF41798a0BcF287b996046Ca68b395DbC1071";
        UsdcOptimism => "usdc_optimism", Usdc on Optimism, 6, "0x0b2C639c533813f4Aa9D7837CAf62653d097Ff85";
        UsdsOptimism => "usds_optimism", Usds on Optimism, 18, "0x4F13a96EC5C4Cf34e442b46Bbd98a0791F20edC3";

        // LINK and WETH are Binance's own copies, which exchanges trade, not the ERC-677 LINK from
        // Chainlink's PegSwap.
        LinkBep20 => "link_bep20", Link on Bsc, 18, "0xF8A0BF9cF54Bb92F17374d9e9A321E6a111a51bD";
        WethBep20 => "weth_bep20", Weth on Bsc, 18, "0x2170Ed0880ac9A755fd29B2688956BD959F933F8";
        EnaBep20 => "ena_bep20", Ena on Bsc, 18, LAYERZERO_ENA;
        // Binance-Peg USDT and USDC carry 18 decimals, unlike their Ethereum originals.
        UsdtBep20 => "usdt_bep20", Usdt on Bsc, 18, "0x55d398326f99059fF775485246999027B3197955";
        UsdcBep20 => "usdc_bep20", Usdc on Bsc, 18, "0x8AC76a51cc950d9822D68b83fE1Ad97B32Cd580d";
        XautBep20 => "xaut_bep20", Xaut on Bsc, 6, "0x21cAef8A43163Eea865baeE23b9C2E327696A3bf";

        // Issuer deployments, not bridged copies such as USDC.e and the PoS DAI. LINK, WBTC, and
        // WETH are the PoS bridge's copies, not the ERC-677 LINK from Chainlink's PegSwap.
        LinkPolygon => "link_polygon", Link on Polygon, 18, "0x53E0bca35eC356BD5ddDFebbD1Fc0fD03FaBad39";
        WbtcPolygon => "wbtc_polygon", Wbtc on Polygon, 8, "0x1BFD67037B42Cf73acF2047067bd4F2C47D9BfD6";
        WethPolygon => "weth_polygon", Weth on Polygon, 18, "0x7ceB23fD6bC0adD59E62ac25578270cFf1b9f619";
        UsdtPolygon => "usdt_polygon", Usdt on Polygon, 6, "0xc2132D05D31c914a87C6611C10748AEb04B58e8F";
        UsdcPolygon => "usdc_polygon", Usdc on Polygon, 6, "0x3c499c542cEF5E3811e1192ce70d8cC03d5c3359";
        PyusdPolygon => "pyusd_polygon", Pyusd on Polygon, 6, "0x99aF3EeA856556646C98c8B9b2548Fe815240750";
        XautPolygon => "xaut_polygon", Xaut on Polygon, 6, "0xF1815bd50389c46847f0Bda824eC8da914045D14";

        // Issuer deployments, not bridged copies such as USDC.e. PYUSD0 is out because LayerZero
        // issues it, not Paxos. LINK and WETH have no issuer deployment here, so they're the
        // Avalanche Bridge's LINK.e and WETH.e.
        LinkAvalanche => "link_avalanche", Link on Avalanche, 18, "0x5947BB275c521040051D82396192181b413227A3";
        WethAvalanche => "weth_avalanche", Weth on Avalanche, 18, "0x49D5c2BdFfac6CE2BFdB6640F4F80f226bc10bAB";
        UsdtAvalanche => "usdt_avalanche", Usdt on Avalanche, 6, "0x9702230A8Ea53601f5cD2dc00fDBc13d4dF4A8c7";
        UsdcAvalanche => "usdc_avalanche", Usdc on Avalanche, 6, "0xB97EF9Ef8734C71904D8002F8b6Bc66Dd9c48a6E";
        UsdsAvalanche => "usds_avalanche", Usds on Avalanche, 18, "0x86Ff09db814ac346a7C6FE2Cd648F27706D1D470";
        XautAvalanche => "xaut_avalanche", Xaut on Avalanche, 6, "0x2775d5105276781B4b85bA6eA6a6653bEeD1dd32";

        LinkSpl => "link_spl", Link on Solana, 9, "LinkhB3afbBKb2EQQu7s7umdZceV3wcvAUJhQAfQ23L";
        WbtcSpl => "wbtc_spl", Wbtc on Solana, 8, "5XZw2LKTyrfvfiskJ78AMpackRjPcyCif1WhUsPDuVqQ";
        EnaSpl => "ena_spl", Ena on Solana, 9, "72QvBVwpxqmheEPfaCwWSWqEFsUy3rhWt6JhQBMNTwD1";
        PumpSpl => "pump_spl", Pump on Solana, 6, "pumpCmXqMfrsAkQ5r49WcJnRayYRqmXz6ae8H7H9Dfn";
        JupSpl => "jup_spl", Jup on Solana, 6, "JUPyiwrYJFskUPiHa7hkeR8VUtAeFoSYbKedZNsDvCN";
        UsdtSpl => "usdt_spl", Usdt on Solana, 6, "Es9vMFrzaCERmJfrF4H2FYD4KCoNkY11McCe8BenwNYB";
        UsdcSpl => "usdc_spl", Usdc on Solana, 6, "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v";
        UsdsSpl => "usds_spl", Usds on Solana, 6, "USDSwr9ApdHk5bvJKMjzff41FfuX8bSxdKcR81vTwcA";
        UsdgSpl => "usdg_spl", Usdg on Solana, 6, "2u1tszSeqZ3qBWF3uNGPFc8TzMk2tdiwknnRMWGWjGWH";
        PyusdSpl => "pyusd_spl", Pyusd on Solana, 6, "2b1kV6DkPAnxd5ixfnxCpjxmKwqjjaYmCZfHsFu24GXo";
        XautSpl => "xaut_spl", Xaut on Solana, 6, "AymATz4TCL9sWNEEV9Kvyz45CHVhDZ6kUgjTJPzLpU9P";
        PaxgSpl => "paxg_spl", Paxg on Solana, 6, "5GgRAEmv8ZxF2PR5hY72Qs5x1bnQ6UK2RbTPoqJ3wSwW";

        WbtcTrc20 => "wbtc_trc20", Wbtc on Tron, 8, "TYhWwKpw43ENFWBTGpzLHn3882f2au7SMi";
        UsdtTrc20 => "usdt_trc20", Usdt on Tron, 6, "TR7NHqjeKQxGTCi8q8ZY4pL8otSzgjLj6t";

        EnaJetton => "ena_jetton", Ena on Ton, 6, "EQAFhZFZYye0llsl785OzOJG9QT6PXyYUdmiC4U95lBuHh1S";
        UsdtJetton => "usdt_jetton", Usdt on Ton, 6, "EQCxE6mUtQJKFnGfaROTKOt1lZbDiiX1kCixRv7Nw2Id_sDs";
        XautJetton => "xaut_jetton", Xaut on Ton, 6, "EQA1R_LuQCLHlMgOo1S4G7Y7W1cd0FrAkbA10Zq7rddKxi9k";
    }
}

impl TokenId {
    pub fn at(chain: ChainId, contract: &str) -> Option<Self> {
        Self::on(chain).find(|token| token.contract() == contract)
    }

    /// In declaration order.
    pub fn on(chain: ChainId) -> impl Iterator<Item = Self> {
        Self::ALL.into_iter().filter(move |token| token.chain() == chain)
    }

    pub const fn coin(self) -> Coin {
        self.deployment().coin
    }

    pub const fn chain(self) -> ChainId {
        self.deployment().chain
    }

    pub const fn decimals(self) -> u8 {
        self.deployment().decimals
    }

    /// Mainnet contract address, SPL mint, or jetton master.
    pub const fn contract(self) -> &'static str {
        self.deployment().contract
    }
}

/// A TON address is the longest spelling any chain uses.
const MAX_CONTRACT_BYTES: usize = 48;

/// Zero-padded ASCII, which keeps every asset `Copy`.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct Contract([u8; MAX_CONTRACT_BYTES]);

impl Contract {
    fn new(text: &str) -> Option<Self> {
        let is_spelled = |byte: u8| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_');
        if text.is_empty() || !text.bytes().all(is_spelled) {
            return None;
        }
        let mut bytes = [0; MAX_CONTRACT_BYTES];
        bytes.get_mut(..text.len())?.copy_from_slice(text.as_bytes());
        Some(Self(bytes))
    }

    fn as_str(&self) -> &str {
        let end = self.0.iter().position(|byte| *byte == 0).unwrap_or(MAX_CONTRACT_BYTES);
        str::from_utf8(&self.0[..end]).expect("`new` admits only ASCII")
    }
}

impl fmt::Debug for Contract {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for Contract {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for Contract {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::new(&text).ok_or_else(|| D::Error::custom("not a token contract"))
    }
}

/// A token the user added.
///
/// The decimals are part of its identity, so an amount recorded at one scale is never read at
/// another.
#[cfg_attr(feature = "ipc", derive(specta::Type))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CustomToken {
    chain: ChainId,
    #[cfg_attr(feature = "ipc", specta(type = String))]
    contract: Contract,
    #[serde(deserialize_with = "bounded_decimals")]
    #[cfg_attr(feature = "ipc", specta(type = u8))]
    decimals: u8,
}

fn bounded_decimals<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u8, D::Error> {
    let decimals = u8::deserialize(deserializer)?;
    if decimals > CustomToken::MAX_DECIMALS {
        return Err(D::Error::custom("more decimals than an amount can hold"));
    }
    Ok(decimals)
}

impl CustomToken {
    /// An [`Amount`](crate::Amount) can't hold one whole unit of a finer token.
    pub const MAX_DECIMALS: u8 = 38;

    /// `contract` must be the spelling `ChainTable::token_contract` returns, because two spellings
    /// would be two tokens. `None` for text no chain spells a contract with.
    pub fn new(chain: ChainId, contract: &str, decimals: u8) -> Option<Self> {
        let contract = Contract::new(contract)?;
        (decimals <= Self::MAX_DECIMALS).then_some(Self { chain, contract, decimals })
    }

    pub const fn chain(self) -> ChainId {
        self.chain
    }

    pub const fn decimals(self) -> u8 {
        self.decimals
    }

    pub fn contract(&self) -> &str {
        self.contract.as_str()
    }

    pub(crate) fn key(&self) -> String {
        format!("{}:{}:{}", self.chain, self.decimals, self.contract())
    }

    pub(crate) fn parse_key(key: &str) -> Option<Self> {
        let (chain, rest) = key.split_once(':')?;
        let (decimals, contract) = rest.split_once(':')?;
        Self::new(ChainId::parse(chain)?, contract, decimals.parse().ok()?)
    }
}

#[cfg_attr(feature = "ipc", derive(specta::Type))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Token {
    Listed(TokenId),
    Custom(CustomToken),
}

impl Token {
    pub const fn chain(self) -> ChainId {
        match self {
            Self::Listed(token) => token.chain(),
            Self::Custom(token) => token.chain(),
        }
    }

    pub const fn decimals(self) -> u8 {
        match self {
            Self::Listed(token) => token.decimals(),
            Self::Custom(token) => token.decimals(),
        }
    }

    pub fn contract(&self) -> &str {
        match self {
            Self::Listed(token) => token.contract(),
            Self::Custom(token) => token.contract(),
        }
    }

    /// A token the user added can be one this version lists itself.
    #[must_use]
    pub fn or_listed(self) -> Self {
        TokenId::at(self.chain(), self.contract()).map_or(self, Self::Listed)
    }
}

impl From<TokenId> for Token {
    fn from(token: TokenId) -> Self {
        Self::Listed(token)
    }
}

impl From<CustomToken> for Token {
    fn from(token: CustomToken) -> Self {
        Self::Custom(token)
    }
}

/// What a contract says about itself, which anyone can make say anything. Only the decimals are
/// facts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenFacts {
    pub decimals: u8,
    pub name: Option<String>,
    pub symbol: Option<String>,
    /// Token-2022's `PermanentDelegate`, who can move or burn the token in any account.
    pub has_permanent_delegate: bool,
    /// A TEP-177 jetton, some of whose supply its holders claim from an airdrop.
    pub is_mintless: bool,
}

impl TokenFacts {
    pub const MAX_NAME_CHARS: usize = 64;
    pub const MAX_SYMBOL_CHARS: usize = 16;

    pub fn new(decimals: u8, name: Option<&str>, symbol: Option<&str>) -> Self {
        Self {
            decimals,
            name: name.and_then(|name| clean_label(name, Self::MAX_NAME_CHARS)),
            symbol: symbol.and_then(|symbol| clean_label(symbol, Self::MAX_SYMBOL_CHARS)),
            has_permanent_delegate: false,
            is_mintless: false,
        }
    }
}

/// Drawn by Jelly, so bytes from a server or a file never reach the webview as they came.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenLogo {
    pub webp: Vec<u8>,
    /// `#rrggbb`, for charts.
    pub color: String,
}

#[async_trait]
pub trait TokenReader: Send + Sync + fmt::Debug {
    /// `contract` is the spelling `ChainTable::token_contract` returns.
    ///
    /// `None` for an address that is no token. Refuses, as [`ChainError::InvalidInput`], a token
    /// this adapter couldn't send.
    async fn token_facts(&self, contract: &str) -> Result<Option<TokenFacts>, ChainError>;
}

/// Characters that draw nothing or reorder their neighbors, which let one ticker pass for
/// another. `char::is_control` covers the rest.
pub(crate) const fn is_invisible(c: char) -> bool {
    matches!(
        c,
        '\u{ad}'
            | '\u{34f}'
            | '\u{61c}'
            | '\u{115f}'..='\u{1160}'
            | '\u{17b4}'..='\u{17b5}'
            | '\u{180b}'..='\u{180f}'
            | '\u{200b}'..='\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}'
            | '\u{2800}'
            | '\u{3164}'
            | '\u{fe00}'..='\u{fe0f}'
            | '\u{feff}'
            | '\u{ffa0}'
            | '\u{fff0}'..='\u{fffb}'
            | '\u{1d173}'..='\u{1d17a}'
            | '\u{e0000}'..='\u{e0fff}'
    )
}

/// `None` when nothing visible is left.
pub fn clean_label(raw: &str, max_chars: usize) -> Option<String> {
    let visible: String = raw
        .chars()
        .filter(|c| c.is_whitespace() || !(c.is_control() || is_invisible(*c)))
        .collect();
    let spaced = visible.split_whitespace().collect::<Vec<_>>().join(" ");
    let label = spaced.chars().take(max_chars).collect::<String>().trim_end().to_owned();
    (!label.is_empty()).then_some(label)
}
