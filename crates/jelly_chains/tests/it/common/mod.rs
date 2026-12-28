use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use jelly_core::{
    AdapterBuilder, Amount, AssetId, ChainId, PhraseLength, SecretText, TxDirection, TxOutcome,
    TxRequest, WalletColor, test_util::TxRequestBuilder,
};
use jelly_engine::{
    AddressRecord, EngineDeps, PassphraseInput, TxEntry, TxQuery, WalletEngine,
    test_util::{BreakableClock, config, last_sync_failure, settled, sync_passes, wait_for_pass},
};
use jelly_net::{
    EndpointRegistry, Network,
    test_util::{self, LoopbackHttp},
};
use jelly_vault::test_util::MemoryKeyStore;
use tempfile::TempDir;

pub(crate) fn registry() -> EndpointRegistry {
    EndpointRegistry::new(jelly_chains::chains().entries())
}

pub(crate) fn direct_network() -> Arc<Network> {
    test_util::direct_network(jelly_chains::chains().entries())
}

pub(crate) async fn serve(replies: Vec<(&'static str, &'static str)>) -> LoopbackHttp {
    let next = AtomicUsize::new(0);
    LoopbackHttp::start(move |_| {
        let (status, body) = replies
            .get(next.fetch_add(1, Ordering::SeqCst))
            .copied()
            .unwrap_or(("503 Service Unavailable", ""));
        (status, body.to_owned())
    })
    .await
    .expect("a loopback server")
}

/// A row of the activity.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Listed {
    pub(crate) txid: String,
    pub(crate) direction: TxDirection,
    pub(crate) outcome: TxOutcome,
    pub(crate) amount: u128,
    pub(crate) fee: Option<u128>,
    pub(crate) height: Option<u64>,
    pub(crate) counterparty: Option<String>,
}

/// One wallet with one address, whose app can be closed and opened again.
pub(crate) struct Desk {
    pub(crate) engine: WalletEngine,
    pub(crate) address: AddressRecord,
    /// The database takes no row while it's broken, as if the app were gone.
    pub(crate) clock: Arc<BreakableClock>,
    chain: ChainId,
    wallet_id: i64,
    keystore: Arc<MemoryKeyStore>,
    builder: Arc<dyn AdapterBuilder>,
    /// Declared last so the engine drops before the directory is removed.
    scratch: TempDir,
}

fn password() -> SecretText {
    SecretText::new(String::from("correct horse battery staple"))
}

async fn start(
    scratch: &TempDir,
    clock: &Arc<BreakableClock>,
    keystore: &Arc<MemoryKeyStore>,
    builder: &Arc<dyn AdapterBuilder>,
) -> WalletEngine {
    let deps = EngineDeps {
        data_dir: scratch.path().to_path_buf(),
        clock: Arc::<BreakableClock>::clone(clock),
        keystore: Arc::<MemoryKeyStore>::clone(keystore),
        builder: Arc::clone(builder),
        table: jelly_chains::chains(),
    };
    WalletEngine::start(config(), deps).await.expect("the engine starts").engine
}

impl Desk {
    pub(crate) async fn new(chain: ChainId, builder: Arc<dyn AdapterBuilder>) -> Self {
        let scratch = TempDir::new().expect("a scratch directory");
        let (clock, keystore) = (Arc::default(), Arc::default());
        let engine = start(&scratch, &clock, &keystore, &builder).await;
        let (color, length) = (WalletColor::default(), PhraseLength::Twelve);
        let created = engine
            .create_seed_wallet("payments", color, password(), length, PassphraseInput::None, None)
            .await
            .expect("the wallet is created");
        let address = engine.add_address(chain, None, None).await.expect("the address is added");
        let wallet_id = created.wallet.id;
        Self { engine, address, clock, chain, wallet_id, keystore, builder, scratch }
    }

    pub(crate) async fn reopened(self) -> Self {
        self.engine.shutdown().await.expect("the engine shuts down");
        self.clock.set_broken(false);
        let engine = start(&self.scratch, &self.clock, &self.keystore, &self.builder).await;
        engine.list_txs(TxQuery::default()).await.expect_err("the wallet is still locked");
        engine.unlock_wallet(self.wallet_id, password(), None).await.expect("the wallet opens");
        Self { engine, ..self }
    }

    /// Returns after a pass that began after the call.
    pub(crate) async fn sync(&self) {
        for _ in 0..2 {
            let passes = sync_passes(&self.engine, self.chain);
            self.engine.sync_now(Some(self.chain)).await.expect("the chain is watched");
            wait_for_pass(&self.engine, self.chain, passes).await;
        }
        assert_eq!(last_sync_failure(&self.engine, self.chain), None, "the last pass failed");
        settled(&self.engine).await;
    }

    pub(crate) fn request(&self, to: &str, amount: u128) -> TxRequest {
        let asset = AssetId::Native(self.chain);
        TxRequestBuilder::new(self.address.id, to, asset, Amount::from_base_units(amount)).build()
    }

    /// The id and the fee.
    pub(crate) async fn send(&self, to: &str, amount: u128) -> (String, u128) {
        let prepared = self.engine.prepare_tx(self.request(to, amount)).await.expect("it builds");
        let txid = self.engine.submit_tx(prepared.id, password()).await.expect("it goes out");
        (txid.value().to_owned(), prepared.preview.fee.base_units())
    }

    /// What came in goes first.
    pub(crate) async fn activity(&self) -> Vec<Listed> {
        let page = self.engine.list_txs(TxQuery::default()).await.expect("the rows are listed");
        let mut rows = page.rows;
        rows.sort_by_key(|row| row.direction != TxDirection::Incoming);
        let listed = |row: TxEntry| Listed {
            txid: row.txid,
            direction: row.direction,
            outcome: row.outcome,
            amount: row.amount.base_units(),
            fee: row.fee.map(Amount::base_units),
            height: row.height,
            counterparty: row.counterparty,
        };
        rows.into_iter().map(listed).collect()
    }

    pub(crate) async fn balance(&self) -> u128 {
        let balances = self.engine.list_balances().await.expect("the balances are listed");
        balances.iter().map(|balance| balance.amount.base_units()).sum()
    }
}
