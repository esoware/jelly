use bitcoin::block::Header;
use bitcoin::consensus::deserialize;
use jelly_core::{Amount, ChainId, KeyKind, ScriptKind, Transport};
use jelly_keypair::PathTemplate;
use jelly_utxo::{
    BumpMethod, FeeMarket,
    test_util::{auction, kwu},
};

use crate::common::{
    BITCOIN, BITCOIN_CASH, DOGECOIN, LITECOIN, TABLES, checkpoint_header, genesis_header, spec,
};

#[test]
fn each_table_carries_its_chains_published_constants() {
    for (params, chain) in [
        (BITCOIN, ChainId::Bitcoin),
        (LITECOIN, ChainId::Litecoin),
        (BITCOIN_CASH, ChainId::BitcoinCash),
        (DOGECOIN, ChainId::Dogecoin),
    ] {
        assert_eq!(params.chain, chain);
    }
    // `DEFAULT_MIN_RELAY_TX_FEE` and `DEFAULT_INCREMENTAL_RELAY_FEE` are 100 per kvB on
    // Bitcoin since Core 29.1, and still 1000 on Litecoin and Bitcoin Cash.
    assert_eq!(BITCOIN.min_relay_fee, kwu(25));
    assert_eq!(BITCOIN.incremental_relay_fee, kwu(25));
    for params in [LITECOIN, BITCOIN_CASH] {
        assert_eq!(params.min_relay_fee, kwu(250), "{}", params.chain);
        assert_eq!(params.incremental_relay_fee, kwu(250), "{}", params.chain);
    }
    // Dogecoin relays at a tenth of its 0.01 DOGE/kB recommendation and replaces in
    // steps of a tenth of that.
    assert_eq!(DOGECOIN.min_relay_fee, kwu(25_000));
    assert_eq!(DOGECOIN.incremental_relay_fee, kwu(2_500));

    assert_eq!(BITCOIN.max_money, Amount::from_base_units(21_000_000 * 100_000_000));
    assert_eq!(BITCOIN_CASH.max_money, BITCOIN.max_money, "a split keeps the supply cap");
    assert_eq!(
        LITECOIN.max_money,
        Amount::from_base_units(84_000_000 * 100_000_000),
        "four times Bitcoin's cap"
    );
    assert_eq!(
        DOGECOIN.max_money,
        Amount::from_base_units(10_000_000_000 * 100_000_000),
        "ten billion DOGE bounds one transaction, not the supply"
    );

    for (params, ceiling) in
        [(BITCOIN, 10_000_000), (LITECOIN, 10_000_000), (BITCOIN_CASH, 2_000_000)]
    {
        assert_eq!(params.fee_ceiling, Amount::from_base_units(ceiling), "{}", params.chain);
        assert_eq!(params.coinbase_maturity, 100, "{}", params.chain);
    }
    assert_eq!(DOGECOIN.fee_ceiling, Amount::from_base_units(100 * 100_000_000));
    assert_eq!(DOGECOIN.coinbase_maturity, 240);
    for (params, seconds) in [(BITCOIN, 600), (LITECOIN, 150), (BITCOIN_CASH, 60), (DOGECOIN, 60)] {
        assert_eq!(params.block_interval_seconds, seconds, "{}", params.chain);
    }
}

#[test]
fn each_table_carries_its_reference_wallets_fee_policy() {
    assert_eq!(BITCOIN.min_tx_fee, kwu(250));
    assert_eq!(LITECOIN.min_tx_fee, kwu(2_500));
    assert_eq!(BITCOIN_CASH.min_tx_fee, kwu(250), "one sat per byte");
    assert_eq!(DOGECOIN.min_tx_fee, kwu(250_000), "a thousand koinu per byte");
    assert_eq!(auction(&BITCOIN).target_blocks, [6, 3, 1]);
    assert_eq!(auction(&LITECOIN).target_blocks, [24, 6, 2]);
    for (params, api_route, api_fallback_route) in [
        (BITCOIN, "/v1/fees/precise", Some("/v1/fees/recommended")),
        (LITECOIN, "/v1/fees/recommended", None),
    ] {
        let auction = auction(&params);
        assert_eq!(auction.api_route, api_route, "{}", params.chain);
        assert_eq!(auction.api_fallback_route, api_fallback_route, "{}", params.chain);
    }
    for params in [BITCOIN_CASH, DOGECOIN] {
        assert_eq!(params.fee_market, FeeMarket::Flat, "{}", params.chain);
    }
    for params in TABLES {
        assert!(params.min_tx_fee >= params.min_relay_fee, "{}", params.chain);
    }
}

/// Bitcoin and Dogecoin nodes relay replacements by default. Litecoin's relay them only
/// when configured to, so a child pays instead. Bitcoin Cash offers no bump.
#[test]
fn each_table_signals_and_offers_replacement_as_its_nodes_honor_it() {
    for (params, should_signal, bump_method) in [
        (BITCOIN, true, Some(BumpMethod::Replace { level_step: kwu(250) })),
        (LITECOIN, true, Some(BumpMethod::ChildPaysForParent)),
        (BITCOIN_CASH, false, None),
        (DOGECOIN, true, Some(BumpMethod::Replace { level_step: kwu(25_000) })),
    ] {
        assert_eq!(params.should_signal_replacement, should_signal, "{}", params.chain);
        assert_eq!(params.bump_method, bump_method, "{}", params.chain);
        assert_eq!(params.bump_method.is_some(), spec(&params).can_bump_fee, "{}", params.chain);
        let sequence = params.input_sequence();
        assert!(
            sequence.enables_absolute_lock_time(),
            "{}: the anti-fee-sniping locktime needs a non-final sequence",
            params.chain
        );
        assert_eq!(sequence.is_rbf(), should_signal, "{}", params.chain);
    }
}

#[test]
fn each_table_has_segwit_exactly_when_its_metadata_says_so() {
    for params in TABLES {
        let metadata = spec(&params);
        assert_eq!(
            metadata.fee_rate_unit.is_some_and(|unit| unit.ends_with("/vB")),
            params.script_kinds.contains(&ScriptKind::P2wpkh),
            "{}",
            params.chain
        );
        assert_eq!(params.script_kinds, metadata.script_kinds, "{}", params.chain);
        assert_eq!(Some(params.fee_rate_unit), metadata.fee_rate_unit, "{}", params.chain);
    }
}

#[test]
fn each_spec_asks_for_only_the_keys_and_transports_the_framework_serves() {
    for params in TABLES {
        let metadata = spec(&params);
        assert_eq!(metadata.key_kind, KeyKind::Secp256k1, "{}", params.chain);
        assert_eq!(metadata.primary_transport(), Transport::ElectrumSsl, "{}", params.chain);
    }
}

#[test]
fn each_default_path_derives_the_default_flavor_at_the_chains_coin_type() {
    for params in TABLES {
        let metadata = spec(&params);
        let default_script = metadata.default_script.unwrap();
        assert_eq!(
            PathTemplate::parse(metadata.default_path).path_at(0).unwrap(),
            PathTemplate::bip44(default_script.purpose().unwrap(), metadata.slip44)
                .path_at(0)
                .unwrap(),
            "{}",
            params.chain
        );
    }
}

#[test]
fn each_table_offers_the_fee_levels_its_market_prices() {
    for params in TABLES {
        let metadata = spec(&params);
        assert_eq!(params.fee_levels(), metadata.fee_levels, "{}", params.chain);
    }
}

#[test]
fn no_flat_market_warns_about_the_fee_its_levels_pay() {
    for params in TABLES.into_iter().filter(|params| params.fee_market == FeeMarket::Flat) {
        let high_fee = spec(&params).high_fee;
        assert!(
            u128::from(params.min_tx_fee.sat_per_kwu()) * 400_000 <= high_fee.base_units() * 1000,
            "{}",
            params.chain
        );
    }
}

#[test]
fn only_bitcoin_cash_signs_with_a_fork_id_and_carries_tokens() {
    for params in TABLES {
        let is_bitcoin_cash = params.chain == ChainId::BitcoinCash;
        assert_eq!(params.has_fork_id, is_bitcoin_cash, "{}", params.chain);
        assert_eq!(params.has_cash_tokens, is_bitcoin_cash, "{}", params.chain);
        assert_eq!(params.has_slp_tokens, is_bitcoin_cash, "{}", params.chain);
    }
}

#[test]
fn each_table_names_its_own_unit() {
    assert_eq!(BITCOIN.format_rate(kwu(375)), "1.5 sat/vB");
    assert_eq!(LITECOIN.format_rate(kwu(375)), "1.5 lit/vB");
    assert_eq!(BITCOIN_CASH.format_rate(kwu(375)), "1.5 sat/B");
    assert_eq!(DOGECOIN.format_rate(DOGECOIN.min_tx_fee), "1000 koinu/B");
}

#[test]
fn each_chain_warns_about_its_own_ambiguous_address_forms() {
    assert!(
        BITCOIN.address_notes.is_empty(),
        "the legacy forms other chains share are Bitcoin's own"
    );
    assert!(DOGECOIN.address_notes.is_empty(), "Dogecoin's version bytes are its own");
    assert_eq!(LITECOIN.address_notes.len(), 1);
    let note = &LITECOIN.address_notes[0];
    assert_eq!(note.prefix, "3");
    assert!(note.message.contains("Bitcoin"), "{}", note.message);

    let prefixes: Vec<&str> = BITCOIN_CASH.address_notes.iter().map(|note| note.prefix).collect();
    assert_eq!(prefixes, ["1", "3"], "both legacy forms are Bitcoin's too");
    for note in BITCOIN_CASH.address_notes {
        assert!(note.message.contains("Bitcoin Cash"), "{}", note.message);
    }
}

#[test]
fn only_litecoin_refuses_an_address_form_by_name() {
    for params in [BITCOIN, BITCOIN_CASH, DOGECOIN] {
        assert!(params.address_refusals.is_empty(), "{}", params.chain);
    }
    let prefixes: Vec<&str> =
        LITECOIN.address_refusals.iter().map(|refusal| refusal.prefix).collect();
    assert_eq!(prefixes, ["ltcmweb", "ltc1g", "ltc1f"]);
    for refusal in LITECOIN.address_refusals {
        assert_eq!(refusal.prefix, refusal.prefix.to_ascii_lowercase());
        assert!(refusal.message.contains("MWEB"), "{}", refusal.message);
    }
}

/// Bitcoin prices a change output at Core's consolidation rate, Litecoin and
/// Bitcoin Cash at their relay floor, and Dogecoin at the rate every spend pays.
#[test]
fn each_chain_prices_change_its_own_way() {
    assert_eq!(BITCOIN.long_term_fee_rate, kwu(2_500));
    assert_eq!(LITECOIN.long_term_fee_rate, kwu(250));
    assert_eq!(BITCOIN_CASH.long_term_fee_rate, BITCOIN_CASH.min_relay_fee);
    assert_eq!(DOGECOIN.long_term_fee_rate, DOGECOIN.min_tx_fee);
}

#[test]
fn every_recorded_header_hashes_to_its_tables_block() {
    for params in TABLES {
        let electrum = params.electrum_chain();
        let genesis: Header = deserialize(&hex::decode(genesis_header(&params)).unwrap()).unwrap();
        assert_eq!(genesis.block_hash(), electrum.genesis, "{}", params.chain);
        match (checkpoint_header(&params), electrum.checkpoint) {
            (Some(hex_text), Some(checkpoint)) => {
                let header: Header = deserialize(&hex::decode(hex_text).unwrap()).unwrap();
                assert_eq!(header.block_hash(), checkpoint.hash, "{}", params.chain);
            }
            (None, None) => {}
            (recorded, named) => panic!("{}: {recorded:?} {named:?}", params.chain),
        }
    }
}

/// Feathercoin and Litecoin Cash kept Litecoin's block zero, so Litecoin proves a
/// block mined after both parted from it.
#[test]
fn litecoin_proves_a_block_past_the_chains_that_share_its_block_zero() {
    let checkpoint = LITECOIN.electrum_chain().checkpoint.expect("a checkpoint");
    assert_eq!(checkpoint.height, 2_520_000);
    assert_eq!(
        checkpoint.hash.to_string(),
        "54cd0ef48a977c5bb9c845e0c67a4e9d17a5894b084aea4bf7e594122f5c0dc1"
    );
}

#[test]
fn bitcoin_and_bitcoin_cash_share_block_zero_and_part_at_the_checkpoint() {
    assert_eq!(BITCOIN_CASH.electrum_chain().genesis, BITCOIN.electrum_chain().genesis);
    let bitcoin = BITCOIN.electrum_chain().checkpoint.expect("a checkpoint");
    let bitcoin_cash = BITCOIN_CASH.electrum_chain().checkpoint.expect("a checkpoint");
    assert_ne!(bitcoin.hash, bitcoin_cash.hash);
    assert_eq!(bitcoin.height, 975_000);
    assert_eq!(
        bitcoin.hash.to_string(),
        "00000000000000000001be5a79adba906d80e75f34b8fe8b42983ba127faefd0"
    );
    assert_eq!(bitcoin_cash.height, 840_000);
    assert_eq!(
        bitcoin_cash.hash.to_string(),
        "000000000000000000b3cfd73dbd87c5e6cae26d89a5956ee78193733f61340e"
    );
}

#[test]
fn every_table_proves_a_distinct_chain() {
    for (index, params) in TABLES.iter().enumerate() {
        for other in &TABLES[index + 1..] {
            assert_ne!(
                params.electrum_chain(),
                other.electrum_chain(),
                "{} {}",
                params.chain,
                other.chain
            );
        }
    }
    assert!(DOGECOIN.electrum_chain().is_merge_mined);
}

#[test]
fn each_electrum_chain_keeps_its_cursors_under_its_own_stream() {
    for params in TABLES {
        assert_eq!(
            params.scan_stream.as_str(),
            format!("{}.electrum_status", params.chain.as_str()),
            "the chains store the same cursor bytes under different names"
        );
    }
}
