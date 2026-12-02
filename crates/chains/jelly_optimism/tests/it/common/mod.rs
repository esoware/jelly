use jelly_evm::test_util::Vectors;

const VECTORS_JSON: &str = include_str!("../../vectors/addresses.json");

pub(crate) fn vectors() -> Vectors {
    serde_json::from_str(VECTORS_JSON).expect("the address vectors are json")
}
