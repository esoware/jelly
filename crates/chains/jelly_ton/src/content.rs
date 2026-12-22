//! What a jetton says about itself, laid out by
//! <https://github.com/ton-blockchain/TEPs/blob/master/text/0064-token-data-standard.md>.

use serde_json::Value;
use sha2::{Digest as _, Sha256};
use tonlib_core::TonHash;
use tonlib_core::cell::dict::predefined_readers::{
    key_reader_256bit, val_reader_snake_formatted_string,
};
use tonlib_core::cell::{Cell, CellParser, TonCellError};

/// The standard's own default.
const DEFAULT_DECIMALS: &str = "9";

const ON_CHAIN: u8 = 0;
const OFF_CHAIN: u8 = 1;

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Content {
    pub(crate) name: Option<String>,
    pub(crate) symbol: Option<String>,
    decimals: Option<String>,
    pub(crate) uri: Option<String>,
}

impl Content {
    pub(crate) fn read(cell: &Cell) -> Option<Self> {
        let mut parser = cell.parser();
        match parser.load_byte().ok()? {
            ON_CHAIN => {
                let fields = parser.load_dict(256, key_reader_256bit, read_text).ok()?;
                let field = |name: &str| {
                    let key: [u8; 32] = Sha256::digest(name).into();
                    let bytes = fields.get(&TonHash::from(key))?;
                    Some(String::from_utf8(bytes.clone()).unwrap_or_default())
                };
                let label = |name: &str| field(name).filter(|text| !text.is_empty());
                Some(Self {
                    name: label("name"),
                    symbol: label("symbol"),
                    // One that can't be read stays, so the default never stands in for it.
                    decimals: field("decimals"),
                    uri: field("uri"),
                })
            }
            OFF_CHAIN => {
                let uri = parser.load_snake_format_aligned(false).ok()?;
                let uri = String::from_utf8(uri).unwrap_or_default();
                Some(Self { uri: Some(uri), ..Self::default() })
            }
            _ => None,
        }
    }

    pub(crate) const fn is_whole(&self) -> bool {
        self.name.is_some() && self.symbol.is_some() && self.decimals.is_some()
    }

    pub(crate) const fn has_decimals(&self) -> bool {
        self.decimals.is_some()
    }

    /// What the chain itself says wins over the document it links to.
    pub(crate) fn fill(&mut self, document: &Value) {
        let field = |name: &str| match document.get(name)? {
            Value::String(text) => Some(text.clone()),
            Value::Number(number) => Some(number.to_string()),
            Value::Null => None,
            Value::Bool(_) | Value::Array(_) | Value::Object(_) => Some(String::new()),
        };
        self.name = self.name.take().or_else(|| field("name"));
        self.symbol = self.symbol.take().or_else(|| field("symbol"));
        self.decimals = self.decimals.take().or_else(|| field("decimals"));
    }

    pub(crate) fn decimals(&self) -> Option<u8> {
        self.decimals.as_deref().unwrap_or(DEFAULT_DECIMALS).trim().parse().ok()
    }
}

/// A failing server can answer 200 with JSON of its own, which may have a `name` too.
pub(crate) fn is_metadata(document: &Value) -> bool {
    ["symbol", "decimals"]
        .into_iter()
        .any(|field| document.get(field).is_some_and(|value| !value.is_null()))
}

/// Reads one value in another layout, such as an embedded image, as empty instead of losing the
/// rest.
#[expect(clippy::unnecessary_wraps, reason = "the dictionary parser takes this signature")]
fn read_text(parser: &mut CellParser<'_>) -> Result<Vec<u8>, TonCellError> {
    Ok(val_reader_snake_formatted_string(parser).unwrap_or_default())
}
