use std::collections::BTreeSet;

use jelly_bitcoin::{ENTRY, PARAMS, SPEC};
use jelly_core::Transport;
use jelly_net::DefaultEndpoints;

#[test]
fn the_shipped_endpoints_use_exactly_the_specs_transports() {
    let file: DefaultEndpoints = serde_json::from_str(ENTRY.default_endpoints()).unwrap();
    assert_eq!(file.chain, SPEC.chain);
    let used: BTreeSet<Transport> =
        file.endpoints.iter().map(|endpoint| endpoint.transport).collect();
    let declared: BTreeSet<Transport> = SPEC.transports.iter().copied().collect();
    assert_eq!(used, declared);
}

/// `EcashHeight` in `chainparams.cpp` of ecash-com/bitcoin, live since 2026-10-29. Not the eCash
/// that split from Bitcoin Cash.
#[test]
fn bug_the_checkpoint_follows_the_ecash_split() {
    const ECASH_SPLIT_HEIGHT: u32 = 973_728;
    let checkpoint = PARAMS.checkpoint.expect("a checkpoint");
    assert!(
        checkpoint.height >= ECASH_SPLIT_HEIGHT,
        "the checkpoint should tell eCash's servers from Bitcoin's, but both have block {}",
        checkpoint.height
    );
}
