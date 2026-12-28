use jelly_core::{ChainId, CoreError, EndpointHealth, EndpointHealthRecord};

use crate::common::harness;

const CHAIN: ChainId = ChainId::Ethereum;

fn health(url: &str, score_permille: u16) -> EndpointHealthRecord {
    EndpointHealthRecord {
        chain: CHAIN,
        url: url.to_owned(),
        health: EndpointHealth {
            score_permille,
            latency_ms: Some(80),
            last_seen_unix_secs: 1_700_000_000,
        },
    }
}

#[tokio::test]
async fn endpoint_health_is_written_whole_or_not_at_all() {
    let harness = harness().await;
    let refused = harness
        .engine
        .put_endpoint_health(vec![
            health("https://one.example", 900),
            health("https://two.example", 1_001),
        ])
        .await;
    assert!(matches!(refused, Err(CoreError::Storage { .. })), "{refused:?}");
    assert!(harness.engine.list_endpoint_health().await.unwrap().is_empty(), "half a write landed");

    let rows = vec![health("https://one.example", 900), health("https://two.example", 750)];
    harness.engine.put_endpoint_health(rows.clone()).await.unwrap();
    assert_eq!(harness.engine.list_endpoint_health().await.unwrap(), rows);

    harness.engine.put_endpoint_health(Vec::new()).await.unwrap();
    assert_eq!(harness.engine.list_endpoint_health().await.unwrap(), rows);
}
