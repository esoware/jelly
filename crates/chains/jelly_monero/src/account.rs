use std::fmt;

use monero_address::SubaddressIndex;
use monero_wallet::ed25519::{Commitment, CompressedPoint, Point, Scalar};
use monero_wallet::{ViewPair, WalletOutput};
use zeroize::Zeroizing;

use crate::error::MoneroError;
use crate::keys::{MoneroKeys, subaddress_secret};
use crate::subaddress::Subaddress;

const SPEND_NOT_REDUCED: &str = "the spend key is not a reduced ed25519 scalar";

#[cfg_attr(feature = "test-util", derive(Clone))]
pub struct MoneroAccount {
    keys: MoneroKeys,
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

impl From<MoneroKeys> for MoneroAccount {
    fn from(keys: MoneroKeys) -> Self {
        let point = CompressedPoint::from(keys.public_spend())
            .decompress()
            .expect("the public spend key is a curve point");
        let view = Zeroizing::new(
            keys.with_view_bytes(|bytes| Scalar::read(&mut bytes.as_slice()))
                .expect("the view key is a reduced scalar"),
        );
        let view_pair = ViewPair::new(point, view).expect("the public spend key is torsion free");
        let spend = Zeroizing::new(
            keys.with_spend_bytes(|bytes| Scalar::read(&mut bytes.as_slice()))
                .expect("the spend key is a reduced scalar"),
        );
        Self { keys, view_pair, spend }
    }
}

impl MoneroAccount {
    pub fn public_spend(&self) -> [u8; 32] {
        self.view_pair.spend().compress().to_bytes()
    }

    pub(crate) const fn view_pair(&self) -> &ViewPair {
        &self.view_pair
    }

    pub fn address(&self, major: u32, minor: u32) -> String {
        self.keys.address(major, minor)
    }

    pub(crate) fn signing_key(
        &self,
        key: &Zeroizing<[u8; 32]>,
        subaddress: Subaddress,
    ) -> Result<Zeroizing<Scalar>, MoneroError> {
        let held = Zeroizing::new(read_scalar(key, SPEND_NOT_REDUCED)?);
        let scalar = match subaddress.index() {
            None => held,
            Some(index) => {
                let offset = self.subaddress_offset(index);
                Zeroizing::new(Scalar::from(Scalar::into(*held) - Scalar::into(*offset)))
            }
        };
        // monero-ed25519 has no public basepoint multiplication, and a commitment to zero
        // with mask k is k G.
        let public = Commitment::new(*scalar, 0).commit().compress().to_bytes();
        if public != self.public_spend() {
            return Err(MoneroError::KeyNotOwner);
        }
        Ok(scalar)
    }

    fn subaddress_offset(&self, index: SubaddressIndex) -> Zeroizing<Scalar> {
        let offset = self
            .keys
            .with_view_bytes(|view| subaddress_secret(view, index.account(), index.address()));
        Zeroizing::new(
            Scalar::read(&mut offset.as_bytes().as_slice())
                .expect("the offset is a reduced scalar"),
        )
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

fn read_scalar(bytes: &[u8; 32], what: &'static str) -> Result<Scalar, MoneroError> {
    Scalar::read(&mut bytes.as_slice()).map_err(|_| MoneroError::Key { what })
}

#[cfg(test)]
mod tests {
    use monero_address::Network;
    use serde::Deserialize;

    use super::*;
    use crate::fixtures::{SPEND_KEY, account};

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
    fn the_scanner_watches_the_addresses_the_account_hands_out() {
        let vectors: AddressVectors =
            serde_json::from_str(include_str!("../tests/vectors/subaddresses.json"))
                .expect("the vector file parses");
        for published in &vectors.accounts {
            let spend: [u8; 32] = hex::decode(&published.spend_key)
                .expect("hex")
                .try_into()
                .expect("a 32-byte spend key");
            let account = MoneroAccount::from(MoneroKeys::from_spend_bytes(&spend));
            let primary = account.view_pair().legacy_address(Network::Mainnet).to_string();
            assert_eq!(primary, published.primary);
            assert_eq!(account.address(0, 0), primary);
            for row in &published.rows {
                let index = SubaddressIndex::new(row.major, row.minor).expect("a subaddress index");
                let scanned = account.view_pair().subaddress(Network::Mainnet, index).to_string();
                assert_eq!(scanned, row.address, "({}, {})", row.major, row.minor);
                assert_eq!(account.address(row.major, row.minor), scanned);
            }
        }
    }

    #[test]
    fn only_this_accounts_own_spend_key_signs_for_it() {
        let account = account();
        let scalar = account
            .signing_key(&Zeroizing::new(SPEND_KEY), Subaddress::PRIMARY)
            .expect("its own key");
        assert_eq!(*scalar, read_scalar(&SPEND_KEY, SPEND_NOT_REDUCED).expect("a reduced key"));
        let mut other = SPEND_KEY;
        other[0] ^= 1;
        assert!(matches!(
            account.signing_key(&Zeroizing::new(other), Subaddress::PRIMARY),
            Err(MoneroError::KeyNotOwner)
        ));
        assert!(matches!(
            account.signing_key(&Zeroizing::new([0xff; 32]), Subaddress::PRIMARY),
            Err(MoneroError::Key { .. })
        ));
    }

    #[test]
    fn the_key_behind_a_subaddress_signs_for_that_subaddress_and_no_other() {
        let account = account();
        let keys = MoneroKeys::from_spend_bytes(&SPEND_KEY);
        let own = read_scalar(&SPEND_KEY, SPEND_NOT_REDUCED).expect("a reduced key");
        for (major, minor) in [(0, 1), (1, 0), (2, 7)] {
            let held = keys.key_material_at(major, minor).with_bytes(|bytes| {
                Zeroizing::new(<[u8; 32]>::try_from(bytes).expect("a 32-byte key"))
            });
            let subaddress = Subaddress::new(major, minor);
            let scalar = account.signing_key(&held, subaddress).expect("the key behind it");
            assert_eq!(*scalar, own, "({major}, {minor}) recovers the account's spend key");
            assert!(
                matches!(
                    account.signing_key(&held, Subaddress::PRIMARY),
                    Err(MoneroError::KeyNotOwner)
                ),
                "({major}, {minor})'s key is not the primary address's"
            );
            assert!(
                matches!(
                    account.signing_key(&held, Subaddress::new(major, minor + 1)),
                    Err(MoneroError::KeyNotOwner)
                ),
                "({major}, {minor})'s key is not its neighbor's"
            );
        }
        assert!(matches!(
            account.signing_key(&Zeroizing::new(SPEND_KEY), Subaddress::new(0, 1)),
            Err(MoneroError::KeyNotOwner)
        ));
    }

    #[test]
    fn a_debug_line_carries_the_identity_and_neither_secret() {
        let rendered = format!("{:?}", account());
        assert!(rendered.contains("redacted"), "{rendered}");
        assert!(rendered.contains(&hex::encode(account().public_spend())), "{rendered}");
        assert!(!rendered.contains(&hex::encode(SPEND_KEY)), "{rendered}");
        let view =
            MoneroKeys::from_spend_bytes(&SPEND_KEY).with_view_bytes(|bytes| hex::encode(bytes));
        assert!(!rendered.contains(&view), "{rendered}");
    }
}
