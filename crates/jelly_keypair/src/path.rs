use std::collections::BTreeSet;

use bitcoin::bip32::{self, ChildNumber};
use jelly_core::{DerivationPath, KeyError};

pub type Bip32Path = bip32::DerivationPath;

const INDEX_PLACEHOLDER: &str = "{index}";

/// BIP-32 stores depth in one byte.
const MAX_PATH_DEPTH: usize = 255;

/// Use this, never [`Bip32Path`]'s `FromStr`, which refuses `M` and `H`, accepts a `+`
/// before an index, and reports no position.
///
/// Also takes U+2019 as a hardened marker, since note apps replace `'` with it. Error
/// components count from zero after the optional `m`.
pub fn parse_path(text: &str) -> Result<Bip32Path, KeyError> {
    let components = parts(text)
        .enumerate()
        .map(|(component, part)| parse_component(part, component))
        .collect::<Result<Vec<_>, _>>()?;
    if components.len() > MAX_PATH_DEPTH {
        return Err(KeyError::PathTooDeep { got: components.len(), max: MAX_PATH_DEPTH });
    }
    Ok(components.into())
}

fn parts(text: &str) -> impl Iterator<Item = &str> {
    let mut parts = text.trim().split('/').peekable();
    parts.next_if(|part| matches!(*part, "m" | "M"));
    parts
}

fn parse_component(part: &str, component: usize) -> Result<ChildNumber, KeyError> {
    let malformed = || KeyError::InvalidPath { component };
    let (digits, is_hardened) = match part.strip_suffix(['\'', '\u{2019}', 'h', 'H']) {
        Some(digits) => (digits, true),
        None => (part, false),
    };
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(malformed());
    }
    let index: u32 = digits.parse().map_err(|_| malformed())?;
    if is_hardened {
        ChildNumber::from_hardened_idx(index)
    } else {
        ChildNumber::from_normal_idx(index)
    }
    .map_err(|_| malformed())
}

/// Address rows store this form, so it must not change.
pub fn stored_path(path: &Bip32Path) -> DerivationPath {
    if path.is_master() {
        DerivationPath::new("m")
    } else {
        DerivationPath::new(format!("m/{path}"))
    }
}

pub fn purpose_of(path: &Bip32Path) -> Option<u32> {
    match path.as_ref().first() {
        Some(ChildNumber::Hardened { index }) => Some(*index),
        Some(ChildNumber::Normal { .. }) | None => None,
    }
}

pub const fn child_index(child: ChildNumber) -> u32 {
    match child {
        ChildNumber::Normal { index } | ChildNumber::Hardened { index } => index,
    }
}

/// The deepest node whose xpub is safe to export.
pub fn account_prefix(path: &Bip32Path) -> Option<Bip32Path> {
    let components = path.as_ref();
    let last = components.iter().rposition(ChildNumber::is_hardened)?;
    Some(Bip32Path::from(&components[..=last]))
}

#[derive(Debug, PartialEq, Eq)]
pub struct PathTemplate {
    prefix: Vec<ChildNumber>,
    is_index_hardened: bool,
    suffix: Vec<ChildNumber>,
}

impl PathTemplate {
    /// Reads a template such as `m/44'/501'/{index}'/0'`. Panics on a malformed one, which
    /// is a bug in its spec.
    pub fn parse(template: &str) -> Self {
        let mut prefix = Vec::new();
        let mut suffix = Vec::new();
        let mut is_index_hardened = None;
        for (component, part) in parts(template).enumerate() {
            if let Some(marker) = part.strip_prefix(INDEX_PLACEHOLDER) {
                assert!(
                    is_index_hardened.is_none(),
                    "the path template {template} names two indices"
                );
                is_index_hardened = Some(match marker {
                    "" => false,
                    "'" | "h" | "H" => true,
                    _ => panic!("the path template {template} marks its index with {marker}"),
                });
                continue;
            }
            let child = parse_component(part, component).unwrap_or_else(|error| {
                panic!("the path template {template} is malformed: {error}")
            });
            if is_index_hardened.is_some() { suffix.push(child) } else { prefix.push(child) }
        }
        let is_index_hardened = is_index_hardened
            .unwrap_or_else(|| panic!("the path template {template} names no index"));
        Self { prefix, is_index_hardened, suffix }
    }

    pub fn bip44(purpose: u32, coin: u32) -> Self {
        Self {
            prefix: vec![
                ChildNumber::Hardened { index: purpose },
                ChildNumber::Hardened { index: coin },
                ChildNumber::Hardened { index: 0 },
                ChildNumber::Normal { index: 0 },
            ],
            is_index_hardened: false,
            suffix: Vec::new(),
        }
    }

    pub fn path_at(&self, index: u32) -> Result<Bip32Path, KeyError> {
        let varying = if self.is_index_hardened {
            ChildNumber::from_hardened_idx(index)
        } else {
            ChildNumber::from_normal_idx(index)
        }
        .map_err(|_| KeyError::ChildIndexOutOfRange { index })?;
        Ok(self
            .prefix
            .iter()
            .copied()
            .chain([varying])
            .chain(self.suffix.iter().copied())
            .collect())
    }

    pub fn index_of(&self, path: &Bip32Path) -> Option<u32> {
        let rest = path.as_ref().strip_prefix(self.prefix.as_slice())?;
        let (varying, tail) = rest.split_first()?;
        if varying.is_hardened() != self.is_index_hardened || tail != self.suffix.as_slice() {
            return None;
        }
        Some(child_index(*varying))
    }

    pub fn next_index<'a>(&self, used_paths: impl IntoIterator<Item = &'a DerivationPath>) -> u32 {
        let taken_indices: BTreeSet<u32> = used_paths
            .into_iter()
            .filter_map(|path| parse_path(path.as_str()).ok())
            .filter_map(|path| self.index_of(&path))
            .collect();
        (0..=u32::MAX)
            .find(|index| !taken_indices.contains(index))
            .expect("a child index is below 2^31, so some index is free")
    }
}
