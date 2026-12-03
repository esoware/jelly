use std::fmt;
use std::iter;

use bip39::Language;
use jelly_core::{KeyError, PhraseLength, phrase_words, random_fill};
use jelly_keypair::Seed;
use sha2::Sha512;
use unicode_normalization::UnicodeNormalization as _;
use zeroize::Zeroizing;

/// Fixed by BIP-39, so never raise it.
const SEED_ROUNDS: u32 = 2048;

const SEED_SALT_PREFIX: &str = "mnemonic";

/// The library's `zeroize` feature wipes the word indices on drop.
pub struct Mnemonic(bip39::Mnemonic);

impl Mnemonic {
    pub fn generate(length: PhraseLength) -> Result<Self, KeyError> {
        let entropy_bytes = match length {
            PhraseLength::Twelve => 16,
            PhraseLength::TwentyFour => 32,
        };
        let mut entropy = Zeroizing::new(vec![0u8; entropy_bytes]);
        random_fill(&mut entropy)?;
        Self::from_entropy(&entropy)
    }

    pub fn from_entropy(entropy: &[u8]) -> Result<Self, KeyError> {
        bip39::Mnemonic::from_entropy(entropy).map(Self).map_err(key_error)
    }

    pub fn parse(phrase: &str) -> Result<Self, KeyError> {
        bip39::Mnemonic::parse_in_normalized(Language::English, &normalize_phrase(phrase))
            .map(Self)
            .map_err(key_error)
    }

    pub fn word_count(&self) -> usize {
        self.0.word_count()
    }

    pub fn phrase(&self) -> Zeroizing<String> {
        join_words(|| self.0.words().map(str::chars))
    }

    pub fn with_entropy<R>(&self, read: impl FnOnce(&[u8]) -> R) -> R {
        let entropy = Zeroizing::new(self.0.to_entropy_array());
        let (bytes, length) = &*entropy;
        read(&bytes[..*length])
    }

    /// Every passphrase yields a valid seed, so a wrong one opens a different wallet instead
    /// of failing.
    pub fn to_seed(&self, passphrase: &str) -> Seed {
        let phrase = self.phrase();
        let salt = collect_exact(|| SEED_SALT_PREFIX.chars().chain(passphrase.nfkd()));
        let mut seed = Box::new([0u8; Seed::LEN]);
        pbkdf2::pbkdf2_hmac::<Sha512>(
            phrase.as_bytes(),
            salt.as_bytes(),
            SEED_ROUNDS,
            seed.as_mut_slice(),
        );
        Seed::from_boxed(seed)
    }
}

impl fmt::Debug for Mnemonic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Mnemonic({} words, <redacted>)", self.word_count())
    }
}

fn key_error(error: bip39::Error) -> KeyError {
    match error {
        bip39::Error::BadWordCount(got) => KeyError::InvalidWordCount { got },
        bip39::Error::UnknownWord(index) => KeyError::UnknownWord { index },
        bip39::Error::BadEntropyBitCount(bits) => KeyError::InvalidEntropyLength { got: bits / 8 },
        bip39::Error::InvalidChecksum => KeyError::PhraseChecksum,
        bip39::Error::AmbiguousLanguages(_) => {
            unreachable!("only language detection reports this, and every parse names English")
        }
    }
}

/// BIP-39 requires only NFKD. The rest lets a phrase pasted with odd spacing, capitals, or
/// list numbers parse, since the library matches words exactly.
fn normalize_phrase(phrase: &str) -> Zeroizing<String> {
    join_words(|| phrase_words(phrase).map(|word| word.chars().flat_map(char::to_lowercase).nfkd()))
}

fn join_words<W>(words: impl Fn() -> W) -> Zeroizing<String>
where
    W: Iterator<Item: Iterator<Item = char>>,
{
    collect_exact(|| words().flat_map(|word| iter::once(' ').chain(word)).skip(1))
}

/// `chars` must yield the same text on every call. Sizing the buffer up front means it
/// never reallocates and leaves an unwiped copy.
fn collect_exact<C>(chars: impl Fn() -> C) -> Zeroizing<String>
where
    C: Iterator<Item = char>,
{
    let mut collected = Zeroizing::new(String::with_capacity(chars().map(char::len_utf8).sum()));
    collected.extend(chars());
    collected
}

#[cfg(test)]
mod tests {
    use jelly_keypair::test_util::TEST_PHRASE;

    use super::*;

    #[test]
    fn normalizing_word_by_word_matches_normalizing_the_joined_phrase() {
        for phrase in [
            TEST_PHRASE,
            "  \u{0130}stanbul\tCAF\u{00c9}\u{3000}\u{fb01}le ",
            "a\u{00a8}b \u{0301}c \u{ff21}",
            "",
        ] {
            let lowered: Vec<String> = phrase
                .split_whitespace()
                .map(|word| word.chars().flat_map(char::to_lowercase).collect())
                .collect();
            let whole: String = lowered.join(" ").nfkd().collect();
            assert_eq!(normalize_phrase(phrase).as_str(), whole, "{phrase:?}");
        }
    }

    #[test]
    fn a_joined_phrase_is_built_in_a_buffer_of_its_exact_size() {
        for joined in [
            Mnemonic::parse(TEST_PHRASE).expect("the phrase parses").phrase(),
            normalize_phrase("  \u{0130}stanbul\tCAF\u{00c9}\u{3000}\u{fb01}le \u{fdfa}"),
        ] {
            assert_eq!(
                joined.capacity(),
                String::with_capacity(joined.len()).capacity(),
                "{:?}",
                joined.as_str()
            );
        }
    }

    #[test]
    fn the_library_mnemonic_wipes_on_drop() {
        fn wipes_on_drop<T: zeroize::ZeroizeOnDrop>() {}
        wipes_on_drop::<bip39::Mnemonic>();
    }
}
