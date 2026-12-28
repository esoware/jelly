use bitcoin::consensus::encode::serialize_hex;
use bitcoin::hashes::{Hash as _, sha256d};
use bitcoin::{CompactTarget, OutPoint, Transaction, TxIn, Txid};
use jelly_electrum::{
    BlockProof, ElectrumChain, ElectrumClient, ElectrumError, Method, OldBlocks,
    test_util::{ANYTHING_ELSE, Answer, FakeBlocks, FakeElectrum, bitcoin_chain},
};
use jelly_net::NetError;

use crate::common::{quoted, tx};

/// The last block the compiled root covers.
const CHECKPOINT: u32 = 5;
const OLD: u32 = 3;
const NEW: u32 = 8;

fn txid(seed: u8) -> Txid {
    Txid::from_byte_array([seed; 32])
}

/// Block [`OLD`] holds 1 to 3 and block [`NEW`] holds 4 to 10.
fn blocks() -> FakeBlocks {
    let old: Vec<Txid> = (1..=3).map(txid).collect();
    let new: Vec<Txid> = (4..=10).map(txid).collect();
    let filled = FakeBlocks::up_to(OLD - 1).mined(OLD, 1_600_000_100, &old);
    (OLD + 1..NEW)
        .fold(filled, |blocks, height| blocks.mined(height, 1_600_000_200, &[txid(200)]))
        .mined(NEW, 1_600_000_300, &new)
}

async fn client(fake: &FakeElectrum, proof: BlockProof) -> ElectrumClient {
    let chain = ElectrumChain { block_proof: Some(proof), ..bitcoin_chain() };
    fake.client_expecting(chain).await.expect("the fake negotiates")
}

const fn is_blamed(error: &ElectrumError) -> bool {
    matches!(error, ElectrumError::Protocol { .. })
}

#[tokio::test]
async fn a_transaction_is_mined_once_its_branch_leads_to_a_real_header() {
    let blocks = blocks();
    let fake = FakeElectrum::new();
    blocks.serve(&fake, Some(CHECKPOINT));
    let client = client(&fake, blocks.proof(CHECKPOINT)).await;
    let mined: Vec<(Txid, u32)> = (1..=10)
        .map(|seed| (txid(seed), if seed <= 3 { OLD } else { NEW }))
        .chain([(txid(4), OLD), (txid(99), NEW)])
        .collect();
    let headers = client.inclusions(&mined, OldBlocks::Proven).await.expect("honest answers");
    for (&(txid, height), header) in mined.iter().zip(&headers).take(10) {
        assert_eq!(*header, Some(blocks.header(height)), "{txid} in {height}");
    }
    assert_eq!(headers[10..], [None, None], "the server says they are not in there");
    assert!(client.inclusions(&[], OldBlocks::Proven).await.expect("nothing to ask").is_empty());
}

#[tokio::test]
async fn a_chain_without_a_proof_takes_the_servers_word() {
    let blocks = blocks().forging(NEW, |header| header.bits = CompactTarget::from_consensus(0));
    let fake = FakeElectrum::new();
    blocks.serve(&fake, None);
    let client = fake.client().await.expect("the fake negotiates");
    let mined = [(txid(99), NEW), (txid(1), OLD), (txid(5), NEW)];
    let headers = client.inclusions(&mined, OldBlocks::Proven).await.expect("two headers");
    let expected = [NEW, OLD, NEW].map(|height| Some(blocks.header(height)));
    assert_eq!(headers, expected);
    assert!(!fake.has_been_called(Method::GetMerkle));
}

/// Every header here is one that a server can write for free.
#[tokio::test]
async fn a_header_that_took_no_work_fails_the_server() {
    let honest = blocks();
    let proof = honest.proof(CHECKPOINT);
    let harder = BlockProof { max_target: CompactTarget::from_consensus(0x1f7f_ffff), ..proof };
    let without_work = |height| {
        honest.clone().forging(height, |header| {
            while header.validate_pow(header.target()).is_ok() {
                header.nonce += 1;
            }
        })
    };
    for (what, blocks, proof, mined) in [
        ("a hash above its target", without_work(NEW), proof, (txid(4), NEW)),
        ("a target easier than the chain's", honest.clone(), harder, (txid(4), NEW)),
        (
            "an old block with work of its own",
            honest.clone().mined(OLD, 1_700_000_000, &[txid(1), txid(66)]),
            proof,
            (txid(66), OLD),
        ),
        (
            "an old block of another chain",
            honest.clone(),
            FakeBlocks::up_to(6).proof(5),
            (txid(1), OLD),
        ),
    ] {
        let fake = FakeElectrum::new();
        blocks.serve(&fake, Some(CHECKPOINT));
        let client = client(&fake, proof).await;
        for old_blocks in [OldBlocks::Proven, OldBlocks::Trusted] {
            let error = client.inclusions(&[mined], old_blocks).await.expect_err(what);
            assert!(is_blamed(&error), "{what}: {error}");
        }
    }
}

#[tokio::test]
async fn new_headers_in_a_row_have_to_chain() {
    let honest = blocks();
    let parted = honest.clone().mined(NEW - 1, 1_600_000_999, &[txid(200), txid(201)]);
    let fake = FakeElectrum::new();
    parted.serve(&fake, Some(CHECKPOINT));
    let client = client(&fake, honest.proof(CHECKPOINT)).await;
    let mined = [(txid(200), NEW - 1), (txid(4), NEW)];
    let error = client.inclusions(&mined, OldBlocks::Proven).await.expect_err("a refusal");
    assert!(is_blamed(&error), "{error}");
    client.inclusions(&mined[..1], OldBlocks::Proven).await.expect("either alone is real");
}

#[tokio::test]
async fn a_branch_that_leads_elsewhere_fails_the_server() {
    let blocks = blocks();
    let fake = FakeElectrum::new();
    blocks.serve(&fake, Some(CHECKPOINT));
    let client = client(&fake, blocks.proof(CHECKPOINT)).await;
    let asked = async |answer: String| {
        let answers = [(ANYTHING_ELSE.to_owned(), answer)];
        fake.always(Method::GetMerkle, Answer::Keyed(answers.into()));
        client.inclusions(&[(txid(66), NEW)], OldBlocks::Proven).await
    };
    let node = txid(7);
    for answer in [
        format!(r#"{{"block_height":{NEW},"pos":0,"merkle":[]}}"#),
        format!(r#"{{"block_height":{NEW},"pos":1,"merkle":["{node}","{node}","{node}"]}}"#),
        format!(r#"{{"block_height":{NEW},"pos":1,"merkle":["{}"]}}"#, txid(66)),
        format!(r#"{{"block_height":{NEW},"pos":9,"merkle":["{node}"]}}"#),
    ] {
        let error = asked(answer.clone()).await.expect_err("no block holds it");
        assert!(is_blamed(&error), "{answer}: {error}");
    }
    // A reorganization between two answers moves a transaction, and that is no lie.
    let elsewhere = format!(r#"{{"block_height":{OLD},"pos":0,"merkle":[]}}"#);
    assert_eq!(asked(elsewhere).await.expect("an answer"), [None]);
}

/// romanz/electrs takes only a height. Another server could ignore the second one.
#[tokio::test]
async fn a_server_that_cannot_prove_old_blocks_is_believed_only_when_the_user_chose_it() {
    let blocks = blocks();
    let header = quoted(&serialize_hex(&blocks.header(OLD)));
    for ignores_it in [false, true] {
        let fake = FakeElectrum::new();
        blocks.serve(&fake, None);
        let client = client(&fake, blocks.proof(CHECKPOINT)).await;
        let mined = [(txid(1), OLD), (txid(4), NEW)];
        client.inclusions(&mined[1..], OldBlocks::Proven).await.expect("a new block needs neither");
        if ignores_it {
            let answers = [(ANYTHING_ELSE.to_owned(), header.clone())];
            fake.always(Method::BlockHeader, Answer::Keyed(answers.into()));
        }
        let old = &mined[..1];
        let error = client.inclusions(old, OldBlocks::Proven).await.expect_err("no proof");
        assert!(matches!(error, ElectrumError::Net(NetError::PassedOver { .. })), "{error}");
        let headers = client.inclusions(old, OldBlocks::Trusted).await.expect("it is believed");
        assert_eq!(headers, [Some(blocks.header(OLD))]);

        let error = client.inclusions(&[(txid(4), OLD)], OldBlocks::Trusted).await;
        assert_eq!(error.expect("an answer"), [None], "the branch still has to lead there");
    }
}

/// Electrum's vectors for CVE-2017-12842. The halves of this transaction read as txids.
const SHORT_TX: &str = "0200000001cb659c5528311901a7aada7db817bd6e3ce2f05d1c62c385b7caadb65fac75201234000000fabcdefa01abcd1234010000000405060708fabcdefa";

fn coinbase() -> Transaction {
    let first = TxIn { previous_output: OutPoint::null(), ..TxIn::default() };
    Transaction { input: vec![first], ..tx() }
}

#[tokio::test]
async fn txids_that_happen_to_read_as_a_transaction_count_once_the_tree_says_how_deep_it_is() {
    let bytes = hex::decode(SHORT_TX).expect("hex");
    let half = |range| Txid::from_slice(&bytes[range]).expect("32 bytes");
    let (left, right) = (half(0..32), half(32..64));
    let first = coinbase();
    let first_txid = first.compute_txid();

    let by_chance = [first_txid, txid(1), left, right];
    let short = Txid::from_raw_hash(sha256d::Hash::hash(&bytes));
    let attacked = [first_txid, txid(1), txid(1), short];
    for (txids, is_real) in [(by_chance, true), (attacked, false)] {
        let blocks = blocks().mined(NEW + 1, 1_600_000_400, &txids);
        let fake = FakeElectrum::new();
        blocks.serve(&fake, Some(CHECKPOINT));
        if !is_real {
            // One level deeper than the tree goes, under the short transaction.
            let [sibling, above] = [
                txid(1).to_raw_hash(),
                sha256d::Hash::hash(
                    &[first_txid.to_byte_array(), txid(1).to_byte_array()].concat(),
                ),
            ];
            let answer = format!(
                r#"{{"block_height":{},"pos":7,"merkle":["{left}","{sibling}","{above}"]}}"#,
                NEW + 1
            );
            let answers = [(ANYTHING_ELSE.to_owned(), answer)];
            fake.always(Method::GetMerkle, Answer::Keyed(answers.into()));
        }
        let client = client(&fake, blocks.proof(CHECKPOINT)).await;
        let mined = [(right, NEW + 1)];
        let unknown = client.inclusions(&mined, OldBlocks::Proven).await.expect("an answer");
        assert_eq!(unknown, [None], "the server doesn't say what the block starts with");

        fake.always(Method::TxidFromPosition, Answer::Result(blocks.first_of(NEW + 1)));
        fake.always(Method::GetTransaction, Answer::Result(quoted(&serialize_hex(&first))));
        let read = client.inclusions(&mined, OldBlocks::Proven).await;
        if is_real {
            assert_eq!(read.expect("a real block"), [Some(blocks.header(NEW + 1))]);
        } else {
            assert!(is_blamed(&read.expect_err("no such transaction")));
        }
    }
}
