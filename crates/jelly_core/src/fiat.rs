use crate::wire_enum;

wire_enum! {
    #[cfg_attr(feature = "ipc", derive(specta::Type))]
    /// Every one but the dollar needs a Kraken pair against the dollar.
    pub enum FiatCurrency {
        Usd => "usd",
        Eur => "eur",
        Gbp => "gbp",
        Aud => "aud",
        Cad => "cad",
        Jpy => "jpy",
        Chf => "chf",
    }
}
