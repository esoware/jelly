use std::collections::BTreeMap;
use std::slice::from_ref;

use jelly_core::{Address, ChainAdapter as _, ScriptKind};
use jelly_electrum::{
    Method,
    test_util::{Answer, script_hash},
};
use jelly_utxo::{UtxoParams, test_util::test_key};

use crate::common::{BITCOIN, BITCOIN_CASH, DOGECOIN, Harness, LITECOIN, REFUSED_HISTORY, Setup};

/// The key of a bare WIF is behind each of these.
fn candidates(params: &UtxoParams) -> Vec<(ScriptKind, Address, String)> {
    params
        .script_kinds
        .iter()
        .map(|&kind| {
            let key = test_key(params, kind, 1);
            let address = Address::assume_canonical(params.chain, key.address().to_owned());
            (kind, address, script_hash(&key.script_pubkey()))
        })
        .collect()
}

#[tokio::test]
async fn bug_the_legacy_address_of_an_imported_key_is_found_by_its_history() {
    let listed = format!(r#"[{{"tx_hash":"{}","height":2}}]"#, "11".repeat(32));
    for params in [BITCOIN, LITECOIN] {
        for history in [listed.as_str(), REFUSED_HISTORY] {
            let harness = Harness::new(Setup::on(&params));
            let candidates = candidates(&params);
            let answers: BTreeMap<String, String> = candidates
                .iter()
                .map(|(kind, _, hash)| {
                    let is_used = *kind == ScriptKind::P2pkh;
                    (hash.clone(), if is_used { history } else { "[]" }.to_owned())
                })
                .collect();
            harness.chain.server.always(Method::GetHistory, Answer::Keyed(answers));
            let addresses: Vec<Address> =
                candidates.iter().map(|(_, address, _)| address.clone()).collect();
            let probe = harness.adapter.script_probe().expect("one key has several addresses");
            let used = probe.used(&addresses).await.unwrap();
            let legacy = candidates.iter().find(|(kind, ..)| *kind == ScriptKind::P2pkh).unwrap();
            assert_eq!(used, from_ref(&legacy.1), "{}: {history}", params.chain);
            assert!(!probe.should_check_derived_keys(), "a new address doesn't wait for it");
        }
    }
}

#[test]
fn a_chain_with_one_address_type_has_nothing_to_look_for() {
    for params in [BITCOIN_CASH, DOGECOIN] {
        assert!(Harness::new(Setup::on(&params)).adapter.script_probe().is_none());
    }
}
