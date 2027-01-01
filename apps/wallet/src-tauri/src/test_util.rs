use std::path::Path;

use specta::datatype::{DataType, Fields};
use specta_typescript::Typescript;
use tauri_specta::{BuilderConfiguration, LanguageExt};

pub use crate::surface::COMMAND_NAMES;
use crate::surface::builder;

pub fn export_bindings(path: &Path) -> Result<(), specta_typescript::Error> {
    builder()
        // Every type has one shape in both directions.
        .disable_serde_phases()
        // `Amount` and `Price` cross as decimal strings that the frontend parses as bigint,
        // so every other IPC integer must stay below 2^53.
        .dangerously_cast_bigints_to_number()
        .export(PresentNulls(Typescript::default()), path)
}

/// serde reads a missing field as `None`, so specta would mark every `Option` optional. Rust
/// always writes the null, and the frontend always sends it.
struct PresentNulls(Typescript);

impl LanguageExt for PresentNulls {
    type Error = specta_typescript::Error;

    #[expect(clippy::renamed_function_params, reason = "the trait calls it `cfg`")]
    fn export(self, builder: &BuilderConfiguration, path: &Path) -> Result<(), Self::Error> {
        let mut builder = builder.clone();
        builder.types.for_each_named_mut(|declared| {
            if let Some(DataType::Struct(shape)) = &mut declared.ty {
                keep_present(&mut shape.fields);
            } else if let Some(DataType::Enum(shape)) = &mut declared.ty {
                for (_, variant) in &mut shape.variants {
                    keep_present(&mut variant.fields);
                }
            }
        });
        self.0.export(&builder, path)
    }
}

fn keep_present(fields: &mut Fields) {
    if let Fields::Named(named) = fields {
        for (_, field) in &mut named.fields {
            field.attributes.remove("specta:nullable");
        }
    }
}
