use std::sync::Arc;

use jelly_core::{Amount, ChainAdapter as _, ChainError, FeeQuote, TxDetail, TxRequest};
use jelly_tron::{
    Route,
    test_util::{OWNER, RECIPIENT},
};

use crate::common::{
    Answer, FRESH, FakeNode, TRX, USDT_ASSET, USDT_ORIGIN, contract, detail, funded, ready,
    request, resources, send_max,
};

async fn quote(fake: &Arc<FakeNode>, request: &TxRequest) -> FeeQuote {
    let harness = ready(fake).await;
    harness.adapter.quote_fee(request).await.expect("a quote")
}

async fn preview_details(fake: &Arc<FakeNode>, request: &TxRequest) -> Vec<TxDetail> {
    let harness = ready(fake).await;
    harness.adapter.build_tx(request).await.expect("a build").preview.details
}

#[tokio::test]
async fn tron_offers_no_fee_choice_because_it_has_no_fee_market() {
    let fake = funded(100_000_000);
    let quote = quote(&fake, &request(TRX, RECIPIENT, 1_000_000)).await;
    assert_eq!(quote.fee, Amount::ZERO, "the daily allowance covers this transfer");
    assert_eq!(quote.custom, None);
    assert!(quote.levels.is_empty());
    let rows = preview_details(&fake, &request(TRX, RECIPIENT, 1_000_000)).await;
    assert!(detail(&rows, "Bandwidth charge").unwrap().contains("No TRX is burned."));
    assert_eq!(detail(&rows, "Estimated burn").unwrap(), "0 TRX");
}

#[tokio::test]
async fn a_token_transfer_spells_out_bandwidth_energy_and_the_burn() {
    let fake = funded(100_000_000);
    let ask = request(USDT_ASSET, RECIPIENT, 5_000_000);
    let quote = quote(&fake, &ask).await;
    assert_eq!(quote.fee, Amount::from_base_units(13_026_600));

    let rows = preview_details(&fake, &ask).await;
    assert_eq!(detail(&rows, "Energy").unwrap(), "130285 needed, 19 available");
    assert!(detail(&rows, "Energy charge").unwrap().contains("130266 energy short"));
    assert!(detail(&rows, "Bandwidth charge").unwrap().contains("free daily bandwidth"));
    let limit = detail(&rows, "Fee limit").unwrap();
    assert!(
        limit.starts_with("The fee limit is 100 TRX."),
        "the floor, above the measured need: {limit}"
    );
    assert!(limit.contains("ceiling, not a charge"), "{limit}");
    assert_eq!(detail(&rows, "Estimated burn").unwrap(), "13.0266 TRX");
}

#[tokio::test]
async fn a_token_contracts_deployer_pays_its_share_of_the_energy() {
    // Longer than the needle `funded` uses, so this script wins.
    let origin = format!(r#""address":"{USDT_ORIGIN}""#);
    let shared = |balance_sun| {
        funded(balance_sun).always(Route::Contract, contract(USDT_ORIGIN, 0)).on_matching(
            Route::AccountResource,
            &origin,
            resources(0, 0, 100_000),
        )
    };
    let fake = shared(13_026_600);
    let ask = request(USDT_ASSET, RECIPIENT, 5_000_000);
    let quote = quote(&fake, &ask).await;
    assert_eq!(quote.fee, Amount::from_base_units(3_026_600), "30285 energy burned at 100 sun");

    let rows = preview_details(&fake, &ask).await;
    assert_eq!(
        detail(&rows, "Energy").unwrap(),
        "130285 needed, 100000 paid by the token contract, 19 available"
    );
    assert!(detail(&rows, "Energy charge").unwrap().contains("30266 energy short"));

    let short = ready(&shared(13_026_599)).await.adapter.build_tx(&ask).await;
    assert!(
        matches!(short, Err(ChainError::InsufficientFunds { needed, .. })
            if needed == Amount::from_base_units(13_026_600)),
        "the balance can't count on the deployer's energy: {short:?}"
    );
}

#[tokio::test]
async fn a_deployer_share_that_cannot_be_read_leaves_the_caller_paying_all_of_it() {
    let origin = format!(r#""address":"{USDT_ORIGIN}""#);
    let unread_terms = funded(100_000_000).always(Route::Contract, Answer::Transport);
    let unread_energy = funded(100_000_000)
        .always(Route::Contract, contract(USDT_ORIGIN, 0))
        .on_matching(Route::AccountResource, &origin, Answer::Transport);
    for fake in [unread_terms, unread_energy] {
        let quote = quote(&fake, &request(USDT_ASSET, RECIPIENT, 5_000_000)).await;
        assert_eq!(quote.fee, Amount::from_base_units(13_026_600));
    }
}

#[tokio::test]
async fn a_caller_that_deployed_the_token_pays_all_of_its_energy() {
    let fake = funded(100_000_000).always(Route::Contract, contract(OWNER, 0));
    let quote = quote(&fake, &request(USDT_ASSET, RECIPIENT, 5_000_000)).await;
    assert_eq!(quote.fee, Amount::from_base_units(13_026_600));
}

#[tokio::test]
async fn a_transfer_to_a_fresh_address_quotes_the_activation_fee() {
    let fake = funded(100_000_000).on_matching(Route::Account, FRESH, Answer::body("{}"));
    let quote = quote(&fake, &request(TRX, FRESH, 1_000_000)).await;
    assert_eq!(quote.fee, Amount::from_base_units(1_100_000));
    let rows = preview_details(&fake, &request(TRX, FRESH, 1_000_000)).await;
    assert!(
        detail(&rows, "Bandwidth charge").unwrap().contains("account-creation fee"),
        "the charge line names the rule that applied"
    );
}

#[tokio::test]
async fn a_transfer_that_burns_says_the_pools_fell_short() {
    let fake = funded(100_000_000).always(Route::AccountResource, resources(400, 200, 0));
    let quote = quote(&fake, &request(TRX, RECIPIENT, 1_000_000)).await;
    assert!(quote.fee > Amount::ZERO);
    let rows = preview_details(&fake, &request(TRX, RECIPIENT, 1_000_000)).await;
    let charge = detail(&rows, "Bandwidth charge").unwrap();
    assert!(charge.contains("Neither pool covers"), "{charge}");
    assert!(charge.contains("1000 sun"), "{charge}");
}

#[tokio::test]
async fn staked_energy_that_covers_a_call_costs_nothing() {
    let fake = funded(100_000_000).always(Route::AccountResource, resources(0, 100_000, 200_000));
    let ask = request(USDT_ASSET, RECIPIENT, 5_000_000);
    let quote = quote(&fake, &ask).await;
    assert_eq!(quote.fee, Amount::ZERO);
    let rows = preview_details(&fake, &ask).await;
    assert!(detail(&rows, "Energy charge").unwrap().contains("No TRX is burned."));
    assert!(detail(&rows, "Bandwidth charge").unwrap().contains("staked bandwidth"));
}

#[tokio::test]
async fn a_quote_and_the_build_after_it_agree_on_the_fee() {
    let fake = funded(100_000_000).always(Route::AccountResource, resources(600, 0, 0));
    let harness = ready(&fake).await;
    let ask = request(TRX, RECIPIENT, 1_000_000);
    let quote = harness.adapter.quote_fee(&ask).await.unwrap();
    let unsigned = harness.adapter.build_tx(&ask).await.unwrap();
    assert_eq!(quote.fee, unsigned.preview.fee);
}

#[tokio::test]
async fn a_send_max_quote_names_the_amount_the_build_after_it_sends() {
    let fake = funded(100_000_000).always(Route::AccountResource, resources(600, 0, 0));
    let harness = ready(&fake).await;
    let ask = send_max(TRX, RECIPIENT);
    let quote = harness.adapter.quote_fee(&ask).await.unwrap();
    let unsigned = harness.adapter.build_tx(&ask).await.unwrap();
    assert_eq!(quote.max_amount, Some(unsigned.preview.amount));
    assert_eq!(
        quote.max_amount.and_then(|amount| amount.checked_add(quote.fee)),
        Some(Amount::from_base_units(100_000_000))
    );

    let fixed = harness.adapter.quote_fee(&request(TRX, RECIPIENT, 1_000_000)).await.unwrap();
    assert_eq!(fixed.max_amount, None);
}
