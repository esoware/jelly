mod payment_uris {
    use jelly_core::{AddressError, Amount, ChainId, PaymentUri, payment_uri};

    #[test]
    fn a_uri_splits_into_its_target_and_query() {
        let uri = payment_uri("bitcoin", " BITCOIN:bc1q?amount=1&label=x ").expect("a uri");
        assert_eq!(uri.target, "bc1q");
        assert_eq!(uri.query, "amount=1&label=x");
        assert_eq!(uri.param("label"), Some("x"));
        assert_eq!(uri.param("memo"), None);
        assert_eq!(uri.params().count(), 2);
    }

    #[test]
    fn a_double_slash_and_a_missing_query_are_both_fine() {
        let uri = payment_uri("ethereum", "ethereum://0xabc").expect("a uri");
        assert_eq!(uri, PaymentUri { target: "0xabc", query: "" });
        assert_eq!(uri.params().count(), 0);
    }

    #[test]
    fn another_scheme_or_no_scheme_is_not_a_uri() {
        assert_eq!(payment_uri("bitcoin", "litecoin:ltc1q"), None);
        assert_eq!(payment_uri("bitcoin", "bc1q"), None);
    }

    #[test]
    fn parameter_names_are_percent_decoded_and_values_are_not() {
        let uri = payment_uri("solana", "solana:abc?%6Demo=hi%20there").expect("a uri");
        assert_eq!(uri.param("memo"), Some("hi%20there"));
    }

    const fn request(query: &str) -> PaymentUri<'_> {
        PaymentUri { target: "bc1q", query }
    }

    #[test]
    fn a_required_or_repeated_parameter_voids_the_request() {
        let unsupported = Err(AddressError::UnsupportedRequest { chain: ChainId::Bitcoin });
        for query in ["REQ-POP=1", "%72eq-pop=1", "a=1&A=2", "a=1&%61=2"] {
            assert_eq!(request(query).check(ChainId::Bitcoin), unsupported, "{query}");
        }
        for query in ["", "a=1&b=1", "require=1"] {
            assert_eq!(request(query).check(ChainId::Bitcoin), Ok(()), "{query}");
        }
    }

    #[test]
    fn a_requested_amount_is_plain_decimals_and_more_than_zero() {
        let coins = |query| request(query).coins("amount", ChainId::Bitcoin);
        assert_eq!(coins("label=1"), Ok(None));
        assert_eq!(coins("AMOUNT=20.3"), Ok(Some(Amount::from_base_units(2_030_000_000))));
        assert_eq!(
            request("amount=5").amount("amount", ChainId::Ton, 0),
            Ok(Some(Amount::from_base_units(5)))
        );
        for query in ["amount=", "amount=1e5", "amount=1,5", "amount=0.0", "amount=0.000000001"] {
            let refused = Err(AddressError::RequestedAmount { chain: ChainId::Bitcoin });
            assert_eq!(coins(query), refused, "{query}");
        }
    }
}

mod phrases {
    use jelly_core::phrase_words;

    #[test]
    fn list_numbers_and_separators_are_not_words() {
        let words: Vec<&str> = phrase_words("1. abandon, 2)ability;3: able\n4-about").collect();
        assert_eq!(words, ["abandon", "ability", "able", "about"]);
        assert_eq!(phrase_words("   ").count(), 0);
    }
}
