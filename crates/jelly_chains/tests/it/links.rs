use jelly_chains::chains;
use jelly_core::{
    AddressError, Amount, ChainId, KeyError, KeyKind, PaymentRequest, test_util::key_material_of,
};
use proptest::prelude::*;
use proptest::test_runner::RngSeed;

const PROPERTY_SEED: u64 = 20_261_228;

fn linked_chains() -> Vec<ChainId> {
    ChainId::ALL.into_iter().filter(|chain| chains().spec(*chain).has_payment_links).collect()
}

/// The one of a key whose bytes are `seed`, in each kind of address the chain has.
fn address_of(chain: ChainId, seed: [u8; 32], script_index: usize) -> String {
    let (entry, spec) = (chains().entry(chain), chains().spec(chain));
    let key = key_material_of(spec.key_kind, seed.to_vec());
    let kinds = spec.script_kinds;
    let script = (!kinds.is_empty()).then(|| kinds[script_index % kinds.len()]);
    entry.address(&key, script).expect("every key has an address")
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 512,
        rng_seed: RngSeed::Fixed(PROPERTY_SEED),
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    /// As `components/zip321/src/lib.rs` in librustzcash checks of its own requests.
    #[test]
    fn a_link_that_jelly_writes_is_one_that_it_reads(
        chain in prop::sample::select(linked_chains()),
        // Below the order of every curve.
        first in 1u8..0x10,
        rest: [u8; 31],
        script_index: usize,
        units in prop_oneof![0u64..100_000_000, any::<u64>()],
    ) {
        let mut seed = [first; 32];
        seed[1..].copy_from_slice(&rest);
        // Monero's scalars are in the other order.
        if chains().spec(chain).key_kind == KeyKind::MoneroSpend {
            seed.reverse();
        }
        let address = address_of(chain, seed, script_index);
        let amount = Amount::from(units);
        match chains().payment_link(chain, &address, amount) {
            Ok(link) => {
                let read = chains().payment_request(chain, &link).unwrap();
                let wanted = PaymentRequest::to(&address).of_coin(Some(amount));
                prop_assert_eq!(read, wanted, "{}", link);
            }
            Err(KeyError::Address(AddressError::AmountOutOfRange { least, most, .. })) => {
                prop_assert!(amount < least || amount > most, "{} on {:?}", amount, chain);
            }
            Err(error) => prop_assert!(false, "{address}: {error}"),
        }
    }
}

#[test]
fn a_link_asks_for_what_the_chain_can_carry() {
    let ask = |chain, units| {
        chains().payment_link(chain, &address_of(chain, [7; 32], 0), Amount::from_base_units(units))
    };
    let one_coin = |chain: ChainId| 10_u128.pow(chain.native_decimals().into());
    for chain in ChainId::ALL {
        let asked = ask(chain, one_coin(chain));
        assert_eq!(asked.is_ok(), linked_chains().contains(&chain), "{asked:?}");
    }
    // Bitcoin Core's dust limits of a taproot and a segwit output.
    for (script_index, least_sats, least) in [(0, 330, "0.0000033"), (1, 294, "0.00000294")] {
        let address = address_of(ChainId::Bitcoin, [7; 32], script_index);
        let ask = |sats| chains().payment_link(ChainId::Bitcoin, &address, Amount::from(sats));
        let refused = ask(least_sats - 1).unwrap_err().to_string();
        assert_eq!(refused, format!("Enter an amount from {least} BTC to 21000000 BTC."));
        assert!(ask(least_sats).unwrap().ends_with(&format!("?amount={least}")));
    }
    let ton = ask(ChainId::Ton, 1).unwrap();
    assert!(ton.starts_with("ton://transfer/UQ") && ton.ends_with("?amount=1"), "{ton}");
    let cash = ask(ChainId::BitcoinCash, one_coin(ChainId::BitcoinCash)).unwrap();
    assert!(cash.starts_with("bitcoincash:q") && cash.ends_with("?amount=1"), "{cash}");
    for chain in linked_chains() {
        ask(chain, 0).unwrap_err();
    }
}
