use jelly_core::{ChainId, CoreError, KeyError};
use jelly_engine::{AddressRecord, PassphraseInput};
use jelly_keypair::test_util::TEST_PHRASE;
use jelly_mnemonic::Mnemonic;

use crate::common::{Harness, harness, secret_text};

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
    harness.engine.import_private_key(chain, secret_text(input), None, None, None).await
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

/// The first from `MyTonWallet`'s `tonMnemonic.ts`, the second from tonlib-core.
#[tokio::test]
async fn bug_a_ton_phrase_is_named_when_restored_as_a_wallet() {
    let harness = harness().await;
    let mistyped = TWENTY_FOUR_WORDS.replace("lava", "trap");
    let ton = KeyError::ChainSeedPhrase { chain: ChainId::Ton }.to_string();
    let checksum = "The seed phrase checksum is incorrect. Check the words and their order.";
    for (phrase, reading, expected) in [
        (
            "this solve pencil path magnet sea extra input kangaroo economy home define spoil \
             anger arctic document van display devote monitor wedding exile jewel cause",
            Some(ChainId::Ton),
            ton.as_str(),
        ),
        (
            "fancy carpet hello mandate penalty trial consider property top vicious exit rebuild \
             tragic profit urban major total month holiday sudden rib gather media vicious",
            Some(ChainId::Ton),
            ton.as_str(),
        ),
        (mistyped.as_str(), None, checksum),
    ] {
        assert_eq!(harness.engine.second_reading(secret_text(phrase)).await.unwrap(), reading);
        let refused = harness.restore(phrase, PassphraseInput::None).await;
        assert!(
            matches!(refused, Err(CoreError::InvalidInput { ref detail }) if detail == expected),
            "{refused:?}"
        );
    }
    assert!(harness.engine.list_wallets().await.unwrap().is_empty());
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
        harness.restore(phrase, PassphraseInput::None).await.unwrap();
        let reading = harness.engine.second_reading(secret_text(phrase)).await;
        assert_eq!(reading.unwrap(), Some(ChainId::Ton));
        import(&harness, ChainId::Ton, phrase).await.expect("TON reads it as a key");
    }
    for phrase in [TEST_PHRASE, TWENTY_FOUR_WORDS] {
        let reading = harness.engine.second_reading(secret_text(phrase)).await;
        assert_eq!(reading.unwrap(), None);
    }
}
