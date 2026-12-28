use std::collections::HashMap;
use std::iter;
use std::sync::LazyLock;

use cuprate_cryptonight::cryptonight_hash_v0;
use curve25519_dalek::Scalar;
use jelly_core::{
    ImportedAccount, KeyError, KeyKind, KeyMaterial, SecretText, collect_secret, phrase_words,
};
use monero_seed::{Language, Seed};
use polyseed::{Language as PolyseedLanguage, Polyseed, PolyseedError};
use sha2::Sha256;
use unicode_normalization::UnicodeNormalization as _;
use zeroize::Zeroizing;

const SEED_WORDS: usize = 25;
const POLYSEED_WORDS: usize = 16;

/// In every language.
const LISTED_WORDS: u32 = 1_626;

/// With the letters that tell the words of a list apart. The first English list is left out,
/// because a seed in it has no checksum.
const LANGUAGES: [(Language, usize); 12] = [
    (Language::Chinese, 1),
    (Language::English, 3),
    (Language::Dutch, 4),
    (Language::French, 4),
    (Language::Spanish, 4),
    (Language::German, 4),
    (Language::Italian, 4),
    (Language::Portuguese, 4),
    (Language::Japanese, 3),
    (Language::Russian, 4),
    (Language::Esperanto, 4),
    (Language::Lojban, 4),
];

const POLYSEED_LANGUAGES: [PolyseedLanguage; 10] = [
    PolyseedLanguage::English,
    PolyseedLanguage::Japanese,
    PolyseedLanguage::Korean,
    PolyseedLanguage::Spanish,
    PolyseedLanguage::French,
    PolyseedLanguage::Italian,
    PolyseedLanguage::Czech,
    PolyseedLanguage::Portuguese,
    PolyseedLanguage::ChineseSimplified,
    PolyseedLanguage::ChineseTraditional,
];

/// `ENCRYPTED_MASK` in the reference implementation. The crate reads the words of an encrypted
/// Polyseed and can't decrypt them.
const POLYSEED_ENCRYPTED: u8 = 1 << 4;
const POLYSEED_MASK_SALT: &[u8] = b"POLYSEED mask\0\xff\xff";
const POLYSEED_MASK_ROUNDS: u32 = 10_000;
/// 150 bits.
const POLYSEED_SECRET_BYTES: usize = 19;
const POLYSEED_LAST_BYTE_BITS: u8 = 0x3f;

static WORD_LISTS: LazyLock<Vec<WordList>> =
    LazyLock::new(|| LANGUAGES.map(|(language, letters)| WordList::new(language, letters)).into());

/// Decodes what wallet2 does, its offset passphrase included. Refuses 24 words, which have no
/// checksum to catch a typo.
pub(crate) fn import(
    words: &str,
    passphrase: Option<&SecretText>,
) -> Result<ImportedAccount, KeyError> {
    let composed = collect_secret(words.nfc().flat_map(char::to_lowercase));
    let words: Vec<&str> = phrase_words(&composed).collect();
    let passphrase = passphrase.filter(|passphrase| !passphrase.with_str(str::is_empty));
    let (seed_key, offset, birthday_unix_secs) = match words.len() {
        SEED_WORDS => (read_seed(&words)?, passphrase, None),
        POLYSEED_WORDS => {
            let read = read_polyseed(&words)?;
            let birthday = i64::try_from(read.birthday)
                .map_err(|_| KeyError::internal("a Polyseed's birthday has ten bits"))?;
            // The passphrase of an encrypted Polyseed decrypts it, and offsets any other one.
            let offset = passphrase.filter(|_| !read.is_encrypted);
            (read.key(passphrase)?, offset, Some(birthday))
        }
        got => return Err(KeyError::MoneroSeedWordCount { got }),
    };
    let mut spend = Zeroizing::new(Scalar::from_bytes_mod_order(*seed_key));
    if let Some(passphrase) = offset {
        let hash = Zeroizing::new(passphrase.with_str(|text| cryptonight_hash_v0(text.as_bytes())));
        *spend -= *Zeroizing::new(Scalar::from_bytes_mod_order(*hash));
    }
    if *spend == Scalar::ZERO {
        return Err(KeyError::InvalidSecretKey);
    }
    let key = KeyMaterial::new(KeyKind::MoneroSpend, Zeroizing::new(spend.as_bytes().to_vec()));
    Ok(ImportedAccount { key, birthday_unix_secs })
}

/// What words say in one language.
struct Reading<T> {
    /// No word is shortened.
    is_whole: bool,
    /// `None` when the checksum fails.
    value: Option<T>,
}

/// Words shortened to a few letters can be in several lists, and a checksum lets one wrong
/// language in 24 through. A language that lists every word as written comes first.
fn settle<T: PartialEq>(mut readings: Vec<Reading<T>>) -> Result<T, KeyError> {
    if readings.iter().any(|reading| reading.is_whole) {
        readings.retain(|reading| reading.is_whole);
    }
    let mut values = readings.into_iter().filter_map(|reading| reading.value);
    let first = values.next().ok_or(KeyError::PhraseChecksum)?;
    if values.all(|other| other == first) { Ok(first) } else { Err(KeyError::AmbiguousSeedWords) }
}

/// `monero_seed::Seed::from_string` panics on three words that encode more than 32 bits, so
/// nothing a user types may reach it.
fn read_seed(words: &[&str]) -> Result<Zeroizing<[u8; 32]>, KeyError> {
    let mut readings = Vec::new();
    let mut most_listed = 0;
    for list in &*WORD_LISTS {
        let numbers = Zeroizing::new(list.numbers_of(words));
        most_listed = most_listed.max(numbers.len());
        if numbers.len() == words.len() {
            readings.push(list.read(words, &numbers));
        }
    }
    if readings.is_empty() {
        return Err(KeyError::UnknownWord { index: most_listed });
    }
    settle(readings)
}

struct WordList {
    prefix_letters: usize,
    words: Vec<ListedWord>,
    by_prefix: HashMap<String, usize>,
}

struct ListedWord {
    lowercase: String,
    /// As the list spells it, which is what the checksum covers.
    prefix: String,
}

impl WordList {
    fn new(language: Language, prefix_letters: usize) -> Self {
        let words: Vec<ListedWord> = listed_words(language)
            .iter()
            .map(|word| ListedWord {
                lowercase: word.to_lowercase(),
                prefix: prefix(word, prefix_letters).to_owned(),
            })
            .collect();
        let by_prefix = words
            .iter()
            .enumerate()
            .map(|(number, word)| (prefix(&word.lowercase, prefix_letters).to_owned(), number))
            .collect();
        Self { prefix_letters, words, by_prefix }
    }

    /// Ends before the first word that isn't listed.
    fn numbers_of(&self, words: &[&str]) -> Vec<usize> {
        let mut numbers = Vec::with_capacity(words.len());
        numbers.extend(
            words
                .iter()
                .map_while(|word| self.by_prefix.get(prefix(word, self.prefix_letters)).copied()),
        );
        numbers
    }

    fn read(&self, words: &[&str], numbers: &[usize]) -> Reading<Zeroizing<[u8; 32]>> {
        let is_whole =
            words.iter().zip(numbers).all(|(word, &number)| self.words[number].lowercase == *word);
        let (key_numbers, checksum) = numbers.split_at(SEED_WORDS - 1);
        let is_intact = checksum == [key_numbers[self.checksum_place(key_numbers)]];
        Reading { is_whole, value: is_intact.then(|| self.key(key_numbers)).flatten() }
    }

    /// Which of the words is repeated at the end.
    fn checksum_place(&self, numbers: &[usize]) -> usize {
        let letters = numbers.iter().flat_map(|&number| self.words[number].prefix.bytes());
        crc32(letters) as usize % numbers.len()
    }

    /// `None` when three words encode more than the four bytes they stand for.
    fn key(&self, numbers: &[usize]) -> Option<Zeroizing<[u8; 32]>> {
        let size = self.words.len();
        let mut key = Zeroizing::new([0; 32]);
        for (bytes, [first, second, third]) in
            key.as_chunks_mut::<4>().0.iter_mut().zip(numbers.as_chunks().0)
        {
            let encoded = first
                + size * ((size + second - first) % size)
                + size * size * ((size + third - second) % size);
            *bytes = u32::try_from(encoded).ok()?.to_le_bytes();
        }
        Some(key)
    }
}

/// `monero-seed` keeps its lists private, so this has them written out. Four bytes that hold a
/// number below the length of the list encode as its word, three times.
fn listed_words(language: Language) -> Vec<String> {
    let numbers: Vec<u32> = (0..LISTED_WORDS).collect();
    let mut listed = Vec::with_capacity(numbers.len());
    for eight in numbers.chunks(8) {
        let mut entropy = Zeroizing::new([0; 32]);
        for (bytes, number) in entropy.as_chunks_mut::<4>().0.iter_mut().zip(eight) {
            *bytes = number.to_le_bytes();
        }
        let phrase = Seed::from_entropy(language, entropy)
            .expect("the last four bytes are too small for an unreduced scalar")
            .to_string();
        listed.extend(phrase.split(' ').step_by(3).take(eight.len()).map(str::to_owned));
    }
    listed
}

fn prefix(word: &str, letters: usize) -> &str {
    word.char_indices().nth(letters).map_or(word, |(end, _)| &word[..end])
}

fn crc32(bytes: impl Iterator<Item = u8>) -> u32 {
    const POLYNOMIAL: u32 = 0xedb8_8320;
    !bytes.fold(u32::MAX, |checksum, byte| {
        (0..8).fold(checksum ^ u32::from(byte), |checksum, _| {
            if checksum & 1 == 1 { (checksum >> 1) ^ POLYNOMIAL } else { checksum >> 1 }
        })
    })
}

#[derive(PartialEq)]
struct ReadPolyseed {
    is_encrypted: bool,
    birthday: u64,
    entropy: Zeroizing<[u8; 32]>,
}

impl ReadPolyseed {
    fn key(&self, passphrase: Option<&SecretText>) -> Result<Zeroizing<[u8; 32]>, KeyError> {
        let mut entropy = self.entropy.clone();
        if self.is_encrypted {
            let mask = passphrase.ok_or(KeyError::SeedPassphraseRequired)?.with_str(polyseed_mask);
            for (byte, mask) in entropy.iter_mut().zip(&mask[..POLYSEED_SECRET_BYTES]) {
                *byte ^= mask;
            }
            entropy[POLYSEED_SECRET_BYTES - 1] &= POLYSEED_LAST_BYTE_BITS;
        }
        // The language only matters to the words.
        Polyseed::from(PolyseedLanguage::English, 0, self.birthday, entropy)
            .map(|seed| seed.key())
            .map_err(|_| KeyError::internal("a decrypted Polyseed has 150 bits"))
    }
}

/// `polyseed_crypt` in the reference implementation.
fn polyseed_mask(passphrase: &str) -> Zeroizing<[u8; 32]> {
    let passphrase = collect_secret(passphrase.nfkd());
    let mut mask = Zeroizing::new([0; 32]);
    pbkdf2::pbkdf2_hmac::<Sha256>(
        passphrase.as_bytes(),
        POLYSEED_MASK_SALT,
        POLYSEED_MASK_ROUNDS,
        mask.as_mut_slice(),
    );
    mask
}

/// The crate panics on more than 16 words, so the caller counts them.
fn read_polyseed(words: &[&str]) -> Result<ReadPolyseed, KeyError> {
    let spaced = words.iter().flat_map(|word| iter::once(' ').chain(word.nfkd()));
    let phrase = collect_secret(spaced.skip(1));
    let mut readings = Vec::new();
    let mut is_supported = true;
    for language in POLYSEED_LANGUAGES {
        readings.push(match Polyseed::from_string(language, phrase.clone()) {
            Ok(seed) => Reading {
                is_whole: seed.to_string() == phrase,
                value: Some(ReadPolyseed {
                    is_encrypted: seed.features() & POLYSEED_ENCRYPTED != 0,
                    birthday: seed.birthday(),
                    entropy: seed.entropy().clone(),
                }),
            },
            Err(PolyseedError::InvalidSeed) => continue,
            Err(PolyseedError::InvalidChecksum | PolyseedError::InvalidEntropy) => {
                Reading { is_whole: false, value: None }
            }
            Err(PolyseedError::UnsupportedFeatures) => {
                is_supported = false;
                continue;
            }
        });
    }
    if !is_supported && readings.iter().all(|reading| reading.value.is_none()) {
        return Err(KeyError::UnsupportedPolyseed);
    }
    if readings.is_empty() {
        let index = POLYSEED_LANGUAGES.map(|language| listed_run(language, &phrase));
        return Err(KeyError::UnknownWord { index: index.into_iter().max().unwrap_or_default() });
    }
    settle(readings)
}

/// How many words the list of `language` has before the first one it lacks. The crate looks a
/// word up before it checks anything else, so a lone one tells.
fn listed_run(language: PolyseedLanguage, phrase: &str) -> usize {
    phrase
        .split(' ')
        .take_while(|word| {
            let read = Polyseed::from_string(language, Zeroizing::new((*word).to_owned()));
            !matches!(read, Err(PolyseedError::InvalidSeed))
        })
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::account::MoneroAccount;

    fn secret(text: &str) -> SecretText {
        SecretText::new(text.to_owned())
    }

    fn key_hex(words: &str) -> String {
        let account = import(words, None).unwrap_or_else(|error| panic!("{words}: {error}"));
        account.key.with_bytes(|bytes| hex::encode(bytes))
    }

    fn address(words: &str, passphrase: Option<&str>) -> String {
        let account = import(words, passphrase.map(secret).as_ref()).expect("a seed");
        MoneroAccount::try_from(&account.key).expect("a reduced key").address(0, 0)
    }

    fn refusal(words: &str) -> KeyError {
        import(words, None).expect_err("no seed")
    }

    fn repeated(words: &str, times: usize) -> String {
        vec![words; times].join(" ")
    }

    /// From monero's `tests/functional_tests/wallet.py`.
    const LEGACY: &str = "velvet lymph giddy number token physics poetry unquoted nibs useful \
                          sabotage limits benches lifestyle eden nitrogen anvil fewest avoid batch \
                          vials washing fences goat unquoted";
    const LEGACY_ADDRESS: &str = "42ey1afDFnn4886T7196doS9GPMzexD9gXpsZJDwVjeRVdFCSoHnv7KPbBeGpzJBzHRCAs9UxqeoyFQMYbqSWYTfJJQAWDm";
    const POLYSEED: &str = "pulse tone truth head invite orphan sock wet crumble oven price corn \
                            pilot antenna luxury strategy";
    const POLYSEED_ADDRESS: &str = "455jFA8HBVzH6nMt2AnNXGR77VR3BypYJXYiYCRkHmTY6XtqebWpu9RhA8gv6q68fC9cuSg2NUX49Wtgtr9Az5ynGgogCzt";
    const POLYSEED_BIRTHDAY: i64 = 1_783_033_776;
    /// The same Polyseed under the passphrase `abc`.
    const POLYSEED_OFFSET_ADDRESS: &str = "49PemLZHxP1hCUsbcRZVrAJWBjn7dYi9UQGEqTVAo3hWY1a8PD14Mdcf2fNC5QN3iM6XahTc9qdMi2W3i75C2KU5B7ZDiqn";

    #[test]
    fn a_seed_opens_the_account_wallet2_opens() {
        assert_eq!(address(LEGACY, None), LEGACY_ADDRESS);
        assert_eq!(address(LEGACY, Some("")), LEGACY_ADDRESS);
        assert_ne!(address(LEGACY, Some("abc")), LEGACY_ADDRESS);
        assert_eq!(
            key_hex(LEGACY),
            "148d78d2aba7dbca5cd8f6abcfb0b3c009ffbdbea1ff373d50ed94d78286640e"
        );
        assert_eq!(import(LEGACY, None).expect("a seed").birthday_unix_secs, None);
    }

    #[test]
    fn a_polyseed_opens_the_account_wallet2_opens_with_its_birthday() {
        assert_eq!(address(POLYSEED, None), POLYSEED_ADDRESS);
        assert_eq!(address(POLYSEED, Some("abc")), POLYSEED_OFFSET_ADDRESS);
        let account = import(POLYSEED, None).expect("a seed");
        assert_eq!(account.birthday_unix_secs, Some(POLYSEED_BIRTHDAY));
    }

    /// Written by tevador's `polyseed_encode` from the English one.
    #[test]
    fn a_polyseed_opens_the_same_account_in_every_language() {
        let translated: Vec<String> =
            serde_json::from_str(include_str!("../tests/vectors/polyseed.json"))
                .expect("the vector file parses");
        assert_eq!(translated.len(), POLYSEED_LANGUAGES.len() - 1);
        for words in &translated {
            assert_eq!(key_hex(words), key_hex(POLYSEED), "{words}");
            let decomposed: String = words.nfd().collect();
            assert_eq!(key_hex(&decomposed), key_hex(POLYSEED), "{words}, decomposed");
        }
    }

    /// Written by tevador's `polyseed_crypt` from the one above.
    #[test]
    fn an_encrypted_polyseed_asks_for_the_passphrase_that_decrypts_it() {
        for (words, passphrase) in [
            (
                "engage galaxy outside brand worry swear lounge day kitten need trade odor section \
                 abandon battle bench",
                "CakeWallet",
            ),
            (
                "cereal festival throw wasp conduct scrub fold monitor screen lecture random seed \
                 famous middle tenant teach",
                "contrase\u{f1}a",
            ),
        ] {
            assert!(matches!(refusal(words), KeyError::SeedPassphraseRequired), "{words}");
            assert_eq!(address(words, Some(passphrase)), POLYSEED_ADDRESS);
            assert_ne!(address(words, Some("another")), POLYSEED_ADDRESS);
        }
    }

    #[test]
    fn a_polyseed_of_a_later_version_is_refused() {
        // From the tests of the `polyseed` crate.
        let words = "include domain claim resemble urban hire lunch bird crucial fire best wife \
                     ring warm ignore model";
        assert!(matches!(refusal(words), KeyError::UnsupportedPolyseed));
    }

    #[test]
    fn a_seed_that_monero_seed_writes_reads_back_in_every_language() {
        let entropy = Scalar::from_bytes_mod_order([0x5a; 32]).to_bytes();
        for (language, letters) in LANGUAGES {
            let words = Seed::from_entropy(language, Zeroizing::new(entropy))
                .expect("a reduced scalar")
                .to_string();
            assert_eq!(key_hex(&words), hex::encode(entropy), "{language:?}");
            let decomposed: String = words.nfd().collect();
            assert_eq!(key_hex(&decomposed), hex::encode(entropy), "{language:?}, decomposed");
            assert_eq!(key_hex(&words.to_uppercase()), hex::encode(entropy), "{language:?}");
            let list = WordList::new(language, letters);
            assert_eq!(list.words.len(), list.by_prefix.len(), "{language:?}");
        }
    }

    /// The phrases are from monero's `tests/unit_tests/mnemonics.cpp`.
    #[test]
    fn shortened_and_capitalized_words_are_read_as_wallet2_does() {
        let shortened = "crim bam scamp gna limi woma wron tuit birth mundane donuts square \
                         cohesive dolphin titans narrate fue saved wrap aloof magic mirr toget upda \
                         wra";
        let account = import(shortened, None).expect("a seed");
        let written = MoneroAccount::try_from(&account.key).expect("a reduced key").to_seed_words();
        for (typed, whole) in shortened.split(' ').zip(written.split(' ')) {
            assert!(whole.starts_with(typed), "{typed} is read as {whole}");
        }
        let german = "Neubau umarmen Abart umarmen Turban feilen Brett Bargeld Episode Milchkuh \
                      Substanz Jahr Armband Maibaum Tand Gr\u{fc}nalge Tabak erziehen Federboa \
                      Lobrede Tenor Leuchter Curry Diskurs Tenor";
        assert_eq!(key_hex(german), key_hex(&german.to_lowercase()));
        let listed = LEGACY.replace(' ', ",\n 1. ");
        assert_eq!(key_hex(&listed), key_hex(LEGACY));
    }

    #[test]
    fn a_language_that_lists_every_word_as_written_comes_first() {
        let portuguese = "cinzento luxuriante leonardo gnostico digressao cupula fifa broxar \
                          iniquo louvor ovario dorsal ideologo besuntar decurso rosto susto lemure \
                          unheiro pagodeiro nitroglicerina eclusa mazurca bigorna gnostico";
        let french = "jungle rapport rang koala pire demain soupe queue sondage essai rustre \
                      palace truite ficher neveu vent sorte puma membre affirmer borner notice \
                      papier pincer ficher";
        // These words encode a key above the group order, which wallet2 reduces.
        assert_eq!(
            key_hex(portuguese),
            "8cd935119af35439be13033d531fc9e254cc0019c6c0d5aa0bf572ed96b6e20a"
        );
        assert_eq!(
            key_hex(french),
            "4266cfff38a3ce8eaaf85422986ac6d263ca32406b3622dc23903018303e5c08"
        );
        // English has plumbers and no pluma. wallet2 guesses English unless it is told Spanish.
        assert_eq!(key_hex(&repeated("pluma", 25)), "b4050000".repeat(8));
        assert!(matches!(refusal(&repeated("plum", 25)), KeyError::AmbiguousSeedWords));
    }

    #[test]
    fn three_words_that_encode_more_than_32_bits_are_refused() {
        let words = repeated("zoom zones zombie", 8) + " zombie";
        assert!(matches!(refusal(&words), KeyError::PhraseChecksum));
    }

    #[test]
    fn a_mistyped_seed_names_its_mistake() {
        for count in [0, 1, 12, 13, 15, 17, 24, 26, 60] {
            let refused = refusal(&repeated("abbey", count));
            assert!(
                matches!(refused, KeyError::MoneroSeedWordCount { got } if got == count),
                "{count}: {refused}"
            );
        }
        for (words, place) in [(LEGACY, 3), (POLYSEED, 5)] {
            let mut typed: Vec<&str> = words.split(' ').collect();
            typed.swap(0, 1);
            assert!(matches!(refusal(&typed.join(" ")), KeyError::PhraseChecksum), "{words}");
            typed[place] = "qqqq";
            let refused = refusal(&typed.join(" "));
            assert!(
                matches!(refused, KeyError::UnknownWord { index } if index == place),
                "{refused}"
            );
        }
    }

    #[test]
    fn a_seed_whose_key_is_zero_is_refused() {
        assert!(matches!(refusal(&repeated("abbey", 25)), KeyError::InvalidSecretKey));
    }
}
