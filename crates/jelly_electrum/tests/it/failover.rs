use std::sync::Arc;
use std::time::Duration;

use bitcoin::Txid;
use jelly_core::{ChainId, Rejection, RejectionKind, RetryPolicy, Transport, test_util::FakeClock};
use jelly_electrum::{
    ElectrumClient, ElectrumError, Method, ProtocolVersion, classify, classify_broadcast,
    test_util::{
        Answer, ENDPOINT_URL, FakeElectrum, bitcoin_chain, bitcoin_genesis_header, endpoint_label,
        foreign_genesis_header,
    },
};
use jelly_net::{Endpoint, HealthClass, NetError, NetRuntime, Outcome, PacerPolicy, Pool};

use crate::common::{FEE_HISTOGRAM, histogram_buckets, old_server_version, quoted, raw, tx};

fn runtime() -> (Arc<NetRuntime>, Arc<FakeClock>) {
    let clock = Arc::new(FakeClock::default());
    let runtime =
        NetRuntime::with_pacing(Arc::<FakeClock>::clone(&clock), PacerPolicy::UNTHROTTLED);
    (runtime, clock)
}

fn pool_at(
    urls: &[&str],
    fake: &FakeElectrum,
    runtime: &Arc<NetRuntime>,
) -> Arc<Pool<ElectrumClient>> {
    let endpoints = urls
        .iter()
        .map(|url| {
            Endpoint::parse(ChainId::Bitcoin, Transport::ElectrumSsl, url).expect("a canonical url")
        })
        .collect();
    Arc::new(runtime.pool(
        ChainId::Bitcoin,
        Transport::ElectrumSsl,
        Arc::new(fake.connector(bitcoin_chain())),
        endpoints,
    ))
}

fn pool_on(fake: &FakeElectrum, runtime: &Arc<NetRuntime>) -> Arc<Pool<ElectrumClient>> {
    pool_at(&[ENDPOINT_URL], fake, runtime)
}

fn pool_over(fake: &FakeElectrum) -> Arc<Pool<ElectrumClient>> {
    pool_on(fake, &runtime().0)
}

fn pool_of_two(fake: &FakeElectrum) -> Arc<Pool<ElectrumClient>> {
    pool_at(&[ENDPOINT_URL, "ssl://electrum2.invalid:50002"], fake, &runtime().0)
}

fn rejected(retry: RetryPolicy) -> ElectrumError {
    ElectrumError::Rejected {
        endpoint: endpoint_label(),
        rejection: Rejection::new(RejectionKind::Unclassified, retry, "refused"),
    }
}

mod classification {
    use super::*;

    #[test]
    fn a_read_stops_the_walk_only_when_the_node_made_up_its_mind() {
        for retry in
            [RetryPolicy::DidNotLand, RetryPolicy::FinalEverywhere, RetryPolicy::AlreadyLanded]
        {
            let error = NetError::from(rejected(retry));
            assert_eq!(classify(&error), Outcome::Fail, "{}", retry.as_str());
        }
        let error = NetError::from(rejected(RetryPolicy::TryAnotherEndpoint));
        assert_eq!(classify(&error), Outcome::Rotate);
    }

    #[test]
    fn a_method_the_negotiated_protocol_lacks_stops_the_walk() {
        let error = NetError::from(ElectrumError::MethodUnavailable {
            endpoint: endpoint_label(),
            method: Method::MempoolInfo,
            since: ProtocolVersion::V1_6,
            negotiated: ProtocolVersion::V1_4,
        });
        assert_eq!(classify(&error), Outcome::Fail);
    }

    #[test]
    fn a_transport_failure_rotates() {
        let error = NetError::from(ElectrumError::Closed { endpoint: endpoint_label() });
        assert_eq!(classify(&error), Outcome::Rotate);
        assert_eq!(classify_broadcast(&error), Outcome::Rotate);
    }

    #[test]
    fn a_broadcast_treats_every_refusal_as_the_answer() {
        for retry in RetryPolicy::ALL {
            let error = NetError::from(rejected(retry));
            assert_eq!(classify_broadcast(&error), Outcome::Accept, "{}", retry.as_str());
        }
    }

    #[test]
    fn the_typed_failure_survives_the_trip_through_net_error() {
        let original = ElectrumError::BatchLength {
            endpoint: endpoint_label(),
            method: Method::ListUnspent,
            requested: 3,
            received: 1,
        };
        let text = original.to_string();
        let recovered = ElectrumError::from(NetError::from(original));
        assert_eq!(recovered.to_string(), text);
        assert!(
            matches!(recovered, ElectrumError::BatchLength { requested: 3, received: 1, .. }),
            "{recovered}"
        );
    }

    #[test]
    fn a_plain_network_failure_is_not_mistaken_for_an_electrum_one() {
        let net = NetError::Timeout { endpoint: endpoint_label(), elapsed_millis: 10 };
        let wrapped = ElectrumError::from(net);
        assert!(matches!(wrapped, ElectrumError::Net(NetError::Timeout { .. })), "{wrapped}");
        assert_eq!(classify(&NetError::from(wrapped)), Outcome::Rotate);
    }
}

mod walking {
    use super::*;

    async fn bucket_count(pool: &Pool<ElectrumClient>) -> Result<usize, ElectrumError> {
        pool.call("fee_histogram", classify, async |client: Arc<ElectrumClient>| {
            client.fee_histogram().await.map(|buckets| buckets.len()).map_err(NetError::from)
        })
        .await
        .map_err(ElectrumError::from)
    }

    async fn broadcast_on(pool: &Pool<ElectrumClient>) -> Result<Txid, NetError> {
        pool.broadcast_once("broadcast", classify_broadcast, async |client: Arc<ElectrumClient>| {
            client.broadcast(&tx()).await.map_err(NetError::from)
        })
        .await
    }

    #[tokio::test(start_paused = true)]
    async fn the_pool_answers_through_the_typed_api() {
        let fake = FakeElectrum::new();
        fake.serves_bitcoin();
        fake.always(Method::FeeHistogram, Answer::Result(raw(FEE_HISTOGRAM, "/result")));
        let pool = pool_over(&fake);
        assert_eq!(bucket_count(&pool).await.expect("the endpoint answers"), histogram_buckets());
        assert_eq!(pool.endpoints().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_read_no_endpoint_answers_becomes_the_aggregate() {
        let fake = FakeElectrum::new();
        fake.serves_bitcoin();
        fake.always(
            Method::FeeHistogram,
            Answer::Error { code: -32601, message: "unknown method".to_owned() },
        );
        let pool = pool_over(&fake);
        let error = bucket_count(&pool).await.expect_err("the only endpoint refuses");
        assert!(matches!(error, ElectrumError::Net(NetError::AllFailed { .. })), "{error}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_server_below_the_protocol_a_method_needs_keeps_its_health() {
        let fake = FakeElectrum::new();
        fake.serves_bitcoin();
        fake.always(Method::ServerVersion, old_server_version());
        let (runtime, _) = runtime();
        let pool = pool_on(&fake, &runtime);
        let error = pool
            .call("mempool_info", classify, async |client: Arc<ElectrumClient>| {
                client.mempool_info().await.map_err(NetError::from)
            })
            .await
            .map_err(ElectrumError::from)
            .expect_err("the server negotiated 1.4");
        assert!(matches!(error, ElectrumError::MethodUnavailable { .. }), "{error}");

        let health = runtime.health().entry(ChainId::Bitcoin, pool.endpoints()[0].url());
        assert_eq!(health.health.failures, 0, "{health:?}");
        assert_ne!(health.class, HealthClass::Quarantined, "{health:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn an_endpoint_on_the_wrong_chain_is_disqualified() {
        let fake = FakeElectrum::new();
        fake.always(Method::BlockHeader, Answer::Result(quoted(&foreign_genesis_header())));
        let (runtime, clock) = runtime();
        let pool = pool_on(&fake, &runtime);
        let first = bucket_count(&pool).await.expect_err("the endpoint is on another chain");
        assert!(matches!(first, ElectrumError::Net(NetError::AllFailed { .. })), "{first}");

        // Past the pacer's backoff, so only the disqualification keeps the endpoint out.
        clock.advance(Duration::from_secs(1));
        let sockets = fake.sockets_opened();
        let second = bucket_count(&pool).await.expect_err("and stays disqualified");
        assert!(matches!(second, ElectrumError::Net(NetError::NoneReady { .. })), "{second}");
        assert_eq!(fake.sockets_opened(), sockets, "a disqualified endpoint is never dialed");
    }

    #[tokio::test(start_paused = true)]
    async fn a_single_attempt_broadcast_keeps_every_rejection() {
        for (message, kind, retry) in [
            ("txn-already-in-mempool", RejectionKind::AlreadyKnown, RetryPolicy::AlreadyLanded),
            ("txn-mempool-conflict", RejectionKind::DoubleSpend, RetryPolicy::TryAnotherEndpoint),
            (
                "the server is having a bad day",
                RejectionKind::Unclassified,
                RetryPolicy::TryAnotherEndpoint,
            ),
        ] {
            let fake = FakeElectrum::new();
            fake.serves_bitcoin();
            fake.always(
                Method::Broadcast,
                Answer::Error { code: -26, message: message.to_owned() },
            );
            let error = broadcast_on(&pool_over(&fake))
                .await
                .map_err(ElectrumError::from)
                .expect_err("the node refuses");
            let rejection = error.rejection().unwrap_or_else(|| panic!("{message}: {error}"));
            assert_eq!(rejection.kind, kind, "{message}");
            assert_eq!(rejection.retry, retry, "{message}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn bug_a_broadcast_whose_reconnect_fails_goes_to_the_next_endpoint() {
        let txid = tx().compute_txid();
        let fake = FakeElectrum::new();
        fake.always(Method::Broadcast, Answer::Result(quoted(&txid.to_string())));
        let pool = pool_of_two(&fake);
        let client = pool
            .call("watch", classify, async |client: Arc<ElectrumClient>| Ok(client))
            .await
            .expect("the first endpoint connects");
        fake.on(Method::HeadersSubscribe, Answer::HangUp);
        client.watch(&[]).await.expect_err("the first endpoint closes its socket");
        fake.on(Method::ServerVersion, Answer::HangUp);

        let sent = broadcast_on(&pool).await;
        assert_eq!(
            sent.as_ref().ok(),
            Some(&txid),
            "expected the second endpoint to take the transaction, since the first one was never \
             sent it, but {} broadcasts went out and the send ended with {sent:?}",
            fake.calls_to(Method::Broadcast).len(),
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_broadcast_whose_reconnect_stalls_goes_to_the_next_endpoint() {
        let txid = tx().compute_txid();
        let fake = FakeElectrum::new();
        fake.always(Method::Broadcast, Answer::Result(quoted(&txid.to_string())));
        let pool = pool_of_two(&fake);
        let client = pool
            .call("watch", classify, async |client: Arc<ElectrumClient>| Ok(client))
            .await
            .expect("the first endpoint connects");
        fake.on(Method::HeadersSubscribe, Answer::HangUp);
        client.watch(&[]).await.expect_err("the first endpoint closes its socket");
        fake.on(Method::ServerVersion, Answer::Silence);

        assert_eq!(broadcast_on(&pool).await.expect("the second endpoint takes it"), txid);
        assert_eq!(fake.calls_to(Method::Broadcast).len(), 1);
    }

    /// `ElectrumX` answers a session past its cost limit with aiorpcX's
    /// `EXCESSIVE_RESOURCE_USAGE` before the request's handler runs.
    #[tokio::test(start_paused = true)]
    async fn bug_a_broadcast_electrumx_turned_away_unread_goes_to_the_next_endpoint() {
        let txid = tx().compute_txid();
        let fake = FakeElectrum::new();
        fake.on(
            Method::Broadcast,
            Answer::Error { code: -101, message: "excessive resource usage".to_owned() },
        );
        fake.always(Method::Broadcast, Answer::Result(quoted(&txid.to_string())));

        let sent = broadcast_on(&pool_of_two(&fake)).await;
        assert_eq!(
            sent.as_ref().ok(),
            Some(&txid),
            "expected the second endpoint to take the transaction, since the first one turned it \
             away unread, but the send ended with {sent:?}"
        );
    }

    /// The pool identifies an endpoint once per session, so only the rebuilt client's own
    /// proof keeps a foreign chain out.
    #[tokio::test(start_paused = true)]
    async fn a_client_rebuilt_after_a_failure_proves_its_chain_before_serving() {
        let fake = FakeElectrum::new();
        fake.serves_bitcoin();
        fake.always(Method::FeeHistogram, Answer::Result(raw(FEE_HISTOGRAM, "/result")));
        let (runtime, clock) = runtime();
        let pool = pool_on(&fake, &runtime);
        assert_eq!(
            bucket_count(&pool).await.expect("the proved endpoint answers"),
            histogram_buckets()
        );

        fake.on(Method::FeeHistogram, Answer::Error { code: 1, message: "busy".to_owned() });
        bucket_count(&pool).await.expect_err("one failure that rotates");

        fake.always(Method::ServerFeatures, Answer::Result("{}".to_owned()));
        fake.always(Method::BlockHeader, Answer::Result(quoted(&foreign_genesis_header())));
        clock.advance(Duration::from_secs(1));
        fake.forget_calls();
        let answered = bucket_count(&pool).await;
        let methods: Vec<Method> = fake.calls().iter().map(|call| call.method).collect();
        assert!(answered.is_err(), "a foreign chain answered {answered:?}, calls {methods:?}");
        assert!(
            methods.contains(&Method::BlockHeader),
            "block zero was never asked for: {methods:?}"
        );
        assert!(
            !methods.contains(&Method::FeeHistogram),
            "the foreign chain was read before its proof: {methods:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn the_first_socket_is_proved_before_any_request_reaches_it() {
        let fake = FakeElectrum::new();
        fake.on(Method::BlockHeader, Answer::Result(quoted(&bitcoin_genesis_header())));
        fake.always(Method::FeeHistogram, Answer::Result(raw(FEE_HISTOGRAM, "/result")));
        let pool = pool_over(&fake);
        bucket_count(&pool).await.expect("the endpoint answers");

        let calls = fake.calls();
        let header = calls
            .iter()
            .position(|call| call.method == Method::BlockHeader)
            .expect("block zero was asked for");
        let work = calls
            .iter()
            .position(|call| call.method == Method::FeeHistogram)
            .expect("the histogram was asked for");
        assert!(header < work, "{calls:?}");
    }
}
