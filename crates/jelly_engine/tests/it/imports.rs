use jelly_core::{ChainId, CoreError, SecretText, WalletColor};
use jelly_engine::{AddressRecord, PassphraseInput, WalletRecord};
use jelly_keypair::test_util::TEST_PHRASE;
use jelly_mnemonic::Mnemonic;

use crate::common::{Harness, PASSWORD, harness, secret};

const SEED_PHRASE: &str =
    "This is a seed phrase, not a private key. Restore it as a wallet instead.";

/// Every word shares its first three letters with a Monero word, as in about one 24-word
/// phrase in thirty. Monero matches words by those letters.
const TWENTY_FOUR_WORDS: &str = "secret busy topic cage length tragic soon smooth fragile slender secret thank alone dilemma camera relief song firm that country inject energy trap lava";

/// From knaccc/subaddress-js.
const MONERO_SEED: &str = "vary ambush western rafts session laboratory jerseys napkin muffin exult tolerant efficient ensign fewest sulking wonders pledge alerts acquire tubes rogue outbreak lifestyle lopped pledge";

async fn import(
    harness: &Harness,
    chain: ChainId,
    input: &str,
) -> Result<AddressRecord, CoreError> {
    harness
        .engine
        .import_private_key(chain, SecretText::new(input.to_owned()), None, None, None)
        .await
}

fn is_named_a_seed_phrase(outcome: &Result<AddressRecord, CoreError>) -> bool {
    matches!(outcome, Err(CoreError::InvalidInput { detail }) if detail == SEED_PHRASE)
}

#[tokio::test]
async fn a_seed_phrase_is_named_rather_than_read_as_a_key() {
    let harness = harness().await;
    harness.seed_wallet("keys").await;
    for chain in [ChainId::Bitcoin, ChainId::Ethereum, ChainId::Solana] {
        let refused = import(&harness, chain, TEST_PHRASE).await;
        assert!(is_named_a_seed_phrase(&refused), "{chain:?}: {refused:?}");
    }
}

#[tokio::test]
async fn a_twenty_four_word_seed_phrase_is_named_rather_than_read_as_a_monero_seed() {
    assert_eq!(Mnemonic::parse(TWENTY_FOUR_WORDS).unwrap().phrase().split(' ').count(), 24);
    let harness = harness().await;
    harness.seed_wallet("keys").await;
    for chain in [ChainId::Bitcoin, ChainId::Ethereum] {
        let refused = import(&harness, chain, TWENTY_FOUR_WORDS).await;
        assert!(
            is_named_a_seed_phrase(&refused),
            "expected {chain:?} to name the phrase a seed phrase, as it does a 12-word one, \
             got {refused:?}"
        );
    }
}

#[tokio::test]
async fn a_seed_phrase_that_is_no_ton_seed_is_named_on_ton() {
    let twenty_four = format!("{} art", ["abandon"; 23].join(" "));
    assert_eq!(Mnemonic::parse(&twenty_four).unwrap().phrase().split(' ').count(), 24);
    let harness = harness().await;
    harness.seed_wallet("keys").await;
    for phrase in [TEST_PHRASE, twenty_four.as_str()] {
        let refused = import(&harness, ChainId::Ton, phrase).await;
        assert!(
            is_named_a_seed_phrase(&refused),
            "expected a valid BIP-39 phrase that is no TON seed to be named a seed phrase, \
             as on every other chain, got {refused:?}"
        );
    }
}

/// Monero's scanner watches only the wallet's own account, so a standalone key there
/// would never show its funds.
#[tokio::test]
async fn monero_holds_no_standalone_keys() {
    let harness = harness().await;
    harness.seed_wallet("keys").await;
    let refused = import(&harness, ChainId::Monero, MONERO_SEED).await;
    assert!(matches!(refused, Err(CoreError::Unsupported(_))), "{refused:?}");
    let refused = harness.engine.create_imported_address(ChainId::Monero, None, None).await;
    assert!(matches!(refused, Err(CoreError::Unsupported(_))), "{refused:?}");
    assert!(harness.engine.list_addresses(Some(ChainId::Monero)).await.unwrap().is_empty());
}

async fn restore(harness: &Harness, phrase: &str) -> Result<WalletRecord, CoreError> {
    let phrase = SecretText::new(phrase.to_owned());
    let (color, password) = (WalletColor::default(), secret(PASSWORD));
    harness
        .engine
        .import_seed_wallet("restored", color, password, phrase, PassphraseInput::None, None)
        .await
}

/// The first from `MyTonWallet`'s `tonMnemonic.ts`, the second from tonlib-core.
#[tokio::test]
async fn bug_a_ton_phrase_is_named_when_restored_as_a_wallet() {
    let harness = harness().await;
    for phrase in [
        "this solve pencil path magnet sea extra input kangaroo economy home define spoil anger \
         arctic document van display devote monitor wedding exile jewel cause",
        "fancy carpet hello mandate penalty trial consider property top vicious exit rebuild \
         tragic profit urban major total month holiday sudden rib gather media vicious",
    ] {
        let refused = restore(&harness, phrase).await;
        let Err(CoreError::InvalidInput { detail }) = &refused else {
            panic!("{refused:?}");
        };
        assert_eq!(
            detail,
            "These words are not a wallet's seed phrase, but they match a TON one. Check them, or \
             create a wallet and import them as a key on TON."
        );
    }
    let mistyped = TWENTY_FOUR_WORDS.replace("lava", "trap");
    let refused = restore(&harness, &mistyped).await;
    assert!(
        matches!(&refused, Err(CoreError::InvalidInput { detail })
            if detail == "The seed phrase checksum is incorrect. Check the words and their order."),
        "{refused:?}"
    );
    assert!(harness.engine.list_wallets().await.unwrap().is_empty());
}

#[tokio::test]
async fn a_monero_seed_is_named_when_restored_as_a_wallet() {
    let harness = harness().await;
    let polyseed = "pulse tone truth head invite orphan sock wet crumble oven price corn pilot \
                    antenna luxury strategy";
    let encrypted = "engage galaxy outside brand worry swear lounge day kitten need trade odor \
                     section abandon battle bench";
    for words in [MONERO_SEED, polyseed, encrypted] {
        let refused = restore(&harness, words).await;
        assert!(
            matches!(&refused, Err(CoreError::InvalidInput { detail })
                if detail == "These words restore only a Monero account. Create a wallet and \
                              enter them as its Monero seed."),
            "{refused:?}"
        );
    }
    let refused = restore(&harness, &["zoo"; 16].join(" ")).await;
    assert!(
        matches!(&refused, Err(CoreError::InvalidInput { detail })
            if detail == "Enter 12, 15, 18, 21 or 24 words. You entered 16."),
        "{refused:?}"
    );
}

/// Both found by search.
#[tokio::test]
async fn a_phrase_that_is_a_ton_one_too_is_restored_and_its_second_reading_told() {
    let harness = harness().await;
    for phrase in [
        "nominee nation pyramid transfer wild elder ranch suspect honey spike finger hidden donor \
         cliff useful disagree average walnut modify color profit coach system cat",
        "scrub quote monster wealth depth crisp used female void beyond black ice liberty grain \
         dawn health lunar chapter scale seminar pipe erase abandon mail",
    ] {
        restore(&harness, phrase).await.unwrap();
        let reading = harness.engine.second_reading(SecretText::new(phrase.to_owned())).await;
        assert_eq!(reading.unwrap(), Some(ChainId::Ton));
        import(&harness, ChainId::Ton, phrase).await.expect("TON reads it as a key");
    }
    for phrase in [TEST_PHRASE, TWENTY_FOUR_WORDS] {
        let reading = harness.engine.second_reading(SecretText::new(phrase.to_owned())).await;
        assert_eq!(reading.unwrap(), None);
    }
}
