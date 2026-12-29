use std::fmt;
use std::future;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use jelly_core::{
    Amount, ChainAdapter, ChainError, ChainSyncProgress, Clock, CursorStore, CustomToken, Deadline,
    EventSink, FeeQuote, KeyMaterial, PendingTracker, SignedTx, TokenFacts, TokenReader, TxId,
    TxRequest, Undelivered, UnsignedTx, WatchedAddress, sole_key,
};
use jelly_net::{Pool, WsClient};
use parking_lot::RwLock;
use tokio::sync::Mutex as AsyncMutex;

use crate::broadcast::{self, Attempt, Delivery};
use crate::client::{self, SolanaClient};
use crate::config::{CHAIN, SolanaConfig};
use crate::error::SolanaError;
use crate::node::SolanaNode;
use crate::payload::SolanaPayload;
use crate::pending::Tracked;
use crate::send::{self, Inputs, Plan};
use crate::state::States;
use crate::sync::{self, PassInputs};
use crate::token::{self, TokenTable};
use crate::watched::{self, Watched};
use crate::{address, sign};

const TARGET: &str = "jelly::solana::adapter";
const WATCH_FLOOR: Duration = Duration::from_secs(2);

pub struct SolanaAdapter {
    config: SolanaConfig,
    client: SolanaClient,
    states: States,
    pushes: Option<Arc<Pool<WsClient>>>,
    clock: Arc<dyn Clock>,
    watch: RwLock<Arc<[Watched]>>,
    tokens: TokenTable,
    pass: AsyncMutex<()>,
}

impl fmt::Debug for SolanaAdapter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SolanaAdapter")
            .field("watched", &self.watch.read().len())
            .field("in_flight", &self.states.sends.all().len())
            .finish_non_exhaustive()
    }
}

impl SolanaAdapter {
    pub fn new(
        node: Arc<dyn SolanaNode>,
        cursors: Arc<dyn CursorStore>,
        clock: Arc<dyn Clock>,
        tokens: Vec<CustomToken>,
        pushes: Option<Arc<Pool<WsClient>>>,
        config: SolanaConfig,
    ) -> Self {
        let client = SolanaClient::new(node, &config);
        let table = TokenTable::new(&tokens);
        Self {
            config,
            client,
            states: States::new(cursors, tokens),
            pushes,
            clock,
            watch: RwLock::new(Arc::from([])),
            tokens: table,
            pass: AsyncMutex::default(),
        }
    }

    #[cfg(feature = "test-util")]
    pub fn in_flight(&self) -> usize {
        self.states.sends.all().len()
    }

    fn watch_set(&self) -> Arc<[Watched]> {
        Arc::clone(&self.watch.read())
    }

    async fn resolve(&self, request: &TxRequest) -> Result<Plan, SolanaError> {
        let watched = self.watch_set();
        let inputs = Inputs {
            client: &self.client,
            config: &self.config,
            states: &self.states,
            watched: &watched,
            tokens: &self.tokens,
        };
        send::resolve(&inputs, request).await
    }
}

#[async_trait]
impl ChainAdapter for SolanaAdapter {
    async fn set_watch_set(&self, addresses: &[WatchedAddress]) -> Result<(), ChainError> {
        let _pass = self.pass.lock().await;
        let resolved = watched::resolve(addresses)?;
        let ids: Vec<i64> = resolved.iter().map(|entry| entry.address_id).collect();
        self.states.sends.ensure_readable()?;
        let current = self.watch_set();
        let admitted: Vec<i64> = resolved
            .iter()
            .filter(|entry| !current.contains(entry))
            .map(|entry| entry.address_id)
            .collect();
        if !admitted.is_empty() {
            self.states.sends.load(&admitted).await?;
            self.states.load(&admitted).await?;
        }
        self.states.retain(&ids);
        *self.watch.write() = Arc::from(resolved);
        Ok(())
    }

    async fn sync(
        &self,
        deadline: Deadline,
        events: &dyn EventSink,
    ) -> Result<ChainSyncProgress, ChainError> {
        let _pass = self.pass.lock().await;
        self.states.sends.ensure_readable()?;
        let watched = self.watch_set();
        self.states.load(&watched.iter().map(|entry| entry.address_id).collect::<Vec<_>>()).await?;
        let tokens = self.tokens.load(&self.client).await?;
        let inputs = PassInputs {
            client: &self.client,
            config: &self.config,
            states: &self.states,
            tokens: &tokens,
            clock: self.clock.as_ref(),
        };
        Ok(sync::run(&inputs, &watched, deadline, events).await?)
    }

    /// Public endpoints never answer `logsSubscribe`, so this subscribes to each account
    /// instead.
    async fn wait_activity(&self) {
        let Some(pushes) = self.pushes.as_ref() else {
            future::pending::<()>().await;
            return;
        };
        pushes
            .wait_push("solana watch", WATCH_FLOOR, || {
                let tokens = self.tokens.known();
                self.watch_set()
                    .iter()
                    .flat_map(|entry| entry.accounts(&tokens))
                    .map(|(_, account)| client::account_subscription(&account))
                    .collect()
            })
            .await;
    }

    async fn quote_fee(&self, request: &TxRequest) -> Result<FeeQuote, ChainError> {
        let plan = self.resolve(request).await?;
        Ok(plan.quote()?)
    }

    async fn build_tx(&self, request: &TxRequest) -> Result<UnsignedTx, ChainError> {
        let plan = self.resolve(request).await?;
        Ok(send::build(plan, &self.states)?)
    }

    /// Tracking starts here, the last point with both the signature and the payload in hand.
    fn sign_tx(&self, tx: &UnsignedTx, keys: &[KeyMaterial]) -> Result<SignedTx, ChainError> {
        let key = sole_key(keys)?;
        let payload = SolanaPayload::of(tx)?;
        let signed = sign::sign(payload, key)?;
        self.states.sends.ensure_readable()?;
        let payer = payload.payer;
        let address_id = self
            .watch_set()
            .iter()
            .find(|entry| entry.owner == payer)
            .map(|entry| entry.address_id)
            .ok_or(SolanaError::PayerNotWatched)?;
        let rent = tx.preview.rent.unwrap_or(Amount::ZERO);
        let charge = tx.preview.fee.base_units().saturating_add(rent.base_units());
        let send = Tracked {
            signature: signed.txid.value().to_owned(),
            address_id,
            payer: payer.to_string(),
            asset: payload.asset,
            amount: payload.amount,
            recipient: payload.recipient.clone(),
            expiry_height: payload.expiry_height,
            charge_lamports: u64::try_from(charge).unwrap_or(u64::MAX),
            raw: BASE64.encode(signed.raw.as_bytes()),
        };
        Ok(self.states.sends.track(vec![address_id], send, signed))
    }

    async fn broadcast(&self, tx: &SignedTx) -> Result<TxId, ChainError> {
        let chain = tx.chain();
        if chain != CHAIN {
            return Err(SolanaError::ForeignChain { chain }.into());
        }
        let (raw, signature) = (tx.raw.as_bytes(), tx.txid.value());
        let attempt =
            async |_send| match broadcast::deliver(&self.client, raw, signature, Attempt::First)
                .await
            {
                Ok(delivery) => {
                    if delivery == Delivery::AlreadyLanded {
                        tracing::info!(
                            target: TARGET,
                            "the network already had this transaction, so the send is done"
                        );
                    }
                    Ok(())
                }
                Err(error) => Err(Undelivered {
                    is_absent: matches!(error, SolanaError::Rejected(_))
                        || matches!(&error, SolanaError::Net(error) if error.is_unsent()),
                    error: error.into(),
                }),
            };
        self.states.sends.submit(tx, attempt).await
    }

    fn pending_tracker(&self) -> Option<&dyn PendingTracker> {
        Some(self)
    }

    fn token_reader(&self) -> Option<&dyn TokenReader> {
        Some(self)
    }
}

#[async_trait]
impl TokenReader for SolanaAdapter {
    async fn token_facts(&self, contract: &str) -> Result<Option<TokenFacts>, ChainError> {
        let mint = address::parse("the token", contract)?;
        let accounts = self.client.accounts(&[mint, token::metaplex_address(&mint)], None).await?;
        let [mint, metaplex] = accounts.as_slice() else {
            unreachable!("one answer comes back for each address")
        };
        let Some(mint) = mint else { return Ok(None) };
        Ok(token::facts(mint, metaplex.as_ref())?)
    }
}

#[async_trait]
impl PendingTracker for SolanaAdapter {
    /// Matched by message, because the caller has no signature.
    async fn discard(&self, tx: &UnsignedTx) -> Result<(), ChainError> {
        let payload = SolanaPayload::of(tx)?;
        let message = &payload.message_bytes;
        self.states.sends.release_unsent(|held| held.payment.is_signed_message(message));
        Ok(())
    }
}
