use jelly_core::{AssetId, Coin};

/// Wrapped ether uses ether's ticker, because Kraken lists no market for it and it
/// redeems one for one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Ticker(Coin);

impl Ticker {
    pub(crate) const fn of(coin: Coin) -> Self {
        Self(if matches!(coin, Coin::Weth) { Coin::Eth } else { coin })
    }

    pub(crate) fn all() -> impl Iterator<Item = Self> {
        Coin::ALL.into_iter().filter(|&coin| Self::of(coin).0 == coin).map(Self)
    }

    pub(crate) const fn coin(self) -> Coin {
        self.0
    }

    pub(crate) fn assets(self) -> impl Iterator<Item = AssetId> {
        AssetId::all().filter(move |asset| asset.coin().map(Self::of) == Some(self))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_coin_but_wrapped_ether_trades_under_its_own_ticker() {
        for coin in Coin::ALL.into_iter().filter(|coin| *coin != Coin::Weth) {
            assert_eq!(Ticker::of(coin).coin(), coin, "{coin}");
        }
        assert_eq!(Ticker::of(Coin::Weth), Ticker::of(Coin::Eth));
        assert!(Ticker::all().all(|ticker| ticker.coin() != Coin::Weth));
    }

    #[test]
    fn every_ticker_prices_an_asset() {
        for ticker in Ticker::all() {
            assert!(ticker.assets().next().is_some(), "{ticker:?} prices nothing");
        }
    }
}
