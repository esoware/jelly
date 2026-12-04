use std::collections::HashMap;
use std::sync::{Arc, Weak};

use jelly_core::{ChainId, CoreError, PinStore, SpkiPin};
use jelly_store::{PinRow, Store, StoreError};
use parking_lot::RwLock;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::engine::Inner;

const TARGET: &str = "jelly::engine::pins";

/// A host's key is written when first seen and again only if it changes, so the queue
/// only holds a burst.
const QUEUE_DEPTH: usize = 64;

/// [`PinStore`] runs inside a certificate verifier mid-handshake, so neither method may block or
/// touch the disk.
///
/// A dropped write loses the pin's persistence but not its effect, because the session compares
/// against the map.
///
/// A pin stored without a port was recorded before pins were keyed by port. It still answers
/// for every port of its host that has no pin of its own, so no host it covered is trusted on
/// first use again.
#[derive(Debug)]
pub(crate) struct PinCache {
    pins: RwLock<Pins>,
    writes: mpsc::Sender<PinRow>,
}

/// Keyed by chain and port first, so a lookup borrows the host instead of allocating a key.
type Pins = HashMap<(ChainId, Option<u16>), HashMap<String, SpkiPin>>;

impl PinStore for PinCache {
    fn get(&self, chain: ChainId, host: &str, port: u16) -> Result<Option<SpkiPin>, CoreError> {
        let pins = self.pins.read();
        let pinned = |port| pins.get(&(chain, port)).and_then(|hosts| hosts.get(host)).copied();
        Ok(pinned(Some(port)).or_else(|| pinned(None)))
    }

    fn put(&self, chain: ChainId, host: &str, port: u16, pin: SpkiPin) -> Result<(), CoreError> {
        self.pins.write().entry((chain, Some(port))).or_default().insert(host.to_owned(), pin);
        let row = PinRow { chain, host: host.to_owned(), port: Some(port), pin };
        if self.writes.try_send(row).is_err() {
            tracing::warn!(
                target: TARGET,
                chain = chain.as_str(),
                "a tls pin was not queued for the database"
            );
        }
        Ok(())
    }
}

pub(crate) async fn load(
    store: &Store,
) -> Result<(Arc<PinCache>, mpsc::Receiver<PinRow>), StoreError> {
    let rows = store.list_pins().await?;
    let mut pins = Pins::new();
    for row in rows {
        pins.entry((row.chain, row.port)).or_default().insert(row.host, row.pin);
    }
    let (writes, incoming) = mpsc::channel(QUEUE_DEPTH);
    Ok((Arc::new(PinCache { pins: RwLock::new(pins), writes }), incoming))
}

/// Cancellation closes the queue, but the writer still stores what was in it, because the
/// store stays open until the tracker drains.
///
/// Holds the engine weakly, so it never keeps alive an engine dropped without a shutdown.
pub(crate) async fn persist(
    weak: Weak<Inner>,
    mut incoming: mpsc::Receiver<PinRow>,
    cancel: CancellationToken,
) {
    loop {
        let queued = tokio::select! {
            biased;
            queued = incoming.recv() => queued,
            () = cancel.cancelled() => {
                incoming.close();
                continue;
            }
        };
        let Some(row) = queued else {
            return;
        };
        let Some(inner) = weak.upgrade() else {
            return;
        };
        if let Err(error) = inner.store.put_pin(row).await {
            tracing::warn!(target: TARGET, %error, "a tls pin was not stored");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::WalletEngine;
    use crate::fixtures::deps;
    use crate::test_util::config;

    fn pins() -> (PinCache, mpsc::Receiver<PinRow>) {
        let (writes, incoming) = mpsc::channel(QUEUE_DEPTH);
        (PinCache { pins: RwLock::new(HashMap::new()), writes }, incoming)
    }

    async fn engine_on(directory: &Path) -> WalletEngine {
        WalletEngine::start(config(), deps(directory)).await.expect("the engine starts").engine
    }

    const PORT: u16 = 50002;

    #[test]
    fn a_pin_is_answered_per_chain_host_and_port() {
        let (store, _incoming) = pins();
        let pin = SpkiPin { sha256: [7u8; 32], first_seen_unix_secs: 1 };
        store.put(ChainId::Bitcoin, "one.example", PORT, pin).expect("the map accepts a pin");

        assert_eq!(store.get(ChainId::Bitcoin, "one.example", PORT).expect("a read"), Some(pin));
        assert_eq!(store.get(ChainId::Bitcoin, "one.example", 50001).expect("a read"), None);
        assert_eq!(store.get(ChainId::Bitcoin, "two.example", PORT).expect("a read"), None);
        assert_eq!(store.get(ChainId::Litecoin, "one.example", PORT).expect("a read"), None);
    }

    #[test]
    fn a_recorded_pin_is_queued_once() {
        let (store, mut incoming) = pins();
        let pin = SpkiPin { sha256: [1u8; 32], first_seen_unix_secs: 2 };
        store.put(ChainId::Monero, "node.example", PORT, pin).expect("the map accepts a pin");

        let row = incoming.try_recv().expect("the write was queued");
        assert_eq!(row.chain, ChainId::Monero);
        assert_eq!(row.host, "node.example");
        assert_eq!(row.port, Some(PORT));
        assert_eq!(row.pin, pin);
        assert!(incoming.try_recv().is_err(), "one pin is one write");
    }

    #[test]
    fn a_full_queue_still_records_the_pin_in_memory() {
        let (store, _incoming) = pins();
        let pin = SpkiPin { sha256: [2u8; 32], first_seen_unix_secs: 3 };
        for n in 0..QUEUE_DEPTH + 4 {
            let host = format!("host-{n}.example");
            store.put(ChainId::Ethereum, &host, PORT, pin).expect("a full queue is not a failure");
        }
        let last = format!("host-{}.example", QUEUE_DEPTH + 3);
        assert_eq!(store.get(ChainId::Ethereum, &last, PORT).expect("a read"), Some(pin));
    }

    #[tokio::test]
    async fn a_recorded_pin_is_answered_again_by_the_next_engine() {
        let directory = tempfile::tempdir().expect("a scratch directory");
        let pin = SpkiPin { sha256: [3u8; 32], first_seen_unix_secs: 4 };

        let engine = engine_on(directory.path()).await;
        engine
            .pin_store()
            .put(ChainId::Bitcoin, "node.example", PORT, pin)
            .expect("the map accepts it");
        // The writer signals nothing. Each read yields to it, so the loop ends once the row
        // lands.
        let stored = loop {
            let stored = engine.inner.store.list_pins().await.expect("a read");
            if !stored.is_empty() {
                break stored;
            }
        };
        assert_eq!(
            stored,
            vec![PinRow {
                chain: ChainId::Bitcoin,
                host: "node.example".to_owned(),
                port: Some(PORT),
                pin
            }]
        );
        engine.shutdown().await.expect("the engine shuts down");

        let engine = engine_on(directory.path()).await;
        assert_eq!(
            engine.pin_store().get(ChainId::Bitcoin, "node.example", PORT).expect("a read"),
            Some(pin)
        );
        engine.shutdown().await.expect("the engine shuts down");
    }

    #[tokio::test]
    async fn a_pin_from_before_ports_holds_for_every_port_without_a_pin_of_its_own() {
        let directory = tempfile::tempdir().expect("a scratch directory");
        let earlier = SpkiPin { sha256: [8u8; 32], first_seen_unix_secs: 5 };
        let engine = engine_on(directory.path()).await;
        let row = PinRow {
            chain: ChainId::Bitcoin,
            host: "node.example".to_owned(),
            port: None,
            pin: earlier,
        };
        engine.inner.store.put_pin(row).await.expect("the row is stored");
        engine.shutdown().await.expect("the engine shuts down");

        let engine = engine_on(directory.path()).await;
        let pins = engine.pin_store();
        for port in [50001, PORT] {
            assert_eq!(pins.get(ChainId::Bitcoin, "node.example", port).unwrap(), Some(earlier));
        }
        assert_eq!(pins.get(ChainId::Bitcoin, "other.example", PORT).unwrap(), None);
        assert_eq!(pins.get(ChainId::Litecoin, "node.example", PORT).unwrap(), None);

        let replaced = SpkiPin { sha256: [9u8; 32], first_seen_unix_secs: 6 };
        pins.put(ChainId::Bitcoin, "node.example", PORT, replaced).unwrap();
        assert_eq!(pins.get(ChainId::Bitcoin, "node.example", PORT).unwrap(), Some(replaced));
        assert_eq!(pins.get(ChainId::Bitcoin, "node.example", 50001).unwrap(), Some(earlier));
        engine.shutdown().await.expect("the engine shuts down");
    }

    #[tokio::test]
    async fn a_pin_still_queued_when_the_engine_is_canceled_is_stored() {
        let directory = tempfile::tempdir().expect("a scratch directory");
        let engine = engine_on(directory.path()).await;
        let (writes, incoming) = mpsc::channel(QUEUE_DEPTH);
        let row = PinRow {
            chain: ChainId::Bitcoin,
            host: "node.example".to_owned(),
            port: Some(PORT),
            pin: SpkiPin { sha256: [5u8; 32], first_seen_unix_secs: 6 },
        };
        writes.try_send(row.clone()).expect("the queue has room");
        let cancel = CancellationToken::new();
        cancel.cancel();

        persist(Arc::downgrade(&engine.inner), incoming, cancel).await;
        assert_eq!(engine.inner.store.list_pins().await.expect("a read"), vec![row]);
        engine.shutdown().await.expect("the engine shuts down");
    }
}
