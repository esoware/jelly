use jelly_core::{KeyError, PhraseLength};
use jelly_keypair::test_util::TEST_PHRASE;
use jelly_mnemonic::Mnemonic;
use proptest::{prelude::*, test_runner::RngSeed};

const PROPERTY_SEED: u64 = 20_261_021;

#[test]
fn phrase_whitespace_and_case_are_normalized() {
    let spaced = TEST_PHRASE.replace(' ', "\u{3000}");
    let mnemonic = Mnemonic::parse(&spaced).expect("ideographic spaces are whitespace");
    assert_eq!(mnemonic.phrase().as_str(), TEST_PHRASE);

    let mixed = Mnemonic::parse(
        "  Abandon\tabandon  abandon abandon abandon abandon abandon abandon abandon abandon abandon\nABOUT ",
    )
    .expect("the phrase parses");
    assert_eq!(mixed.phrase().as_str(), TEST_PHRASE);
}

#[test]
fn list_numbers_and_separators_are_not_words() {
    let numbered: Vec<String> =
        TEST_PHRASE.split(' ').enumerate().map(|(i, word)| format!("{}. {word}", i + 1)).collect();
    let glued: Vec<String> =
        TEST_PHRASE.split(' ').enumerate().map(|(i, word)| format!("{}){word}", i + 1)).collect();
    let each = |write: fn(usize, &str) -> String| {
        let words = TEST_PHRASE.split(' ').enumerate().map(|(i, word)| write(i + 1, word));
        words.collect::<Vec<_>>().join("\n")
    };
    for phrase in [
        numbered.join("\n"),
        glued.join(" "),
        TEST_PHRASE.replace(' ', ", "),
        format!("\"{TEST_PHRASE}\""),
        format!("{TEST_PHRASE}."),
        format!("\u{201c}{TEST_PHRASE}.\u{201d}"),
        each(|_, word| format!("'{word}'")),
        each(|number, word| format!("#{number} {word}")),
        each(|number, word| format!("{number}/ {word}")),
        each(|_, word| format!("\u{2022} {word}")),
    ] {
        assert_eq!(
            Mnemonic::parse(&phrase).expect("the phrase parses").phrase().as_str(),
            TEST_PHRASE,
            "{phrase}"
        );
    }
}

#[test]
fn a_word_cut_to_a_unique_start_of_four_letters_or_more_is_completed() {
    let phrase = "legal winner thank year wave sausage worth useful legal winner thank yellow";
    let stamped: Vec<&str> = phrase.split(' ').map(|word| &word[..word.len().min(4)]).collect();
    let mnemonic = Mnemonic::parse(&stamped.join(" ")).expect("four letters name a word");
    assert_eq!(mnemonic.phrase().as_str(), phrase);

    let short = TEST_PHRASE.replacen("abandon", "aba", 1);
    assert!(matches!(Mnemonic::parse(&short), Err(KeyError::UnknownWord { index: 0 })));
    let longer = TEST_PHRASE.replacen("abandon", "abandoned", 1);
    assert!(matches!(Mnemonic::parse(&longer), Err(KeyError::UnknownWord { index: 0 })));
}

/// From Electrum's `test_wallet_vertical.py` and `test_mnemonic.py`.
#[test]
fn bug_an_electrum_seed_is_named_and_not_called_wrong() {
    for seed in [
        "cycle rocket west magnet parrot shuffle foot correct salt library feed song",
        "bitter grass shiver impose acquire brush forget axis eager alone wine silver",
        "cram swing cover prefer miss modify ritual silly deliver chunk behind inform able",
        "  fRoSt pig brisk excIte novel rePort CamEra enlist axis nation nOVeL dEsert ",
        "bind clever room kidney crucial sausage spy edit canvas soul liquid ribbon slam open \
         alpha suffer gate relax voice carpet law hill woman tonight abstract",
    ] {
        let refused = Mnemonic::parse(seed);
        assert!(matches!(refused, Err(KeyError::ElectrumSeed)), "{seed}: {refused:?}");
    }
    let mistyped = "cycle rocket west magnet parrot shuffle foot correct salt library feed feed";
    assert!(matches!(Mnemonic::parse(mistyped), Err(KeyError::PhraseChecksum)));
}

/// Found by search. One phrase in 215 passes both checks, and it's a BIP-39 one more often.
#[test]
fn a_phrase_that_is_an_electrum_seed_too_still_parses() {
    let both = "faint install grace local bonus loan awesome remind wheat rule screen renew";
    assert_eq!(Mnemonic::parse(both).expect("a valid phrase").phrase().as_str(), both);
}

#[test]
fn malformed_phrases_are_rejected_with_their_reason() {
    let bad_checksum = TEST_PHRASE.replace("about", "abandon");
    assert!(matches!(Mnemonic::parse(&bad_checksum), Err(KeyError::PhraseChecksum)));

    let unknown = TEST_PHRASE.replacen("abandon", "notaword", 1);
    assert!(matches!(Mnemonic::parse(&unknown), Err(KeyError::UnknownWord { index: 0 })));
    let unknown_later = TEST_PHRASE.replace("about", "notaword");
    assert!(matches!(Mnemonic::parse(&unknown_later), Err(KeyError::UnknownWord { index: 11 })));

    assert!(matches!(
        Mnemonic::parse("abandon abandon about"),
        Err(KeyError::InvalidWordCount { got: 3 })
    ));
    assert!(matches!(Mnemonic::parse(""), Err(KeyError::InvalidWordCount { got: 0 })));
}

#[test]
fn entropy_of_an_illegal_length_is_rejected_with_its_length() {
    for entropy_bytes in [0usize, 15, 17, 31, 33, 64] {
        assert!(
            matches!(
                Mnemonic::from_entropy(&vec![0u8; entropy_bytes]),
                Err(KeyError::InvalidEntropyLength { got }) if got == entropy_bytes
            ),
            "{entropy_bytes} bytes of entropy is not a phrase"
        );
    }
}

#[test]
fn a_generated_phrase_has_the_requested_length_and_reparses_to_its_entropy() {
    for length in PhraseLength::ALL {
        let (word_count, entropy_bytes) = match length {
            PhraseLength::Twelve => (12, 16),
            PhraseLength::TwentyFour => (24, 32),
        };
        let mnemonic = Mnemonic::generate(length).expect("generate");
        assert_eq!(mnemonic.phrase().split(' ').count(), word_count);
        assert_eq!(mnemonic.with_entropy(<[u8]>::len), entropy_bytes);
        let again = Mnemonic::parse(&mnemonic.phrase()).expect("reparse");
        mnemonic.with_entropy(|entropy| {
            again.with_entropy(|reparsed| assert_eq!(reparsed, entropy));
        });
    }
}

#[test]
fn two_generated_phrases_differ() {
    let first = Mnemonic::generate(PhraseLength::TwentyFour).expect("generate");
    let second = Mnemonic::generate(PhraseLength::TwentyFour).expect("generate");
    assert_ne!(first.phrase().as_str(), second.phrase().as_str());
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 256,
        rng_seed: RngSeed::Fixed(PROPERTY_SEED),
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn entropy_round_trips_through_its_phrase(
        entropy in prop::sample::select(&[16usize, 20, 24, 28, 32])
            .prop_flat_map(|entropy_bytes| prop::collection::vec(any::<u8>(), entropy_bytes))
    ) {
        let mnemonic = Mnemonic::from_entropy(&entropy).expect("legal entropy");
        let back = Mnemonic::parse(&mnemonic.phrase()).expect("its own words parse");
        prop_assert!(back.with_entropy(|recovered| recovered == entropy.as_slice()));
    }
}
