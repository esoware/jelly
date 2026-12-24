use jelly_chains::chains;
use jelly_core::{ChainId, CustomFee, FeeLevel, ScriptKind};
use jelly_keypair::{PathTemplate, stored_path};

#[test]
fn every_chain_derives_under_its_expected_coin_type() {
    let expected = [
        (ChainId::Bitcoin, 0),
        (ChainId::Litecoin, 2),
        (ChainId::Dogecoin, 3),
        (ChainId::BitcoinCash, 145),
        (ChainId::Zcash, 133),
        (ChainId::Ethereum, 60),
        (ChainId::Arbitrum, 60),
        (ChainId::Base, 60),
        (ChainId::Optimism, 60),
        (ChainId::Bsc, 60),
        (ChainId::Polygon, 60),
        (ChainId::Avalanche, 60),
        (ChainId::Solana, 501),
        (ChainId::Tron, 195),
        (ChainId::Xrp, 144),
        (ChainId::Ton, 607),
        (ChainId::Monero, 128),
    ];
    assert_eq!(expected.map(|(chain, _)| chain), ChainId::ALL);
    for (chain, slip44) in expected {
        assert_eq!(chains().spec(chain).slip44, slip44, "{}", chain.as_str());
    }
}

/// Wallets derive Avalanche's C-Chain at coin type 60, though its X-Chain and P-Chain use
/// 9000.
#[test]
fn every_evm_network_derives_ethereums_address_under_its_own_name() {
    let ethereum = chains().spec(ChainId::Ethereum);
    for (chain, name) in [
        (ChainId::Arbitrum, "Arbitrum One"),
        (ChainId::Base, "Base"),
        (ChainId::Optimism, "OP Mainnet"),
        (ChainId::Bsc, "BNB Smart Chain"),
        (ChainId::Polygon, "Polygon"),
        (ChainId::Avalanche, "Avalanche C-Chain"),
    ] {
        let spec = chains().spec(chain);
        assert_eq!(spec.slip44, ethereum.slip44, "{}", chain.as_str());
        assert_eq!(spec.default_path, ethereum.default_path, "{}", chain.as_str());
        assert_eq!(chain.display_name(), name);
    }
}

#[test]
fn every_chain_spec_is_complete() {
    for chain in ChainId::ALL {
        let spec = chains().spec(chain);
        assert!(!chain.display_name().is_empty(), "{}", chain.as_str());
        assert!(spec.default_path.contains("{index}"), "{}", spec.default_path);
        assert!(
            spec.explorer_tx_url.is_some_and(|template| template.contains("{txid}")),
            "{:?}",
            spec.explorer_tx_url
        );
        assert!(
            spec.explorer_address_url.is_none_or(|template| template.contains("{address}")),
            "{:?}",
            spec.explorer_address_url
        );
        assert!(chain.native_decimals() <= 38);
        assert!(spec.settled_confirmations > 0, "{}", chain.as_str());
    }
}

#[test]
fn only_the_utxo_chains_and_ton_have_script_flavors() {
    for chain in ChainId::ALL {
        let spec = chains().spec(chain);
        let has_flavors = chain.is_utxo() || chain == ChainId::Ton;
        assert_eq!(!spec.script_kinds.is_empty(), has_flavors, "{}", chain.as_str());
        assert_eq!(spec.default_script.is_some(), has_flavors, "{}", chain.as_str());
        if let Some(default) = spec.default_script {
            assert!(spec.script_kinds.contains(&default));
        }
    }
}

#[test]
fn script_flavors_and_defaults_match_what_each_chain_supports() {
    for chain in [ChainId::Dogecoin, ChainId::BitcoinCash] {
        let spec = chains().spec(chain);
        assert_eq!(spec.script_kinds, [ScriptKind::P2pkh], "{}", chain.as_str());
        assert_eq!(spec.default_script, Some(ScriptKind::P2pkh), "{}", chain.as_str());
    }
    assert_eq!(chains().spec(ChainId::Bitcoin).default_script, Some(ScriptKind::P2wpkh));
    let litecoin = chains().spec(ChainId::Litecoin);
    assert_eq!(litecoin.default_script, Some(ScriptKind::P2wpkh));
    assert!(
        !litecoin.script_kinds.contains(&ScriptKind::P2tr),
        "Litecoin support is segwit v0 only"
    );
    let ton = chains().spec(ChainId::Ton);
    assert_eq!(ton.script_kinds, [ScriptKind::TonV5r1, ScriptKind::TonV4r2, ScriptKind::TonV3r2]);
    assert_eq!(ton.default_script, Some(ScriptKind::TonV5r1));
}

/// Zcash prices logical actions, not bytes.
#[test]
fn exactly_the_byte_priced_chains_name_a_fee_rate_unit_and_take_a_custom_rate() {
    for chain in ChainId::ALL {
        let spec = chains().spec(chain);
        let is_byte_priced =
            (chain.is_utxo() && chain != ChainId::Zcash) || chain == ChainId::Monero;
        assert_eq!(spec.fee_rate_unit.is_some(), is_byte_priced, "{}", chain.as_str());
        assert_eq!(spec.custom_fee == Some(CustomFee::Rate), is_byte_priced, "{}", chain.as_str());
    }
    assert_eq!(chains().spec(ChainId::Bitcoin).fee_rate_unit, Some("sat/vB"));
    assert_eq!(chains().spec(ChainId::Litecoin).fee_rate_unit, Some("lit/vB"));
    assert_eq!(chains().spec(ChainId::Dogecoin).fee_rate_unit, Some("koinu/B"));
    assert_eq!(chains().spec(ChainId::BitcoinCash).fee_rate_unit, Some("sat/B"));
    assert_eq!(chains().spec(ChainId::Monero).fee_rate_unit, Some("piconero/B"));
}

/// Bitcoin and Dogecoin replace by BIP-125.
///
/// EVM chains replace by nonce, which can also cancel. Litecoin Core refuses replacements without
/// `-mempoolreplacement`, so a Litecoin bump is a child that spends the change.
///
/// Bitcoin Cash and Monero can't replace, and Solana, TRON, XRP, TON, and Zcash payments
/// expire instead.
///
/// The Bitcoin family's adapter records nothing about a send, so it learns of one only
/// from a server.
#[test]
fn capability_flags_agree_with_the_chains_that_have_them() {
    for chain in ChainId::ALL {
        let spec = chains().spec(chain);
        let can_bump = matches!(
            chain,
            ChainId::Bitcoin
                | ChainId::Litecoin
                | ChainId::Dogecoin
                | ChainId::Ethereum
                | ChainId::Arbitrum
                | ChainId::Base
                | ChainId::Optimism
                | ChainId::Bsc
                | ChainId::Polygon
                | ChainId::Avalanche
        );
        assert_eq!(spec.can_bump_fee, can_bump, "{}", chain.as_str());
        let can_cancel = matches!(
            chain,
            ChainId::Ethereum
                | ChainId::Arbitrum
                | ChainId::Base
                | ChainId::Optimism
                | ChainId::Bsc
                | ChainId::Polygon
                | ChainId::Avalanche
        );
        assert_eq!(spec.can_cancel, can_cancel, "{}", chain.as_str());
        let is_bitcoin_family = matches!(
            chain,
            ChainId::Bitcoin | ChainId::Litecoin | ChainId::Dogecoin | ChainId::BitcoinCash
        );
        assert_eq!(spec.can_track_sends, !is_bitcoin_family, "{}", chain.as_str());
        let is_xrp = chain == ChainId::Xrp;
        assert_eq!(spec.can_delete_account, is_xrp, "{}", chain.as_str());
        assert_eq!(spec.has_destination_tags, is_xrp, "{}", chain.as_str());
        let is_monero = chain == ChainId::Monero;
        assert_eq!(spec.has_subaddresses, is_monero, "{}", chain.as_str());
        assert_eq!(spec.needs_account_key, is_monero, "{}", chain.as_str());
        let is_evm = spec.custom_fee == Some(CustomFee::FeeCap)
            || spec.custom_fee == Some(CustomFee::GasPrice);
        assert_eq!(spec.can_pin_nonce, is_evm, "{}", chain.as_str());
        assert_eq!(spec.can_carry_data, is_evm, "{}", chain.as_str());
    }
}

/// Dogecoin and Bitcoin Cash reference wallets pay one flat rate, and XRP and Zcash have
/// one network fee. TRON and TON charge what the protocol computes.
#[test]
fn every_chain_offers_the_fee_levels_and_custom_fee_its_market_allows() {
    for chain in ChainId::ALL {
        let spec = chains().spec(chain);
        let (levels, custom): (&[FeeLevel], Option<CustomFee>) = match chain {
            ChainId::Bitcoin | ChainId::Litecoin | ChainId::Monero => {
                (&FeeLevel::ALL, Some(CustomFee::Rate))
            }
            ChainId::Dogecoin | ChainId::BitcoinCash => {
                (&[FeeLevel::Normal], Some(CustomFee::Rate))
            }
            ChainId::Ethereum
            | ChainId::Arbitrum
            | ChainId::Base
            | ChainId::Optimism
            | ChainId::Polygon
            | ChainId::Avalanche => (&FeeLevel::ALL, Some(CustomFee::FeeCap)),
            ChainId::Bsc => (&FeeLevel::ALL, Some(CustomFee::GasPrice)),
            ChainId::Solana => (&FeeLevel::ALL, Some(CustomFee::PriorityFee)),
            ChainId::Zcash | ChainId::Xrp => (&[FeeLevel::Normal], Some(CustomFee::Total)),
            ChainId::Tron | ChainId::Ton => (&[], None),
        };
        assert_eq!(spec.fee_levels, levels, "{}", chain.as_str());
        assert_eq!(spec.custom_fee, custom, "{}", chain.as_str());
    }
}

#[test]
fn every_chain_lists_its_primary_transport_first() {
    for chain in ChainId::ALL {
        let spec = chains().spec(chain);
        assert_eq!(spec.transports.first(), Some(&spec.primary_transport), "{}", chain.as_str());
    }
}

/// Monero outputs become spendable after 10 blocks.
#[test]
fn settled_confirmations_match_each_chains_finality() {
    let expected = [
        (ChainId::Bitcoin, 6),
        (ChainId::Litecoin, 6),
        (ChainId::Dogecoin, 6),
        (ChainId::BitcoinCash, 6),
        (ChainId::Zcash, 10),
        (ChainId::Ethereum, 12),
        (ChainId::Arbitrum, 1),
        (ChainId::Base, 1),
        (ChainId::Optimism, 1),
        (ChainId::Bsc, 3),
        (ChainId::Polygon, 5),
        (ChainId::Avalanche, 1),
        (ChainId::Solana, 1),
        (ChainId::Tron, 19),
        (ChainId::Xrp, 1),
        (ChainId::Ton, 1),
        (ChainId::Monero, 10),
    ];
    assert_eq!(expected.map(|(chain, _)| chain), ChainId::ALL);
    for (chain, depth) in expected {
        assert_eq!(chains().spec(chain).settled_confirmations, depth, "{}", chain.as_str());
    }
}

/// Base has made a block every 200 ms since its Denim upgrade:
/// <https://docs.base.org/upgrades/denim/200ms-blocks>.
#[test]
fn bug_base_gives_a_late_indexer_an_hour_of_real_blocks() {
    let waited_secs = jelly_base::PARAMS.indexer_lag_blocks() * 200 / 1_000;
    assert!(
        waited_secs >= 3_600,
        "expected an hour before a block's history counts as read, got {waited_secs} s"
    );
}

/// The frontend shows `default_path`, but the engine derives from its parsed template.
#[test]
fn default_paths_match_their_parsed_templates() {
    for chain in ChainId::ALL {
        let default_path = chains().spec(chain).default_path;
        let template = PathTemplate::parse(default_path);
        for slot in [0u32, 1, 7] {
            let default = template.path_at(slot).unwrap();
            assert_eq!(
                stored_path(&default).as_str(),
                default_path.replace("{index}", &slot.to_string()),
                "{}",
                chain.as_str()
            );
            assert_eq!(template.index_of(&default), Some(slot));
        }
    }
}
