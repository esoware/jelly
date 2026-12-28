use jelly_core::ChainAdapter as _;
use jelly_tron::{Route, TronConfig, test_util::raw_data_hex};

use crate::common::{
    Answer, FakeNode, Harness, USDT_ASSET, account, base, canonical, detail, fixture, recorded,
    request, transfer_arguments, watched,
};

#[tokio::test]
async fn a_rebuild_reproduces_the_recorded_mainnet_usdt_transfer() {
    let tx = recorded(fixture!("tx_usdt"));
    let owner = canonical(&tx.value().owner_address);
    let calldata = hex::decode(tx.value().data.as_deref().unwrap()).unwrap();
    let (recipient_body, amount) = transfer_arguments(&calldata);
    let recipient = canonical(&hex::encode(recipient_body));
    let fee_limit = u64::try_from(tx.raw_data.fee_limit).unwrap();

    let fake = FakeNode::new();
    let fake = base(&fake)
        .always(Route::NowBlock, Answer::body(fixture!("now_block_usdt")))
        .on_matching(Route::Account, &owner, account(&owner, 100_000_000))
        .on_matching(Route::Account, &recipient, account(&recipient, 1))
        .on_matching(
            Route::ConstantContract,
            "balanceOf(address)",
            Answer::body(fixture!("constant_balance_of")),
        )
        .on_matching(
            Route::ConstantContract,
            "transfer(address,uint256)",
            Answer::body(fixture!("constant_transfer")),
        );
    let harness =
        Harness::with(&fake, TronConfig { expiration: tx.window(), ..TronConfig::default() });
    harness.adapter.set_watch_set(&[watched(1, &owner)]).await.unwrap();

    // The recorded fee limit is this build's floor, so an automatic rebuild reproduces it.
    assert_eq!(fee_limit, 100_000_000);
    let unsigned =
        harness.adapter.build_tx(&request(USDT_ASSET, &recipient, amount)).await.unwrap();
    assert_eq!(raw_data_hex(&unsigned), tx.raw_data_hex);
    assert_eq!(detail(&unsigned.preview.details, "Transaction id").unwrap(), tx.txid);
}
