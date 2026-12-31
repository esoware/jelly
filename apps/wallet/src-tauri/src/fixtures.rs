use std::fs;
use std::path::Path;
use std::sync::Arc;

use jelly_core::SystemClock;
use jelly_engine::test_util;
use jelly_vault::test_util::MemoryKeyStore;

use crate::services::{Services, ShellDeps};

pub(crate) async fn started(data_dir: &Path) -> Arc<Services> {
    started_with(data_dir, r#"{"isPriceFeedEnabled":false}"#).await
}

pub(crate) async fn started_with(data_dir: &Path, settings: &str) -> Arc<Services> {
    fs::write(data_dir.join("settings.json"), settings).unwrap();
    let deps = ShellDeps {
        data_dir: data_dir.to_path_buf(),
        clock: Arc::new(SystemClock),
        keystore: Arc::new(MemoryKeyStore::new()),
    };
    Services::start(test_util::config(), deps).await.unwrap()
}
