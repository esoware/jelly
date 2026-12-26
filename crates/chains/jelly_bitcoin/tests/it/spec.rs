use jelly_bitcoin::PARAMS;

/// `EcashHeight` in ecash-com/bitcoin's `chainparams.cpp`, not the eCash from Bitcoin Cash.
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
