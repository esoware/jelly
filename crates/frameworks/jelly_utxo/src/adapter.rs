mod bump;
mod child_paying;
mod client;
mod holdings;
mod market;
mod quote;
mod replacing;
mod search;
mod send;
mod state;
mod sync;
mod watched;

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use bitcoin::{Transaction, Txid};
use jelly_core::{
    Address, AddressSearch, Amount, AssetId, ChainAdapter, ChainError, ChainSyncProgress, Clock,
    CursorStore, Deadline, EventSink, FeeBump, FeeQuote, HeldSend, KeyMaterial, PendingTracker,
    ScriptProbe, SendBook, SignedTx, TxCancel, TxDirection, TxPreview, TxRequest, Undelivered,
    UnsignedTx, WatchedAddress,
};
use jelly_electrum::ElectrumClient;
use jelly_net::Pool;
use parking_lot::RwLock;
use tokio::sync::Mutex;
use tokio::time::sleep;

use crate::adapter::client::UtxoClient;
use crate::adapter::market::{FeeCache, FeeContext};
use crate::adapter::send::Plan;
use crate::adapter::state::ChainState;
use crate::adapter::watched::Watched;
use crate::claim::OutpointClaims;
use crate::cpfp::Waiting;
use crate::error::UtxoError;
use crate::fee_api::FeeApi;
use crate::params::UtxoParams;
use crate::pass::{Decoded, Fetched};
use crate::prevout::PrevoutMap;
use crate::sent::SentTx;
use crate::unsettled::Unsettled;

const TARGET: &str = "jelly::utxo::adapter";

const WATCH_RETRY: Duration = Duration::from_secs(5);

pub struct UtxoAdapter {
    params: UtxoParams,
    client: UtxoClient,
    sends: SendBook<SentTx>,
    cursors: Arc<dyn CursorStore>,
    clock: Arc<dyn Clock>,
    watched: RwLock<Arc<[Watched]>>,
    state: RwLock<ChainState>,
    claims: OutpointClaims,
    fee_cache: FeeCache,
    /// Held for a whole pass, which makes `sync` single-flight. The transactions are what a
    /// pass that ran out of time had fetched.
    pass: Mutex<Fetched>,
    /// The last pass left history undecoded, so the next one starts at once.
    is_behind: AtomicBool,
    is_blocked: AtomicBool,
}

impl fmt::Debug for UtxoAdapter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UtxoAdapter")
            .field("chain", &self.params.chain)
            .field("watched", &self.watched.read().len())
            .field("claimed", &self.claims.len())
            .field("tip", &self.state.read().tip())
            .finish_non_exhaustive()
    }
}

impl UtxoAdapter {
    pub fn new(
        params: &UtxoParams,
        pool: Arc<Pool<ElectrumClient>>,
        cursors: Arc<dyn CursorStore>,
        clock: Arc<dyn Clock>,
        fee_api: Option<Arc<dyn FeeApi>>,
    ) -> Result<Self, ChainError> {
        let chain = params.chain;
        params.check_chain(pool.chain()).map_err(|error| error.into_chain_error(chain))?;
        Ok(Self {
            params: *params,
            client: UtxoClient::new(pool, Arc::clone(&clock)),
            sends: SendBook::new(Arc::clone(&cursors)),
            cursors,
            clock,
            watched: RwLock::new(Arc::from([])),
            state: RwLock::new(ChainState::default()),
            claims: OutpointClaims::default(),
            fee_cache: FeeCache::new(fee_api),
            pass: Mutex::new(Fetched::default()),
            is_behind: AtomicBool::new(false),
            is_blocked: AtomicBool::new(false),
        })
    }

    #[cfg(feature = "test-util")]
    pub(crate) const fn claims(&self) -> &OutpointClaims {
        &self.claims
    }

    fn watch_set(&self) -> Arc<[Watched]> {
        Arc::clone(&self.watched.read())
    }

    fn ensure_readable(&self) -> Result<(), UtxoError> {
        if self.is_blocked.load(Ordering::Acquire) {
            return Err(UtxoError::UnreadableState);
        }
        Ok(self.sends.ensure_readable()?)
    }

    fn block_if_unreadable(&self, error: &UtxoError) {
        if matches!(error, UtxoError::UnreadableState) {
            self.is_blocked.store(true, Ordering::Release);
        }
    }

    async fn admit(&self, addresses: &[WatchedAddress]) -> Result<(), UtxoError> {
        self.ensure_readable()?;
        let resolved = watched::resolve(&self.params, addresses)?;
        let watched = self.watch_set();
        let admitted = resolved.iter().filter(|entry| !watched.contains(entry));
        let stored = self
            .load_cursors(admitted.clone())
            .await
            .inspect_err(|error| self.block_if_unreadable(error))?;
        let admitted_ids: Vec<i64> = admitted.clone().map(|entry| entry.address_id).collect();
        self.sends.load(&admitted_ids).await?;
        let mut state = self.state.write();
        state.retain(&resolved);
        for entry in admitted {
            if let Some(cursor) = stored.get(&entry.address_id) {
                state.adopt(entry, cursor);
            }
        }
        drop(state);
        let address_ids: Vec<i64> = resolved.iter().map(|entry| entry.address_id).collect();
        self.sends.retain(&address_ids);
        *self.watched.write() = Arc::from(resolved);
        Ok(())
    }

    fn sources(&self, address_ids: &[i64]) -> Result<Vec<Watched>, UtxoError> {
        self.ensure_readable()?;
        if address_ids.is_empty() {
            return Err(UtxoError::NoSource);
        }
        let watched = self.watch_set();
        let mut sources: Vec<Watched> = Vec::with_capacity(address_ids.len());
        for &address_id in address_ids {
            let entry = watched
                .iter()
                .find(|entry| entry.address_id == address_id)
                .ok_or(UtxoError::NotWatched { address_id })?;
            if !sources.contains(entry) {
                sources.push(entry.clone());
            }
        }
        Ok(sources)
    }

    fn check_asset(&self, asset: AssetId) -> Result<(), UtxoError> {
        if asset == AssetId::Native(self.params.chain) {
            Ok(())
        } else {
            Err(UtxoError::ForeignAsset { asset, chain: self.params.chain })
        }
    }

    async fn fee_context(&self) -> FeeContext {
        self.fee_cache.get(&self.params, &self.client, self.clock.as_ref()).await
    }

    async fn plan(&self, sources: Vec<Watched>, request: &TxRequest) -> Result<Plan, UtxoError> {
        let holdings = self.holdings(&sources);
        Plan::resolve(&self.params, &self.client, sources, holdings, request).await
    }

    async fn quote(&self, request: &TxRequest) -> Result<FeeQuote, UtxoError> {
        self.check_asset(request.asset)?;
        let sources = self.sources(&request.from_address_ids)?;
        let fee_context = self.fee_context().await;
        let rate = fee_context.rate_of(&self.params, &request.fee)?;
        let plan = self.plan(sources, request).await?;
        quote::quote(&self.params, &plan, &fee_context, rate)
    }

    async fn prepare(&self, request: &TxRequest) -> Result<UnsignedTx, UtxoError> {
        self.check_asset(request.asset)?;
        let sources = self.sources(&request.from_address_ids)?;
        let fee_context = self.fee_context().await;
        let rate = fee_context.rate_of(&self.params, &request.fee)?;
        let mut plan = self.plan(sources, request).await?;
        plan.tip_height = send::lock_height(&self.params, &self.client, plan.tip_height).await;
        let built = send::build(&self.params, &fee_context, &plan, rate)?;
        let (owner, outpoints) = (built.payload.unsigned_txid(), built.payload.outpoints());
        let conflicts = plan.unsettled().conflicts(owner, &outpoints);
        let ancestors = self.ancestors(plan.unsettled(), &outpoints);
        let waiting = Waiting::of(&built.payload, ancestors.as_deref(), rate, Amount::ZERO);
        let mut unsigned = send::unsigned(&self.params, &built, &fee_context, 0, waiting)?;
        unsigned.preview.warnings.extend(plan.contested_warnings(&self.params, &conflicts));
        self.claims.claim(owner, &outpoints)?;
        self.claims.evict(owner, plan.unsettled().spenders(&outpoints));
        Ok(unsigned)
    }

    fn sign(&self, tx: &UnsignedTx, keys: &[KeyMaterial]) -> Result<SignedTx, UtxoError> {
        self.ensure_readable()?;
        let payload = send::payload_of(&self.params, tx)?;
        let signed = send::sign(&self.params, tx, payload, keys)?;
        let watched = self.watch_set();
        let address_ids: Vec<i64> = payload
            .intent()
            .sources
            .iter()
            .filter_map(|source| watched.iter().find(|entry| entry.address == *source))
            .map(|entry| entry.address_id)
            .collect();
        let Some(&address_id) = address_ids.first() else {
            return Err(UtxoError::payload("it spends from no watched address"));
        };
        self.claims.sign(payload.unsigned_txid(), signed.compute_txid());
        let TxPreview { ref from, ref to, amount, .. } = tx.preview;
        let spent = PrevoutMap::of(payload.outpoints().into_iter().zip(payload.prevouts()));
        let sent = SentTx {
            chain: self.params.chain,
            address_id,
            decoded: Arc::new(Decoded::new(signed, &spent)),
            direction: if from.contains(to) {
                TxDirection::SelfTransfer
            } else {
                TxDirection::Outgoing
            },
            to: Some(to.clone()),
            amount,
        };
        let signed = sent.signed();
        Ok(self.sends.track(address_ids, sent, signed))
    }

    fn sent(&self) -> impl Iterator<Item = SentTx> {
        self.sends.all().into_iter().filter(HeldSend::is_sent).map(|held| held.payment)
    }

    fn with_sent(&self, known: &Unsettled) -> Unsettled {
        let mut unsettled = known.clone();
        unsettled.extend_unseen(self.sent().map(|sent| sent.pending()));
        unsettled
    }

    fn unsettled(&self) -> Unsettled {
        self.with_sent(self.state.read().unsettled())
    }

    fn decoded(&self) -> BTreeMap<Txid, Arc<Decoded>> {
        let mut decoded = self.state.read().decoded().clone();
        decoded.extend(self.sent().map(|sent| (sent.txid(), sent.decoded)));
        decoded
    }

    async fn deliver(&self, tx: &Transaction) -> Result<(), Undelivered> {
        send::deliver(&self.client, tx).await.map_err(|error| {
            let can_be_kept = matches!(error, UtxoError::Net(ref inner) if !inner.is_unsent())
                || error.rejection().is_some_and(|rejection| !rejection.retry.proves_absent());
            // A rebuilt payment can have the same txid as one that a pass has seen.
            let is_seen = self.state.read().unsettled().contains(&tx.compute_txid());
            Undelivered {
                is_absent: !can_be_kept && !is_seen,
                error: error.into_chain_error(self.params.chain),
            }
        })
    }
}

#[async_trait]
impl ChainAdapter for UtxoAdapter {
    async fn set_watch_set(&self, addresses: &[WatchedAddress]) -> Result<(), ChainError> {
        let _pass = self.pass.lock().await;
        self.admit(addresses).await.map_err(|error| error.into_chain_error(self.params.chain))
    }

    /// A pass cut at `deadline` leaves in-memory state as its last round left it.
    async fn sync(
        &self,
        deadline: Deadline,
        events: &dyn EventSink,
    ) -> Result<ChainSyncProgress, ChainError> {
        let mut fetched = self.pass.lock().await;
        self.ensure_readable().map_err(|error| error.into_chain_error(self.params.chain))?;
        // A pass that fails waits out its backoff.
        self.is_behind.store(false, Ordering::Release);
        let watched = self.watch_set();
        let passed = self
            .run_pass(&watched, &mut fetched, deadline, events)
            .await
            .inspect_err(|error| self.block_if_unreadable(error))
            .map_err(|error| error.into_chain_error(self.params.chain))?;
        let Some(progress) = passed else {
            return Err(ChainError::endpoints_down(
                self.params.chain,
                "a sync pass inside its deadline",
                Vec::new(),
            ));
        };
        Ok(progress)
    }

    /// The pool logs its own failures, so this logs only a failed subscription.
    async fn wait_activity(&self) {
        if self.is_behind.load(Ordering::Acquire) {
            return;
        }
        loop {
            let scripts: Vec<bitcoin::ScriptBuf> = self
                .watch_set()
                .iter()
                .map(|entry| entry.script.script_pubkey().to_owned())
                .collect();
            if let Ok(client) = self.client.watch_client().await {
                match client.watch(&scripts).await {
                    Ok(()) => return,
                    Err(error) => tracing::debug!(
                        target: TARGET,
                        chain = self.params.chain.as_str(),
                        %error,
                        "the activity listener failed"
                    ),
                }
            }
            sleep(WATCH_RETRY).await;
        }
    }

    async fn quote_fee(&self, request: &TxRequest) -> Result<FeeQuote, ChainError> {
        self.quote(request).await.map_err(|error| error.into_chain_error(self.params.chain))
    }

    async fn build_tx(&self, request: &TxRequest) -> Result<UnsignedTx, ChainError> {
        self.prepare(request).await.map_err(|error| error.into_chain_error(self.params.chain))
    }

    fn sign_tx(&self, tx: &UnsignedTx, keys: &[KeyMaterial]) -> Result<SignedTx, ChainError> {
        self.sign(tx, keys).map_err(|error| error.into_chain_error(self.params.chain))
    }

    /// The coins stay claimed until a pass lists the payment.
    async fn broadcast(&self, tx: &SignedTx) -> Result<(), ChainError> {
        if let Err(error) = self.ensure_readable() {
            let error = error.into_chain_error(self.params.chain);
            return Err(self.sends.give_up(&tx.txid, error));
        }
        let attempt = async |sent: SentTx| self.deliver(&sent.decoded.tx).await;
        self.sends.submit(tx, attempt).await
    }

    fn fee_bump(&self) -> Option<&dyn FeeBump> {
        self.params.bump_method.is_some().then_some::<&dyn FeeBump>(self)
    }

    fn tx_cancel(&self) -> Option<&dyn TxCancel> {
        self.params.can_replace().then_some::<&dyn TxCancel>(self)
    }

    fn pending_tracker(&self) -> Option<&dyn PendingTracker> {
        Some(self)
    }

    fn address_search(&self) -> Option<&dyn AddressSearch> {
        Some(self)
    }

    fn script_probe(&self) -> Option<&dyn ScriptProbe> {
        (self.params.script_kinds.len() > 1).then_some::<&dyn ScriptProbe>(self)
    }
}

/// A bare WIF names no address type, and older wallets mean P2PKH by one.
#[async_trait]
impl ScriptProbe for UtxoAdapter {
    async fn used(&self, addresses: &[Address]) -> Result<Vec<Address>, ChainError> {
        let used = async {
            let scripts = addresses
                .iter()
                .map(|address| self.params.script_pubkey(address.value()))
                .collect::<Result<Vec<_>, _>>()?;
            self.client.used(&scripts).await
        };
        let used = used.await.map_err(|error| error.into_chain_error(self.params.chain))?;
        Ok(addresses
            .iter()
            .zip(used)
            .filter(|(_, used)| *used)
            .map(|(found, _)| found.clone())
            .collect())
    }

    fn should_check_derived_keys(&self) -> bool {
        false
    }
}

#[async_trait]
impl PendingTracker for UtxoAdapter {
    async fn discard(&self, tx: &UnsignedTx) -> Result<(), ChainError> {
        let payload = send::payload_of(&self.params, tx)
            .map_err(|error| error.into_chain_error(self.params.chain))?;
        self.claims.release(payload.unsigned_txid());
        self.sends.release_unsent(|held| held.payment.is_of(payload.unsigned_tx()));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::thread;

    use jelly_core::{
        Transport,
        test_util::{FakeClock, FakeEventSink, MemoryCursorStore, WatchedAddressBuilder},
    };
    use jelly_electrum::test_util::ENDPOINT_URL;
    use jelly_net::{Endpoint, NetRuntime, PacerPolicy};

    use super::*;
    use crate::fixtures::{BITCOIN, RECEIVED_SAT, Received, received};
    use crate::test_util::{
        BLOCK_UNIX_SECONDS, FakeChain, MINED_AT, TIP, signed_by, tx_spending, units,
    };
    use crate::utxo::{Origin, Utxo};

    const fn assert_send_sync<T: Send + Sync>() {}
    const _: () = assert_send_sync::<UtxoAdapter>();

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn bug_a_pass_never_frees_a_spent_coin_while_a_build_still_reads_it_as_unspent() {
        let Received { ours, theirs, funding, payment } = received();
        let send = signed_by(
            &BITCOIN,
            &[&ours],
            &[&payment],
            tx_spending(&payment, 0, &[(theirs.script_pubkey(), 100_000)]),
        );
        let (txid, spent) = (send.compute_txid(), send.input[0].previous_output);
        let chain = FakeChain::new();
        chain.server.serves_bitcoin();
        chain.tip(TIP, BLOCK_UNIX_SECONDS);
        chain.header(BLOCK_UNIX_SECONDS);
        chain.history(&[(payment.compute_txid(), i32::try_from(MINED_AT).unwrap()), (txid, 0)]);
        chain.unspent(&[]);
        chain.transactions(&[funding, payment, send]);

        let params = UtxoParams { checkpoint: None, ..*BITCOIN };
        let clock: Arc<dyn Clock> = Arc::new(FakeClock::default());
        let runtime = NetRuntime::with_pacing(Arc::clone(&clock), PacerPolicy::UNTHROTTLED);
        let connector = Arc::new(chain.server.connector(params.electrum_chain()));
        let endpoint = Endpoint::parse(params.chain, Transport::ElectrumSsl, ENDPOINT_URL).unwrap();
        let pool = runtime.pool(params.chain, Transport::ElectrumSsl, connector, vec![endpoint]);
        let cursors = Arc::new(MemoryCursorStore::new());
        let adapter = UtxoAdapter::new(&params, Arc::new(pool), cursors, clock, None).unwrap();
        let watched = WatchedAddressBuilder::new(7, params.chain, ours.address()).build();
        adapter.set_watch_set(&[watched]).await.unwrap();
        let script = ours.script().clone();
        let coin = Utxo::new(spent, units(RECEIVED_SAT), script, Some(MINED_AT), Origin::Ordinary);
        adapter.state.write().record(7, vec![coin], &[], true);
        adapter.claims.claim(txid, &[spent]).unwrap();

        let adapter = Arc::new(adapter);
        let passing = Arc::clone(&adapter);
        let (pass, offered) = {
            let reading = adapter.state.read();
            let pass = tokio::spawn(async move {
                let deadline = passing.clock.deadline_in(Duration::from_secs(60));
                passing.sync(deadline, &FakeEventSink::new()).await
            });
            // A waiting writer turns new readers away, so this ends when the pass has to publish.
            while !pass.is_finished() && adapter.state.try_read().is_some() {
                thread::sleep(Duration::from_millis(1));
            }
            (pass, reading.spendable(7, &adapter.claims))
        };
        pass.await.unwrap().unwrap();
        assert!(
            offered.is_empty(),
            "the send in the mempool should hold its coin until the pass publishes the new coins, \
             but a build was offered {offered:?}"
        );
    }
}
