use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use jelly_net::{
    EndpointRegistry, Network,
    test_util::{self, LoopbackHttp},
};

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
