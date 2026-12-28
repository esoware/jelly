use jelly_core::{ChainId, Coin, ReservationSlot, ScanStream, ScriptKind, TokenId};

mod declaration {
    use crate::common::json;

    jelly_core::wire_enum! {
        pub(crate) enum Sample {
            First => "first",
            Second => "second",
        }
    }

    #[test]
    fn a_crate_visible_enum_expands_and_round_trips_through_its_wire_strings() {
        assert_eq!(Sample::COUNT, 2);
        assert_eq!(Sample::ALL, [Sample::First, Sample::Second]);
        for variant in Sample::ALL {
            assert_eq!(Sample::parse(variant.as_str()), Some(variant));
            assert_eq!(variant.to_string(), variant.as_str());
            let text = json(&variant);
            assert_eq!(text, format!("\"{}\"", variant.as_str()));
            assert_eq!(serde_json::from_str::<Sample>(&text).expect("it deserializes"), variant);
        }
        assert_eq!(Sample::parse("third"), None);
        assert!(Sample::First < Sample::Second, "ordering follows declaration order");
    }
}

mod chains {
    use super::ChainId;

    /// A new chain fails to compile here until it has a row.
    #[test]
    fn native_decimals_match_each_chains_smallest_unit() {
        let expected = [
            (ChainId::Bitcoin, 8),
            (ChainId::Litecoin, 8),
            (ChainId::Dogecoin, 8),
            (ChainId::BitcoinCash, 8),
            (ChainId::Zcash, 8),
            (ChainId::Ethereum, 18),
            (ChainId::Arbitrum, 18),
            (ChainId::Base, 18),
            (ChainId::Optimism, 18),
            (ChainId::Bsc, 18),
            (ChainId::Polygon, 18),
            (ChainId::Avalanche, 18),
            (ChainId::Solana, 9),
            (ChainId::Tron, 6),
            (ChainId::Xrp, 6),
            (ChainId::Ton, 9),
            (ChainId::Monero, 12),
        ];
        assert_eq!(expected.map(|(chain, _)| chain), ChainId::ALL);
        for (chain, decimals) in expected {
            assert_eq!(chain.native_decimals(), decimals, "{}", chain.as_str());
        }
    }
}

mod scripts {
    use super::ScriptKind;

    #[test]
    fn script_kinds_carry_their_bip44_purpose() {
        assert_eq!(ScriptKind::P2tr.purpose(), Some(86));
        assert_eq!(ScriptKind::P2wpkh.purpose(), Some(84));
        assert_eq!(ScriptKind::P2shP2wpkh.purpose(), Some(49));
        assert_eq!(ScriptKind::P2pkh.purpose(), Some(44));
    }

    #[test]
    fn a_ton_wallet_version_derives_under_no_purpose_of_its_own() {
        for kind in [
            ScriptKind::TonV5r1,
            ScriptKind::TonV4r2,
            ScriptKind::TonTelegram,
            ScriptKind::TonV3r2,
            ScriptKind::TonV3r1,
        ] {
            assert_eq!(kind.purpose(), None, "{kind}");
        }
    }
}

mod coins {
    use super::{ChainId, Coin, TokenId};

    #[test]
    fn every_coin_is_some_chains_or_some_tokens() {
        for coin in Coin::ALL {
            let is_native = ChainId::ALL.iter().any(|chain| chain.coin() == coin);
            let is_token = TokenId::ALL.iter().any(|token| token.coin() == coin);
            assert!(is_native || is_token, "{coin}");
        }
    }

    #[test]
    fn no_two_coins_share_a_symbol() {
        for (at, coin) in Coin::ALL.into_iter().enumerate() {
            let twin =
                Coin::ALL.into_iter().skip(at + 1).find(|other| other.symbol() == coin.symbol());
            assert_eq!(twin, None, "{} appears twice", coin.symbol());
        }
    }

    #[test]
    fn every_chain_names_its_own_coin() {
        let expected = [
            (ChainId::Bitcoin, "BTC", "Bitcoin"),
            (ChainId::Litecoin, "LTC", "Litecoin"),
            (ChainId::Dogecoin, "DOGE", "Dogecoin"),
            (ChainId::BitcoinCash, "BCH", "Bitcoin Cash"),
            (ChainId::Zcash, "ZEC", "Zcash"),
            (ChainId::Ethereum, "ETH", "Ethereum"),
            (ChainId::Arbitrum, "ETH", "Ethereum"),
            (ChainId::Base, "ETH", "Ethereum"),
            (ChainId::Optimism, "ETH", "Ethereum"),
            (ChainId::Bsc, "BNB", "BNB"),
            (ChainId::Polygon, "POL", "Polygon"),
            (ChainId::Avalanche, "AVAX", "Avalanche"),
            (ChainId::Solana, "SOL", "Solana"),
            (ChainId::Tron, "TRX", "TRON"),
            (ChainId::Xrp, "XRP", "XRP"),
            (ChainId::Ton, "GRAM", "Gram"),
            (ChainId::Monero, "XMR", "Monero"),
        ];
        assert_eq!(expected.map(|(chain, _, _)| chain), ChainId::ALL);
        for (chain, symbol, name) in expected {
            assert_eq!(chain.coin().symbol(), symbol, "{}", chain.as_str());
            assert_eq!(chain.coin().display_name(), name, "{}", chain.as_str());
        }
    }
}

mod cursors {
    use super::{ReservationSlot, ScanStream};

    #[test]
    fn every_label_names_a_family_and_a_stream() {
        for stream in ScanStream::ALL {
            assert_eq!(stream.as_str().matches('.').count(), 1, "{}", stream.as_str());
        }
        for slot in ReservationSlot::ALL {
            assert_eq!(slot.as_str().matches('.').count(), 1, "{}", slot.as_str());
        }
    }

    /// Stream and reservation names share one column.
    #[test]
    fn scan_streams_and_reservation_slots_share_no_label() {
        for stream in ScanStream::ALL {
            assert!(ReservationSlot::parse(stream.as_str()).is_none(), "{stream}");
        }
        for slot in ReservationSlot::ALL {
            assert!(ScanStream::parse(slot.as_str()).is_none(), "{slot}");
        }
    }
}
