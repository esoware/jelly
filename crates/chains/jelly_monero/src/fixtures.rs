use monero_wallet::Scanner;

use crate::account::MoneroAccount;
use crate::keys::MoneroKeys;
use crate::pending::InFlight;
use crate::state::OwnedOutput;
use crate::subaddress::Subaddress;
use crate::test_util::{recorded, recorded_block};

pub(crate) const SPEND_KEY: [u8; 32] = [7u8; 32];

/// Need not be a curve point.
pub(crate) const PUBLIC_SPEND: [u8; 32] = [0x11; 32];

pub(crate) fn account() -> MoneroAccount {
    MoneroAccount::from(MoneroKeys::from_spend_bytes(&SPEND_KEY))
}

pub(crate) fn in_flight(txid: [u8; 32], key_images: Vec<[u8; 32]>) -> InFlight {
    InFlight {
        txid,
        key_images,
        raw: Vec::new(),
        sent_at_height: 1_000,
        amount_piconero: 500,
        recipient: "4AAA".to_owned(),
        subaddress: Subaddress::PRIMARY,
        endpoint: "https://user:secret@node.invalid:18081".to_owned(),
    }
}

pub(crate) fn recorded_account() -> MoneroAccount {
    let spend: [u8; 32] =
        hex::decode(recorded().spend_key).expect("hex").try_into().expect("a 32-byte spend key");
    MoneroAccount::from(MoneroKeys::from_spend_bytes(&spend))
}

pub(crate) fn recorded_outputs() -> Vec<OwnedOutput> {
    let account = recorded_account();
    Scanner::new(account.view_pair().clone())
        .scan(recorded_block(&recorded()))
        .expect("the block scans")
        .ignore_additional_timelock()
        .into_iter()
        .map(|output| {
            let key_image = account.key_image(&output);
            OwnedOutput::new(output, 5, 0, key_image, None)
        })
        .collect()
}
