use jelly_keypair::{
    parse_path,
    test_util::{TEST_PHRASE, test_seed},
};
use jelly_mnemonic::Mnemonic;

fn seed_hex(mnemonic: &Mnemonic, passphrase: &str) -> String {
    mnemonic.to_seed(passphrase).with_bytes(|bytes| hex::encode(bytes))
}

#[test]
fn the_abandon_phrase_expands_to_the_test_seed_and_a_passphrase_changes_it() {
    let mnemonic = Mnemonic::parse(TEST_PHRASE).expect("the phrase parses");
    assert_eq!(seed_hex(&mnemonic, ""), test_seed().with_bytes(|bytes| hex::encode(bytes)));
    assert_ne!(seed_hex(&mnemonic, ""), seed_hex(&mnemonic, "x"));
}

#[test]
fn the_passphrase_is_nfkd_normalized() {
    let mnemonic = Mnemonic::parse(TEST_PHRASE).expect("the phrase parses");
    let composed = seed_hex(&mnemonic, "caf\u{00e9}");
    assert_eq!(composed, seed_hex(&mnemonic, "cafe\u{0301}"));
    assert_ne!(composed, seed_hex(&mnemonic, "cafe"));
    // Cross-checked against PBKDF2-HMAC-SHA512 over the NFKD forms.
    assert_eq!(
        composed,
        "af8bbd2566df7b69d926f2b09dfdbd75db6c994a3399b2cc65f928d63e3fd4e6\
         1218ee0d15f8c810be4d45e66d47b43c15a5cc753976b1666912377ff7ae9818"
    );
    assert_eq!(seed_hex(&mnemonic, "\u{ff21}"), seed_hex(&mnemonic, "A"));
}

fn account_xpub(phrase: &str, passphrase: &str, path: &str) -> String {
    let seed = Mnemonic::parse(phrase).expect("the phrase parses").to_seed(passphrase);
    seed.xpub_at(&parse_path(path).expect("the path parses")).expect("the account derives")
}

/// From Electrum's `test_wallet_vertical.py`. NFKD changes the bytes of this passphrase.
#[test]
fn a_passphrase_of_combining_characters_and_emoji_gives_electrums_account() {
    const PASSPHRASE_HEX: &str = "e282bf20f09f988020f09f98882020202020e3818620e38191e3819fe381be20e3828fe3828b2077cda2cda2cd9d68cda16fcda2cda120ccb8cda26bccb5cd9f6eccb4cd98c7ab77ccb8cc9b73cd9820cc80cc8177cd98cda2e1b8a9ccb561d289cca1cda27420cca7cc9568cc816fccb572cd8fccb5726f7273cca120ccb6cda1cda06cc4afccb665cd9fcd9f20ccb6cd9d696ecda220cd8f74cc9568ccb7cca1cd9f6520cd9fcd9f64cc9b61cd9c72cc95cda16bcca2cca820cda168ccb465cd8f61ccb7cca2cca17274cc81cd8f20ccb4ccb7cda0c3b2ccb5ccb666ccb82075cca7cd986ec3adcc9bcd9c63cda2cd8f6fccb7cd8f64ccb8cda265cca1cd9d3fcd9e";
    let passphrase = String::from_utf8(hex::decode(PASSPHRASE_HEX).expect("hex")).expect("text");
    assert_eq!(
        account_xpub(
            "treat dwarf wealth gasp brass outside high rent blood crowd make initial",
            &passphrase,
            "m/44'/0'/0'",
        ),
        "xpub6D85QDBajeLe2JXJrZeGyQCaw47PWKi3J9DPuHakjTkVBWCxVQQkmMVMSSfnw39tj9FntbozpRtb1AJ8ubjeVSBhyK4M5mzdvsXZzKPwodT"
    );
}

/// From wallet-core's `TWBitcoinCashTests.cpp` and `TWZcashAddressTests.cpp`.
#[test]
fn accounts_of_other_coin_types_give_wallet_cores_xpubs() {
    const PHRASE: &str = "ripple scissors kick mammal hire column oak again sun offer wealth tomorrow wagon turn fatal";
    for (path, xpub) in [
        (
            "m/44'/145'/0'",
            "xpub6CEHLxCHR9sNtpcxtaTPLNxvnY9SQtbcFdov22riJ7jmhxmLFvXAoLbjHSzwXwNNuxC1jUP6tsHzFV9rhW9YKELfmR9pJaKFaM8C3zMPgjw",
        ),
        (
            "m/44'/133'/0'",
            "xpub6CksSgKBhD9KaLgxLE9LXpSj74b2EB9d1yKvhWxrstk4Md8gmiJb5GwkMeBhpLxVjACMdNbRsAm2GG5ehVuyq42QBYYPAjXjcBxMVmpaaNL",
        ),
    ] {
        assert_eq!(account_xpub(PHRASE, "TREZOR", path), xpub, "{path}");
    }
}
