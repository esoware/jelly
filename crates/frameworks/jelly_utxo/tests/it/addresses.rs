use bitcoin::hashes::Hash as _;
use bitcoin::{ScriptBuf, WScriptHash};
use jelly_core::{Address, ChainAdapter as _, ChainError, ScriptKind, TxWarningKind};
use jelly_electrum::{
    Method,
    test_util::{Answer, script_hash},
};
use jelly_utxo::{
    UtxoParams,
    test_util::{claimed, spendable_kind, test_key},
};

use crate::common::{
    BITCOIN, BITCOIN_CASH, CHAINS, DOGECOIN, Harness, LITECOIN, Setup, TABLES, address_vectors,
    kind_of, payload, rows, synced, text, watched,
};

const FUNDING_SAT: u64 = 500_000;
const PAYMENT_SAT: u64 = 100_000;

const WITH_UNWATCHABLE_ROWS: [UtxoParams; 3] = [BITCOIN, BITCOIN_CASH, DOGECOIN];

fn p2wsh(params: &UtxoParams) -> String {
    let script_pubkey = ScriptBuf::new_p2wsh(&WScriptHash::hash(&[0x51]));
    params.address_of(&script_pubkey).expect("a P2WSH script has an address")
}

#[test]
fn an_address_is_canonicalised_before_it_is_used() {
    for params in TABLES {
        for row in &rows(&address_vectors(&params), "/canonical") {
            let input = text(row, "input");
            assert_eq!(
                params.canonical(&input).unwrap(),
                text(row, "output"),
                "{}: {}",
                params.chain,
                text(row, "note")
            );
        }
    }
}

#[test]
fn an_address_from_another_network_or_a_broken_one_is_refused() {
    for params in TABLES {
        for row in &rows(&address_vectors(&params), "/invalid") {
            let address = text(row, "address");
            assert!(
                params.canonical(&address).is_err(),
                "{}: {address} was accepted but {}",
                params.chain,
                text(row, "note")
            );
        }
    }
}

#[test]
fn an_address_this_build_cannot_spend_from_is_still_a_valid_address() {
    let mut cases = vec![(LITECOIN, p2wsh(&LITECOIN))];
    for params in WITH_UNWATCHABLE_ROWS {
        let unwatchable = rows(&address_vectors(&params), "/unwatchable");
        assert!(!unwatchable.is_empty(), "{}", params.chain);
        cases.extend(unwatchable.iter().map(|row| (params, text(row, "address"))));
    }
    for (params, address) in cases {
        let chain = params.chain;
        let canonical = params.canonical(&address).unwrap();
        assert_eq!(canonical, address, "{chain}");
        let script_pubkey = params.script_pubkey(&canonical).unwrap();
        assert_eq!(
            params.address_of(script_pubkey.as_script()).as_deref(),
            Some(canonical.as_str()),
            "{chain}"
        );
        assert!(spendable_kind(&params, &canonical).is_err(), "{chain}: {address}");
    }
}

#[tokio::test]
async fn the_form_litecoin_will_not_pay_is_refused_by_name() {
    let (harness, _wallet) = synced(Setup::on(&LITECOIN), ScriptKind::P2wpkh, &[FUNDING_SAT]).await;
    let refused = rows(&address_vectors(&LITECOIN), "/refused");
    assert_eq!(refused.len(), 1);
    for row in &refused {
        let address = text(row, "address");
        let note = text(row, "note");
        for spelling in [address.clone(), format!("  {}", address.to_uppercase())] {
            let error = harness
                .adapter
                .build_tx(&harness.request(&spelling, PAYMENT_SAT, "1"))
                .await
                .err()
                .ok_or_else(|| format!("{spelling} was accepted but {note}"))
                .unwrap();
            assert!(matches!(error, ChainError::InvalidAddress(_)), "{error}");
            assert!(error.to_string().contains("MWEB"), "{error}");
        }
    }
    assert!(claimed(&harness.adapter).is_empty());
}

#[tokio::test]
async fn a_recipient_that_is_not_an_address_is_refused_before_a_coin_is_claimed() {
    let (harness, _wallet) = synced(Setup::on(&LITECOIN), ScriptKind::P2wpkh, &[FUNDING_SAT]).await;
    let error = harness
        .adapter
        .build_tx(&harness.request("not an address", PAYMENT_SAT, "1"))
        .await
        .expect_err("not an address");
    assert!(matches!(error, ChainError::InvalidAddress(_)), "{error}");
    assert!(claimed(&harness.adapter).is_empty());
}

#[tokio::test]
async fn a_form_litecoin_derives_no_key_for_is_still_paid() {
    let payable = rows(&address_vectors(&LITECOIN), "/payable");
    assert_eq!(payable.len(), 2);
    for row in &payable {
        // One wallet per row, because a build holds a claim on the coin it selected.
        let (harness, wallet) =
            synced(Setup::on(&LITECOIN), ScriptKind::P2wpkh, &[FUNDING_SAT]).await;
        let address = text(row, "address");
        let expected = LITECOIN.script_pubkey(&address).unwrap();
        assert_eq!(hex::encode(expected.as_bytes()), text(row, "scriptPubkey"), "{address}");

        let unsigned =
            harness.adapter.build_tx(&harness.request(&address, PAYMENT_SAT, "1")).await.unwrap();
        let payload = payload(&unsigned);
        assert_eq!(payload.to, address);
        assert_eq!(unsigned.preview.to, address, "the preview names the recipient as written");
        assert!(
            payload.tx.output.iter().any(|txout| txout.script_pubkey == expected),
            "{address} is not the script the recipient output pays"
        );
        harness.adapter.sign_tx(&unsigned, &[wallet.ours.material()]).unwrap();
    }
}

#[test]
fn the_only_script_kinds_each_chain_derives_are_the_ones_it_declares() {
    let pubkey = *test_key(&LITECOIN, ScriptKind::P2wpkh, 1).pubkey();
    BITCOIN_CASH.key_address(ScriptKind::P2tr, &pubkey).unwrap_err();
    for params in CHAINS {
        for &kind in params.script_kinds {
            let derived = params.key_address(kind, &pubkey).unwrap();
            assert_eq!(spendable_kind(&params, &derived).unwrap(), kind);
        }
    }
}

#[tokio::test]
async fn a_recipient_in_litecoins_ambiguous_legacy_form_is_paid_with_a_warning() {
    let legacy = rows(&address_vectors(&LITECOIN), "/canonical")
        .into_iter()
        .find_map(|row| {
            let address = text(&row, "output");
            address.starts_with('3').then_some(address)
        })
        .expect("the vectors carry a 3... address");

    for (params, is_warned) in [(LITECOIN, true), (BITCOIN, false)] {
        let (harness, _wallet) = synced(Setup::on(&params), kind_of(&params), &[FUNDING_SAT]).await;
        let unsigned =
            harness.adapter.build_tx(&harness.request(&legacy, PAYMENT_SAT, "1")).await.unwrap();
        assert_eq!(
            unsigned
                .preview
                .warnings
                .iter()
                .any(|warning| warning.kind == TxWarningKind::AmbiguousAddress),
            is_warned,
            "{}: {:?}",
            params.chain,
            unsigned.preview.warnings
        );

        let payload = payload(&unsigned);
        assert_eq!(payload.to, legacy);
        let expected = params.script_pubkey(&legacy).unwrap();
        assert!(
            payload.tx.output.iter().any(|txout| txout.script_pubkey == expected),
            "the recipient output pays the script the 3... address names"
        );
    }
}

#[tokio::test]
async fn a_watch_set_row_that_does_not_resolve_fails_the_whole_set() {
    for (params, other) in [(BITCOIN, LITECOIN), (LITECOIN, BITCOIN)] {
        let (harness, wallet) = synced(Setup::on(&params), kind_of(&params), &[FUNDING_SAT]).await;
        let chain = params.chain;

        let foreign = test_key(&other, kind_of(&other), 1);
        let error = harness
            .watch(&[watched(&other, 8, foreign.address())])
            .await
            .expect_err("another chain is refused");
        assert!(matches!(error, ChainError::InvalidInput { .. }), "{chain}: {error}");

        for row in &rows(&address_vectors(&params), "/invalid") {
            let address = text(row, "address");
            assert!(
                harness.watch(&[watched(&params, 9, &address)]).await.is_err(),
                "{chain}: {address}"
            );
        }

        // This build pays P2WSH but can't sign for it, so it can't be watched.
        let error = harness
            .watch(&[wallet.address(), watched(&params, 11, &p2wsh(&params))])
            .await
            .expect_err("an address this build cannot spend from is refused");
        assert!(error.to_string().contains("cannot spend this output type"), "{chain}: {error}");

        // The build proves every refusal left the watch set as it was.
        harness
            .adapter
            .build_tx(&harness.request(wallet.theirs.address(), 50_000, "2"))
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn an_address_litecoin_refuses_by_name_cannot_be_watched_either() {
    let harness = Harness::new(Setup::on(&LITECOIN));
    let file = address_vectors(&LITECOIN);
    let mweb = text(&rows(&file, "/refused")[0], "address");
    let error = harness.watch(&[watched(&LITECOIN, 10, &mweb)]).await.expect_err("mweb is refused");
    assert!(matches!(error, ChainError::InvalidAddress(_)), "{error}");
    assert!(
        harness.watch(&[watched(&LITECOIN, 10, &mweb.to_uppercase())]).await.is_err(),
        "bech32 permits an all-uppercase spelling"
    );
}

/// A bare WIF doesn't say which address of its key was used.
#[tokio::test]
async fn bug_the_legacy_address_of_an_imported_key_is_found_by_its_history() {
    let listed = format!(r#"[{{"tx_hash":"{}","height":2}}]"#, "11".repeat(32));
    // A server refuses only a history that is too long for it.
    let refused = r#"null,"error":{"code":1,"message":"history too large"}"#.to_owned();
    for params in [BITCOIN, LITECOIN] {
        let keys = params.script_kinds.iter().map(|kind| test_key(&params, *kind, 1));
        let addresses: Vec<Address> = keys
            .map(|key| Address::assume_canonical(params.chain, key.address().to_owned()))
            .collect();
        let legacy = test_key(&params, ScriptKind::P2pkh, 1);
        for history in [&listed, &refused] {
            let harness = Harness::new(Setup::on(&params));
            let answers = [
                (script_hash(&legacy.script_pubkey()), history.clone()),
                ("*".to_owned(), "[]".to_owned()),
            ];
            harness.chain.server.always(Method::GetHistory, Answer::Keyed(answers.into()));
            let probe = harness.adapter.script_probe().expect("one key has several addresses");
            let used = probe.used(&addresses).await.unwrap();
            let used: Vec<&str> = used.iter().map(Address::value).collect();
            assert_eq!(used, [legacy.address()], "{}: {history}", params.chain);
        }
    }
}
