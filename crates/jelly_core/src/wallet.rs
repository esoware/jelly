use serde::{Deserialize, Deserializer, Serialize, de::Error as _};

use crate::wire_enum;

wire_enum! {
    #[cfg_attr(feature = "ipc", derive(specta::Type))]
    pub enum PassphrasePolicy {
        None => "none",
        /// Kept in the vault.
        Stored => "stored",
        /// Never persisted, so every unlock asks for it.
        Prompt => "prompt",
    }
}

#[cfg_attr(feature = "ipc", derive(specta::Type))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct WalletColor(String);

impl WalletColor {
    pub fn parse(text: &str) -> Option<Self> {
        let digits = text.strip_prefix('#')?;
        if digits.len() != 6 || !digits.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return None;
        }
        Some(Self(text.to_ascii_lowercase()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A neutral gray, for a wallet whose color was lost.
impl Default for WalletColor {
    fn default() -> Self {
        Self(String::from("#71717a"))
    }
}

impl<'de> Deserialize<'de> for WalletColor {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::parse(&text).ok_or_else(|| D::Error::custom("Enter a six-digit hex color."))
    }
}

wire_enum! {
    #[cfg_attr(feature = "ipc", derive(specta::Type))]
    /// What a rebuilt database can lack. Balances and history sync again and aren't named.
    pub enum DatabasePart {
        Wallets => "wallets",
        Addresses => "addresses",
        Contacts => "contacts",
        /// What the user wrote about transactions.
        Notes => "notes",
        Tokens => "tokens",
        Endpoints => "endpoints",
        /// The record of payments in flight. They may still go through.
        Sends => "sends",
    }
}
