use jelly_core::{ChainId, Transport};
use jelly_net::{Endpoint, EndpointOrigin, NetError, UrlRejection};

#[test]
fn nonsense_is_refused_without_echoing_it_back() {
    for (input, reason) in [
        ("", UrlRejection::Empty),
        ("   ", UrlRejection::Empty),
        ("example.com", UrlRejection::Unparsable),
        ("ftp://example.com", UrlRejection::UnsupportedScheme),
        ("https://", UrlRejection::Unparsable),
    ] {
        let error =
            Endpoint::parse(ChainId::Ethereum, Transport::HttpJsonrpc, input).expect_err(input);
        assert!(
            matches!(error, NetError::InvalidUrl { reason: found } if found == reason),
            "{input}"
        );
        assert!(!error.to_string().contains("example.com"), "{input}");
    }
}

#[test]
fn declaration_order_is_preference_order_among_origins() {
    assert!(EndpointOrigin::Pinned < EndpointOrigin::User);
    assert!(EndpointOrigin::User < EndpointOrigin::Default);
}

#[test]
fn a_hostname_that_starts_with_127_is_not_loopback() {
    for input in ["http://127.attacker.example", "http://127.0.0.1.attacker.example:8545"] {
        let parsed = Endpoint::parse(ChainId::Ethereum, Transport::HttpJsonrpc, input);
        assert!(
            matches!(
                parsed,
                Err(NetError::InvalidUrl { reason: UrlRejection::PlaintextNotAllowed })
            ),
            "{input} was admitted as plaintext loopback: {parsed:?}"
        );
    }
}
