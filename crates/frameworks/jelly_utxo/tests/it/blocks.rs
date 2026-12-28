//! A payment counts as mined once a server shows the block that holds it.

use std::sync::Arc;

use bitcoin::hashes::Hash as _;
use bitcoin::{ScriptBuf, Transaction, Txid};
use jelly_core::{
    Amount, ChainAdapter as _, CursorBytes, CursorScope, CursorStore as _, ScriptKind, TxOutcome,
    TxRecord,
    test_util::{MemoryCursorStore, balances, records},
};
use jelly_electrum::{
    Method, OldBlocks,
    test_util::{ANYTHING_ELSE, Answer, EASIEST_TARGET, FakeBlocks, FakeElectrum},
};
use jelly_net::EndpointOrigin;
use jelly_utxo::{
    BlockProof, UtxoParams,
    test_util::{BLOCK_UNIX_SECONDS, tx_paying, tx_spending, units},
};
use serde_json::Value;

use crate::common::{
    BITCOIN, Harness, Ledger, Setup, Wallet, checkpoint_header, genesis_header, quoted, text,
};

const FUNDING_SAT: u64 = 200_000;
/// The last block under the root.
const CHECKPOINT: u32 = 5;
const OLD: u32 = 3;
const NEW: u32 = 20;
const TIP: u32 = 22;

fn wallet() -> Wallet {
    Wallet::new(&BITCOIN, ScriptKind::P2wpkh, &[FUNDING_SAT])
}

/// A block's time says which block it is.
pub(crate) fn holding(mined: &[(&Transaction, u32, u32)]) -> FakeBlocks {
    mined.iter().fold(FakeBlocks::up_to(TIP), |blocks, (tx, height, unix_seconds)| {
        blocks.mined(*height, *unix_seconds, &[Txid::all_zeros(), tx.compute_txid()])
    })
}

/// Only the blocks up to [`CHECKPOINT`] have to be the ones served later.
pub(crate) fn proven_by(blocks: &FakeBlocks) -> UtxoParams {
    let mut root = blocks.proof(CHECKPOINT).root.to_byte_array();
    root.reverse();
    let block_proof =
        BlockProof { height: CHECKPOINT, root, max_target: EASIEST_TARGET, has_short_txs: true };
    UtxoParams { block_proof: Some(block_proof), checkpoint: None, ..BITCOIN }
}

fn listing(wallet: &Wallet, height: u32) -> Ledger {
    Ledger::new().known(&wallet.funding).confirmed(&wallet.payment, height).unspent(
        &wallet.payment,
        0,
        FUNDING_SAT,
        height,
    )
}

fn serve(harness: &Harness, index: usize, ledger: &Ledger, blocks: &FakeBlocks) {
    let chain = harness.servers().nth(index).expect("a server");
    ledger.serve_on(chain);
    chain.tip(TIP, BLOCK_UNIX_SECONDS);
    blocks.serve(&chain.server, Some(CHECKPOINT));
}

struct Seen {
    records: Vec<TxRecord>,
    balance: Option<Amount>,
    is_complete: bool,
}

async fn pass(harness: &Harness) -> Seen {
    let progress = harness.sync().await.expect("a server answers");
    let emitted = harness.drain();
    Seen {
        records: records(&emitted),
        balance: balances(&emitted).last().map(|(_, _, balance)| *balance),
        is_complete: progress.is_history_complete,
    }
}

impl Seen {
    fn heights(&self) -> Vec<Option<u64>> {
        self.records.iter().map(|record| record.height.value()).collect()
    }
}

async fn can_spend(harness: &Harness, wallet: &Wallet) -> bool {
    let request = harness.request(wallet.theirs.address(), 50_000, "2");
    match harness.adapter.build_tx(&request).await {
        Ok(unsigned) => {
            let tracker = harness.adapter.pending_tracker().expect("the adapter tracks sends");
            tracker.discard(&unsigned).await.expect("the claim goes");
            true
        }
        Err(_) => false,
    }
}

#[tokio::test]
async fn a_payment_in_a_real_block_is_confirmed_at_that_blocks_time() {
    for height in [OLD, NEW] {
        let wallet = wallet();
        let blocks = holding(&[(&wallet.payment, height, 1_650_000_000)]);
        let harness = Harness::new(Setup::on(&proven_by(&blocks)));
        serve(&harness, 0, &listing(&wallet, height), &blocks);
        harness.watch(&[wallet.address()]).await.unwrap();
        let seen = pass(&harness).await;
        assert!(seen.is_complete);
        assert_eq!(seen.heights(), [Some(u64::from(height))]);
        assert_eq!(seen.records[0].timestamp, Some(1_650_000_000));
        assert!(can_spend(&harness, &wallet).await);

        harness.forget_calls();
        assert!(pass(&harness).await.records.is_empty());
        assert_eq!(harness.calls(Method::GetMerkle), 0, "it is proven once");
    }
}

/// The first server makes the payment up, and with it a block and its header.
#[tokio::test(start_paused = true)]
async fn bug_a_payment_a_server_makes_up_is_never_confirmed() {
    for height in [OLD, NEW] {
        for has_proof in [false, true] {
            let wallet = wallet();
            let real = FakeBlocks::up_to(TIP);
            let harness = Harness::new(Setup { other_servers: 1, ..Setup::on(&proven_by(&real)) });
            let made_up = holding(&[(&wallet.payment, height, BLOCK_UNIX_SECONDS)]);
            let made_up = made_up.forging(height, |header| {
                while header.validate_pow(header.target()).is_ok() {
                    header.nonce += 1;
                }
            });
            let claimed = if has_proof { &made_up } else { &real };
            serve(&harness, 0, &listing(&wallet, height), claimed);
            serve(&harness, 1, &Ledger::new(), &real);
            let message = "No such mempool or blockchain transaction".to_owned();
            let unknown = Answer::Error { code: 2, message };
            harness.others[0].server.always(Method::GetTransaction, unknown);
            harness.watch(&[wallet.address()]).await.unwrap();

            let seen = pass(&harness).await;
            let shown = seen.heights();
            assert!(shown.iter().all(Option::is_none), "{height} {has_proof}: at most pending");
            assert!(!can_spend(&harness, &wallet).await, "{height} {has_proof}");

            // The honest server leads from now on, and the payment ends like any that vanished.
            let mut outcomes = Vec::new();
            for tip in TIP..=TIP + 6 {
                harness.others[0].tip(tip, BLOCK_UNIX_SECONDS);
                let seen = pass(&harness).await;
                assert_eq!(seen.balance, Some(Amount::ZERO), "{height} {has_proof} at {tip}");
                outcomes.extend(seen.records.iter().map(|record| record.outcome));
            }
            assert_eq!(outcomes, vec![TxOutcome::Replaced; shown.len()], "{height} {has_proof}");
        }
    }
}

/// With nobody else to ask, the wallet still never shows what the server can't show.
#[tokio::test]
async fn bug_the_only_server_cannot_confirm_a_payment_it_makes_up() {
    let wallet = wallet();
    let real = FakeBlocks::up_to(TIP);
    let harness = Harness::new(Setup::on(&proven_by(&real)));
    let elsewhere =
        FakeBlocks::up_to(TIP).mined(OLD, 1_650_000_000, &[wallet.payment.compute_txid()]);
    serve(&harness, 0, &listing(&wallet, OLD), &elsewhere);
    harness.watch(&[wallet.address()]).await.unwrap();
    harness.sync().await.expect_err("its old block is not of this chain");
    assert!(harness.records().is_empty());
}

/// As after a reorganization that one server has seen and the next has not.
#[tokio::test]
async fn a_payment_without_a_proof_waits_until_there_is_one() {
    let wallet = wallet();
    let blocks = holding(&[(&wallet.payment, NEW, 1_650_000_000)]);
    let harness = Harness::new(Setup::on(&proven_by(&blocks)));
    serve(&harness, 0, &listing(&wallet, NEW), &FakeBlocks::up_to(TIP));
    harness.watch(&[wallet.address()]).await.unwrap();
    let seen = pass(&harness).await;
    assert_eq!((seen.heights(), seen.balance), (vec![None], Some(units(FUNDING_SAT))));
    assert!(!can_spend(&harness, &wallet).await, "a stranger's payment has to confirm first");

    serve(&harness, 0, &listing(&wallet, NEW), &blocks);
    let seen = pass(&harness).await;
    assert_eq!(seen.heights(), [Some(u64::from(NEW))]);
    assert!(can_spend(&harness, &wallet).await);
}

#[tokio::test]
async fn a_height_nobody_can_show_never_takes_a_confirmation_back() {
    let wallet = wallet();
    let blocks = holding(&[(&wallet.payment, NEW, 1_650_000_000)]);
    let harness = Harness::new(Setup::on(&proven_by(&blocks)));
    serve(&harness, 0, &listing(&wallet, NEW), &blocks);
    harness.watch(&[wallet.address()]).await.unwrap();
    pass(&harness).await;

    serve(&harness, 0, &listing(&wallet, NEW + 1), &blocks);
    let seen = pass(&harness).await;
    assert!(seen.records.is_empty() && !seen.is_complete);
    assert_eq!(seen.balance, Some(units(FUNDING_SAT)));
    assert!(can_spend(&harness, &wallet).await);
}

/// romanz/electrs can't prove an old block, and many run it for themselves.
#[tokio::test]
async fn a_users_own_server_is_believed_about_old_blocks_and_a_shipped_one_is_not() {
    for (origin, is_believed) in [
        (EndpointOrigin::Default, false),
        (EndpointOrigin::User, true),
        (EndpointOrigin::Pinned, true),
    ] {
        let wallet = wallet();
        let blocks = holding(&[(&wallet.payment, OLD, 1_650_000_000)]);
        let harness = Harness::new(Setup { origin, ..Setup::on(&proven_by(&blocks)) });
        serve(&harness, 0, &listing(&wallet, OLD), &blocks);
        blocks.serve(&harness.chain.server, None);
        harness.watch(&[wallet.address()]).await.unwrap();
        let outcome = harness.sync().await;
        let heights: Vec<Option<u64>> =
            harness.records().iter().map(|record| record.height.value()).collect();
        if is_believed {
            assert!(outcome.unwrap().is_history_complete);
            assert_eq!(heights, [Some(u64::from(OLD))], "{origin:?}");
        } else {
            assert!(outcome.is_err() || heights == [None], "{origin:?}: {heights:?}");
        }
    }
}

/// The history doesn't change, so only the block says so.
#[tokio::test]
async fn bug_a_payment_mined_again_at_the_same_height_takes_its_new_blocks_time() {
    let wallet = wallet();
    let first = holding(&[(&wallet.payment, NEW, 1_650_000_000)]);
    let harness = Harness::new(Setup::on(&proven_by(&first)));
    serve(&harness, 0, &listing(&wallet, NEW), &first);
    harness.watch(&[wallet.address()]).await.unwrap();
    assert_eq!(pass(&harness).await.records[0].timestamp, Some(1_650_000_000));
    assert!(pass(&harness).await.records.is_empty());

    let second = holding(&[(&wallet.payment, NEW, 1_650_000_600)]);
    serve(&harness, 0, &listing(&wallet, NEW), &second);
    let seen = pass(&harness).await;
    let read: Vec<_> = seen.records.iter().map(|row| (row.height.value(), row.timestamp)).collect();
    assert_eq!(read, [(Some(u64::from(NEW)), Some(1_650_000_600))]);
    assert_eq!(seen.balance, Some(units(FUNDING_SAT)));
    assert!(pass(&harness).await.records.is_empty(), "once");

    let restarted = Harness::over(Setup::on(&harness.params), Arc::clone(&harness.cursors));
    serve(&restarted, 0, &listing(&wallet, NEW), &first);
    restarted.watch(&[wallet.address()]).await.unwrap();
    assert_eq!(pass(&restarted).await.records[0].timestamp, Some(1_650_000_000));
}

/// As long as an inner node of a block's tree, so a branch to it could be a branch to half of one.
#[tokio::test]
async fn a_transaction_of_64_bytes_never_counts_as_mined() {
    let wallet = wallet();
    let short = wallet.spending(&wallet.payment, 0, &[(ScriptBuf::from(vec![0x6a; 4]), 1_000)]);
    assert_eq!(short.base_size(), 64);
    let blocks =
        holding(&[(&wallet.payment, NEW - 1, 1_650_000_000), (&short, NEW, 1_650_000_600)]);
    for (has_short_txs, height) in [(true, None), (false, Some(u64::from(NEW)))] {
        let params = proven_by(&blocks);
        let block_proof = params.block_proof.map(|proof| BlockProof { has_short_txs, ..proof });
        let harness = Harness::new(Setup::on(&UtxoParams { block_proof, ..params }));
        let ledger = Ledger::new()
            .known(&wallet.funding)
            .confirmed(&wallet.payment, NEW - 1)
            .confirmed(&short, NEW);
        serve(&harness, 0, &ledger, &blocks);
        harness.watch(&[wallet.address()]).await.unwrap();
        let seen = pass(&harness).await;
        let txid = short.compute_txid().to_string();
        let record = seen.records.iter().find(|record| record.txid.value() == txid).unwrap();
        assert_eq!(record.height.value(), height, "{has_short_txs}");
    }
}

/// The coin list has heights of its own, which nothing proves.
#[tokio::test]
async fn a_coin_is_as_confirmed_as_the_history_says() {
    let wallet = wallet();
    let blocks = FakeBlocks::up_to(TIP);
    let harness = Harness::new(Setup::on(&proven_by(&blocks)));
    let ledger = Ledger::new().known(&wallet.funding).mempool(&wallet.payment).unspent(
        &wallet.payment,
        0,
        FUNDING_SAT,
        OLD,
    );
    serve(&harness, 0, &ledger, &blocks);
    harness.watch(&[wallet.address()]).await.unwrap();
    assert_eq!(pass(&harness).await.balance, Some(units(FUNDING_SAT)));
    assert!(!can_spend(&harness, &wallet).await);
}

/// What an older version read stays, or an update would ask for the proof of every payment at once.
#[tokio::test]
async fn an_upgrade_asks_for_no_proof_of_what_is_stored() {
    let file: Value =
        serde_json::from_str(include_str!("../vectors/released_cursors.json")).unwrap();
    let rows = file["0.5.0"].as_array().unwrap();
    let row = rows.iter().find(|row| row["name"] == "settled").unwrap();
    let cursors = Arc::new(MemoryCursorStore::new());
    let bytes = CursorBytes::new(hex::decode(text(row, "cursor")).unwrap());
    cursors.advance(CursorScope::Address(7), BITCOIN.scan_stream, bytes).await.unwrap();
    let harness = Harness::over(Setup::on(&jelly_bitcoin::PARAMS), cursors);
    let wallet = Wallet::new(&BITCOIN, ScriptKind::P2wpkh, &[500_000]);
    wallet.ledger().serve(&harness);
    harness.watch(&[wallet.address()]).await.unwrap();
    let seen = pass(&harness).await;
    assert!(seen.is_complete && seen.records.is_empty());
    assert_eq!(seen.balance, Some(units(500_000)));
    assert_eq!(harness.calls(Method::GetMerkle), 0);

    // What is new needs one, though.
    let funding = tx_paying(&[(wallet.theirs.script_pubkey(), 9_000)]);
    let new = tx_spending(&funding, 0, &[(wallet.ours.script_pubkey(), 8_000)]);
    let refused = r#"null,"error":{"code":1,"message":"not in the block"}"#.to_owned();
    let answers = Answer::Keyed([(ANYTHING_ELSE.to_owned(), refused)].into());
    harness.chain.server.always(Method::GetMerkle, answers);
    let height = 799_950;
    wallet.ledger().known(&funding).confirmed(&new, height).serve(&harness);
    let _ = harness.sync().await;
    assert!(harness.records().iter().all(|record| record.height.value().is_none()));
}

/// Mainnet blocks on both sides of each compiled root, against the tables the app ships.
#[tokio::test]
async fn the_shipped_proofs_accept_the_real_chain_and_nothing_beside_it() {
    let file: Value = serde_json::from_str(include_str!("../vectors/block_proofs.json")).unwrap();
    for (params, chain) in
        [(jelly_bitcoin::PARAMS, "bitcoin"), (jelly_bitcoin_cash::PARAMS, "bitcoin_cash")]
    {
        let proof = params.block_proof.unwrap();
        let rows = file[chain].as_array().unwrap();
        assert_eq!(rows.len(), 4);
        for row in rows {
            let height = u32::try_from(row["height"].as_u64().unwrap()).unwrap();
            let txid: Txid = text(row, "txid").parse().unwrap();
            let fake = FakeElectrum::new();
            let identity = [genesis_header(&params), checkpoint_header(&params).unwrap()];
            fake.on(Method::BlockHeader, Answer::Each(identity.map(|hex| quoted(&hex)).to_vec()));
            let header = text(row, "header");
            let answer = if height <= proof.height {
                format!(r#"{{"header":"{header}","branch":{}}}"#, row["branch"])
            } else {
                quoted(&header)
            };
            fake.always(Method::BlockHeader, Answer::Result(answer.clone()));
            let merkle = format!(
                r#"{{"block_height":{height},"pos":{},"merkle":{}}}"#,
                row["pos"], row["merkle"]
            );
            fake.always(Method::GetMerkle, Answer::Result(merkle));
            let client = fake.client_expecting(params.electrum_chain()).await.unwrap();
            let read = client.inclusions(&[(txid, height)], OldBlocks::Proven).await.unwrap();
            let read = read[0].expect("a real block").merkle_root;
            assert_eq!(header[72..136], hex::encode(read.to_byte_array()), "{chain} {height}");

            let other = Txid::from_byte_array([7; 32]);
            client.inclusions(&[(other, height)], OldBlocks::Proven).await.expect_err("not there");
            // One more second, which the root and the work both cover.
            let mut bytes = hex::decode(&header).unwrap();
            bytes[68] ^= 1;
            fake.always(
                Method::BlockHeader,
                Answer::Result(answer.replace(&header, &hex::encode(bytes))),
            );
            let changed = client.inclusions(&[(txid, height)], OldBlocks::Proven).await;
            changed.expect_err("no such block");
        }
    }
}

#[tokio::test]
async fn every_kind_of_server_the_app_ships_proves_an_old_block() {
    let file: Value = serde_json::from_str(include_str!("../vectors/block_proofs.json")).unwrap();
    let recorded = &file["servers"];
    let height = u32::try_from(recorded["height"].as_u64().unwrap()).unwrap();
    let txid: Txid = text(recorded, "txid").parse().unwrap();
    let params = jelly_bitcoin::PARAMS;
    let answers = recorded["answers"].as_array().unwrap();
    assert_eq!(answers.len(), 3, "Fulcrum, ElectrumX, and Blockstream's electrs");
    for server in answers {
        let fake = FakeElectrum::new();
        let identity = [genesis_header(&params), checkpoint_header(&params).unwrap()];
        fake.on(Method::BlockHeader, Answer::Each(identity.map(|hex| quoted(&hex)).to_vec()));
        fake.always(Method::BlockHeader, Answer::Result(server["header"].to_string()));
        let absent = format!(r#"null,"error":{}"#, server["absent"]["error"]);
        let merkles = [
            (format!(r#"["{txid}",{height}]"#), server["merkle"].to_string()),
            (ANYTHING_ELSE.to_owned(), absent),
        ];
        fake.always(Method::GetMerkle, Answer::Keyed(merkles.into()));
        let client = fake.client_expecting(params.electrum_chain()).await.unwrap();
        let mined = [(txid, height), (Txid::from_byte_array([7; 32]), height)];
        let read = client.inclusions(&mined, OldBlocks::Proven).await;
        let read = read.unwrap_or_else(|error| panic!("{}: {error}", server["software"]));
        assert!(read[0].is_some() && read[1].is_none(), "{}: {read:?}", server["software"]);
    }
}
