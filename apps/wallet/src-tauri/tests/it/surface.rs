use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;

use jelly_lib::test_util::{COMMAND_NAMES, export_bindings};
use jelly_prices::Price;
use serde_json::Value;

use crate::common::{manifest_dir, tauri_conf};

const BINDINGS_PATH: &str = "../src/ipc/bindings.gen.ts";

const FIAT_PATH: &str = "../src/lib/fiat.ts";

const PACKAGE_PATH: &str = "../package.json";

fn committed_path() -> PathBuf {
    manifest_dir().join(BINDINGS_PATH)
}

fn generated() -> String {
    let directory = tempfile::tempdir().expect("a temporary directory");
    let path = directory.path().join("bindings.gen.ts");
    export_bindings(&path).expect("the bindings export");
    fs::read_to_string(path).expect("the exported bindings read")
}

#[test]
#[ignore = "writes the committed bindings; run with --ignored to refresh"]
fn regenerate_bindings() {
    fs::write(committed_path(), generated()).unwrap();
}

#[test]
fn the_committed_bindings_match_the_builder() {
    assert_eq!(
        generated(),
        fs::read_to_string(committed_path()).unwrap(),
        "bindings.gen.ts is stale; run `just bindings`"
    );
}

#[test]
fn the_bindings_are_ascii() {
    let offender = generated().lines().find(|line| !line.is_ascii()).map(str::to_owned);
    assert!(offender.is_none(), "non-ascii in the generated bindings: {offender:?}");
}

#[test]
fn amounts_and_prices_cross_as_decimal_strings() {
    let generated = generated();
    for declaration in ["export type Amount = string", "export type Price = string"] {
        assert!(generated.contains(declaration), "missing: {declaration}");
    }
}

#[test]
fn every_field_that_crosses_ipc_is_camel_case() {
    const RUNTIME: &str = "/* Tauri Specta runtime */";
    let generated = generated();
    let surface = generated.split(RUNTIME).next().unwrap_or(&generated);
    let names = field_names(surface);
    for name in &names {
        assert!(!name.contains('_'), "`{name}` crosses IPC in snake case");
        assert!(
            name.starts_with(|c: char| c.is_ascii_lowercase()),
            "`{name}` crosses IPC without a lower case initial"
        );
    }
    assert!(names.iter().any(|name| name == "canRepairProxy"), "the scanner found {names:?}");
}

fn field_names(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut names = Vec::new();
    let mut start: Option<usize> = None;
    let mut previous = '\n';
    for (at, &c) in chars.iter().enumerate() {
        if c.is_ascii_alphanumeric() || c == '_' || c == '$' {
            if start.is_none() && is_field_start(previous) {
                start = Some(at);
            }
            continue;
        }
        if let Some(from) = start.take()
            && is_field_end(&chars, at)
        {
            names.push(chars[from..at].iter().collect());
        }
        if !c.is_whitespace() || c == '\n' {
            previous = c;
        }
    }
    names
}

const fn is_field_start(previous: char) -> bool {
    matches!(previous, '\n' | '{' | ';' | ',')
}

fn is_field_end(chars: &[char], at: usize) -> bool {
    match chars[at] {
        ':' => true,
        '?' => chars.get(at + 1) == Some(&':'),
        _ => false,
    }
}

/// Prices cross IPC without their scale, so Rust and TypeScript must agree on it.
#[test]
fn the_interface_reads_a_price_at_the_scale_rust_writes_it() {
    let fiat = fs::read_to_string(manifest_dir().join(FIAT_PATH)).unwrap();
    let declared = format!("const PRICE_DECIMALS = {}", Price::DECIMALS);
    assert!(fiat.contains(&declared), "{FIAT_PATH} does not declare `{declared}`");
}

/// Tauri chooses the working directory of the build hooks, so they name the workspace
/// package rather than a relative path.
#[test]
fn the_interface_is_built_by_name_rather_than_by_path() {
    let package = fs::read_to_string(manifest_dir().join(PACKAGE_PATH)).unwrap();
    let manifest = serde_json::from_str::<Value>(&package).unwrap();
    let name = manifest
        .get("name")
        .and_then(Value::as_str)
        .expect("the interface's manifest declares a package name");

    let config = tauri_conf();
    for hook in ["beforeDevCommand", "beforeBuildCommand"] {
        let script = config
            .pointer(&format!("/build/{hook}"))
            .and_then(Value::as_str)
            .unwrap_or_else(|| panic!("{hook} is not configured"));
        assert!(script.contains(&format!("vp run {name}#")), "{hook} is `{script}`");
    }
}

#[test]
fn every_command_name_is_distinct() {
    let distinct: BTreeSet<&&str> = COMMAND_NAMES.iter().collect();
    assert_eq!(distinct.len(), COMMAND_NAMES.len(), "a command is mounted twice");
}
