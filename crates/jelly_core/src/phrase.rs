use crate::wire_enum;

wire_enum! {
    #[cfg_attr(feature = "ipc", derive(specta::Type))]
    pub enum PhraseLength {
        Twelve => "twelve",
        TwentyFour => "twenty_four",
    }
}

/// Drops list numbers such as `1.` or `12)` from a numbered backup. No word in any list
/// contains a digit or this punctuation.
pub fn phrase_words(phrase: &str) -> impl Iterator<Item = &str> + Clone {
    phrase
        .split(|c: char| c.is_whitespace() || c == ',' || c == ';')
        .map(|token| {
            token.trim_start_matches(|c: char| {
                c.is_ascii_digit() || matches!(c, '.' | ')' | ':' | '-')
            })
        })
        .filter(|word| !word.is_empty())
}
