use std::sync::Arc;
use std::time::Duration;

use jelly_core::{FeeRate, Transport, test_util::FakeClock};
use jelly_net::test_util::{LoopbackHttp, http_pool};
use jelly_utxo::{Auction, FeeApi as _, MempoolFeeApi, UtxoParams, test_util::auction};
use tokio::time::timeout;

use crate::common::BITCOIN;

const WHOLE_NUMBER_ROUTE: &str = "/v1/fees/recommended";

const RECOMMENDED: &str =
    r#"{"fastestFee":12,"halfHourFee":8,"hourFee":4,"economyFee":2,"minimumFee":1}"#;

/// A deployment that predates the precise route, answering 404 to every other route.
async fn fee_host() -> LoopbackHttp {
    LoopbackHttp::start(|request| {
        if request.path() == WHOLE_NUMBER_ROUTE {
            ("200 OK", RECOMMENDED.to_owned())
        } else {
            ("404 Not Found", String::new())
        }
    })
    .await
    .expect("the loopback host starts")
}

fn paths(host: &LoopbackHttp) -> Vec<String> {
    host.requests().iter().map(|request| request.path().to_owned()).collect()
}

fn fee_api(params: &UtxoParams, auction: &Auction, urls: &[&str]) -> MempoolFeeApi {
    let clock = Arc::new(FakeClock::default());
    MempoolFeeApi::new(http_pool(params.chain, Transport::FeeApi, clock, urls), auction)
}

#[tokio::test]
async fn a_host_without_the_precise_route_is_read_through_the_whole_number_one() {
    let host = fee_host().await;
    let market = auction(&BITCOIN);
    let api = fee_api(&BITCOIN, &market, &[host.url()]);
    let fees = timeout(Duration::from_secs(20), api.recommended()).await.unwrap().unwrap();

    assert_eq!(fees.half_hour, FeeRate::from_sat_per_kwu(2_000));
    assert_eq!(paths(&host), [market.api_route, WHOLE_NUMBER_ROUTE]);
}

#[tokio::test]
async fn without_a_fallback_a_missing_route_fails_after_one_request() {
    let host = fee_host().await;
    let market = Auction { api_fallback_route: None, ..auction(&BITCOIN) };
    let api = fee_api(&BITCOIN, &market, &[host.url()]);
    timeout(Duration::from_secs(20), api.recommended())
        .await
        .unwrap()
        .expect_err("a host without the route has no rate to give");
    assert_eq!(paths(&host), [market.api_route]);
}

#[tokio::test]
async fn bug_a_host_that_refuses_the_request_never_hides_the_rates_of_the_next_one() {
    for status in ["400 Bad Request", "401 Unauthorized", "403 Forbidden", "404 Not Found"] {
        let refusing =
            LoopbackHttp::start(move |_| (status, String::new())).await.expect("the host starts");
        let serving = fee_host().await;
        let market = auction(&BITCOIN);
        let api = fee_api(&BITCOIN, &market, &[refusing.url(), serving.url()]);
        let answered = timeout(Duration::from_secs(20), api.recommended()).await.unwrap();
        let fees = answered.unwrap_or_else(|error| {
            panic!("{status} speaks for one host, but no other was asked: {error}")
        });
        assert_eq!(fees.half_hour, FeeRate::from_sat_per_kwu(2_000), "{status}");
        assert_eq!(paths(&refusing)[0], market.api_route, "{status}: it was asked first");
    }
}
