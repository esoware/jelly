use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use jelly_core::SystemClock;
use jelly_engine::test_util;
use jelly_lib::{ShellConfig, ShellDeps};
use jelly_prices::PriceFeedConfig;
use jelly_vault::test_util::MemoryKeyStore;
use secrecy::SecretString;
use serde_json::Value;

pub(crate) const PASSWORD: &str = "correct horse battery staple";

pub(crate) fn secret(value: &str) -> SecretString {
    SecretString::from(value.to_owned())
}

pub(crate) fn manifest_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

pub(crate) fn tauri_conf() -> Value {
    let text =
        fs::read_to_string(manifest_dir().join("tauri.conf.json")).expect("tauri.conf.json reads");
    serde_json::from_str(&text).expect("tauri.conf.json is json")
}

pub(crate) fn offline_config() -> ShellConfig {
    ShellConfig {
        engine: test_util::config(),
        prices: PriceFeedConfig { tickers: BTreeSet::new() },
    }
}

pub(crate) fn deps(data_dir: &Path) -> ShellDeps {
    ShellDeps {
        data_dir: data_dir.to_path_buf(),
        clock: Arc::new(SystemClock),
        keystore: Arc::new(MemoryKeyStore::new()),
    }
}
