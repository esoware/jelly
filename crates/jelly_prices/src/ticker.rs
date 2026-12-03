use jelly_core::{AssetId, Coin};

/// Wrapped ether uses ether's ticker, because Kraken lists no market for it and it
/// redeems one for one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Ticker(Coin);

impl Ticker {
    pub const fn of(coin: Coin) -> Self {
        Self(if matches!(coin, Coin::Weth) { Coin::Eth } else { coin })
    }

    pub fn all() -> impl Iterator<Item = Self> {
        Coin::ALL.into_iter().filter(|&coin| Self::of(coin).0 == coin).map(Self)
    }

    pub const fn coin(self) -> Coin {
        self.0
    }

    pub fn assets(self) -> impl Iterator<Item = AssetId> {
        AssetId::all().filter(move |asset| Self::of(asset.coin()) == self)
    }
}
