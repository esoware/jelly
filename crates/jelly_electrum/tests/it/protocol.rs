use bitcoin::consensus::deserialize;
use bitcoin::hashes::{Hash as _, sha256};
use bitcoin::{Script, ScriptBuf, Transaction, Txid};
use jelly_electrum::{
    ElectrumError, HistoryEntry, Method, Tip,
    test_util::{Answer, Call, FakeElectrum, script_hash},
};

use crate::common::{
    BLOCK_HEADER, HISTORY, LISTUNSPENT, SERVER_VERSION, SERVER_VERSION_FAIL, answer_of,
    header_hash, header_hex, number_at, quoted, raw, rows, script, strings_at, text_at, vector,
};

const GENESIS_COINBASE: &str = "01000000010000000000000000000000000000000000000000000000000000000000000000ffffffff4d04ffff001d0104455468652054696d65732030332f4a616e2f32303039204368616e63656c6c6f72206f6e206272696e6b206f66207365636f6e64206261696c6f757420666f722062616e6b73ffffffff0100f2052a01000000434104678afdb0fe5548271967f1a67130b7105cd6a828e03909a67962e0ea1f61deb649f6bc3f4cef38c4f35504e51ec112de5c384df7ba0b8d578a4c702b6bf11d5fac00000000";
const GENESIS_COINBASE_TXID: &str =
    "4a5e1e4baab89f3a32518a88c31bc87f618f76673e2cc77ab2127b7afdeda33b";

const LITECOIN_HOGEX: &str = "020000000008025d4ced0e013362e9fd61f564ed8fbfb7e87ec4d7bde765dfb1d00a947bc609610000000000ffffffff089df252a764e1759cad007c353e4bfe723589f999574c0f2e587c92fbc35b5e0000000000ffffffff01d9c77186cc290000225820ec36b7d01e94af8029e9429978d9a45c27e334d18c26ab2518f8b3c7fb3e79cd0000000000";
const LITECOIN_HOGEX_TXID: &str =
    "4a0fcff630b8c758ba9591cd20a50be1bdd372c8c23d26bb6f1bf3b27f3edbeb";

fn genesis_coinbase() -> Transaction {
    deserialize(&hex::decode(GENESIS_COINBASE).expect("hex")).expect("a transaction")
}

mod negotiation {
    use super::*;

    #[tokio::test]
    async fn every_recorded_answer_negotiates() {
        for case in rows(&vector(SERVER_VERSION), "/cases") {
            let fake = FakeElectrum::new();
            fake.always(Method::ServerVersion, answer_of(&case));
            let client = fake.client().await.expect("the answer negotiates");
            assert_eq!(client.software().await, Some(text_at(&case, "/software")));
            assert_eq!(
                client.protocol().await.map(|protocol| protocol.to_string()),
                Some(text_at(&case, "/protocol"))
            );
        }
    }

    #[tokio::test]
    async fn every_recorded_failure_is_refused_by_the_right_variant() {
        for case in rows(&vector(SERVER_VERSION_FAIL), "/cases") {
            let fake = FakeElectrum::new();
            fake.always(Method::ServerVersion, answer_of(&case));
            let error = fake.client().await.expect_err("the handshake fails");
            let name = text_at(&case, "/expect");
            let is_matched = match name.as_str() {
                "rpc" => matches!(error, ElectrumError::Rpc { .. }),
                "unsupported_version" => {
                    matches!(error, ElectrumError::UnsupportedVersion { .. })
                }
                other => panic!("the vector names an unknown outcome: {other}"),
            };
            assert!(is_matched, "{name}: {error}");
        }
    }
}

mod scripts {
    use super::*;

    #[tokio::test]
    async fn a_history_decodes_its_confirmations() {
        let fake = FakeElectrum::new();
        fake.always(Method::GetHistory, Answer::Result(raw(HISTORY, "/result")));
        let client = fake.client().await.expect("the fake negotiates");
        let answered = client.histories(&[&script()]).await.expect("a history");
        let entries = answered[0].as_ref().expect("one script, one history");
        let want = vector(HISTORY);

        assert_eq!(
            entries.len(),
            usize::try_from(number_at(&want, "/expect/entries")).expect("an entry count")
        );
        let confirmed = entries.iter().filter(|entry| entry.height.is_some()).count();
        assert_eq!(
            confirmed,
            usize::try_from(number_at(&want, "/expect/confirmed")).expect("a confirmed count")
        );
        assert_eq!(
            entries.first().and_then(|entry| entry.height),
            Some(
                u32::try_from(number_at(&want, "/expect/first_confirmed_height"))
                    .expect("a block height")
            )
        );
    }

    #[tokio::test]
    async fn the_scripthash_the_server_is_asked_for_is_the_published_one() {
        let fake = FakeElectrum::new();
        fake.always(Method::GetHistory, Answer::Result(raw(HISTORY, "/result")));
        let client = fake.client().await.expect("the fake negotiates");
        client.histories(&[&script()]).await.expect("a history");

        let published = text_at(&vector(HISTORY), "/scripthash");
        let asked = fake.calls_to(Method::GetHistory);
        assert_eq!(
            asked.first().map(|call| call.params.clone()),
            Some(format!("[\"{published}\"]"))
        );
    }

    #[tokio::test]
    async fn a_mempool_fee_nothing_reads_never_costs_the_history() {
        let fake = FakeElectrum::new();
        let entry = format!(r#"[{{"tx_hash":"{GENESIS_COINBASE_TXID}","height":0,"fee":-0.5}}]"#);
        fake.always(Method::GetHistory, Answer::Result(entry));
        let client = fake.client().await.expect("the fake negotiates");
        let histories = client.histories(&[&script()]).await.expect("a history");
        assert_eq!(histories[0].as_ref().map(Vec::len).ok(), Some(1));
    }

    /// `ElectrumX` can list a transaction in the block that just took it and still in the mempool.
    #[tokio::test]
    async fn bug_a_transaction_listed_twice_counts_once_and_as_mined_if_it_is() {
        let fake = FakeElectrum::new();
        let client = fake.client().await.expect("the fake negotiates");
        let txid = GENESIS_COINBASE_TXID.parse().expect("a txid");
        for (heights, height) in [
            ([900_000, 0], Some(900_000)),
            ([-1, 900_000], Some(900_000)),
            ([900_000, 900_000], Some(900_000)),
            ([0, 0], None),
        ] {
            let listed = heights.map(|height| (GENESIS_COINBASE_TXID, height));
            fake.always(Method::GetHistory, listing(&listed));
            let histories = client.histories(&[&script()]).await.expect("a history");
            let history = histories[0].as_ref().expect("one script, one history");
            assert_eq!(*history, [HistoryEntry { txid, height }], "{heights:?}");
        }
    }

    fn listing(entries: &[(&str, i32)]) -> Answer {
        let row =
            |(txid, height): &(&str, i32)| format!(r#"{{"tx_hash":"{txid}","height":{height}}}"#);
        Answer::Result(format!("[{}]", entries.iter().map(row).collect::<Vec<_>>().join(",")))
    }

    /// The protocol's status is the SHA-256 of `txid:height:` for each entry in the server's order.
    fn status_of(entries: &[(&str, i32)]) -> String {
        let row = |(txid, height): &(&str, i32)| format!("{txid}:{height}:");
        let preimage: String = entries.iter().map(row).collect();
        quoted(&sha256::Hash::hash(preimage.as_bytes()).to_string())
    }

    #[tokio::test]
    async fn bug_a_history_whose_status_has_not_changed_is_not_asked_for_again() {
        let fake = FakeElectrum::new();
        let client = fake.client().await.expect("the fake negotiates");
        let asked = async |entries: &[(&str, i32)], status: &str| {
            fake.always(Method::GetHistory, listing(entries));
            fake.always(Method::ScripthashSubscribe, Answer::Result(status.to_owned()));
            fake.forget_calls();
            let histories = client.histories(&[&script()]).await.expect("a history");
            assert_eq!(histories[0].as_ref().map(Vec::len).ok(), Some(entries.len()));
            fake.calls_to(Method::GetHistory).len()
        };
        let mined = (GENESIS_COINBASE_TXID, 900_000);
        let waiting = (LITECOIN_HOGEX_TXID, -1);
        let one = status_of(&[mined]);
        assert_eq!(asked(&[mined], &one).await, 1, "nothing is known yet");
        assert_eq!(asked(&[mined], &one).await, 0);
        let both = status_of(&[mined, waiting]);
        assert_eq!(asked(&[mined, waiting], &both).await, 1, "something changed");
        assert_eq!(asked(&[mined, waiting], &both).await, 0);
        assert_eq!(asked(&[], "null").await, 1);
        assert_eq!(asked(&[], "null").await, 0);

        // It changed between the two answers, or the server is confused.
        for _ in 0..2 {
            assert_eq!(asked(&[mined, waiting], &one).await, 1);
        }
        let refused = r#"null,"error":{"code":1,"message":"subscription limit reached"}"#;
        for _ in 0..2 {
            assert_eq!(asked(&[mined], refused).await, 1, "without a status it has to ask");
        }

        assert_eq!(asked(&[mined], &one).await, 0, "the last answer already hashed to it");
        fake.on(Method::ScripthashSubscribe, Answer::HangUp);
        assert_eq!(asked(&[mined], &one).await, 1, "a new socket can be another server");
    }

    fn listening(entries: &[(&str, i32)], status: String) -> FakeElectrum {
        let fake = FakeElectrum::new();
        fake.always(Method::HeadersSubscribe, Answer::Result(raw(BLOCK_HEADER, "/tip")));
        fake.always(Method::ScripthashSubscribe, Answer::Result(status));
        fake.always(Method::GetHistory, listing(entries));
        fake
    }

    #[tokio::test]
    async fn the_first_histories_on_a_connection_are_read_without_their_statuses() {
        let mined = [(GENESIS_COINBASE_TXID, 900_000)];
        for is_watched in [false, true] {
            let fake = listening(&mined, status_of(&mined));
            let client = fake.client().await.expect("the fake negotiates");
            if is_watched {
                client.watch(&[&script()]).await.expect("a fresh registration resolves");
            }
            for (statuses, histories) in [(0, 1), (1, 0)] {
                fake.forget_calls();
                client.histories(&[&script()]).await.expect("a history");
                assert_eq!(fake.calls_to(Method::ScripthashSubscribe).len(), statuses);
                assert_eq!(fake.calls_to(Method::GetHistory).len(), histories);
            }
        }
    }

    /// A payment that came between the two would go unnoticed.
    #[tokio::test]
    async fn an_address_added_to_a_connection_is_subscribed_before_its_history_is_read() {
        let (first, added) = (script(), ScriptBuf::from_bytes(vec![7; 22]));
        let call = |method: Method, script: &Script| Call {
            method,
            params: format!("[\"{}\"]", script_hash(script)),
        };
        for is_first_known in [true, false] {
            let fake = listening(&[], "null".to_owned());
            let client = fake.client().await.expect("the fake negotiates");
            if is_first_known {
                client.histories(&[&first]).await.expect("a history");
            } else {
                client.watch(&[&first]).await.expect("a fresh registration resolves");
            }
            fake.forget_calls();
            client.histories(&[&first, &added]).await.expect("two histories");

            let subscribed =
                [&first, &added].map(|script| call(Method::ScripthashSubscribe, script));
            let unread = if is_first_known { vec![&added] } else { vec![&first, &added] };
            let read = unread.into_iter().map(|script| call(Method::GetHistory, script));
            assert_eq!(fake.calls(), subscribed.into_iter().chain(read).collect::<Vec<Call>>());
        }
    }

    #[tokio::test]
    async fn unspent_outputs_decode_into_outpoints_values_and_heights() {
        let fake = FakeElectrum::new();
        fake.always(Method::ListUnspent, Answer::Result(raw(LISTUNSPENT, "/result")));
        let client = fake.client().await.expect("the fake negotiates");
        let answered = client.unspents(&[&script()]).await.expect("unspents");
        let unspents = answered[0].as_ref().expect("one script, one list");
        let want = vector(LISTUNSPENT);

        let outpoints: Vec<String> =
            unspents.iter().map(|unspent| unspent.outpoint.to_string()).collect();
        assert_eq!(outpoints, strings_at(&want, "/expect/outpoints"));
        let values: Vec<serde_json::Value> =
            unspents.iter().map(|unspent| unspent.value.to_sat().into()).collect();
        assert_eq!(values, rows(&want, "/expect/values"));
        let heights: Vec<serde_json::Value> =
            unspents.iter().map(|unspent| unspent.height.into()).collect();
        assert_eq!(heights, rows(&want, "/expect/heights"));
    }
}

mod headers {
    use super::*;

    #[tokio::test]
    async fn the_tip_decodes_into_its_height_and_time() {
        let fake = FakeElectrum::new();
        fake.always(Method::HeadersSubscribe, Answer::Result(raw(BLOCK_HEADER, "/tip")));
        let client = fake.client().await.expect("the fake negotiates");
        let mined = Tip { height: 1, unix_seconds: 1_231_469_665 };
        assert_eq!(client.tip().await.expect("a tip"), mined);
    }

    #[tokio::test]
    async fn a_tip_whose_header_does_not_decode_is_refused() {
        let fake = FakeElectrum::new();
        fake.always(
            Method::HeadersSubscribe,
            Answer::Result(r#"{"height":1,"hex":"0100"}"#.to_owned()),
        );
        let client = fake.client().await.expect("the fake negotiates");
        let error = client.tip().await.expect_err("a refusal");
        assert!(
            matches!(error, ElectrumError::Protocol { method: Method::HeadersSubscribe, .. }),
            "{error}"
        );
    }

    #[tokio::test]
    async fn a_batch_of_headers_keeps_the_order_it_asked_for() {
        let fake = FakeElectrum::new();
        fake.always(
            Method::BlockHeader,
            Answer::Each(vec![quoted(&header_hex(0)), quoted(&header_hex(1))]),
        );
        let client = fake.client().await.expect("the fake negotiates");
        let headers = client.block_headers(&[0, 1]).await.expect("two headers");
        let hashes: Vec<String> =
            headers.iter().map(|header| header.block_hash().to_string()).collect();
        assert_eq!(hashes, vec![header_hash(0), header_hash(1)]);
    }

    #[tokio::test]
    async fn consecutive_headers_that_do_not_chain_are_refused() {
        let fake = FakeElectrum::new();
        fake.serves_bitcoin();
        fake.always(
            Method::BlockHeader,
            Answer::Each(vec![quoted(&header_hex(1)), quoted(&header_hex(0))]),
        );
        let client = fake.client().await.expect("the fake negotiates");
        let error = client.block_headers(&[0, 1]).await.expect_err("a refusal");
        assert!(
            matches!(
                error,
                ElectrumError::Protocol {
                    method: Method::BlockHeader,
                    detail: "two consecutive headers do not chain",
                    ..
                }
            ),
            "{error}"
        );
    }

    #[tokio::test]
    async fn a_header_that_is_not_eighty_bytes_is_refused() {
        let fake = FakeElectrum::new();
        let client = fake.client().await.expect("the fake negotiates");
        client.verify_identity().await.expect("the socket is proved");
        for header in ["", "0100", "zz", &"00".repeat(79), &"00".repeat(81)] {
            fake.always(Method::BlockHeader, Answer::Result(quoted(header)));
            let error = client.block_headers(&[0]).await.expect_err("a refusal");
            assert!(
                matches!(
                    error,
                    ElectrumError::Protocol {
                        method: Method::BlockHeader,
                        detail: "a header is not eighty bytes of hex and the chain's own framing",
                        ..
                    }
                ),
                "{header}: {error}"
            );
        }
    }
}

mod txs {
    use super::*;

    #[tokio::test]
    async fn a_transaction_decodes_and_keeps_its_id() {
        let fake = FakeElectrum::new();
        fake.always(Method::GetTransaction, Answer::Result(quoted(GENESIS_COINBASE)));
        let client = fake.client().await.expect("the fake negotiates");
        let txid: Txid = GENESIS_COINBASE_TXID.parse().expect("a txid");
        let fetched = client.txs(&[txid]).await.expect("one transaction");
        let tx = fetched[0].as_ref().expect("one txid, one transaction");
        assert_eq!(tx.compute_txid(), txid);
    }

    #[tokio::test]
    async fn a_transaction_that_is_not_the_one_asked_for_is_refused() {
        let fake = FakeElectrum::new();
        fake.always(Method::GetTransaction, Answer::Result(quoted(GENESIS_COINBASE)));
        let client = fake.client().await.expect("the fake negotiates");
        let other: Txid = "0000000000000000000000000000000000000000000000000000000000000001"
            .parse()
            .expect("a txid");
        let error = client.txs(&[other]).await.expect_err("a refusal");
        assert!(
            matches!(
                error,
                ElectrumError::Protocol {
                    method: Method::GetTransaction,
                    detail: "the server answered with a different transaction",
                    ..
                }
            ),
            "{error}"
        );
    }

    #[tokio::test]
    async fn a_broadcast_the_server_accepts_returns_the_id_we_computed() {
        let fake = FakeElectrum::new();
        fake.always(Method::Broadcast, Answer::Result(quoted(GENESIS_COINBASE_TXID)));
        let client = fake.client().await.expect("the fake negotiates");
        let tx = genesis_coinbase();
        let txid = client.broadcast(&tx).await.expect("the broadcast lands");
        assert_eq!(txid.to_string(), GENESIS_COINBASE_TXID);
    }

    #[tokio::test]
    async fn a_broadcast_answered_with_a_different_id_is_refused() {
        let fake = FakeElectrum::new();
        fake.always(
            Method::Broadcast,
            Answer::Result(quoted(
                "0000000000000000000000000000000000000000000000000000000000000001",
            )),
        );
        let client = fake.client().await.expect("the fake negotiates");
        let error = client.broadcast(&genesis_coinbase()).await.expect_err("the answer is refused");
        assert!(
            matches!(
                error,
                ElectrumError::Protocol {
                    method: Method::Broadcast,
                    detail: "the server answered with a different transaction id",
                    ..
                }
            ),
            "{error}"
        );
    }

    #[tokio::test]
    async fn a_litecoin_hogex_decodes_and_keeps_its_id() {
        let fake = FakeElectrum::new();
        fake.always(Method::GetTransaction, Answer::Result(quoted(LITECOIN_HOGEX)));
        let client = fake.client().await.expect("the fake negotiates");
        let txid: Txid = LITECOIN_HOGEX_TXID.parse().expect("a txid");
        let fetched = client.txs(&[txid]).await.expect("a HogEx is a transaction");
        let tx = fetched[0].as_ref().expect("one txid, one transaction");
        assert_eq!(tx.compute_txid(), txid);
        assert_eq!((tx.input.len(), tx.output.len()), (2, 1));
    }

    /// Litecoin Core's `SerializeTransaction` puts the MWEB body of a transaction that waits in the
    /// mempool before the lock time.
    #[tokio::test]
    async fn bug_an_unconfirmed_litecoin_peg_in_decodes_and_keeps_its_id() {
        let head = "02000000";
        let input = format!("01{}0000000000fdffffff", "11".repeat(32));
        let peg_in = format!("00e1f50500000000225920{}", "22".repeat(32));
        let change = format!("80f0fa0200000000160014{}", "33".repeat(20));
        let witness = format!("0248{}2102{}", "44".repeat(72), "55".repeat(32));
        let every_byte = hex::encode((0..=u8::MAX).collect::<Vec<u8>>());
        let served =
            |body: &str| format!("{head}0009{input}02{peg_in}{change}{witness}{body}40ac2700");
        let txid: Txid = "8592423a6a8849bd05e526d443bebdc4b433e1db0575d37c89ca282ba79ee3dc"
            .parse()
            .expect("a txid");
        let fake = FakeElectrum::new();
        let client = fake.client().await.expect("the fake negotiates");
        for body in [format!("01{every_byte}"), "01".to_owned()] {
            fake.always(Method::GetTransaction, Answer::Result(quoted(&served(&body))));
            let fetched = client.txs(&[txid]).await.expect("a peg-in is a transaction");
            let tx = fetched[0].as_ref().expect("one txid, one transaction");
            assert_eq!(tx.compute_txid(), txid);
            assert_eq!(tx.output.len(), 2);
            assert_eq!(tx.input[0].witness.len(), 2);
            assert_eq!(tx.lock_time.to_consensus_u32(), 2_600_000);
        }

        fake.always(Method::GetTransaction, Answer::Result(quoted(&served(""))));
        let fetched = client.txs(&[txid]).await.expect("one answer");
        assert!(fetched[0].is_err(), "the flag promises at least one byte");
    }
}
