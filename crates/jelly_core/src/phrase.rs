use crate::wire_enum;

wire_enum! {
    #[cfg_attr(feature = "ipc", derive(specta::Type))]
    pub enum PhraseLength {
        Twelve => "twelve",
        TwentyFour => "twenty_four",
    }
}

/// Drops the list numbers, bullets, and quotes around the words. No word in any list has a character
/// that isn't a letter.
pub fn phrase_words(phrase: &str) -> impl Iterator<Item = &str> + Clone {
    phrase
        .split(|c: char| c.is_whitespace() || c == ',' || c == ';')
        .map(|token| token.trim_matches(|c: char| !c.is_alphabetic()))
        .filter(|word| !word.is_empty())
}
