use jelly_chains::chains;
use jelly_core::{
    AddressError, Amount, ChainId, KeyError, KeyKind, PaymentRequest, TokenId,
    test_util::key_material,
};
use jelly_keypair::test_util::BIP84_WIF;

/// The all-abandon BIP-39 test phrase at `m/44'/60'/0'/0/0`.
const HEX_KEY: &str = "1ab42cc412b618bdea3a599e3c9bae199ebf030895b039e9db1e30dafb12b727";
const ETHEREUM_ADDRESS: &str = "0x9858EfFD232B4033E47d90003D41EC34EcaEda94";

// The same phrase at `m/44'/145'/0'/0/0`, `m/44'/2'/0'/0/0`, and `m/44'/3'/0'/0/0`.
const BITCOIN_CASH_WIF: &str = "KxbEv3FeYig2afQp7QEA9R3gwqdTBFwAJJ6Ma7j1SkmZoxC9bAXZ";
const LITECOIN_WIF: &str = "T5b4RiWRs7XG8xZ2bCHBoJcn4JrpMTbGRFYXgoZHd7nD8izwqhMK";
const DOGECOIN_WIF: &str = "QPkeC1ZfHx3c9g7WTj9cQ8gnvk2iSAfAcbq1aVAWjNTwDAKfZUzx";

/// From knaccc/subaddress-js.
const MONERO_SEED: &str = "vary ambush western rafts session laboratory jerseys napkin muffin exult tolerant efficient ensign fewest sulking wonders pledge alerts acquire tubes rogue outbreak lifestyle lopped pledge";

/// The PBKDF2 test vector of the Web3 Secret Storage Definition.
const KEYSTORE: &str = r#"{"crypto":{"cipher":"aes-128-ctr","cipherparams":{"iv":"6087dab2f9fdbbfaddc31a909735c1e6"},"ciphertext":"5318b4d5bcd28de64ee5559e671353e16f075ecae9f99c7a79a38af5f869aa46","kdf":"pbkdf2","kdfparams":{"c":262144,"dklen":32,"prf":"hmac-sha256","salt":"ae3cd4e7013836a3df6bd7241b12db061dbe2c6785853cce422d148a624ce0bd"},"mac":"517ead924a9d0dc3124507e3393d175ce3ff7c1e96529c6c555ce9e51205e9b2"},"id":"3198bc9c-6672-5ab3-d995-4942343ae5b6","version":3}"#;

fn hex_address(chain: ChainId) -> Result<String, KeyError> {
    let imported = chains().import_key(chain, HEX_KEY, None)?;
    let script = chains().spec(chain).resolve_script(None, imported.named_script)?;
    chains().entry(chain).address(&imported.material, script)
}

/// Skips the import, which a chain without standalone keys refuses.
fn default_address(chain: ChainId) -> Result<String, KeyError> {
    let spec = chains().spec(chain);
    let script = spec.resolve_script(None, None)?;
    chains().entry(chain).address(&key_material(spec.key_kind, 7), script)
}

/// The app opens a contract in the explorer the way it opens an address, and finds the listed
/// token behind a search result by its exact spelling.
#[test]
fn every_listed_contract_is_spelled_as_its_chain_spells_it_and_reads_as_an_address() {
    for token in TokenId::ALL {
        let (chain, contract) = (token.chain(), token.contract());
        let spelled = chains().token_contract(chain, contract).expect("the contract is valid");
        assert_eq!(spelled, contract, "{token:?}");
        assert!(chains().spec(chain).explorer_address_url.is_some(), "{chain:?}");
        chains().validate_address(chain, contract).expect("the explorer takes the contract");
    }
}

/// From the token selection test of mytonwallet, `src/global/selectors/transfer.test.ts`.
#[test]
fn an_address_is_accepted_by_its_own_family_and_named_by_every_other_chain() {
    const EVM: [ChainId; 7] = [
        ChainId::Ethereum,
        ChainId::Arbitrum,
        ChainId::Base,
        ChainId::Optimism,
        ChainId::Bsc,
        ChainId::Polygon,
        ChainId::Avalanche,
    ];
    let cases: [(&str, &[ChainId]); 6] = [
        ("TBvwz11CKdgBymTtF7Q6UfhGWQyEqNrodT", &[ChainId::Tron]),
        ("1BoatSLRHtKNngkdXEeobR76b53LETtpyT", &[ChainId::Bitcoin, ChainId::BitcoinCash]),
        ("bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq", &[ChainId::Bitcoin]),
        ("0x742d35Cc6634C0532925a3b844Bc454e4438f44e", &EVM),
        ("35YT7tt9edJbroEKaC3T3XY4cLNWKtVzmyTEfW8LHPEA", &[ChainId::Solana]),
        ("EQAIsixsrb93f9kDyplo_bK5OdgW5r0WCcIJZdGOUG1B282S", &[ChainId::Ton]),
    ];
    for (address, family) in cases {
        for chain in ChainId::ALL {
            let checked = chains().validate_address(chain, address);
            if family.contains(&chain) {
                checked.unwrap_or_else(|error| panic!("{address} on {chain:?}: {error}"));
                continue;
            }
            let expected =
                AddressError::OtherChain { found: family[0], is_shared: family.len() > 1, chain };
            assert_eq!(checked.unwrap_err().to_string(), expected.to_string(), "{chain:?}");
        }
    }
}

#[test]
fn a_contract_of_another_chain_is_named() {
    let refused = |chain, contract| chains().token_contract(chain, contract).unwrap_err();
    assert_eq!(
        refused(ChainId::Ethereum, TokenId::UsdtTrc20.contract()).to_string(),
        "This address belongs to TRON. Enter an address for Ethereum."
    );
    assert_eq!(
        refused(ChainId::Tron, TokenId::UsdtErc20.contract()).to_string(),
        "This address belongs to Ethereum or another chain with the same format. Enter an address for TRON."
    );
}

#[test]
fn marks_that_draw_nothing_are_dropped_only_around_an_address() {
    for chain in ChainId::ALL {
        let address = default_address(chain).unwrap();
        let expected = chains().validate_address(chain, &address).unwrap();
        for pasted in [
            format!("\u{200b}{address}"),
            format!("\u{202a}{address}\u{202c} "),
            format!(" \u{200e}{address}\u{feff}"),
        ] {
            let checked = chains().validate_address(chain, &pasted);
            assert_eq!(checked.expect("the marks are dropped"), expected, "{chain:?}");
        }
        let (start, end) = address.split_at(address.len() / 2);
        chains()
            .validate_address(chain, &format!("{start}\u{200b}{end}"))
            .expect_err("a mark inside the address");
    }
    let contract = TokenId::UsdcErc20.contract();
    let pasted = format!("\u{2066}{contract}\u{2069}");
    assert_eq!(chains().token_contract(ChainId::Ethereum, &pasted).unwrap(), contract);
}

#[test]
fn a_name_is_refused_as_a_name() {
    for chain in ChainId::ALL {
        for name in ["vitalik.eth", "alice.ton", "alice.sol", "donate.getmonero.org"] {
            let refused = chains().payment_request(chain, name);
            assert!(
                matches!(refused, Err(KeyError::Address(AddressError::Name))),
                "{name} on {chain:?}: {refused:?}"
            );
        }
        let link = chains().payment_request(chain, "https://example.com/pay?to=1");
        assert!(!matches!(link, Err(KeyError::Address(AddressError::Name))), "{link:?}");
    }
}

#[test]
fn a_payment_uri_of_another_chain_is_the_wrong_network() {
    let addresses: Vec<(ChainId, String)> =
        ChainId::ALL.into_iter().map(|chain| (chain, default_address(chain).unwrap())).collect();
    for chain in ChainId::ALL {
        let own_scheme = chains().spec(chain).uri_scheme;
        for (other, address) in &addresses {
            let scheme = chains().spec(*other).uri_scheme;
            if scheme == own_scheme {
                continue;
            }
            let target = address.strip_prefix(&format!("{scheme}:")).unwrap_or(address);
            let uri = format!("{scheme}:{target}");
            let refused = chains().validate_address(chain, &uri);
            let Err(KeyError::Address(AddressError::WrongNetwork { chain: refused_on })) = refused
            else {
                panic!("{uri} on {chain:?}: {refused:?}");
            };
            assert_eq!(refused_on, chain, "{uri}");
        }
    }
}

#[test]
fn bug_a_ripple_payment_uri_is_the_wrong_network_on_every_other_chain() {
    let uri = format!("ripple:{}", default_address(ChainId::Xrp).unwrap());
    chains().validate_address(ChainId::Xrp, &uri).expect("XRP reads its own request");
    for chain in ChainId::ALL.into_iter().filter(|chain| *chain != ChainId::Xrp) {
        let refused = chains().validate_address(chain, &uri);
        assert!(
            matches!(refused, Err(KeyError::Address(AddressError::WrongNetwork { .. }))),
            "expected the wrong network on {chain:?}, got {refused:?}"
        );
    }
}

#[test]
fn a_key_of_another_chain_names_the_format_it_is_in() {
    let solana_keypair =
        chains().entry(ChainId::Solana).export_key(&key_material(KeyKind::Ed25519Seed, 7)).unwrap();
    let cases = [
        (ChainId::Bitcoin, LITECOIN_WIF.to_owned(), "Litecoin WIF key"),
        (ChainId::Bitcoin, DOGECOIN_WIF.to_owned(), "Dogecoin WIF key"),
        (ChainId::Ethereum, solana_keypair.as_str().to_owned(), "Solana keypair"),
        (ChainId::Solana, KEYSTORE.to_owned(), "keystore file"),
        (ChainId::Ethereum, BIP84_WIF.to_owned(), "Bitcoin WIF key"),
        (ChainId::Litecoin, BIP84_WIF.to_owned(), "Bitcoin WIF key"),
        (ChainId::Litecoin, format!("p2wpkh:{BIP84_WIF}"), "Bitcoin WIF key"),
        (ChainId::Dogecoin, BITCOIN_CASH_WIF.to_owned(), "Bitcoin WIF key"),
    ];
    for (chain, input, format) in cases {
        let refused = chains().import_key(chain, &input, None);
        let Err(KeyError::WrongChain { format: named, chain: refused_on }) = refused else {
            panic!("{format} on {chain:?}: {refused:?}");
        };
        assert_eq!((named, refused_on), (format, chain));
    }
}

/// Naming Monero would send the user to a chain that takes no standalone keys.
#[test]
fn a_monero_seed_is_named_as_no_chains_key() {
    for chain in [ChainId::Bitcoin, ChainId::Solana, ChainId::Monero] {
        let refused = chains().import_key(chain, MONERO_SEED, None);
        assert!(matches!(refused, Err(KeyError::UnknownFormat)), "{chain:?}: {refused:?}");
    }
}

/// Bitcoin Cash and Zcash write their keys with Bitcoin's WIF version byte.
#[test]
fn a_bitcoin_version_wif_imports_on_every_chain_that_shares_it() {
    for wif in [BIP84_WIF, BITCOIN_CASH_WIF] {
        let secrets: Vec<Vec<u8>> = [ChainId::Bitcoin, ChainId::BitcoinCash, ChainId::Zcash]
            .into_iter()
            .map(|chain| {
                chains().import_key(chain, wif, None).unwrap().material.with_bytes(<[u8]>::to_vec)
            })
            .collect();
        assert!(secrets.iter().all(|secret| *secret == secrets[0]), "{wif}");
    }
}

#[test]
fn bare_hex_imports_to_a_valid_address_on_every_chain_that_holds_standalone_keys() {
    let can_hold_keys = |chain: &ChainId| chains().spec(*chain).can_hold_standalone_keys();
    for chain in ChainId::ALL.into_iter().filter(can_hold_keys) {
        let address = hex_address(chain).unwrap();
        let validated = chains().validate_address(chain, &address).unwrap();
        assert_eq!(validated.value(), address, "{chain:?}");
    }
    assert_eq!(hex_address(ChainId::Ethereum).unwrap(), ETHEREUM_ADDRESS);
}

#[test]
fn a_payment_link_is_read_whole_on_the_chain_it_is_for() {
    const TON_ADDRESS: &str = "UQDv2YSmlrlLH3hLNOVxC8FcQf4F9eGNs4vb2zKma4txo6i3";
    let request = format!(" ton://transfer/{TON_ADDRESS}?text=order%207 ");
    let read = chains().payment_request(ChainId::Ton, &request).unwrap();
    let comment = Some(String::from("order 7"));
    assert_eq!(read, PaymentRequest { comment, ..PaymentRequest::to(TON_ADDRESS) });

    let lowercase = ETHEREUM_ADDRESS.to_ascii_lowercase();
    let read =
        chains().payment_request(ChainId::Ethereum, &format!("ethereum:{lowercase}?value=1"));
    let amount = Some(Amount::from_base_units(1));
    assert_eq!(read.unwrap(), PaymentRequest::to(ETHEREUM_ADDRESS).of_coin(amount));
    assert!(matches!(
        chains().payment_request(ChainId::Ethereum, "bitcoin:bc1q"),
        Err(KeyError::Address(AddressError::WrongNetwork { chain: ChainId::Ethereum }))
    ));
}

#[test]
fn a_plain_address_asks_for_no_asset_on_any_chain() {
    for chain in ChainId::ALL {
        let address = default_address(chain).unwrap();
        let read = chains().payment_request(chain, &address).unwrap();
        assert_eq!(read, PaymentRequest::to(address), "{chain:?}");
    }
}

/// A lookalike is found by what comes after the prefix, on every chain whose addresses it can be
/// one of.
#[test]
fn every_chain_says_what_its_addresses_start_with_and_who_shares_them() {
    let table = chains();
    for chain in ChainId::ALL {
        let (spec, address) = (table.spec(chain), default_address(chain).unwrap());
        let has_prefix = spec.address_prefixes.iter().any(|prefix| address.starts_with(prefix));
        assert_eq!(has_prefix, chain != ChainId::Solana, "{address}");
        assert_eq!(table.entry(chain).listed_spelling(&address), address, "{chain:?}");
        for other in ChainId::ALL {
            let is_shared = table.entry(other).validate_address(&address).is_ok();
            let is_same_family = spec.address_family == table.spec(other).address_family;
            assert_eq!(is_shared, is_same_family, "{address} on {other:?}");
        }
    }
}
