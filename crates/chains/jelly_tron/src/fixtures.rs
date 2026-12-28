use jelly_core::{Amount, test_util::endpoint};

use crate::address;
use crate::config::TRX;
use crate::node::Answered;
use crate::pending::Tracked;
use crate::raw::Header;
use crate::route::Route;
use crate::rpc::{BlockRef, Head, Resources};
use crate::test_util::account_resource;

pub(crate) fn body(value: &str) -> address::Body {
    address::Body::parse("test", value).expect("a test address")
}

pub(crate) fn head() -> Head {
    let block = BlockRef { number: 85_304_913, block_id: [3u8; 32], timestamp_millis: 1_700_000 };
    Head { block, endpoint: endpoint() }
}

pub(crate) fn header() -> Header {
    let block = head().block;
    Header::naming(&block, block.timestamp_millis + 600_000)
}

pub(crate) fn resources(free_used: u64, staked_limit: u64, energy_limit: u64) -> Resources {
    serde_json::from_str(&account_resource(free_used, staked_limit, energy_limit))
        .expect("resources decode")
}

pub(crate) fn tracked(txid: &str, address_id: i64) -> Tracked {
    Tracked {
        txid: txid.to_owned(),
        address_id,
        owner: String::from("TOwner"),
        recipient: String::from("TPeer"),
        asset: TRX,
        amount: Amount::from_base_units(1_000),
        expiration_millis: 1_000_000,
        raw: String::from("0a00"),
        is_sent: false,
        height: None,
        is_reoffered: false,
    }
}

pub(crate) fn answered(route: Route, body: &str) -> Answered {
    Answered::new(endpoint(), route, body.to_owned())
}
