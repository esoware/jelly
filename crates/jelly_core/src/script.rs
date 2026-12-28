use crate::wire_enum;

wire_enum! {
    #[cfg_attr(feature = "ipc", derive(specta::Type))]
    /// A UTXO output script type, or the TON wallet contract that holds the key.
    pub enum ScriptKind {
        P2tr => "p2tr",
        P2wpkh => "p2wpkh",
        P2shP2wpkh => "p2sh_p2wpkh",
        P2pkh => "p2pkh",
        TonV5r1 => "ton_v5r1",
        TonV4r2 => "ton_v4r2",
        TonTelegram => "ton_telegram",
        TonV3r2 => "ton_v3r2",
        TonV3r1 => "ton_v3r1",
    }
}

impl ScriptKind {
    /// TON derives under one path for every contract version.
    pub const fn purpose(self) -> Option<u32> {
        match self {
            Self::P2tr => Some(86),
            Self::P2wpkh => Some(84),
            Self::P2shP2wpkh => Some(49),
            Self::P2pkh => Some(44),
            Self::TonV5r1 | Self::TonV4r2 | Self::TonTelegram | Self::TonV3r2 | Self::TonV3r1 => {
                None
            }
        }
    }
}
