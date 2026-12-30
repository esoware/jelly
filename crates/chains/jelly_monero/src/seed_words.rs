use std::iter::once;

use jelly_core::collect_secret;
use zeroize::Zeroizing;

/// wallet2's word list, in its order.
const ENGLISH: &str = include_str!("english_words.txt");

const WORD_COUNT: usize = 25;

/// No two words of the list share their first three letters.
const PREFIX_CHARS: usize = 3;

/// wallet2's phrase for a spend key. Three words spell each four bytes, and the last repeats the
/// one a checksum of the others points at.
pub(crate) fn seed_words(spend: &[u8; 32]) -> Zeroizing<String> {
    let list: Vec<&str> = ENGLISH.lines().collect();
    let base = list.len();
    let mut indices = Zeroizing::new([0usize; WORD_COUNT]);
    let (triples, last) = indices.as_chunks_mut::<3>();
    let mut checksum = crc32fast::Hasher::new();
    for (segment, triple) in spend.as_chunks::<4>().0.iter().zip(&mut *triples) {
        let value = u32::from_le_bytes(*segment) as usize;
        let first = value % base;
        let second = (value / base + first) % base;
        let third = (value / base / base + second) % base;
        *triple = [first, second, third];
        for index in triple {
            checksum.update(&list[*index].as_bytes()[..PREFIX_CHARS]);
        }
    }
    let spelled = triples.as_flattened();
    last[0] = spelled[checksum.finalize() as usize % spelled.len()];
    let words = indices.iter().flat_map(|index| once(' ').chain(list[*index].chars()));
    collect_secret(words.skip(1))
}
