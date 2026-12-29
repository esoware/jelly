use jelly_core::{ChainId, CoreError, KeyError, SecretText, WalletColor};
use jelly_engine::{AddressRecord, PassphraseInput};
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

#[tokio::test]
async fn bug_a_ton_phrase_is_named_when_restored_as_a_wallet() {
    const TON_SEED: &str = "fancy carpet hello mandate penalty trial consider property top vicious exit rebuild tragic profit urban major total month holiday sudden rib gather media vicious";
    let harness = harness().await;
    let phrase = SecretText::new(TON_SEED.to_owned());
    assert_eq!(harness.engine.second_reading(phrase.clone()).await.unwrap(), Some(ChainId::Ton));
    let (color, passphrase) = (WalletColor::default(), PassphraseInput::None);
    let refused =
        harness.engine.import_seed_wallet("ton", color, secret(PASSWORD), phrase, passphrase).await;
    let expected = KeyError::ChainSeedPhrase { chain: ChainId::Ton }.to_string();
    assert!(
        matches!(refused, Err(CoreError::InvalidInput { ref detail }) if *detail == expected),
        "{refused:?}"
    );
}
