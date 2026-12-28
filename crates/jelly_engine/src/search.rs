use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use jelly_core::{
    Address, AddressSearch, ChainAdapter, ChainError, ChainId, CoreError, ScriptKind, SearchPath,
    wire_enum,
};
use jelly_keypair::{Bip32Path, PathTemplate, parse_path};
use jelly_store::NewAddress;
use parking_lot::Mutex;
use serde::Serialize;
use tokio::join;
use tokio::sync::mpsc::unbounded_channel;
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;

use crate::WalletEngine;
use crate::address::derived_address;
use crate::session::Session;

const TARGET: &str = "jelly::engine::search";

/// For one lookup. Some servers take a request a second, and each address takes a few.
const LOOKUP_TIMEOUT: Duration = Duration::from_mins(3);

/// In a row, after which the network is likely gone.
const MAX_FAILED_LOOKUPS: u32 = 3;

const RETRY_AFTER: Duration = Duration::from_secs(2);

/// A server can call every address used, on a chain where nothing proves it.
const MAX_FOUND: u32 = 1_000;

const INDEX_PLACEHOLDER: &str = "{index}";

wire_enum! {
    #[cfg_attr(feature = "ipc", derive(specta::Type))]
    pub enum SearchEnding {
        /// Nothing more is expected at any path.
        Finished => "finished",
        /// The user ended it, or began another on the same chain.
        Stopped => "stopped",
        /// Servers stopped answering, or it found too much. More addresses can be in use.
        Incomplete => "incomplete",
    }
}

#[cfg_attr(feature = "ipc", derive(specta::Type))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchProgress {
    pub checked: u32,
    /// Those the wallet didn't list before. They stay, however the search ends.
    pub added: u32,
}

#[cfg_attr(feature = "ipc", derive(specta::Type))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchOutcome {
    pub added: u32,
    pub ending: SearchEnding,
}

/// The searches that run, so the user can stop one.
#[derive(Debug, Default)]
pub(crate) struct Searches(Mutex<BTreeMap<ChainId, CancellationToken>>);

impl Searches {
    fn begin(&self, chain: ChainId, session: &CancellationToken) -> CancellationToken {
        let running = session.child_token();
        let earlier = self.0.lock().insert(chain, running.clone());
        if let Some(earlier) = earlier {
            earlier.cancel();
        }
        running
    }

    fn stop(&self, chain: ChainId) {
        let running = self.0.lock().remove(&chain);
        if let Some(running) = running {
            running.cancel();
        }
    }
}

enum Halt {
    /// Holds what the last lookup failed with.
    Unanswered(CoreError),
    Full,
    Failed(CoreError),
}

impl From<CoreError> for Halt {
    fn from(error: CoreError) -> Self {
        Self::Failed(error)
    }
}

impl WalletEngine {
    /// Adds the addresses of the phrase that `chain` shows in use, which another wallet left there.
    ///
    /// Only for a user who asks, since it shows servers which addresses belong together. What it
    /// added stays, even after an error.
    pub async fn find_used_addresses(
        &self,
        chain: ChainId,
        report: impl Fn(SearchProgress) + Send + Sync,
    ) -> Result<SearchOutcome, CoreError> {
        let session = self.require_session().await?;
        let gap_limit = lookup_of(&self.adapter(chain)?)?.gap_limit();
        let running = session.searches.begin(chain, &session.cancel);
        let mut search = Search {
            engine: self,
            session: Arc::clone(&session),
            chain,
            gap_limit,
            report: &report,
            known: BTreeMap::new(),
            progress: SearchProgress::default(),
            failed_lookups: 0,
        };
        let halted = running.run_until_cancelled(search.run()).await;
        let progress = search.progress;
        let ending = match halted {
            None if session.cancel.is_cancelled() => return Err(CoreError::Locked),
            None => SearchEnding::Stopped,
            Some(Ok(())) => SearchEnding::Finished,
            Some(Err(Halt::Full)) => SearchEnding::Incomplete,
            Some(Err(Halt::Unanswered(error))) if progress.checked > 0 => {
                tracing::warn!(
                    target: TARGET,
                    chain = chain.as_str(),
                    %error,
                    "a search for used addresses ended early"
                );
                SearchEnding::Incomplete
            }
            Some(Err(Halt::Unanswered(error) | Halt::Failed(error))) => return Err(error),
        };
        Ok(SearchOutcome { added: progress.added, ending })
    }

    pub async fn stop_address_search(&self, chain: ChainId) -> Result<(), CoreError> {
        self.require_session().await?.searches.stop(chain);
        Ok(())
    }
}

fn lookup_of(adapter: &Arc<dyn ChainAdapter>) -> Result<&dyn AddressSearch, CoreError> {
    let refused = CoreError::Unsupported("nothing tells which addresses of this chain were used");
    adapter.address_search().ok_or(refused)
}

struct Search<'a> {
    engine: &'a WalletEngine,
    session: Arc<Session>,
    chain: ChainId,
    gap_limit: u32,
    report: &'a (dyn Fn(SearchProgress) + Send + Sync),
    /// Whether each address checked so far is used, since two paths can lead to one.
    known: BTreeMap<String, bool>,
    progress: SearchProgress,
    failed_lookups: u32,
}

impl Search<'_> {
    async fn run(&mut self) -> Result<(), Halt> {
        let paths = self.engine.inner.table.spec(self.chain).search_paths;
        for path in paths {
            self.follow(path).await?;
        }
        Ok(())
    }

    async fn follow(&mut self, path: &SearchPath) -> Result<(), Halt> {
        for account in 0u32.. {
            let mut is_used = false;
            for template in path.branches(account) {
                is_used |= self.scan(&template, path.script).await?;
            }
            if !is_used || !path.has_accounts() {
                break;
            }
        }
        Ok(())
    }

    /// Whether any address of `template` is used.
    async fn scan(&mut self, template: &str, script: Option<ScriptKind>) -> Result<bool, Halt> {
        if !template.contains(INDEX_PLACEHOLDER) {
            let sole = parse_path(template).map_err(CoreError::from)?;
            return Ok(self.look_up(vec![sole], script).await?.contains(&true));
        }
        let family = PathTemplate::parse(template);
        let (mut next, mut after_used) = (0, 0);
        loop {
            let end = after_used + self.gap_limit;
            if next >= end {
                return Ok(after_used > 0);
            }
            let paths = (next..end).map(|index| family.path_at(index)).collect::<Result<_, _>>();
            let used = self.look_up(paths.map_err(CoreError::from)?, script).await?;
            for (index, is_used) in (next..end).zip(used) {
                if is_used {
                    after_used = index + 1;
                }
            }
            next = end;
        }
    }

    /// Whether each of `paths` is used. Goes on after a server fails, with the next one.
    async fn look_up(
        &mut self,
        paths: Vec<Bip32Path>,
        script: Option<ScriptKind>,
    ) -> Result<Vec<bool>, Halt> {
        let chain = self.chain;
        let candidates: Vec<NewAddress> = self
            .session
            .derive(move |session| {
                let derived = |path| derived_address(session, chain, path, script, None);
                paths.iter().map(derived).collect::<Result<Vec<_>, CoreError>>()
            })
            .await?;
        while candidates.iter().any(|candidate| !self.known.contains_key(&candidate.address)) {
            match self.ask(&candidates).await {
                Ok(()) => self.failed_lookups = 0,
                Err(Halt::Unanswered(error)) => {
                    self.failed_lookups += 1;
                    if self.failed_lookups == MAX_FAILED_LOOKUPS {
                        return Err(Halt::Unanswered(error));
                    }
                    sleep(RETRY_AFTER).await;
                }
                Err(halt) => return Err(halt),
            }
        }
        Ok(candidates.iter().map(|candidate| self.known[&candidate.address]).collect())
    }

    /// Asks about those of `candidates` that aren't known yet, and adds each used one as soon as it
    /// is found.
    async fn ask(&mut self, candidates: &[NewAddress]) -> Result<(), Halt> {
        // Not the one the search began with, once the user has picked another server.
        let adapter = self.engine.adapter(self.chain).map_err(Halt::Unanswered)?;
        let lookup = lookup_of(&adapter)?;
        let open: Vec<&NewAddress> = candidates
            .iter()
            .filter(|candidate| !self.known.contains_key(&candidate.address))
            .collect();
        let addresses: Vec<Address> = open
            .iter()
            .map(|candidate| Address::assume_canonical(self.chain, candidate.address.clone()))
            .collect();
        let (sender, mut receiver) = unbounded_channel();
        let looking = async move {
            let hand_over = |address: Address| {
                let _ = sender.send(address);
            };
            timeout(LOOKUP_TIMEOUT, lookup.search(&addresses, &hand_over)).await
        };
        let adding = async {
            while let Some(found) = receiver.recv().await {
                let used = open.iter().find(|open| open.address == found.value());
                if let Some(&used) = used
                    && !self.known.contains_key(&used.address)
                {
                    self.add(used.clone()).await?;
                }
            }
            Ok::<_, Halt>(())
        };
        let (looked, added) = join!(looking, adding);
        added?;
        match looked {
            Ok(outcome) => outcome.map_err(|error| Halt::Unanswered(error.into()))?,
            Err(_elapsed) => {
                let late = ChainError::endpoints_down(self.chain, "address search", Vec::new());
                return Err(Halt::Unanswered(late.into()));
            }
        }
        for candidate in open {
            if !self.known.contains_key(&candidate.address) {
                self.note(candidate.address.clone(), false);
            }
        }
        Ok(())
    }

    async fn add(&mut self, new: NewAddress) -> Result<(), Halt> {
        let address = new.address.clone();
        match self.engine.insert_address(new).await {
            Ok(_) => self.progress.added += 1,
            Err(CoreError::AlreadyExists { .. }) => {}
            Err(error) => return Err(error.into()),
        }
        self.note(address, true);
        if self.progress.added == MAX_FOUND { Err(Halt::Full) } else { Ok(()) }
    }

    fn note(&mut self, address: String, is_used: bool) {
        self.known.insert(address, is_used);
        self.progress.checked += 1;
        (self.report)(self.progress);
    }
}
