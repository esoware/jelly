const INPUT_CHARSET: &str = "0123456789()[],'/*abcdefgh@:$%{}IJKLMNOPQRSTUVWXYZ&+-.;<=>?!^_|~ijklmnopqrstuvwxyzABCDEFGH`#\"\\ ";
const CHECKSUM_CHARSET: &[u8; 32] = b"qpzry9x8gf2tvdw0s3jn54khce6mua7l";
const CHECKSUM_CHARS: u32 = 8;

/// Adds the checksum of BIP-380, which Bitcoin Core refuses to import a descriptor without.
pub(crate) fn with_checksum(descriptor: &str) -> String {
    let mut state = 1;
    let mut class = 0;
    let mut grouped = 0;
    for character in descriptor.chars() {
        let position =
            INPUT_CHARSET.find(character).expect("a descriptor holds only characters of the set");
        let position = u64::try_from(position).expect("the set has 96 characters");
        state = step(state, position & 31);
        class = class * 3 + (position >> 5);
        grouped += 1;
        if grouped == 3 {
            state = step(state, class);
            (class, grouped) = (0, 0);
        }
    }
    if grouped > 0 {
        state = step(state, class);
    }
    for _ in 0..CHECKSUM_CHARS {
        state = step(state, 0);
    }
    state ^= 1;
    let mut text = format!("{descriptor}#");
    for index in (0..CHECKSUM_CHARS).rev() {
        let value = usize::try_from((state >> (5 * index)) & 31).expect("five bits");
        text.push(char::from(CHECKSUM_CHARSET[value]));
    }
    text
}

fn step(state: u64, value: u64) -> u64 {
    const GENERATORS: [u64; 5] =
        [0xf5_dee5_1989, 0xa9_fdca_3312, 0x1b_ab10_e32d, 0x37_06b1_677a, 0x64_4d62_6ffd];
    let top = state >> 35;
    let shifted = ((state & 0x7_ffff_ffff) << 5) ^ value;
    GENERATORS.iter().enumerate().fold(shifted, |state, (bit, generator)| {
        if (top >> bit) & 1 == 1 { state ^ generator } else { state }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_checksum_is_the_one_bip_380_publishes() {
        assert_eq!(with_checksum("raw(deadbeef)"), "raw(deadbeef)#89f8spxm");
    }
}
