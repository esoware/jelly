use jelly_core::{ChainId, test_util::search_for};
use jelly_tron::{
    Route,
    test_util::{OWNER, RECIPIENT, TRX_OWNER, TRX_RECIPIENT},
};

use crate::common::{Answer, FakeNode, Harness, account, base, body_of, returned, word};

/// A token payment doesn't activate the account it goes to.
#[tokio::test]
async fn an_activated_account_or_one_that_only_holds_tokens_is_found() {
    let fake = base(&FakeNode::new());
    let asked = [OWNER, RECIPIENT, TRX_OWNER, TRX_RECIPIENT];
    fake.on(Route::Account, Answer::body("{}"));
    fake.on_matching(Route::Account, OWNER, account(OWNER, 0));
    fake.on(Route::ConstantContract, returned(&word(0)));
    let holder = hex::encode(body_of(TRX_OWNER));
    fake.on_matching(Route::ConstantContract, &holder[2..], returned(&word(7)));
    let harness = Harness::new(&fake);
    let (found, outcome) = search_for(&harness.adapter, ChainId::Tron, &asked).await;
    outcome.unwrap();
    assert_eq!(found, [OWNER, TRX_OWNER]);
}

#[tokio::test]
async fn an_address_found_before_a_failure_is_handed_out() {
    let fake = base(&FakeNode::new());
    fake.on_matching(Route::Account, OWNER, account(OWNER, 0));
    fake.on_matching(Route::Account, RECIPIENT, Answer::Transport);
    let harness = Harness::new(&fake);
    let asked = [OWNER, RECIPIENT];
    let (found, outcome) = search_for(&harness.adapter, ChainId::Tron, &asked).await;
    outcome.unwrap_err();
    assert_eq!(found, [OWNER]);
}
