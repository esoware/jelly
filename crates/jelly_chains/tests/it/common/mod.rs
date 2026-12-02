use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use jelly_net::{
    EndpointRegistry, Network,
    test_util::{self, LoopbackHttp},
};

/// A registry over every chain's shipped defaults.
pub(crate) fn registry() -> EndpointRegistry {
    EndpointRegistry::new(jelly_chains::chains().entries())
}

/// A direct network serving every chain, on a fake clock with no pins stored.
pub(crate) fn direct_network() -> Arc<Network> {
    test_util::direct_network(jelly_chains::chains().entries())
}

/// A loopback HTTP server that answers each request with the next of `replies`, as
/// `(status, body)`, and with a 503 once they run out.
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
