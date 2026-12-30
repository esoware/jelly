use jelly_core::WatchedAddress;
use tonlib_core::types::TonAddress;

use crate::address::TonDestination;
use crate::config::CHAIN;
use crate::error::TonError;
use crate::wallet::{Version, version_at};

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Watched {
    pub(crate) address_id: i64,
    pub(crate) address: TonAddress,
    pub(crate) pubkey: [u8; 32],
    pub(crate) version: Version,
}

pub(crate) fn resolve(addresses: &[WatchedAddress]) -> Result<Vec<Watched>, TonError> {
    let mut watched = Vec::with_capacity(addresses.len());
    for entry in addresses {
        let mismatch = TonError::Invalid("The TON source address does not match its wallet key.");
        if entry.chain() != CHAIN {
            return Err(mismatch);
        }
        let pubkey =
            entry.pubkey.ok_or(TonError::Invalid("The TON wallet public key is missing."))?;
        let address = TonDestination::parse(entry.address.value())
            .map_err(|_| TonError::Invalid("The TON source address is not valid."))?
            .address;
        let version = version_at(&pubkey, &address).ok_or(mismatch)?;
        watched.push(Watched { address_id: entry.id, address, pubkey, version });
    }
    Ok(watched)
}

#[cfg(test)]
mod tests {
    use jelly_core::ChainId;
    use jelly_core::test_util::WatchedAddressBuilder;

    use super::*;
    use crate::wallet::wallet_address;

    const PUBKEY: [u8; 32] = [7; 32];

    fn keyed(address_id: i64, chain: ChainId, address: &str) -> WatchedAddress {
        let mut entry = WatchedAddressBuilder::new(address_id, chain, address).build();
        entry.pubkey = Some(PUBKEY);
        entry
    }

    #[track_caller]
    fn assert_refused(addresses: &[WatchedAddress], message: &str) {
        assert!(
            matches!(resolve(addresses), Err(TonError::Invalid(text)) if text == message),
            "expected {message:?}"
        );
    }

    #[test]
    fn each_wallet_version_of_a_key_resolves_to_its_own_version() {
        for version in Version::ALL {
            let address = wallet_address(&PUBKEY, version);
            let resolved = resolve(&[keyed(7, CHAIN, &format!(" {address} "))]).unwrap();
            let [entry] = resolved.as_slice() else { panic!("expected one entry: {resolved:?}") };
            assert_eq!((entry.address_id, entry.version), (7, version));
        }
    }

    #[test]
    fn one_foreign_keyless_unreadable_or_requesting_row_refuses_the_whole_watch_set() {
        let address = wallet_address(&PUBKEY, Version::V5r1);
        let owner = keyed(7, CHAIN, &address);
        let mismatch = "The TON source address does not match its wallet key.";
        assert_refused(&[owner.clone(), keyed(8, ChainId::Tron, &address)], mismatch);
        let keyless = WatchedAddressBuilder::new(8, CHAIN, &address).build();
        assert_refused(&[owner.clone(), keyless], "The TON wallet public key is missing.");
        for unreadable in ["not an address", &format!("ton://transfer/{address}?text=order")] {
            assert_refused(
                &[owner.clone(), keyed(8, CHAIN, unreadable)],
                "The TON source address is not valid.",
            );
        }
        let foreign = wallet_address(&[8; 32], Version::V5r1);
        assert_refused(&[owner, keyed(8, CHAIN, &foreign)], mismatch);
    }
}
