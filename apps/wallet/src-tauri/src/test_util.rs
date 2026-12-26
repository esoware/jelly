use std::path::Path;

use specta_typescript::Typescript;

pub use crate::surface::COMMAND_NAMES;
use crate::surface::builder;

pub fn export_bindings(path: &Path) -> Result<(), specta_typescript::Error> {
    builder().export(Typescript::default(), path)
}
