//! Adds up the prefix code tables `image-webp` would build for a lossless stream. It builds one for
//! every code the stream declares, used or not, and a few megabytes can declare gigabytes of them.
//!
//! <https://www.rfc-editor.org/rfc/rfc9649#section-3>

const LITERALS: usize = 256;
const LENGTH_PREFIXES: usize = 24;
const DISTANCE_PREFIXES: usize = 40;
const MAX_CODE_LENGTH: usize = 15;

const CODE_LENGTH_ORDER: [usize; 19] =
    [17, 18, 0, 1, 2, 3, 4, 5, 16, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];

/// `stream` starts at the transforms. False for a broken one too.
pub(crate) fn has_tables_within(stream: &[u8], width: u32, height: u32, most_bytes: u64) -> bool {
    let [width, height] =
        [width, height].map(|edge| usize::try_from(edge).expect("an edge fits in 14 bits"));
    let mut bits = Bits { bytes: stream, position: 0 };
    let Some(Groups { count, cache_size }) = skim_to_groups(&mut bits, width, height) else {
        return false;
    };
    let mut left_bytes = most_bytes;
    for _ in 0..count {
        for alphabet_size in alphabet_sizes(cache_size) {
            let Some(left) = PrefixCode::read(&mut bits, alphabet_size)
                .and_then(|code| left_bytes.checked_sub(code.table_bytes()))
            else {
                return false;
            };
            left_bytes = left;
        }
    }
    true
}

#[derive(Debug)]
struct Groups {
    count: usize,
    cache_size: usize,
}

/// Reads past the transforms and the entropy image, up to the first group of codes.
fn skim_to_groups(bits: &mut Bits<'_>, width: usize, height: usize) -> Option<Groups> {
    let mut width = width;
    let mut has_transform = [false; 4];
    while bits.read(1)? == 1 {
        let transform = bits.read(2)?;
        if has_transform[transform] {
            return None;
        }
        has_transform[transform] = true;
        match transform {
            0 | 1 => {
                let block_bits = 2 + bits.read(3)?;
                skim_image(bits, blocks(width, block_bits) * blocks(height, block_bits))?;
            }
            2 => {}
            _ => {
                let colors = 1 + bits.read(8)?;
                skim_image(bits, colors)?;
                width = match colors {
                    ..=2 => blocks(width, 3),
                    3..=4 => blocks(width, 2),
                    5..=16 => blocks(width, 1),
                    _ => width,
                };
            }
        }
    }

    let cache_size = read_cache_size(bits)?;
    let last_group = if bits.read(1)? == 1 {
        let block_bits = 2 + bits.read(3)?;
        skim_image(bits, blocks(width, block_bits) * blocks(height, block_bits))?
    } else {
        0
    };
    Some(Groups { count: last_group + 1, cache_size })
}

const fn blocks(edge: usize, block_bits: usize) -> usize {
    edge.div_ceil(1 << block_bits)
}

const fn alphabet_sizes(cache_size: usize) -> [usize; 5] {
    let green = LITERALS + LENGTH_PREFIXES + cache_size;
    [green, LITERALS, LITERALS, LITERALS, DISTANCE_PREFIXES]
}

fn read_cache_size(bits: &mut Bits<'_>) -> Option<usize> {
    if bits.read(1)? == 0 {
        return Some(0);
    }
    let cache_bits = bits.read(4)?;
    (1..=11).contains(&cache_bits).then_some(1 << cache_bits)
}

/// Reads past an image that one group of codes covers. Returns the highest number a pixel's red
/// and green spell, which in the entropy image names a group.
fn skim_image(bits: &mut Bits<'_>, pixels: usize) -> Option<usize> {
    let cache_size = read_cache_size(bits)?;
    let [green_size, red_size, blue_size, alpha_size, distance_size] = alphabet_sizes(cache_size);
    let greens = PrefixCode::read(bits, green_size)?;
    let reds = PrefixCode::read(bits, red_size)?;
    let blues = PrefixCode::read(bits, blue_size)?;
    let alphas = PrefixCode::read(bits, alpha_size)?;
    let distances = PrefixCode::read(bits, distance_size)?;

    let mut highest = 0;
    let mut left = pixels;
    while left > 0 {
        let symbol = greens.next_symbol(bits)?;
        let covered = if symbol < LITERALS {
            let red = reds.next_symbol(bits)?;
            blues.next_symbol(bits)?;
            alphas.next_symbol(bits)?;
            highest = highest.max((red << 8) | symbol);
            1
        } else if symbol < LITERALS + LENGTH_PREFIXES {
            let length = read_extent(bits, symbol - LITERALS)?;
            let distance_prefix = distances.next_symbol(bits)?;
            read_extent(bits, distance_prefix)?;
            length
        } else {
            // The cache holds only colors already seen, and zeros.
            1
        };
        left = left.checked_sub(covered)?;
    }
    Some(highest)
}

fn read_extent(bits: &mut Bits<'_>, prefix: usize) -> Option<usize> {
    if prefix < 4 {
        return Some(prefix + 1);
    }
    let extra_bits = (prefix - 2) >> 1;
    Some(((2 + (prefix & 1)) << extra_bits) + bits.read(extra_bits)? + 1)
}

#[derive(Debug)]
struct Bits<'a> {
    bytes: &'a [u8],
    position: usize,
}

impl Bits<'_> {
    fn read(&mut self, count: usize) -> Option<usize> {
        let mut number = 0;
        for place in 0..count {
            let byte = usize::from(*self.bytes.get(self.position / 8)?);
            number |= ((byte >> (self.position % 8)) & 1) << place;
            self.position += 1;
        }
        Some(number)
    }
}

#[derive(Debug)]
struct PrefixCode {
    /// How many symbols have a code of each length.
    counts: [usize; MAX_CODE_LENGTH + 1],
    /// In the order of their codes. A lone symbol takes no bits.
    symbols: Vec<usize>,
}

impl PrefixCode {
    fn read(bits: &mut Bits<'_>, alphabet_size: usize) -> Option<Self> {
        if bits.read(1)? == 1 {
            return Self::read_simple(bits, alphabet_size);
        }
        let mut length_lengths = [0; CODE_LENGTH_ORDER.len()];
        let listed = 4 + bits.read(4)?;
        for &symbol in &CODE_LENGTH_ORDER[..listed] {
            length_lengths[symbol] = bits.read(3)?;
        }
        let length_code = Self::from_lengths(&length_lengths)?;
        let mut left = if bits.read(1)? == 1 {
            let size_bits = 2 + 2 * bits.read(3)?;
            2 + bits.read(size_bits)?
        } else {
            alphabet_size
        };
        if left > alphabet_size {
            return None;
        }

        let mut lengths = vec![0; alphabet_size];
        let mut symbol = 0;
        let mut previous_length = 8;
        while symbol < alphabet_size && left > 0 {
            left -= 1;
            let (length, repeats) = match length_code.next_symbol(bits)? {
                0 => (0, 1),
                length @ 1..=MAX_CODE_LENGTH => {
                    previous_length = length;
                    (length, 1)
                }
                16 => (previous_length, 3 + bits.read(2)?),
                17 => (0, 3 + bits.read(3)?),
                _ => (0, 11 + bits.read(7)?),
            };
            lengths.get_mut(symbol..symbol + repeats)?.fill(length);
            symbol += repeats;
        }
        Self::from_lengths(&lengths)
    }

    /// `image-webp` gives the first of two symbols the code 0, even when it is the larger one or
    /// the same as the second.
    fn read_simple(bits: &mut Bits<'_>, alphabet_size: usize) -> Option<Self> {
        let has_second = bits.read(1)? == 1;
        let first_bits = if bits.read(1)? == 1 { 8 } else { 1 };
        let mut symbols = vec![bits.read(first_bits)?];
        if has_second {
            symbols.push(bits.read(8)?);
        }
        let mut counts = [0; MAX_CODE_LENGTH + 1];
        counts[1] = symbols.len();
        symbols.iter().all(|&symbol| symbol < alphabet_size).then_some(Self { counts, symbols })
    }

    fn from_lengths(lengths: &[usize]) -> Option<Self> {
        let mut counts = [0; MAX_CODE_LENGTH + 1];
        let mut symbols: Vec<usize> =
            (0..lengths.len()).filter(|&symbol| lengths[symbol] > 0).collect();
        symbols.sort_by_key(|&symbol| lengths[symbol]);
        for &symbol in &symbols {
            counts[lengths[symbol]] += 1;
        }
        (!symbols.is_empty()).then_some(Self { counts, symbols })
    }

    fn next_symbol(&self, bits: &mut Bits<'_>) -> Option<usize> {
        if let [lone] = self.symbols[..] {
            return Some(lone);
        }
        let (mut code, mut first_code, mut shorter) = (0, 0, 0);
        for count in &self.counts[1..] {
            code |= bits.read(1)?;
            if code < first_code + count {
                return self.symbols.get(shorter + code - first_code).copied();
            }
            shorter += count;
            first_code = (first_code + count) << 1;
            code <<= 1;
        }
        None
    }

    /// `image-webp` 0.2.4 looks a code of up to 10 bits up in one table, and takes two tree nodes
    /// for each longer one.
    fn table_bytes(&self) -> u64 {
        const CODE_BYTES: usize = 64;
        const ENTRY_BYTES: usize = 4;
        const NODE_BYTES: usize = 16;
        const TABLE_BITS: usize = 10;
        let longest = self.counts.iter().rposition(|&count| count > 0).unwrap_or(0);
        let past_the_table: usize = self.counts[TABLE_BITS + 1..].iter().sum();
        let table = if self.symbols.len() == 1 {
            0
        } else {
            (ENTRY_BYTES << longest.min(TABLE_BITS)) + 2 * NODE_BYTES * past_the_table
        };
        u64::try_from(CODE_BYTES + table).expect("a table takes kilobytes")
    }
}
