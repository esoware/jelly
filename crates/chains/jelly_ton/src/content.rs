//! What a jetton says about itself, laid out by
//! <https://github.com/ton-blockchain/TEPs/blob/master/text/0064-token-data-standard.md>.

use serde_json::Value;
use sha2::{Digest as _, Sha256};
use tonlib_core::cell::Cell;
use tonlib_core::cell::dict::predefined_readers::val_reader_snake_formatted_string;

use crate::dict;

/// The standard's own default.
const DEFAULT_DECIMALS: &str = "9";

/// TEP-177's address for the proofs a holder claims an airdrop with.
const CLAIMS: &str = "custom_payload_api_uri";

const ON_CHAIN: u8 = 0;
const OFF_CHAIN: u8 = 1;

#[derive(Debug, Default)]
pub(crate) struct Content {
    pub(crate) name: Option<String>,
    pub(crate) symbol: Option<String>,
    decimals: Option<String>,
    pub(crate) uri: Option<String>,
    pub(crate) is_mintless: bool,
}

impl Content {
    pub(crate) fn read(cell: &Cell) -> Option<Self> {
        let mut parser = cell.parser();
        match parser.load_byte().ok()? {
            ON_CHAIN => {
                let fields = parser.load_maybe_cell_ref().ok()?;
                let field = |name: &str| {
                    let key = dict::bits(&Sha256::digest(name));
                    let value = fields.as_ref().map(|root| dict::find(root, &key)).transpose();
                    Some(value.ok()?.flatten().map(|value| read_text(&value)))
                };
                let label = |name: &str| Some(field(name)?.filter(|text| !text.is_empty()));
                Some(Self {
                    name: label("name")?,
                    symbol: label("symbol")?,
                    // One that can't be read stays, so the default never stands in for it.
                    decimals: field("decimals")?,
                    uri: field("uri")?,
                    is_mintless: label(CLAIMS)?.is_some(),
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
        self.is_mintless |= field(CLAIMS).is_some_and(|address| !address.is_empty());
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
fn read_text(value: &Cell) -> String {
    let bytes = val_reader_snake_formatted_string(&mut value.parser()).unwrap_or_default();
    String::from_utf8(bytes).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use jelly_core::test_util::assert_reads_any;

    use super::*;
    use crate::boc;
    use crate::fixtures::changed_cells;

    #[test]
    fn a_changed_content_is_read_or_refused_but_never_panics() {
        let contents = [
            include_str!("../tests/fixtures/hydra_content.txt"),
            include_str!("../tests/fixtures/not_content.txt"),
        ]
        .map(|boc| boc::root(&STANDARD.decode(boc).unwrap()).unwrap());
        assert!(contents.iter().all(|cell| Content::read(cell).is_some()), "each reads unchanged");
        assert_reads_any(2_048, changed_cells(contents.to_vec()), |cell| {
            let _ = Content::read(&cell).and_then(|content| content.decimals());
        });
    }
}
