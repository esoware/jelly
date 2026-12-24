use std::collections::{HashMap, HashSet};

use jelly_core::{ChainEntry, ChainId, ChainSpec, EndpointOverride, Transport};
use parking_lot::RwLock;

use crate::defaults::DefaultEndpoints;
use crate::endpoint::{Endpoint, EndpointOrigin, PlaintextPolicy, UrlRejection, canonicalize};
use crate::error::NetError;

pub(crate) type ChainEntries = &'static [&'static dyn ChainEntry];

const TARGET: &str = "jelly::net::registry";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndpointStatus {
    pub endpoint: Endpoint,
    pub is_enabled: bool,
}

#[derive(Debug)]
struct LoadedOverride {
    row: EndpointOverride,
    endpoint: Endpoint,
}

#[derive(Debug)]
pub struct EndpointRegistry {
    chains: ChainEntries,
    defaults: HashMap<ChainId, Result<DefaultEndpoints, &'static str>>,
    overrides: RwLock<HashMap<ChainId, Vec<LoadedOverride>>>,
}

impl EndpointRegistry {
    pub fn new(chains: ChainEntries) -> Self {
        let defaults = chains
            .iter()
            .map(|entry| {
                let chain = entry.spec().chain;
                (chain, DefaultEndpoints::parse(chain, entry.default_endpoints()))
            })
            .collect();
        Self { chains, defaults, overrides: RwLock::default() }
    }

    fn spec(&self, chain: ChainId) -> Result<&'static ChainSpec, NetError> {
        self.chains
            .iter()
            .map(|entry| entry.spec())
            .find(|spec| spec.chain == chain)
            .ok_or(NetError::NoEndpoints { chain })
    }

    pub fn defaults(&self, chain: ChainId) -> Result<&DefaultEndpoints, NetError> {
        match self.defaults.get(&chain) {
            Some(Ok(file)) => Ok(file),
            Some(Err(detail)) => Err(NetError::Defaults { chain, detail }),
            None => Err(NetError::NoEndpoints { chain }),
        }
    }

    /// Stored rows passed the plaintext check when the user added them.
    ///
    /// The store finds a row only by the exact URL in it, so the user couldn't disable or delete one
    /// whose canonical form has changed since. A row for a shipped endpoint always matches it by URL,
    /// though the URL alone can suggest another transport, as a fee service's does.
    pub fn parse_stored(&self, chain: ChainId, url: &str) -> Result<Endpoint, NetError> {
        let endpoint = self.parse_for_chain(chain, url, PlaintextPolicy::Allowed)?;
        let is_shipped = self
            .defaults(chain)
            .is_ok_and(|defaults| defaults.endpoints.iter().any(|entry| entry.url == url));
        if is_shipped || endpoint.url() == url {
            Ok(endpoint)
        } else {
            Err(UrlRejection::Unparsable.into())
        }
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

    pub fn load_overrides(&self, rows: impl IntoIterator<Item = (ChainId, EndpointOverride)>) {
        let mut by_chain: HashMap<ChainId, Vec<LoadedOverride>> = HashMap::new();
        for (chain, row) in rows {
            if let Some(loaded) = self.load(chain, row) {
                by_chain.entry(chain).or_default().push(loaded);
            }
        }
        *self.overrides.write() = by_chain;
    }

    fn load(&self, chain: ChainId, row: EndpointOverride) -> Option<LoadedOverride> {
        let parsed = match self.parse_stored(chain, &row.url) {
            Ok(parsed) => parsed,
            Err(error) => {
                tracing::warn!(
                    target: TARGET,
                    chain = chain.as_str(),
                    %error,
                    "an unusable stored endpoint was skipped"
                );
                return None;
            }
        };
        let origin = if row.is_pinned { EndpointOrigin::Pinned } else { EndpointOrigin::User };
        let endpoint = parsed.with_input(&row.display).with_origin(origin);
        Some(LoadedOverride { row, endpoint })
    }

    pub fn configured(&self, chain: ChainId) -> Result<Vec<EndpointStatus>, NetError> {
        let overrides = self.overrides.read();
        let rows = overrides.get(&chain).map_or(&[][..], Vec::as_slice);
        let by_url: HashMap<&str, &EndpointOverride> =
            rows.iter().map(|loaded| (loaded.row.url.as_str(), &loaded.row)).collect();
        let curated = &self.defaults(chain)?.endpoints;
        let curated_urls: HashSet<&str> = curated.iter().map(|entry| entry.url.as_str()).collect();

        let mut ordered: Vec<(EndpointOrigin, usize, EndpointStatus)> =
            Vec::with_capacity(rows.len() + curated.len());

        for (index, LoadedOverride { row, endpoint }) in rows.iter().enumerate() {
            if curated_urls.contains(row.url.as_str()) {
                continue;
            }
            let status = EndpointStatus { endpoint: endpoint.clone(), is_enabled: row.is_enabled };
            ordered.push((endpoint.origin(), index, status));
        }

        for (index, entry) in curated.iter().enumerate() {
            let row = by_url.get(entry.url.as_str()).copied();
            let is_pinned = row.is_some_and(|row| row.is_pinned);
            let origin = if is_pinned { EndpointOrigin::Pinned } else { EndpointOrigin::Default };
            let endpoint = Endpoint::parse(chain, entry.transport, &entry.url)?
                .with_origin(origin)
                .with_note(entry.note.clone());
            ordered.push((
                origin,
                rows.len() + index,
                EndpointStatus { endpoint, is_enabled: row.is_none_or(|row| row.is_enabled) },
            ));
        }

        ordered.sort_by_key(|(origin, index, _)| (*origin, *index));
        Ok(ordered.into_iter().map(|(_, _, status)| status).collect())
    }

    pub fn enabled(&self, chain: ChainId, transport: Transport) -> Result<Vec<Endpoint>, NetError> {
        Ok(self
            .configured(chain)?
            .into_iter()
            .filter(|row| row.is_enabled && row.endpoint.transport() == transport)
            .map(|row| row.endpoint)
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
        let wanted = self.spec(chain)?.transport_for(url);
        for row in self.configured(chain)? {
            let transport = row.endpoint.transport();
            // Canonicalizing under a row's transport rewrites the scheme, so `wss://host`
            // would match `https://host`. The typed scheme picks the transport.
            if (transport == Transport::WsJsonrpc) != (wanted == Transport::WsJsonrpc) {
                continue;
            }
            if canonicalize(url, transport, PlaintextPolicy::Allowed)
                .is_ok_and(|candidate| candidate == row.endpoint.url())
            {
                return Ok(Some(row.endpoint));
            }
        }
        Ok(None)
    }
}
