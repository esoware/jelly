use crate::path::{Bip32Path, parse_path};

pub(crate) fn path(text: &str) -> Bip32Path {
    parse_path(text).expect("the fixture path parses")
}
