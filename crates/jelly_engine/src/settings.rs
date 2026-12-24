//! `settings.json` is meant for hand editing.
//!
//! A missing file is written with the defaults so the user can find it. A file that doesn't parse
//! fails startup, because falling back would silently change a setting.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::io::{self, ErrorKind, Write as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

use jelly_core::{
    AssetId, CoreError, FiatCurrency, KeyService, ProxySetting, SecretText, Token, wire_enum,
};
use serde::{Deserialize, Serialize, Serializer};
use tokio::sync::RwLock;
use zeroize::Zeroizing;

use crate::WalletEngine;
use crate::error::{StartupError, blocking};

const SETTINGS_FILE: &str = "settings.json";

wire_enum! {
    #[cfg_attr(feature = "ipc", derive(specta::Type))]
    pub enum AmountEntry {
        Fiat => "fiat",
        Units => "units",
    }
}

wire_enum! {
    #[cfg_attr(feature = "ipc", derive(specta::Type))]
    #[derive(Default)]
    pub enum BackdropSetting {
        #[default]
        Blur => "blur",
        Solid => "solid",
    }
}

#[cfg_attr(feature = "ipc", derive(specta::Type))]
#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppSettings {
    pub auto_lock_minutes: u32,
    pub has_etherscan_api_key: bool,
    pub has_trongrid_api_key: bool,
    pub is_price_feed_enabled: bool,
    /// Charts are hidden while the price feed is off, whatever this says.
    pub is_price_chart_enabled: bool,
    pub proxy: Option<ProxySetting>,
    pub backdrop: BackdropSetting,
    /// The operating system's reduced motion setting is ignored either way.
    pub is_reduced_motion_enabled: bool,
    /// At most one per chain. A chain with none shows its native coin, and so does one whose
    /// token the open wallet doesn't show.
    pub shown_tokens: Vec<Token>,
    pub fiat_currency: FiatCurrency,
    /// Amounts are entered in units while the price feed is off, whatever this says.
    pub amount_entry: AmountEntry,
}

impl From<&StoredSettings> for AppSettings {
    fn from(stored: &StoredSettings) -> Self {
        Self {
            auto_lock_minutes: stored.auto_lock_minutes,
            has_etherscan_api_key: stored.etherscan_api_key.is_some(),
            has_trongrid_api_key: stored.trongrid_api_key.is_some(),
            is_price_feed_enabled: stored.is_price_feed_enabled,
            is_price_chart_enabled: stored.is_price_chart_enabled,
            proxy: stored.proxy.clone(),
            backdrop: stored.backdrop,
            is_reduced_motion_enabled: stored.is_reduced_motion_enabled,
            shown_tokens: stored.shown_tokens.iter().copied().collect(),
            fiat_currency: stored.fiat_currency,
            amount_entry: stored.amount_entry,
        }
    }
}

/// `Debug` reports only whether each API key is present, so a log never echoes a key.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct StoredSettings {
    auto_lock_minutes: u32,
    #[serde(serialize_with = "serialize_api_key")]
    etherscan_api_key: Option<SecretText>,
    #[serde(serialize_with = "serialize_api_key")]
    trongrid_api_key: Option<SecretText>,
    is_price_feed_enabled: bool,
    is_price_chart_enabled: bool,
    pub(crate) proxy: Option<ProxySetting>,
    backdrop: BackdropSetting,
    is_reduced_motion_enabled: bool,
    shown_tokens: BTreeSet<Token>,
    fiat_currency: FiatCurrency,
    amount_entry: AmountEntry,
}

fn serialize_api_key<'a, S: Serializer>(
    key: impl IntoIterator<Item = &'a SecretText>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    match key.into_iter().next() {
        Some(key) => key.with_str(|key| serializer.serialize_some(key)),
        None => serializer.serialize_none(),
    }
}

impl Default for StoredSettings {
    fn default() -> Self {
        Self {
            auto_lock_minutes: 15,
            etherscan_api_key: None,
            trongrid_api_key: None,
            is_price_feed_enabled: true,
            is_price_chart_enabled: true,
            proxy: None,
            backdrop: BackdropSetting::default(),
            is_reduced_motion_enabled: false,
            shown_tokens: BTreeSet::new(),
            fiat_currency: FiatCurrency::Usd,
            amount_entry: AmountEntry::Fiat,
        }
    }
}

impl fmt::Debug for StoredSettings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoredSettings")
            .field("auto_lock_minutes", &self.auto_lock_minutes)
            .field("has_etherscan_api_key", &self.etherscan_api_key.is_some())
            .field("has_trongrid_api_key", &self.trongrid_api_key.is_some())
            .field("is_price_feed_enabled", &self.is_price_feed_enabled)
            .field("is_price_chart_enabled", &self.is_price_chart_enabled)
            .field("proxy", &self.proxy)
            .field("backdrop", &self.backdrop)
            .field("is_reduced_motion_enabled", &self.is_reduced_motion_enabled)
            .field("shown_tokens", &self.shown_tokens)
            .field("fiat_currency", &self.fiat_currency)
            .field("amount_entry", &self.amount_entry)
            .finish()
    }
}

impl StoredSettings {
    fn show_asset(&mut self, asset: AssetId) {
        self.shown_tokens.retain(|token| token.chain() != asset.chain());
        if let AssetId::Token(token) = asset {
            self.shown_tokens.insert(token);
        }
    }

    const fn set_price_feed_enabled(&mut self, is_enabled: bool) {
        self.is_price_feed_enabled = is_enabled;
        self.amount_entry = if is_enabled { AmountEntry::Fiat } else { AmountEntry::Units };
    }

    pub(crate) fn auto_lock(&self) -> Duration {
        auto_lock_duration(self.auto_lock_minutes)
    }

    pub(crate) fn api_keys(&self) -> BTreeMap<KeyService, SecretText> {
        KeyService::ALL
            .into_iter()
            .filter_map(|service| {
                let key = match service {
                    KeyService::Etherscan => self.etherscan_api_key.as_ref(),
                    KeyService::TronGrid => self.trongrid_api_key.as_ref(),
                };
                key.map(|key| (service, key.clone()))
            })
            .collect()
    }
}

#[derive(Debug)]
pub(crate) struct Settings {
    path: PathBuf,
    current: RwLock<StoredSettings>,
}

impl Settings {
    pub(crate) fn load(data_dir: &Path) -> Result<Self, StartupError> {
        let path = data_dir.join(SETTINGS_FILE);
        let settings = match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&Zeroizing::new(bytes))
                .map_err(|source| StartupError::SettingsInvalid { source: Box::new(source) })?,
            Err(error) if error.kind() == ErrorKind::NotFound => {
                let defaults = StoredSettings::default();
                write_atomically(&path, &defaults)
                    .map_err(|source| StartupError::DataDirUnwritable { source })?;
                defaults
            }
            Err(source) => {
                return Err(StartupError::Failed {
                    context: "reading the settings",
                    source: Box::new(source),
                });
            }
        };
        Ok(Self { path, current: RwLock::new(settings) })
    }

    pub(crate) async fn read<T>(&self, view: impl FnOnce(&StoredSettings) -> T) -> T {
        view(&*self.current.read().await)
    }

    /// Publishes the copy only after the write, so a failed write leaves memory and disk
    /// agreeing.
    pub(crate) async fn update(
        &self,
        change: impl FnOnce(&mut StoredSettings),
    ) -> Result<(), CoreError> {
        let mut guard = self.current.write().await;
        let mut next = guard.clone();
        change(&mut next);
        if next == *guard {
            return Ok(());
        }
        let path = self.path.clone();
        let written = next.clone();
        blocking(move || {
            write_atomically(&path, &written)
                .map_err(|error| CoreError::storage("the settings file", error))
        })
        .await?;
        *guard = next;
        Ok(())
    }
}

/// Pretty-printed, because the file exists to be read by a person.
fn write_atomically(path: &Path, settings: &StoredSettings) -> io::Result<()> {
    let directory = path.parent().expect("the settings file is inside the data directory");
    fs::create_dir_all(directory)?;
    let bytes = Zeroizing::new(serde_json::to_vec_pretty(settings)?);
    let mut staged =
        tempfile::Builder::new().prefix(".settings-").suffix(".tmp").tempfile_in(directory)?;
    staged.write_all(&bytes)?;
    staged.as_file().sync_all()?;
    staged.persist(path).map_err(|error| error.error)?;
    Ok(())
}

impl WalletEngine {
    pub async fn app_settings(&self) -> AppSettings {
        self.inner.settings.read(|stored| AppSettings::from(stored)).await
    }

    /// Zero switches auto-lock off.
    pub async fn set_auto_lock_minutes(&self, minutes: u32) -> Result<(), CoreError> {
        self.inner.settings.update(|settings| settings.auto_lock_minutes = minutes).await?;
        self.inner.session.set_timeout(auto_lock_duration(minutes));
        Ok(())
    }

    pub async fn set_etherscan_api_key(&self, key: Option<SecretText>) -> Result<(), CoreError> {
        self.inner.settings.update(|settings| settings.etherscan_api_key = key).await?;
        self.endpoints_changed();
        Ok(())
    }

    pub async fn set_trongrid_api_key(&self, key: Option<SecretText>) -> Result<(), CoreError> {
        self.inner.settings.update(|settings| settings.trongrid_api_key = key).await?;
        self.endpoints_changed();
        Ok(())
    }

    pub async fn set_price_feed_enabled(&self, is_enabled: bool) -> Result<(), CoreError> {
        self.inner.settings.update(|settings| settings.set_price_feed_enabled(is_enabled)).await
    }

    pub async fn set_price_chart_enabled(&self, is_enabled: bool) -> Result<(), CoreError> {
        self.inner.settings.update(|settings| settings.is_price_chart_enabled = is_enabled).await
    }

    pub async fn set_amount_entry(&self, entry: AmountEntry) -> Result<(), CoreError> {
        self.inner.settings.update(|settings| settings.amount_entry = entry).await
    }

    pub async fn set_proxy(&self, proxy: Option<ProxySetting>) -> Result<(), CoreError> {
        self.inner.settings.update(|settings| settings.proxy = proxy).await?;
        self.endpoints_changed();
        Ok(())
    }

    pub async fn set_backdrop(&self, backdrop: BackdropSetting) -> Result<(), CoreError> {
        self.inner.settings.update(|settings| settings.backdrop = backdrop).await
    }

    pub async fn set_reduced_motion_enabled(&self, is_enabled: bool) -> Result<(), CoreError> {
        self.inner.settings.update(|settings| settings.is_reduced_motion_enabled = is_enabled).await
    }

    pub async fn set_shown_asset(&self, asset: AssetId) -> Result<(), CoreError> {
        self.inner.settings.update(|settings| settings.show_asset(asset)).await
    }

    pub async fn set_fiat_currency(&self, currency: FiatCurrency) -> Result<(), CoreError> {
        self.inner.settings.update(|settings| settings.fiat_currency = currency).await
    }
}

fn auto_lock_duration(minutes: u32) -> Duration {
    Duration::from_mins(u64::from(minutes))
}

#[cfg(test)]
mod tests {
    use jelly_core::{ChainId, CustomToken, TokenId};

    use super::*;

    #[test]
    fn minutes_convert_to_a_timeout_and_zero_is_off() {
        assert_eq!(auto_lock_duration(0), Duration::ZERO);
        assert_eq!(auto_lock_duration(15), Duration::from_mins(15));
        assert!(auto_lock_duration(u32::MAX) > Duration::from_secs(60));
    }

    #[test]
    fn the_defaults_round_trip_through_the_file_form() {
        let text = serde_json::to_string_pretty(&StoredSettings::default()).unwrap();
        let parsed: StoredSettings = serde_json::from_str(&text).unwrap();
        assert_eq!(parsed, StoredSettings::default());
        assert!(text.contains("\"autoLockMinutes\": 15"), "{text}");
    }

    #[test]
    fn backdrops_and_amount_entries_are_stored_as_their_wire_strings() {
        assert_eq!(BackdropSetting::ALL.map(BackdropSetting::as_str), ["blur", "solid"]);
        assert_eq!(AmountEntry::ALL.map(AmountEntry::as_str), ["fiat", "units"]);
        for backdrop in BackdropSetting::ALL {
            let stored = serde_json::to_value(backdrop).unwrap();
            assert_eq!(stored, backdrop.as_str());
            assert_eq!(serde_json::from_value::<BackdropSetting>(stored).unwrap(), backdrop);
            assert_eq!(BackdropSetting::parse(backdrop.as_str()), Some(backdrop));
        }
        for entry in AmountEntry::ALL {
            let stored = serde_json::to_value(entry).unwrap();
            assert_eq!(stored, entry.as_str());
            assert_eq!(serde_json::from_value::<AmountEntry>(stored).unwrap(), entry);
            assert_eq!(AmountEntry::parse(entry.as_str()), Some(entry));
        }
    }

    #[test]
    fn a_file_missing_a_key_reads_as_its_default() {
        let parsed: StoredSettings = serde_json::from_str(r#"{"autoLockMinutes":5}"#).unwrap();
        assert_eq!(parsed.auto_lock_minutes, 5);
        assert!(parsed.is_price_feed_enabled);
        assert!(parsed.is_price_chart_enabled);
        assert_eq!(parsed.backdrop, BackdropSetting::Blur);
        assert!(!parsed.is_reduced_motion_enabled);
    }

    #[tokio::test]
    async fn unknown_settings_are_ignored_and_omitted_from_later_writes() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(SETTINGS_FILE);
        let original =
            br#"{"unusedSetting":{"value":"unused"},"autoLockMinutes":5,"backdrop":"solid"}"#;
        fs::write(&path, original).unwrap();

        let settings = Settings::load(directory.path()).unwrap();
        let loaded = settings.read(|stored| (stored.auto_lock_minutes, stored.backdrop)).await;
        assert_eq!(loaded, (5, BackdropSetting::Solid));
        assert_eq!(fs::read(&path).unwrap(), original);

        settings.update(|settings| settings.auto_lock_minutes = 10).await.unwrap();
        let stored: serde_json::Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        assert!(stored.get("unusedSetting").is_none());
        assert_eq!(stored["backdrop"], "solid");
        assert_eq!(stored["autoLockMinutes"], 10);
    }

    #[test]
    fn a_malformed_known_setting_is_refused() {
        let directory = tempfile::tempdir().unwrap();
        fs::write(directory.path().join(SETTINGS_FILE), br#"{"autoLockMinutes":"five"}"#).unwrap();
        assert!(matches!(
            Settings::load(directory.path()),
            Err(StartupError::SettingsInvalid { .. })
        ));
    }

    #[test]
    fn an_unknown_token_is_refused() {
        let refused = serde_json::from_str::<StoredSettings>(r#"{"shownTokens":["usdc_spi"]}"#);
        assert!(refused.is_err(), "a misspelt token must not be silently dropped");
    }

    #[test]
    fn a_custom_token_is_shown_and_read_back_beside_a_listed_one() {
        let mut settings = StoredSettings::default();
        let contract = "TXDk8mbtRbXeYuMNS83CfKPaYYT8XWv9Hz";
        let custom = CustomToken::new(ChainId::Tron, contract, 18).unwrap();
        settings.show_asset(AssetId::Token(custom.into()));
        settings.show_asset(AssetId::Token(TokenId::UsdcSpl.into()));
        let saved = serde_json::to_string(&settings).unwrap();
        let read: StoredSettings = serde_json::from_str(&saved).unwrap();
        assert_eq!(
            read.shown_tokens,
            BTreeSet::from([Token::Listed(TokenId::UsdcSpl), Token::Custom(custom)])
        );
    }

    #[test]
    fn showing_an_asset_replaces_only_its_own_chain() {
        let mut settings = StoredSettings::default();
        settings.show_asset(AssetId::Token(TokenId::UsdtErc20.into()));
        settings.show_asset(AssetId::Token(TokenId::UsdcSpl.into()));
        assert_eq!(
            settings.shown_tokens,
            BTreeSet::from([TokenId::UsdtErc20, TokenId::UsdcSpl].map(Token::Listed))
        );

        settings.show_asset(AssetId::Token(TokenId::UsdcErc20.into()));
        assert_eq!(
            settings.shown_tokens,
            BTreeSet::from([TokenId::UsdcErc20, TokenId::UsdcSpl].map(Token::Listed))
        );

        settings.show_asset(AssetId::Native(ChainId::Solana));
        assert_eq!(settings.shown_tokens, BTreeSet::from([TokenId::UsdcErc20].map(Token::Listed)));

        settings.show_asset(AssetId::Native(ChainId::Bitcoin));
        assert_eq!(settings.shown_tokens, BTreeSet::from([TokenId::UsdcErc20].map(Token::Listed)));
    }

    #[test]
    fn switching_the_price_feed_overrides_the_amount_entry() {
        let mut settings =
            StoredSettings { amount_entry: AmountEntry::Units, ..StoredSettings::default() };
        settings.set_price_feed_enabled(true);
        assert_eq!(settings.amount_entry, AmountEntry::Fiat);

        settings.set_price_feed_enabled(false);
        assert!(!settings.is_price_feed_enabled);
        assert_eq!(settings.amount_entry, AmountEntry::Units);
    }

    #[test]
    fn debug_leaves_out_the_api_keys() {
        let settings = StoredSettings {
            etherscan_api_key: Some(SecretText::new(String::from("SUPERSECRETVALUE"))),
            ..StoredSettings::default()
        };
        let stored = serde_json::to_string(&settings).unwrap();
        let parsed: StoredSettings = serde_json::from_str(&stored).unwrap();
        assert_eq!(parsed, settings);
        let rendered = format!("{settings:?}");
        assert!(!rendered.contains("SUPERSECRETVALUE"), "{rendered}");
        assert!(rendered.contains("has_etherscan_api_key: true"), "{rendered}");
        assert!(rendered.contains("has_trongrid_api_key: false"), "{rendered}");
    }

    #[tokio::test]
    async fn a_change_is_on_disk_before_it_is_answered() {
        let directory = tempfile::tempdir().unwrap();
        let settings = Settings::load(directory.path()).unwrap();
        assert!(directory.path().join(SETTINGS_FILE).is_file(), "the defaults were written");

        settings.update(|settings| settings.auto_lock_minutes = 3).await.unwrap();
        let reloaded = Settings::load(directory.path()).unwrap();
        assert_eq!(reloaded.read(|stored| stored.auto_lock_minutes).await, 3);
        assert_eq!(settings.read(|stored| stored.auto_lock_minutes).await, 3);
    }

    #[test]
    fn a_file_that_does_not_parse_is_a_startup_failure() {
        let directory = tempfile::tempdir().unwrap();
        fs::write(directory.path().join(SETTINGS_FILE), b"{ not json").unwrap();
        assert!(matches!(
            Settings::load(directory.path()),
            Err(StartupError::SettingsInvalid { .. })
        ));
    }

    /// An unreadable file says nothing about whether the directory can be written.
    #[test]
    fn a_file_that_cannot_be_read_is_a_read_failure() {
        let directory = tempfile::tempdir().unwrap();
        fs::create_dir(directory.path().join(SETTINGS_FILE)).unwrap();
        let loaded = Settings::load(directory.path());
        assert!(
            matches!(loaded, Err(StartupError::Failed { context: "reading the settings", .. })),
            "{loaded:?}"
        );
    }
}
