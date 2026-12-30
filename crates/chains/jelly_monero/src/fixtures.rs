use std::sync::Arc;
use std::time::Duration;

use jelly_core::{SystemClock, Transport};
use jelly_net::{Endpoint, HttpClient, NetRuntime, PacerPolicy, test_util::LoopbackHttp};
use monero_wallet::Scanner;

use crate::account::MoneroAccount;
use crate::daemon::MoneroConnector;
use crate::node::PooledNode;
use crate::params::CHAIN;
use crate::pending::InFlight;
use crate::state::OwnedOutput;
use crate::subaddress::Subaddress;
use crate::test_util::{recorded, recorded_block};

pub(crate) const SPEND_KEY: [u8; 32] = [7u8; 32];

/// Need not be a curve point.
pub(crate) const PUBLIC_SPEND: [u8; 32] = [0x11; 32];

pub(crate) fn account() -> MoneroAccount {
    MoneroAccount::from_spend_bytes(&SPEND_KEY).expect("a reduced key")
}

pub(crate) fn in_flight(txid: [u8; 32], key_images: Vec<[u8; 32]>) -> InFlight {
    InFlight {
        txid,
        key_images,
        raw: Vec::new(),
        sent_at_height: 1_000,
        amount_piconero: 500,
        recipient: "4AAA".to_owned(),
        subaddress: Subaddress::PRIMARY,
        endpoint: "https://user:secret@node.invalid:18081".to_owned(),
    }
}

pub(crate) fn recorded_account() -> MoneroAccount {
    let spend: [u8; 32] =
        hex::decode(recorded().spend_key).expect("hex").try_into().expect("a 32-byte spend key");
    MoneroAccount::from_spend_bytes(&spend).expect("a reduced key")
}

pub(crate) fn recorded_outputs() -> Vec<OwnedOutput> {
    let account = recorded_account();
    Scanner::new(account.view_pair().clone())
        .scan(recorded_block(&recorded()))
        .expect("the block scans")
        .ignore_additional_timelock()
        .into_iter()
        .map(|output| {
            let key_image = account.key_image(&output);
            OwnedOutput::new(output, 5, 0, key_image, None)
        })
        .collect()
}

pub(crate) fn pooled(daemons: &[&LoopbackHttp]) -> (Arc<NetRuntime>, PooledNode) {
    let runtime = NetRuntime::with_pacing(Arc::new(SystemClock), PacerPolicy::UNTHROTTLED);
    let client = HttpClient::new(None).expect("an http client");
    let connector = MoneroConnector::new(client, Duration::from_secs(5));
    let endpoints = daemons
        .iter()
        .map(|daemon| {
            Endpoint::parse(CHAIN, Transport::MoneroRpc, daemon.url()).expect("a loopback url")
        })
        .collect();
    let pool = runtime.pool(CHAIN, Transport::MoneroRpc, Arc::new(connector), endpoints);
    (runtime, PooledNode::new(Arc::new(pool)))
}
