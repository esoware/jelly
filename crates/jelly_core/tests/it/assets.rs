use std::collections::BTreeSet;

use jelly_core::{AssetId, ChainId, Coin, CustomToken, Token, TokenFacts, TokenId, clean_label};

#[test]
fn every_asset_has_a_unique_stable_key_that_round_trips() {
    let mut seen = BTreeSet::new();
    for asset in AssetId::all() {
        let key = asset.key();
        assert!(seen.insert(key.clone()), "two assets spell themselves {key}");
        assert_eq!(AssetId::parse_key(&key), Some(asset), "{key}");
    }
    assert_eq!(AssetId::Native(ChainId::Bitcoin).key(), "native:bitcoin");
    assert_eq!(AssetId::Token(TokenId::UsdtErc20.into()).key(), "token:usdt_erc20");
    assert_eq!(AssetId::parse_key("native:namecoin"), None);
    assert_eq!(AssetId::parse_key("usdt_erc20"), None);
    assert_eq!(AssetId::parse_key(""), None);
}

#[test]
fn every_token_carries_its_network_specific_decimals() {
    assert_eq!(TokenId::UsdtBep20.decimals(), 18);
    assert_eq!(TokenId::UsdcBep20.decimals(), 18);
    assert_eq!(TokenId::LinkSpl.decimals(), 9, "Solana's LINK is scaled for its own mint");
    assert_eq!(TokenId::EnaSpl.decimals(), 9, "so is Solana's ENA");
    assert_eq!(TokenId::EnaJetton.decimals(), 6, "and TON's ENA has six");
    assert_eq!(TokenId::WbtcErc20.decimals(), 8, "wrapped bitcoin keeps bitcoin's satoshi");
    for token in TokenId::ALL {
        let expected = match (token.coin(), token.chain()) {
            (Coin::Link | Coin::Ena, ChainId::Solana) => 9,
            (Coin::Ena, ChainId::Ton) => 6,
            (Coin::Wbtc, _) => 8,
            (
                Coin::Link
                | Coin::Weth
                | Coin::Uni
                | Coin::Shib
                | Coin::Ena
                | Coin::Aave
                | Coin::Ondo
                | Coin::Pepe
                | Coin::Arb
                | Coin::Op
                | Coin::Dai
                | Coin::Usds
                | Coin::Paxg,
                chain,
            ) if chain != ChainId::Solana => 18,
            (Coin::Usdt | Coin::Usdc, ChainId::Bsc) => 18,
            _ => 6,
        };
        assert_eq!(token.decimals(), expected, "{}", token.as_str());
    }
}

#[test]
fn every_token_is_spelled_after_the_coin_it_stands_for() {
    for token in TokenId::ALL {
        assert!(token.as_str().starts_with(&format!("{}_", token.coin())), "{token}");
    }
}

const APE: &str = "0x4d224452801ACEd8B2F0aebE155379bb5D594381";
const NOT: &str = "EQAvlWFDxGF2lXm67y4yzC17wYKD9A0guwPkMs1gOsM__NOT";

#[test]
fn a_token_the_user_added_keeps_its_chain_contract_and_scale_through_its_key() {
    for (chain, contract, decimals) in [(ChainId::Ethereum, APE, 18), (ChainId::Ton, NOT, 0)] {
        let token = CustomToken::new(chain, contract, decimals).unwrap();
        assert_eq!((token.chain(), token.contract()), (chain, contract));
        let asset = AssetId::Token(token.into());
        assert_eq!((asset.chain(), asset.decimals()), (chain, decimals));
        assert_eq!((asset.coin(), asset.symbol()), (None, "tokens"), "a ticker is only a claim");
        assert_eq!(AssetId::parse_key(&asset.key()), Some(asset));
    }
    let ape = AssetId::Token(CustomToken::new(ChainId::Ethereum, APE, 18).unwrap().into());
    assert_eq!(ape.key(), format!("custom:ethereum:18:{APE}"));
    for broken in [
        format!("custom:ethereum:{APE}"),
        format!("custom:namecoin:18:{APE}"),
        format!("custom:ethereum:39:{APE}"),
        format!("custom:ethereum:18:{APE} "),
        String::from("custom:ethereum:18:"),
        format!("custom:ethereum:18:{NOT}{NOT}"),
    ] {
        assert_eq!(AssetId::parse_key(&broken), None, "{broken}");
    }
}

#[test]
fn a_listed_token_keeps_the_wire_form_it_had_before_custom_ones() {
    let listed = Token::Listed(TokenId::UsdtErc20);
    assert_eq!(serde_json::to_string(&listed).unwrap(), r#""usdt_erc20""#);
    assert_eq!(serde_json::from_str::<Token>(r#""usdt_erc20""#).unwrap(), listed);

    let custom = Token::Custom(CustomToken::new(ChainId::Ethereum, APE, 18).unwrap());
    let wire = format!(r#"{{"chain":"ethereum","contract":"{APE}","decimals":18}}"#);
    assert_eq!(serde_json::to_string(&custom).unwrap(), wire);
    assert_eq!(serde_json::from_str::<Token>(&wire).unwrap(), custom);
    for refused in [
        r#""not_a_token""#.to_owned(),
        wire.replace("18", "39"),
        wire.replace(APE, "0x4d22 445280"),
        wire.replace("\"decimals\"", "\"scale\""),
    ] {
        serde_json::from_str::<Token>(&refused).unwrap_err();
    }
}

#[test]
fn a_label_loses_what_would_hide_or_reorder_it() {
    for (raw, clean) in [
        ("  Tether \t USD\n", Some("Tether USD")),
        ("US\u{200b}DT", Some("USDT")),
        ("\u{202e}CDSU", Some("CDSU")),
        ("BONK\0\0\0", Some("BONK")),
        ("\u{200d}\u{feff}", None),
        ("", None),
        ("\u{1f438} Pepe", Some("\u{1f438} Pepe")),
    ] {
        assert_eq!(clean_label(raw, 16).as_deref(), clean, "{raw:?}");
    }
    assert_eq!(clean_label("ab cdef", 3).as_deref(), Some("ab"), "no space is left at a cut");
    let facts = TokenFacts::new(6, Some(&"n".repeat(500)), Some(&"s".repeat(500)));
    assert_eq!(facts.name.map(|name| name.len()), Some(TokenFacts::MAX_NAME_CHARS));
    assert_eq!(facts.symbol.map(|symbol| symbol.len()), Some(TokenFacts::MAX_SYMBOL_CHARS));
}

/// `Default_Ignorable_Code_Point` in Unicode's `DerivedCoreProperties.txt`.
#[test]
fn bug_a_label_loses_the_musical_and_shorthand_format_characters_that_draw_nothing() {
    for invisible in ('\u{1d173}'..='\u{1d17a}').chain('\u{1bca0}'..='\u{1bca3}') {
        let within = clean_label(&format!("US{invisible}DT"), 16);
        assert_eq!(within.as_deref(), Some("USDT"), "a ticker loses {invisible:?}");
        let alone = clean_label(&invisible.to_string(), 16);
        assert_eq!(alone, None, "{invisible:?} alone is no label");
    }
}
