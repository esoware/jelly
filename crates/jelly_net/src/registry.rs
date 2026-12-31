use std::collections::{BTreeMap, HashMap};

use jelly_core::{ChainEntry, ChainId, ChainSpec, EndpointOverride, Transport};
use parking_lot::RwLock;

use crate::defaults::DefaultEndpoints;
use crate::endpoint::{Endpoint, EndpointOrigin, PlaintextPolicy, UrlRejection, canonicalize};
use crate::error::NetError;

pub(crate) type ChainEntries = &'static [&'static dyn ChainEntry];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndpointStatus {
    pub endpoint: Endpoint,
    pub is_enabled: bool,
}

#[derive(Debug)]
pub struct EndpointRegistry {
    chains: ChainEntries,
    defaults: HashMap<ChainId, DefaultEndpoints>,
    shipped: BTreeMap<ChainId, Vec<EndpointStatus>>,
    lists: RwLock<BTreeMap<ChainId, Vec<EndpointStatus>>>,
}

impl EndpointRegistry {
    pub fn new(chains: ChainEntries) -> Self {
        let mut defaults = HashMap::new();
        let mut shipped = BTreeMap::new();
        for entry in chains {
            let chain = entry.spec().chain;
            let file = DefaultEndpoints::parse(chain, entry.default_endpoints());
            let list = file.endpoints.iter().map(|entry| {
                let endpoint = Endpoint::parse(chain, entry.transport, &entry.url)
                    .expect("a compiled-in endpoint url parses")
                    .with_note(entry.note.clone());
                EndpointStatus { endpoint, is_enabled: true }
            });
            shipped.insert(chain, list.collect());
            defaults.insert(chain, file);
        }
        let lists = RwLock::new(shipped.clone());
        Self { chains, defaults, shipped, lists }
    }

    fn spec(&self, chain: ChainId) -> Result<&'static ChainSpec, NetError> {
        self.chains
            .iter()
            .map(|entry| entry.spec())
            .find(|spec| spec.chain == chain)
            .ok_or(NetError::NoEndpoints { chain })
    }

    pub fn defaults(&self, chain: ChainId) -> Result<&DefaultEndpoints, NetError> {
        self.defaults.get(&chain).ok_or(NetError::NoEndpoints { chain })
    }

    /// Stored rows passed the plaintext check when the user added them.
    ///
    /// The store finds a row by exact URL, so one whose canonical form changed couldn't be deleted.
    fn parse_stored(&self, chain: ChainId, url: &str) -> Result<Endpoint, NetError> {
        let endpoint = self.parse_for_chain(chain, url, PlaintextPolicy::Allowed)?;
        if endpoint.url() == url { Ok(endpoint) } else { Err(UrlRejection::Unparsable.into()) }
    }

    fn parse_for_chain(
        &self,
        chain: ChainId,
        input: &str,
        plaintext: PlaintextPolicy,
    ) -> Result<Endpoint, NetError> {
        let spec = self.spec(chain)?;
        let transport = spec.transport_for(input);
        if !spec.transports.contains(&transport) {
            return Err(UrlRejection::UnusedTransport.into());
        }
        Endpoint::parse_with(chain, transport, input, plaintext)
    }

    pub fn load_overrides(
        &self,
        rows: impl IntoIterator<Item = (ChainId, EndpointOverride)>,
    ) -> Vec<(ChainId, String, NetError)> {
        let mut lists = self.shipped.clone();
        let mut own: HashMap<ChainId, Vec<EndpointStatus>> = HashMap::new();
        let mut refused = Vec::new();
        for (chain, EndpointOverride { url, is_enabled, is_pinned }) in rows {
            let shipped = lists
                .get_mut(&chain)
                .and_then(|list| list.iter_mut().find(|status| status.endpoint.url() == url));
            // Matched before it is parsed, since a fee service's URL suggests another transport.
            if let Some(status) = shipped {
                status.is_enabled = is_enabled;
                if is_pinned {
                    status.endpoint = status.endpoint.clone().with_origin(EndpointOrigin::Pinned);
                }
                continue;
            }
            let origin = if is_pinned { EndpointOrigin::Pinned } else { EndpointOrigin::User };
            match self.parse_stored(chain, &url) {
                Ok(parsed) => {
                    let endpoint = parsed.with_origin(origin);
                    own.entry(chain).or_default().push(EndpointStatus { endpoint, is_enabled });
                }
                Err(error) => refused.push((chain, url, error)),
            }
        }
        for (chain, list) in &mut lists {
            // The sort is stable, so among pins the user's own go first.
            let mut ordered = own.remove(chain).unwrap_or_default();
            ordered.append(list);
            ordered.sort_by_key(|status| status.endpoint.origin());
            *list = ordered;
        }
        *self.lists.write() = lists;
        refused
    }

    pub fn configured(&self, chain: ChainId) -> Result<Vec<EndpointStatus>, NetError> {
        self.lists.read().get(&chain).cloned().ok_or(NetError::NoEndpoints { chain })
    }

    pub fn enabled(&self, chain: ChainId, transport: Transport) -> Result<Vec<Endpoint>, NetError> {
        let lists = self.lists.read();
        let list = lists.get(&chain).ok_or(NetError::NoEndpoints { chain })?;
        Ok(list
            .iter()
            .filter(|row| row.is_enabled && row.endpoint.transport() == transport)
            .map(|row| row.endpoint.clone())
            .collect())
    }

    pub fn resolve(
        &self,
        chain: ChainId,
        url: &str,
        plaintext: PlaintextPolicy,
    ) -> Result<Endpoint, NetError> {
        if let Some(endpoint) = self.find(chain, url)? {
            return Ok(endpoint);
        }
        Ok(self.parse_for_chain(chain, url, plaintext)?.with_origin(EndpointOrigin::User))
    }

    pub fn find(&self, chain: ChainId, url: &str) -> Result<Option<Endpoint>, NetError> {
        let spec = self.spec(chain)?;
        // Canonicalizing under a transport rewrites the scheme, so `wss://host` would match
        // `https://host`. The typed scheme picks the transport.
        let is_socket = spec.transport_for(url) == Transport::WsJsonrpc;
        let spellings: Vec<String> = spec
            .transports
            .iter()
            .filter(|&&transport| (transport == Transport::WsJsonrpc) == is_socket)
            .filter_map(|&transport| canonicalize(url, transport, PlaintextPolicy::Allowed).ok())
            .collect();
        let lists = self.lists.read();
        let list = lists.get(&chain).ok_or(NetError::NoEndpoints { chain })?;
        let mut endpoints = list.iter().map(|row| &row.endpoint);
        Ok(endpoints.find(|row| spellings.iter().any(|spelling| spelling == row.url())).cloned())
    }
}
