use std::fmt;

use jelly_core::{KeyError, KeyKind, KeyMaterial};
use monero_address::Network;
use monero_wallet::ed25519::{Commitment, Point, Scalar};
use monero_wallet::{ViewPair, WalletOutput};
use zeroize::Zeroizing;

use crate::error::MoneroError;
use crate::seed_words::seed_words;
use crate::subaddress::Subaddress;

/// The one key every subaddress is spent with, and the view key wallet2 hashes from it.
#[cfg_attr(feature = "test-util", derive(Clone))]
pub struct MoneroAccount {
    view_pair: ViewPair,
    spend: Zeroizing<Scalar>,
}

impl fmt::Debug for MoneroAccount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MoneroAccount")
            .field("public_spend", &hex::encode(self.public_spend()))
            .field("spend_key", &"<redacted>")
            .finish_non_exhaustive()
    }
}

impl TryFrom<&KeyMaterial> for MoneroAccount {
    type Error = KeyError;

    fn try_from(material: &KeyMaterial) -> Result<Self, KeyError> {
        if material.kind() != KeyKind::MoneroSpend {
            return Err(KeyError::WrongKeyKind { got: material.kind() });
        }
        material.with_bytes(|bytes| {
            let spend = <&[u8; 32]>::try_from(bytes)
                .map_err(|_| KeyError::InvalidKeyLength { got: bytes.len() })?;
            Self::from_spend_bytes(spend)
        })
    }
}

impl MoneroAccount {
    pub fn from_spend_bytes(bytes: &[u8; 32]) -> Result<Self, KeyError> {
        let spend = Zeroizing::new(
            Scalar::read(&mut bytes.as_slice()).map_err(|_| KeyError::InvalidSecretKey)?,
        );
        let view = Zeroizing::new(Scalar::hash(bytes));
        let view_pair = ViewPair::new(public_key(&spend), view)
            .expect("a multiple of the basepoint is torsion free");
        Ok(Self { view_pair, spend })
    }

    pub(crate) fn to_seed_words(&self) -> Zeroizing<String> {
        seed_words(&Zeroizing::new(<[u8; 32]>::from(*self.spend)))
    }

    pub fn public_spend(&self) -> [u8; 32] {
        self.view_pair.spend().compress().to_bytes()
    }

    pub(crate) const fn view_pair(&self) -> &ViewPair {
        &self.view_pair
    }

    pub fn address(&self, major: u32, minor: u32) -> String {
        match Subaddress::new(major, minor).index() {
            None => self.view_pair.legacy_address(Network::Mainnet),
            Some(index) => self.view_pair.subaddress(Network::Mainnet, index),
        }
        .to_string()
    }

    pub(crate) fn signing_key(
        &self,
        key: &Zeroizing<[u8; 32]>,
    ) -> Result<Zeroizing<Scalar>, MoneroError> {
        let spend = Zeroizing::new(Scalar::read(&mut key.as_slice()).map_err(|_| {
            MoneroError::Key { what: "the spend key is not a reduced ed25519 scalar" }
        })?);
        if *spend != *self.spend {
            return Err(MoneroError::KeyNotOwner);
        }
        Ok(spend)
    }

    /// Uses `monero-ed25519`'s hidden conversions because it has no public point
    /// multiplication. Its version is pinned, and vectors check this against its signing
    /// path.
    pub fn key_image(&self, output: &WalletOutput) -> [u8; 32] {
        let input_key =
            Zeroizing::new(Scalar::into(*self.spend) + Scalar::into(output.key_offset()));
        let hash_point = Point::into(Point::biased_hash(output.key().compress().to_bytes()));
        Point::from(*input_key * hash_point).compress().to_bytes()
    }
}

/// `monero-ed25519` has no public basepoint multiplication, and a commitment to zero with mask k
/// is k G.
fn public_key(secret: &Scalar) -> Point {
    Commitment::new(*secret, 0).commit()
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use proptest::test_runner::RngSeed;
    use serde::Deserialize;

    use super::*;
    use crate::entry::ENTRY;
    use crate::fixtures::{SPEND_KEY, account};

    const PROPERTY_SEED: u64 = 20_261_021;

    fn key_of(hex: &str) -> [u8; 32] {
        hex::decode(hex).expect("hex").try_into().expect("a 32-byte key")
    }

    fn account_of(spend_key: &str) -> MoneroAccount {
        MoneroAccount::from_spend_bytes(&key_of(spend_key)).expect("a reduced key")
    }

    fn material(key: &[u8]) -> KeyMaterial {
        KeyMaterial::new(KeyKind::MoneroSpend, Zeroizing::new(key.to_vec()))
    }

    #[derive(Deserialize)]
    struct AddressVectors {
        accounts: Vec<Published>,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Published {
        spend_key: String,
        primary: String,
        rows: Vec<Row>,
    }

    #[derive(Deserialize)]
    struct Row {
        major: u32,
        minor: u32,
        address: String,
    }

    #[test]
    fn an_account_hands_out_the_addresses_wallet2_does() {
        let vectors: AddressVectors =
            serde_json::from_str(include_str!("../tests/vectors/subaddresses.json"))
                .expect("the vector file parses");
        for published in &vectors.accounts {
            let account = account_of(&published.spend_key);
            assert_eq!(account.address(0, 0), published.primary);
            for row in &published.rows {
                let address = account.address(row.major, row.minor);
                assert_eq!(address, row.address, "({}, {})", row.major, row.minor);
            }
        }
    }

    #[derive(Deserialize)]
    struct SeedVectors {
        accounts: Vec<Seeded>,
    }

    #[derive(Deserialize)]
    struct Seeded {
        name: String,
        phrase: String,
        spend_secret: String,
        view_secret: String,
        public_spend: Option<String>,
        public_view: Option<String>,
        address: Option<String>,
    }

    #[test]
    fn every_published_account_derives_its_seed_keys_and_primary_address() {
        let vectors: SeedVectors =
            serde_json::from_str(include_str!("../tests/vectors/monero_seed.json"))
                .expect("the vector file parses");
        for published in &vectors.accounts {
            let name = &published.name;
            let account = account_of(&published.spend_secret);
            let material = material(&key_of(&published.spend_secret));
            assert_eq!(account.to_seed_words().as_str(), published.phrase, "account {name}");
            assert_eq!(
                ENTRY.account_seed_words(&material).expect("seed words").as_str(),
                published.phrase
            );
            let public_view = account.view_pair().view();
            let view = Scalar::read(&mut key_of(&published.view_secret).as_slice());
            assert_eq!(public_key(&view.expect("a reduced key")), public_view, "account {name}");
            if let Some(want) = &published.public_spend {
                assert_eq!(hex::encode(account.public_spend()), *want);
            }
            if let Some(want) = &published.public_view {
                assert_eq!(hex::encode(public_view.compress().to_bytes()), *want);
            }
            if let Some(want) = &published.address {
                assert_eq!(account.address(0, 0), *want, "(0, 0) is the primary");
                assert_eq!(ENTRY.validate_address(want).expect("validate").value(), *want);
                assert_eq!(
                    ENTRY.address(&material, None).expect("an address"),
                    *want,
                    "the entry renders the primary address of the account"
                );
            }
        }
    }

    #[test]
    fn only_this_accounts_own_spend_key_signs_for_it() {
        let account = account();
        let scalar = account.signing_key(&Zeroizing::new(SPEND_KEY)).expect("its own key");
        assert_eq!(<[u8; 32]>::from(*scalar), SPEND_KEY);
        let mut other = SPEND_KEY;
        other[0] ^= 1;
        assert!(matches!(
            account.signing_key(&Zeroizing::new(other)),
            Err(MoneroError::KeyNotOwner)
        ));
        assert!(matches!(
            account.signing_key(&Zeroizing::new([0xff; 32])),
            Err(MoneroError::Key { .. })
        ));
    }

    #[test]
    fn key_material_that_is_no_reduced_key_of_32_bytes_is_refused() {
        assert!(matches!(
            MoneroAccount::try_from(&material(&[7; 31])),
            Err(KeyError::InvalidKeyLength { got: 31 })
        ));
        assert!(matches!(
            MoneroAccount::try_from(&material(&[0xff; 32])),
            Err(KeyError::InvalidSecretKey)
        ));
    }

    #[test]
    fn a_debug_line_carries_the_identity_and_neither_secret() {
        let account = account();
        let rendered = format!("{account:?}");
        assert!(rendered.contains("redacted"), "{rendered}");
        assert!(rendered.contains(&hex::encode(account.public_spend())), "{rendered}");
        let view = <[u8; 32]>::from(Scalar::hash(SPEND_KEY));
        for secret in [SPEND_KEY, view] {
            assert!(!rendered.contains(&hex::encode(secret)), "{rendered}");
            assert!(!rendered.contains(&format!("{secret:?}")), "{rendered}");
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig {
            cases: 256,
            rng_seed: RngSeed::Fixed(PROPERTY_SEED),
            failure_persistence: None,
            ..ProptestConfig::default()
        })]

        #[test]
        fn every_seed_restores_the_spend_key_it_was_written_for(raw in prop::array::uniform32(any::<u8>())) {
            let spend = <[u8; 32]>::from(Scalar::hash(raw));
            let words = MoneroAccount::from_spend_bytes(&spend).expect("a reduced key").to_seed_words();
            let list: Vec<&str> = include_str!("english_words.txt").lines().collect();
            let place = |word: &str| list.iter().position(|listed| *listed == word).expect("a word");
            let places: Vec<usize> = words.split(' ').map(place).collect();
            let (triples, last) = places.as_chunks::<3>();
            let base = list.len();
            let read: Vec<u8> = triples
                .iter()
                .flat_map(|&[first, second, third]| {
                    let high = (third + base - second) % base * base + (second + base - first) % base;
                    u32::try_from(high * base + first).expect("four bytes").to_le_bytes()
                })
                .collect();
            prop_assert_eq!(read, spend);
            prop_assert_eq!(last.len(), 1);
            prop_assert!(triples.as_flattened().contains(&last[0]));
        }
    }
}
