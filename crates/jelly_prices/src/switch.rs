use tokio::sync::watch;

pub(crate) async fn wait_until_enabled(enabled: &mut watch::Receiver<bool>) -> bool {
    enabled.wait_for(|&is_enabled| is_enabled).await.is_ok()
}

pub(crate) async fn wait_until_disabled(enabled: &mut watch::Receiver<bool>) -> bool {
    enabled.wait_for(|&is_enabled| !is_enabled).await.is_ok()
}
