use crate::common::ENTRIES;

#[test]
fn every_network_derives_at_ethereums_default_path() {
    for entry in ENTRIES {
        let spec = entry.spec();
        let chain = spec.chain;
        assert_eq!(spec.default_path, "m/44'/60'/0'/0/{index}", "{chain}");
    }
}
