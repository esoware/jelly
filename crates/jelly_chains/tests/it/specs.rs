use jelly_chains::chains;
use jelly_core::{ChainId, CursorBytes, CustomFee, FeeLevel, ScriptKind};
use jelly_keypair::{PathTemplate, parse_path, stored_path};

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

#[test]
fn every_search_path_is_one_the_chain_can_derive_and_the_default_one_comes_first() {
    for chain in ChainId::ALL {
        let spec = chains().spec(chain);
        let Some(first) = spec.search_paths.first() else {
            assert!(spec.has_subaddresses, "{chain} names no path to look at");
            continue;
        };
        assert_eq!(first.script, spec.default_script, "{chain}");
        assert_eq!(first.branches(0)[0], spec.default_path, "{chain}");
        for path in spec.search_paths {
            assert_eq!(spec.resolve_script(None, path.script).unwrap(), path.script, "{path:?}");
            for template in path.branches(1) {
                if template.contains("{index}") {
                    PathTemplate::parse(&template).path_at(1).unwrap();
                } else {
                    parse_path(&template).unwrap();
                }
            }
        }
    }
}

#[test]
fn the_evm_networks_are_shown_under_their_own_names() {
    for (chain, name) in [
        (ChainId::Arbitrum, "Arbitrum One"),
        (ChainId::Base, "Base"),
        (ChainId::Optimism, "OP Mainnet"),
        (ChainId::Bsc, "BNB Smart Chain"),
        (ChainId::Polygon, "Polygon"),
        (ChainId::Avalanche, "Avalanche C-Chain"),
    ] {
        assert_eq!(chain.display_name(), name);
    }
}

#[test]
fn every_chain_spec_is_complete() {
    for chain in ChainId::ALL {
        let spec = chains().spec(chain);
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
    assert_eq!(chains().spec(ChainId::Litecoin).default_script, Some(ScriptKind::P2wpkh));
    let ton = chains().spec(ChainId::Ton);
    assert_eq!(ton.script_kinds, [ScriptKind::TonV5r1, ScriptKind::TonV4r2, ScriptKind::TonV3r2]);
}

/// Zcash prices logical actions, not bytes.
#[test]
fn exactly_the_byte_priced_chains_name_a_fee_rate_unit() {
    for chain in ChainId::ALL {
        let spec = chains().spec(chain);
        let is_byte_priced =
            (chain.is_utxo() && chain != ChainId::Zcash) || chain == ChainId::Monero;
        assert_eq!(spec.fee_rate_unit.is_some(), is_byte_priced, "{}", chain.as_str());
    }
}

/// EVM chains replace by nonce, and Bitcoin and Dogecoin by outbidding, which can also cancel.
///
/// The Bitcoin family's adapter records nothing about a send, so it learns of one only
/// from a server.
#[test]
fn capability_flags_agree_with_the_chains_that_have_them() {
    for chain in ChainId::ALL {
        let spec = chains().spec(chain);
        let can_cancel = matches!(
            chain,
            ChainId::Bitcoin
                | ChainId::Dogecoin
                | ChainId::Ethereum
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
        let is_rechecked = is_bitcoin_family || matches!(chain, ChainId::Zcash | ChainId::Monero);
        assert_eq!(spec.can_reread_history, !is_rechecked, "{}", chain.as_str());
        assert_eq!(spec.can_sign_messages, is_bitcoin_family || can_cancel, "{}", chain.as_str());
        let rewound = chains().entry(chain).rewind_scan(&CursorBytes::copied(b"unreadable"));
        assert_eq!(rewound.is_some(), can_cancel, "{}", chain.as_str());
        let is_xrp = chain == ChainId::Xrp;
        assert_eq!(spec.can_delete_account, is_xrp, "{}", chain.as_str());
        assert_eq!(spec.has_destination_tags, is_xrp, "{}", chain.as_str());
        let is_monero = chain == ChainId::Monero;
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
