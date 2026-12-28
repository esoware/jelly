use jelly_bitcoin::ENTRY;
use jelly_core::{AddressError, Amount, ChainId};
use jelly_utxo::test_util::assert_address_vectors;

const VECTORS_JSON: &str = include_str!("../vectors/addresses.json");

#[test]
fn each_address_vector_gives_its_recorded_result() {
    assert_address_vectors(ENTRY, VECTORS_JSON, 8, 11);
}

#[test]
fn bitcoin_tells_a_bad_checksum_from_another_networks_address() {
    let checksum = AddressError::Checksum { chain: ChainId::Bitcoin };
    let network = AddressError::WrongNetwork { chain: ChainId::Bitcoin };
    for (address, want) in [
        ("bc1qcr8te4kr609gcawutmrza0j4xv80jy8z306fyv", checksum),
        ("1LqBGSKuX5yYUonjxT5qGfpUsXKYYWeabB", checksum),
        ("ltc1qjmxnz78nmc8nq77wuxh25n2es7rzm5c2rkk4wh", network),
        ("LUWPbpM43E2p7ZSh8cyTBEkvpHmr3cB8Ez", network),
    ] {
        assert_eq!(ENTRY.validate_address(address), Err(want), "{address}");
    }
}

/// The invoice is from Electrum's `tests/test_bolt11.py`, the address from BIP-352's test vectors.
#[test]
fn what_people_paste_for_an_address_is_refused_by_name() {
    let invoice = "lnbc1ps9zprzpp5qqqsyqcyq5rqwzqfqqqsyqcyq5rqwzqfqqqsyqcyq5rqwzqfqypqsp5zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zygsdqq9qypqszpyrpe4tym8d3q87d43cgdhhlsrt78epu7u99mkzttmt2wtsx0304rrw50addkryfrd3vn3zy467vxwlmf4uz7yvntuwjr2hqjl9lw5cqwtp2dy";
    let silent = "sp1qqgrz6j0lcqnc04vxccydl0kpsj4frfje0ktmgcl2t346hkw30226xqupawdf48k8882j0strrvcmgg2kdawz53a54dd376ngdhak364hzcmynqtn";
    for (pasted, name) in [
        (invoice.to_owned(), "Lightning invoice"),
        (invoice.to_uppercase(), "Lightning invoice"),
        (format!("lightning:{invoice}"), "Lightning invoice"),
        (silent.to_owned(), "silent payment address"),
    ] {
        let refused = ENTRY.validate_address(&pasted).unwrap_err();
        assert!(matches!(refused, AddressError::Refused { .. }), "{pasted}: {refused}");
        assert!(refused.to_string().contains(name), "{pasted}: {refused}");
    }
}

/// The bounds of electrum's `tests/test_payment_identifier.py`, and the amounts that
/// librustzcash's `components/payment_uri/tests/parse.rs` refuses.
#[test]
fn a_request_for_an_amount_that_cannot_be_paid_is_refused() {
    let request = |amount: &str| {
        ENTRY.payment_request(&format!("bitcoin:1RustyRX2oai4EYYDpQGWvEL62BBGqN9T?amount={amount}"))
    };
    for amount in [
        "-1",
        "21000001",
        "0",
        "1e5",
        "",
        "abc",
        "1.123456789",
        "999999999999999999999",
        "200000000000000000",
    ] {
        assert_eq!(
            request(amount),
            Err(AddressError::RequestedAmount { chain: ChainId::Bitcoin }),
            "{amount}"
        );
    }
    for (amount, sats) in [("1.12345678", 112_345_678), ("21000000", 2_100_000_000_000_000)] {
        assert_eq!(request(amount).unwrap().amount, Some(Amount::from_base_units(sats)));
    }
}
