use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::Arc;

use async_trait::async_trait;

use crate::adapter::ChainAdapter;
use crate::chain::ChainId;
use crate::cursor::CursorStore;
use crate::error::ChainError;
use crate::proxy::ProxySetting;
use crate::secret::{KeyMaterial, SecretText};
use crate::token::CustomToken;
use crate::transport::Transport;
use crate::wire_enum;

wire_enum! {
    pub enum KeyService {
        Etherscan => "etherscan",
        TronGrid => "trongrid",
    }
}

/// The cursor store keeps the wallet ID, so a retired adapter can't write into the next
/// session's vault. Read API keys through [`BuildRequest::with_api_key`].
#[derive(Clone)]
pub struct BuildRequest {
    pub chains: Vec<ChainId>,
    pub cursors: Arc<dyn CursorStore>,
    pub proxy: Option<ProxySetting>,
    pub api_keys: BTreeMap<KeyService, SecretText>,
    /// Zero is the safe default. Starting above the true birthday misses funds, and starting
    /// below it only costs scan time.
    pub restore_heights: BTreeMap<ChainId, u64>,
    pub account_keys: BTreeMap<ChainId, Arc<KeyMaterial>>,
    /// Their account key came from another wallet, so it can have been paid before the chain's
    /// derived accounts existed.
    pub imported_accounts: BTreeSet<ChainId>,
    /// On every chain. A token the user hid keeps syncing, so showing it again misses nothing.
    pub tokens: Vec<CustomToken>,
}

impl BuildRequest {
    pub fn with_api_key<R>(&self, service: KeyService, read: impl FnOnce(Option<&str>) -> R) -> R {
        match self.api_keys.get(&service) {
            Some(key) => key.with_str(|key| read(Some(key.trim()).filter(|key| !key.is_empty()))),
            None => read(None),
        }
    }

    pub fn custom_tokens(&self, chain: ChainId) -> Vec<CustomToken> {
        self.tokens.iter().copied().filter(|token| token.chain() == chain).collect()
    }

    pub fn restore_height(&self, chain: ChainId) -> u64 {
        self.restore_heights.get(&chain).copied().unwrap_or_default()
    }

    pub fn account_key(&self, chain: ChainId) -> Option<&KeyMaterial> {
        self.account_keys.get(&chain).map(Arc::as_ref)
    }
}

impl fmt::Debug for BuildRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BuildRequest")
            .field("chains", &self.chains)
            .field("cursors", &self.cursors)
            .field("proxy", &self.proxy)
            .field("api_keys_for", &self.api_keys.keys())
            .field("restore_heights", &self.restore_heights)
            .field("account_keys_for", &self.account_keys.keys())
            .field("imported_accounts", &self.imported_accounts)
            .field("tokens", &self.tokens)
            .finish()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum BuildError {
    #[error("{} has no {transport} endpoint configured", chain.display_name())]
    NoEndpoints { chain: ChainId, transport: Transport },
    #[error("{} can't sync without its account key", chain.display_name())]
    NoKeys { chain: ChainId },
    #[error(transparent)]
    Failed(#[from] ChainError),
}

impl BuildError {
    pub const fn skip_reason(&self) -> SkipReason {
        match *self {
            Self::NoEndpoints { .. } => SkipReason::NoEndpoints,
            Self::NoKeys { .. } => SkipReason::NoKeys,
            Self::Failed(_) => SkipReason::BuildFailed,
        }
    }
}

wire_enum! {
    #[cfg_attr(feature = "ipc", derive(specta::Type))]
    /// Never reported for a chain the wallet switched off.
    pub enum SkipReason {
        NoEndpoints => "no_endpoints",
        /// Permanent for this wallet.
        NoKeys => "no_keys",
        /// The next rebuild retries.
        BuildFailed => "build_failed",
        /// What the chain keeps beside the vault doesn't open, until the user starts it over with a
        /// new restore height.
        StateDamaged => "state_damaged",
    }
}

/// Every requested chain gets one, so a missing chain is a builder defect.
#[derive(Debug, Clone)]
pub enum ChainOutcome {
    Built(Arc<dyn ChainAdapter>),
    Skipped(SkipReason),
}

/// Immutable and published whole, so no reader sees a half-rebuilt set.
#[derive(Debug, Default)]
pub struct AdapterSet {
    outcomes: BTreeMap<ChainId, ChainOutcome>,
}

impl AdapterSet {
    pub fn adapter(&self, chain: ChainId) -> Option<&Arc<dyn ChainAdapter>> {
        match self.outcomes.get(&chain) {
            Some(ChainOutcome::Built(adapter)) => Some(adapter),
            Some(ChainOutcome::Skipped(_)) | None => None,
        }
    }

    pub fn outcome(&self, chain: ChainId) -> Option<&ChainOutcome> {
        self.outcomes.get(&chain)
    }

    /// Takes over what `published` holds for `chains`.
    pub fn adopt(&mut self, published: &Self, chains: &BTreeSet<ChainId>) {
        let adopted = published.outcomes.iter().filter(|(chain, _)| chains.contains(chain));
        self.outcomes.extend(adopted.map(|(chain, outcome)| (*chain, outcome.clone())));
    }

    pub fn built(&self) -> Vec<ChainId> {
        self.adapters().map(|(chain, _)| chain).collect()
    }

    pub fn adapters(&self) -> impl Iterator<Item = (ChainId, &Arc<dyn ChainAdapter>)> {
        self.outcomes.iter().filter_map(|(&chain, outcome)| match *outcome {
            ChainOutcome::Built(ref adapter) => Some((chain, adapter)),
            ChainOutcome::Skipped(_) => None,
        })
    }
}

impl FromIterator<(ChainId, ChainOutcome)> for AdapterSet {
    fn from_iter<I: IntoIterator<Item = (ChainId, ChainOutcome)>>(iter: I) -> Self {
        Self { outcomes: iter.into_iter().collect() }
    }
}

#[async_trait]
pub trait AdapterBuilder: Send + Sync + fmt::Debug {
    async fn build(&self, request: &BuildRequest) -> AdapterSet;
}
