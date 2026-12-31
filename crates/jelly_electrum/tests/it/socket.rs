use std::collections::BTreeMap;
use std::iter::repeat_n;
use std::time::Duration;

use bitcoin::absolute::LockTime;
use bitcoin::consensus::encode::serialize_hex;
use bitcoin::hashes::Hash as _;
use bitcoin::transaction::Version;
use bitcoin::{Amount, OutPoint, ScriptBuf, Transaction, TxIn, TxOut, Txid};
use jelly_electrum::{
    ElectrumError, Method,
    test_util::{Answer, FakeElectrum, script_hash},
};
use jelly_net::NetError;
use tokio::time::{sleep, timeout};

use crate::common::{
    BLOCK_HEADER, FEE_HISTOGRAM, LISTUNSPENT, borrowed, header_hex, histogram_buckets, quoted, raw,
    script, strings_at, tx, vector,
};

fn histogram() -> Answer {
    Answer::Result(raw(FEE_HISTOGRAM, "/result"))
}

mod framing {
    use super::*;

    #[tokio::test]
    async fn a_line_that_arrives_in_pieces_still_decodes() {
        let fake = FakeElectrum::new();
        fake.set_pipe_capacity(8);
        fake.always(Method::FeeHistogram, histogram());
        let client = fake.client().await.expect("the fake negotiates");
        assert_eq!(client.fee_histogram().await.expect("a histogram").len(), histogram_buckets());
    }

    #[tokio::test]
    async fn replies_that_come_back_reversed_reach_the_right_caller() {
        let fake = FakeElectrum::new();
        fake.always(Method::ListUnspent, Answer::Deferred(raw(LISTUNSPENT, "/result")));
        fake.always(Method::FeeHistogram, histogram());
        let client = fake.client().await.expect("the fake negotiates");

        let script = script();
        let scripts = [script.as_script()];
        let (listed, buckets) = tokio::join!(client.unspents(&scripts), client.fee_histogram());

        let listed = listed.expect("the deferred answer still lands");
        let outpoints: Vec<String> = listed[0]
            .as_ref()
            .expect("one script, one list")
            .iter()
            .map(|unspent| unspent.outpoint.to_string())
            .collect();
        assert_eq!(outpoints, strings_at(&vector(LISTUNSPENT), "/expect/outpoints"));
        assert_eq!(buckets.expect("a histogram").len(), histogram_buckets());
    }

    #[tokio::test]
    async fn a_line_that_is_not_json_rpc_ends_the_socket() {
        let fake = FakeElectrum::new();
        fake.on(Method::FeeHistogram, Answer::Result("not json".to_owned()));
        fake.always(Method::FeeHistogram, histogram());
        let client = fake.client().await.expect("the fake negotiates");

        let error = client.fee_histogram().await.expect_err("the line is refused");
        assert!(
            matches!(error, ElectrumError::Protocol { method: Method::FeeHistogram, .. }),
            "{error}"
        );

        assert_eq!(client.fee_histogram().await.expect("a histogram").len(), histogram_buckets());
        assert_eq!(fake.sockets_opened(), 2);
    }

    #[tokio::test]
    async fn an_answer_that_will_not_decode_keeps_the_socket() {
        let fake = FakeElectrum::new();
        fake.on(Method::FeeHistogram, Answer::Result("null".to_owned()));
        fake.always(Method::FeeHistogram, histogram());
        let client = fake.client().await.expect("the fake negotiates");

        let error = client.fee_histogram().await.expect_err("null is not a histogram");
        assert!(matches!(error, ElectrumError::Protocol { .. }), "{error}");
        assert_eq!(client.fee_histogram().await.expect("a histogram").len(), histogram_buckets());
        assert_eq!(fake.sockets_opened(), 1, "one undecodable answer is not a dead socket");
    }
}

mod lifecycle {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_request_that_times_out_retires_the_socket() {
        let fake = FakeElectrum::new();
        fake.on(Method::FeeHistogram, Answer::Silence);
        fake.always(Method::FeeHistogram, histogram());
        let client = fake.client().await.expect("the fake negotiates");

        let error = client.fee_histogram().await.expect_err("the request times out");
        assert!(matches!(error, ElectrumError::Timeout { .. }), "{error}");
        assert_eq!(client.fee_histogram().await.expect("a histogram").len(), histogram_buckets());
        assert_eq!(fake.sockets_opened(), 2);
    }

    #[tokio::test]
    async fn a_server_hanging_up_is_retried_once_on_a_fresh_socket() {
        let fake = FakeElectrum::new();
        fake.on(Method::FeeHistogram, Answer::HangUp);
        fake.always(Method::FeeHistogram, histogram());
        let client = fake.client().await.expect("the fake negotiates");

        assert_eq!(client.fee_histogram().await.expect("a histogram").len(), histogram_buckets());
        assert_eq!(fake.sockets_opened(), 2, "one dial, one re-dial");
    }

    #[tokio::test]
    async fn a_server_that_keeps_hanging_up_is_not_retried_forever() {
        let fake = FakeElectrum::new();
        fake.always(Method::FeeHistogram, Answer::HangUp);
        let client = fake.client().await.expect("the fake negotiates");

        let error = client.fee_histogram().await.expect_err("the socket keeps closing");
        assert!(matches!(error, ElectrumError::Closed { .. }), "{error}");
        assert_eq!(fake.sockets_opened(), 2, "exactly one retry");
    }

    #[tokio::test]
    async fn a_server_hanging_up_on_the_tip_is_asked_exactly_once_more() {
        let fake = FakeElectrum::new();
        fake.on(Method::HeadersSubscribe, Answer::HangUp);
        fake.always(Method::HeadersSubscribe, Answer::Result(raw(BLOCK_HEADER, "/tip")));
        let client = fake.client().await.expect("the fake negotiates");
        client.tip().await.expect("a tip from the second socket");
        assert_eq!(fake.sockets_opened(), 2);

        fake.always(Method::HeadersSubscribe, Answer::HangUp);
        fake.forget_calls();
        let error = client.tip().await.expect_err("the socket keeps closing");
        assert!(matches!(error, ElectrumError::Closed { .. }), "{error}");
        assert_eq!(fake.calls_to(Method::HeadersSubscribe).len(), 2);
        assert_eq!(fake.sockets_opened(), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn a_slow_tip_is_waited_for_and_longer_on_a_second_socket() {
        for (is_first_lost, answered_after_seconds, sockets) in [(false, 4, 1), (true, 12, 2)] {
            let fake = FakeElectrum::new();
            if is_first_lost {
                fake.on(Method::HeadersSubscribe, Answer::Silence);
            }
            fake.on(Method::HeadersSubscribe, Answer::Deferred(raw(BLOCK_HEADER, "/tip")));
            fake.always(Method::FeeHistogram, histogram());
            let client = fake.client().await.expect("the fake negotiates");

            // The fake sends the deferred answer after its next one.
            let release = async {
                sleep(Duration::from_secs(answered_after_seconds)).await;
                client.fee_histogram().await
            };
            let (tip, released) = tokio::join!(client.tip(), release);
            tip.expect("the server is only slow");
            released.expect("a histogram");
            assert_eq!(fake.sockets_opened(), sockets);
        }
    }

    #[tokio::test]
    async fn a_broadcast_is_never_retried() {
        let fake = FakeElectrum::new();
        fake.always(Method::Broadcast, Answer::HangUp);
        let client = fake.client().await.expect("the fake negotiates");

        let error = client.broadcast(&tx()).await.expect_err("the socket closes");
        assert!(matches!(error, ElectrumError::Closed { .. }), "{error}");
        assert_eq!(fake.sockets_opened(), 1, "a send that may have landed is never repeated");
    }

    #[tokio::test]
    async fn the_handshake_is_first_and_names_the_client_and_the_range() {
        let fake = FakeElectrum::new();
        let client = fake.client().await.expect("the fake negotiates");
        drop(client);
        let calls = fake.calls();
        let first = calls.first().expect("the handshake is the first call");
        assert_eq!(first.method, Method::ServerVersion);
        assert_eq!(first.params, r#"["jelly",["1.4","1.6"]]"#);
    }
}

mod batching {
    use super::*;

    /// `ElectrumX`'s default for a coin that isn't merge-mined.
    const ELECTRUMX_MAX_SEND: usize = 1_000_000;

    #[tokio::test]
    async fn an_empty_request_never_reaches_the_wire() {
        let fake = FakeElectrum::new();
        let client = fake.client().await.expect("the fake negotiates");
        client.verify_identity().await.expect("the socket is proved");
        fake.forget_calls();
        assert!(client.histories(&[]).await.expect("nothing to ask").is_empty());
        assert!(client.block_headers(&[]).await.expect("nothing to ask").is_empty());
        assert!(client.txs(&[]).await.expect("nothing to ask").is_empty());
        assert!(client.unspents(&[]).await.expect("nothing to ask").is_empty());
        assert!(fake.calls().is_empty(), "empty requests need no further calls");
        assert_eq!(fake.sockets_opened(), 1);
    }

    #[tokio::test]
    async fn a_batch_answered_with_fewer_elements_is_refused() {
        let fake = FakeElectrum::new();
        fake.always(Method::ListUnspent, Answer::Each(vec![raw(LISTUNSPENT, "/result")]));
        let client = fake.client().await.expect("the fake negotiates");
        let error =
            client.unspents(&[&script(), &script()]).await.expect_err("a short batch is refused");
        assert!(
            matches!(error, ElectrumError::BatchLength { requested: 2, received: 1, .. }),
            "{error}"
        );
    }

    #[tokio::test]
    async fn a_batch_answered_with_errors_fails_with_the_server_error() {
        let fake = FakeElectrum::new();
        let client = fake.client().await.expect("the fake negotiates");
        client.verify_identity().await.expect("the socket is proved");
        fake.always(Method::BlockHeader, Answer::Error { code: -32600, message: "no".to_owned() });
        let error = client.block_headers(&[0, 2]).await.expect_err("the batch fails");
        assert!(matches!(error, ElectrumError::Rpc { code: -32600, .. }), "{error}");
    }

    #[tokio::test]
    async fn bug_a_transaction_a_server_lacks_costs_no_other() {
        let known = tx();
        let lacking = Txid::from_byte_array([1; 32]);
        let fake = FakeElectrum::new();
        let unknown = r#"null,"error":{"code":2,"message":"daemon error"}"#;
        fake.always(
            Method::GetTransaction,
            Answer::Keyed(BTreeMap::from([
                (known.compute_txid().to_string(), quoted(&serialize_hex(&known))),
                (lacking.to_string(), unknown.to_owned()),
            ])),
        );
        let client = fake.client().await.expect("the fake negotiates");
        let fetched = client.txs(&[lacking, known.compute_txid()]).await.expect("an answer");
        assert!(matches!(&fetched[..], [Err(ElectrumError::Rpc { .. }), Ok(tx)] if *tx == known));
    }

    fn two_batches() -> Vec<ScriptBuf> {
        (0..40).map(|seed| ScriptBuf::from_bytes(vec![seed; 22])).collect()
    }

    /// The fake holds a deferred answer back until the next request comes in.
    #[tokio::test(start_paused = true)]
    async fn a_second_batch_does_not_wait_for_the_answer_to_the_first() {
        let fake = FakeElectrum::new();
        fake.on(Method::ListUnspent, Answer::Deferred("[]".to_owned()));
        fake.always(Method::ListUnspent, Answer::Result("[]".to_owned()));
        let client = fake.client().await.expect("the fake negotiates");
        client.unspents(&borrowed(&two_batches())).await.expect("both batches are answered");
        assert_eq!(fake.sockets_opened(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn bug_a_server_that_refuses_two_batches_at_once_is_asked_for_one_at_a_time() {
        let fake = FakeElectrum::new();
        fake.on(Method::ListUnspent, Answer::Silence);
        let message = "Batch limit exceeded".to_owned();
        // This one could mean either batch.
        fake.on(Method::ListUnspent, Answer::Unnamed { code: 4, message });
        fake.always(Method::ListUnspent, Answer::Result("[]".to_owned()));
        let client = fake.client().await.expect("the fake negotiates");
        let unspents =
            client.unspents(&borrowed(&two_batches())).await.expect("one after the other");
        assert!(unspents.len() == 40 && unspents.iter().all(Result::is_ok), "{unspents:?}");
        assert_eq!(fake.sockets_opened(), 2);

        // A held answer never comes when nothing follows, so this shows that the second one waits.
        fake.on(Method::ListUnspent, Answer::Deferred("[]".to_owned()));
        let error = client
            .unspents(&borrowed(&two_batches()))
            .await
            .expect_err("the first is never answered");
        assert!(matches!(error, ElectrumError::Timeout { .. }), "{error}");
    }

    #[tokio::test(start_paused = true)]
    async fn two_calls_at_once_share_the_batches_a_server_is_asked_for() {
        for (is_one_at_a_time, asked) in [(false, 40), (true, 20)] {
            let fake = FakeElectrum::new();
            let client = fake.client().await.expect("the fake negotiates");
            if is_one_at_a_time {
                fake.on(Method::FeeHistogram, Answer::HangUp);
                fake.always(Method::FeeHistogram, histogram());
                client.fee_histogram().await.expect("a histogram on the second socket");
            }

            fake.always(Method::ListUnspent, Answer::Silence);
            let (scripts, txids) = (two_batches(), [tx().compute_txid()]);
            let scripts = borrowed(&scripts);
            let calls = async { tokio::join!(client.unspents(&scripts), client.txs(&txids)) };
            timeout(Duration::from_secs(1), calls).await.expect_err("the first is never answered");
            assert_eq!(fake.calls_to(Method::ListUnspent).len(), asked);
            assert!(!fake.has_been_called(Method::GetTransaction), "one batch more has to wait");

            fake.always(Method::GetTransaction, Answer::Result(quoted(&serialize_hex(&tx()))));
            client.txs(&txids).await.expect("a call that was dropped holds nothing up");
        }
    }

    #[tokio::test]
    async fn an_address_a_server_refuses_costs_the_others_no_second_request() {
        let scripts: Vec<ScriptBuf> =
            (0..20).map(|seed| ScriptBuf::from_bytes(vec![seed; 22])).collect();
        // The fake writes this in place of a result, so it ends that field and adds the error.
        let refused = r#"null,"error":{"code":1,"message":"history too large"}"#;
        let served = scripts.iter().enumerate().map(|(index, script)| {
            (script_hash(script), if index == 7 { refused } else { "[]" }.to_owned())
        });
        let fake = FakeElectrum::new();
        fake.always(Method::GetHistory, Answer::Keyed(served.collect()));
        let client = fake.client().await.expect("the fake negotiates");

        let histories =
            client.histories(&borrowed(&scripts)).await.expect("the other addresses are served");
        for (index, history) in histories.iter().enumerate() {
            assert_eq!(history.is_err(), index == 7, "address {index}: {history:?}");
        }
        assert_eq!(fake.calls_to(Method::GetHistory).len(), scripts.len());
    }

    #[tokio::test]
    async fn a_server_that_wants_fewer_requests_is_not_taken_to_refuse_the_addresses() {
        let fake = FakeElectrum::new();
        let message = "excessive resource usage".to_owned();
        fake.always(Method::GetHistory, Answer::Error { code: -101, message });
        let client = fake.client().await.expect("the fake negotiates");
        let error = client.histories(&[&script(), &script()]).await.expect_err("nothing was read");
        assert!(matches!(error, ElectrumError::Net(NetError::RateLimited { .. })), "{error}");
        assert_eq!(fake.calls_to(Method::GetHistory).len(), 2);
    }

    #[tokio::test]
    async fn a_large_request_fits_the_batch_a_shipped_server_accepts() {
        let fake = FakeElectrum::new();
        fake.always(Method::GetHistory, Answer::Each(repeat_n("[]".to_owned(), 20).collect()));
        let client = fake.client().await.expect("the fake negotiates");
        let script = script();
        let scripts = vec![script.as_script(); 40];
        let histories = client
            .histories(&scripts)
            .await
            .unwrap_or_else(|error| panic!("forty scripts: {error}"));
        assert_eq!(histories.len(), 40);
    }

    #[tokio::test]
    async fn a_request_larger_than_the_batch_limit_is_split() {
        let fake = FakeElectrum::new();
        let client = fake.client().await.expect("the fake negotiates");
        client.verify_identity().await.expect("the socket is proved");
        fake.forget_calls();
        fake.always(Method::BlockHeader, Answer::Each(vec![quoted(&header_hex(0)); 20]));

        // Non-consecutive heights skip the linkage check.
        let heights: Vec<u32> = (0..90).step_by(2).collect();
        let headers = client.block_headers(&heights).await.expect("forty-five headers");
        assert_eq!(headers.len(), 45);
        assert_eq!(fake.calls_to(Method::BlockHeader).len(), 45);
    }

    fn bulky_tx(seed: u8) -> Transaction {
        Transaction {
            version: Version::TWO,
            lock_time: LockTime::ZERO,
            input: vec![TxIn {
                previous_output: OutPoint::new(Txid::all_zeros(), u32::from(seed)),
                ..TxIn::default()
            }],
            output: vec![TxOut {
                value: Amount::from_sat(10_000),
                script_pubkey: ScriptBuf::from_bytes(vec![seed; 30_000]),
            }],
        }
    }

    #[tokio::test]
    async fn a_batch_too_large_for_electrumx_as_a_whole_is_asked_again_in_halves() {
        let bulky: Vec<Transaction> = (0..20).map(bulky_tx).collect();
        let txids: Vec<Txid> = bulky.iter().map(Transaction::compute_txid).collect();
        let served: BTreeMap<String, String> = bulky
            .iter()
            .map(|tx| (tx.compute_txid().to_string(), quoted(&serialize_hex(tx))))
            .collect();
        let largest = served.values().map(String::len).max().unwrap();
        assert!(largest * 10 < ELECTRUMX_MAX_SEND, "each answer alone is far under the limit");

        let fake = FakeElectrum::new();
        fake.set_max_send(ELECTRUMX_MAX_SEND);
        fake.always(Method::GetTransaction, Answer::Keyed(served));
        let client = fake.client().await.expect("the fake negotiates");

        let fetched = client.txs(&txids).await;
        assert!(
            fetched.as_ref().is_ok_and(|served| served.iter().flatten().count() == txids.len()),
            "expected all {} transactions, each answer about {largest} bytes, to be fetched from an \
             ElectrumX server whose limit is {ELECTRUMX_MAX_SEND} bytes per response, but the \
             fetch ended with {:?}",
            txids.len(),
            fetched.map(|served| served.len()),
        );
    }

    /// Blockstream's electrs caps a response line at 8 MiB.
    #[tokio::test]
    async fn bug_a_batch_too_large_for_electrs_as_a_whole_is_asked_again_in_halves() {
        let fake = FakeElectrum::new();
        fake.on(
            Method::GetTransaction,
            Answer::Error {
                code: 1,
                message: "response line exceeds max_response_bytes".to_owned(),
            },
        );
        fake.always(Method::GetTransaction, Answer::Result(quoted(&serialize_hex(&tx()))));
        let client = fake.client().await.expect("the fake negotiates");

        let fetched = client.txs(&[tx().compute_txid(); 2]).await;
        assert!(
            fetched.as_ref().is_ok_and(|served| served.iter().flatten().count() == 2),
            "expected both transactions from an electrs server that refused only to answer them on \
             one line, but the fetch ended with {fetched:?}"
        );
    }
}

mod pushes {
    use super::*;

    #[tokio::test]
    async fn an_unsolicited_push_is_dropped_and_the_socket_carries_on() {
        let fake = FakeElectrum::new();
        fake.always(Method::FeeHistogram, histogram());
        fake.always(Method::ListUnspent, Answer::Result(raw(LISTUNSPENT, "/result")));
        let client = fake.client().await.expect("the fake negotiates");

        fake.push_notification(
            Method::HeadersSubscribe,
            &format!(r#"[{{"height":1,"hex":"{}"}}]"#, header_hex(1)),
        );
        fake.push_notification(Method::HeadersSubscribe, "[42]");
        assert_eq!(client.fee_histogram().await.expect("a histogram").len(), histogram_buckets());

        assert_eq!(client.unspents(&[&script()]).await.expect("unspents").len(), 1);
        assert_eq!(fake.sockets_opened(), 1, "a push is never worth a working socket");
    }
}
