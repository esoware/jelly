use std::collections::BTreeMap;

use bitcoin::{ScriptBuf, Transaction};
use jelly_core::{ScriptKind, test_util::search_for};
use jelly_electrum::{
    Method,
    test_util::{Answer, FakeBlocks, script_hash},
};
use jelly_utxo::{
    UtxoParams,
    test_util::{
        BLOCK_UNIX_SECONDS, MINED_AT, TIP, TestKey, test_key, tx_paying, tx_spending, with_tokens,
    },
};

use crate::blocks::{holding, proven_by};
use crate::common::{
    BITCOIN, BITCOIN_CASH, Harness, REFUSED_HISTORY, ScriptLedger, Setup, TABLES, kind_of,
};

const PAID_SAT: u64 = 50_000;

fn keys(params: &UtxoParams, count: u8) -> Vec<TestKey> {
    (1..=count).map(|seed| test_key(params, kind_of(params), seed)).collect()
}

fn paying(key: &TestKey) -> Transaction {
    let stranger = tx_paying(&[(ScriptBuf::new(), PAID_SAT + 1_000)]);
    tx_spending(&stranger, 0, &[(key.script_pubkey(), PAID_SAT)])
}

/// The positions in `keys` of what a search finds.
async fn found(harness: &Harness, keys: &[TestKey]) -> Vec<usize> {
    let addresses: Vec<&str> = keys.iter().map(TestKey::address).collect();
    let (found, outcome) = search_for(&harness.adapter, harness.params.chain, &addresses).await;
    outcome.expect("a server answers");
    let position = |address: &String| addresses.iter().position(|asked| asked == address);
    let mut positions: Vec<usize> = found.iter().filter_map(position).collect();
    positions.sort_unstable();
    positions
}

#[tokio::test]
async fn an_address_that_was_ever_paid_is_found() {
    for params in TABLES {
        let harness = Harness::new(Setup::on(&params));
        let keys = keys(&params, 20);
        let [spent, waiting] = [&keys[3], &keys[19]];
        let payment = paying(spent);
        let spend = tx_spending(&payment, 0, &[(ScriptBuf::new(), 1_000)]);
        ScriptLedger::new()
            .confirmed(&payment, MINED_AT, &[spent])
            .confirmed(&spend, MINED_AT + 1, &[spent])
            .pending(&paying(waiting), &[waiting])
            .serve(&harness, &keys.iter().collect::<Vec<_>>());
        assert_eq!(found(&harness, &keys).await, [3, 19], "{}", params.chain);
        assert_eq!(harness.calls(Method::ScripthashSubscribe), 0, "nobody watches them");
    }
}

/// Bitcoin Cash sorts a block by txid, so what spends a coin can come before what made it.
#[tokio::test]
async fn an_address_whose_history_starts_with_what_it_spent_is_found() {
    let harness = Harness::new(Setup::on(&BITCOIN_CASH));
    let keys = keys(&BITCOIN_CASH, 1);
    let stranger = tx_paying(&[(ScriptBuf::new(), PAID_SAT)]);
    let payment = tx_spending(&stranger, 0, &[(with_tokens(&keys[0].script_pubkey()), 1_000)]);
    let spend = tx_spending(&payment, 0, &[(ScriptBuf::new(), 600)]);
    ScriptLedger::new()
        .confirmed(&spend, MINED_AT, &[&keys[0]])
        .confirmed(&payment, MINED_AT, &[&keys[0]])
        .serve(&harness, &[&keys[0]]);
    assert_eq!(found(&harness, &keys).await, [0]);
}

#[tokio::test]
async fn a_history_no_server_returns_for_its_length_counts_as_used() {
    let harness = Harness::new(Setup { other_servers: 1, ..Setup::on(&BITCOIN) });
    let keys = keys(&BITCOIN, 3);
    let payment = paying(&keys[2]);
    for chain in harness.servers() {
        ScriptLedger::new()
            .confirmed(&payment, MINED_AT, &[&keys[2]])
            .serve_on(chain, &keys.iter().collect::<Vec<_>>());
    }
    let refusing = |is_refused: bool| {
        let listed = format!(r#"[{{"tx_hash":"{}","height":{MINED_AT}}}]"#, payment.compute_txid());
        let first = if is_refused { REFUSED_HISTORY } else { "[]" };
        Answer::Keyed(BTreeMap::from([
            (script_hash(&keys[0].script_pubkey()), first.to_owned()),
            (script_hash(&keys[1].script_pubkey()), "[]".to_owned()),
            (script_hash(&keys[2].script_pubkey()), listed),
        ]))
    };
    harness.chain.server.always(Method::GetHistory, refusing(true));
    harness.others[0].server.always(Method::GetHistory, refusing(false));
    assert_eq!(found(&harness, &keys).await, [2], "the other server serves it, and it is empty");
    harness.others[0].server.always(Method::GetHistory, refusing(true));
    assert_eq!(found(&harness, &keys).await, [0, 2]);
}

/// The first server lists real transactions, which pay somebody else.
#[tokio::test]
async fn an_address_is_never_used_because_one_server_says_so() {
    for other_servers in [0, 1] {
        let harness = Harness::new(Setup { other_servers, ..Setup::on(&BITCOIN) });
        let keys = keys(&BITCOIN, 20);
        let all: Vec<&TestKey> = keys.iter().collect();
        let real = paying(&keys[4]);
        ScriptLedger::new().confirmed(&real, MINED_AT, &all).serve(&harness, &all);
        for other in &harness.others {
            ScriptLedger::new().confirmed(&real, MINED_AT, &[&keys[4]]).serve_on(other, &all);
        }
        assert_eq!(found(&harness, &keys).await, [4], "with {other_servers} others");
    }
}

/// Nothing proves a transaction that no block holds.
#[tokio::test]
async fn an_unconfirmed_payment_takes_the_word_of_two_servers() {
    for (is_known_elsewhere, expected) in [(true, vec![0]), (false, vec![])] {
        let harness = Harness::new(Setup { other_servers: 1, ..Setup::on(&BITCOIN) });
        let keys = keys(&BITCOIN, 1);
        let payment = paying(&keys[0]);
        ScriptLedger::new().pending(&payment, &[&keys[0]]).serve(&harness, &[&keys[0]]);
        let mut other = ScriptLedger::new();
        if is_known_elsewhere {
            other = other.known(&payment);
        }
        other.serve_on(&harness.others[0], &[&keys[0]]);
        assert_eq!(found(&harness, &keys).await, expected);
    }
}

#[tokio::test]
async fn a_payment_no_block_shows_leaves_its_address_unused() {
    let key = test_key(&BITCOIN, ScriptKind::P2wpkh, 1);
    let payment = paying(&key);
    let mined = holding(&[(&payment, 20, BLOCK_UNIX_SECONDS)]);
    for (blocks, expected) in [(mined, vec![0]), (FakeBlocks::up_to(22), vec![])] {
        let harness = Harness::new(Setup::on(&proven_by(&blocks)));
        ScriptLedger::new().confirmed(&payment, 20, &[&key]).serve(&harness, &[&key]);
        harness.chain.tip(22, BLOCK_UNIX_SECONDS);
        blocks.serve(&harness.chain.server, Some(5));
        let keys = [test_key(&BITCOIN, ScriptKind::P2wpkh, 1)];
        assert_eq!(found(&harness, &keys).await, expected);
    }
}

/// A server that stopped long ago doesn't know what was paid since.
#[tokio::test]
async fn a_server_whose_newest_block_is_old_is_asked_last() {
    let harness = Harness::new(Setup { other_servers: 1, ..Setup::on(&BITCOIN) });
    let keys = keys(&BITCOIN, 2);
    let all: Vec<&TestKey> = keys.iter().collect();
    ScriptLedger::new().serve(&harness, &all);
    harness.chain.tip(TIP - 100, BLOCK_UNIX_SECONDS - 60_000);
    ScriptLedger::new()
        .confirmed(&paying(&keys[1]), MINED_AT, &[&keys[1]])
        .serve_on(&harness.others[0], &all);
    assert_eq!(found(&harness, &keys).await, [1]);
}
