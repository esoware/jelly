use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;

use jelly_core::SystemClock;
use jelly_engine::test_util;
use jelly_prices::PriceFeedConfig;
use jelly_vault::test_util::MemoryKeyStore;

use crate::services::{Services, ShellConfig, ShellDeps};

pub(crate) async fn started(data_dir: &Path) -> Arc<Services> {
    let config = ShellConfig {
        engine: test_util::config(),
        prices: PriceFeedConfig { tickers: BTreeSet::new() },
    };
    let deps = ShellDeps {
        data_dir: data_dir.to_path_buf(),
        clock: Arc::new(SystemClock),
        keystore: Arc::new(MemoryKeyStore::new()),
    };
    Services::start(config, deps).await.unwrap()
}
