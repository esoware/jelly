use monero_epee::{Array, HEADER, Type, VERSION};
use monero_wallet::Scanner;
use monero_wallet::io::VarInt;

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
        offered_at_height: None,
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

/// monerod's answer, with the fields in the order it writes them.
pub(crate) fn distributions_answer(
    distributions: usize,
    amount: u64,
    base: u64,
    start_height: u64,
    data: (&str, &[u8]),
) -> Vec<u8> {
    fn field(encoded: &mut Vec<u8>, name: &str, kind: u8, value: &[u8]) {
        encoded.push(u8::try_from(name.len()).expect("a short name"));
        encoded.extend_from_slice(name.as_bytes());
        encoded.push(kind);
        encoded.extend_from_slice(value);
    }
    fn length(value: usize) -> [u8; 4] {
        ((u32::try_from(value).expect("a short answer") << 2) | 2).to_le_bytes()
    }
    let (name, counts) = data;
    let mut encoded = HEADER.to_vec();
    encoded.extend_from_slice(&[VERSION, 2 << 2]);
    let kind = Type::Object as u8 | Array::Array as u8;
    field(&mut encoded, "distributions", kind, &length(distributions));
    for _ in 0..distributions {
        encoded.push(6 << 2);
        field(&mut encoded, "amount", Type::Uint64 as u8, &amount.to_le_bytes());
        field(&mut encoded, "base", Type::Uint64 as u8, &base.to_le_bytes());
        field(&mut encoded, "binary", Type::Bool as u8, &[1]);
        field(&mut encoded, "compress", Type::Bool as u8, &[1]);
        let text = [&length(counts.len())[..], counts].concat();
        field(&mut encoded, name, Type::String as u8, &text);
        field(&mut encoded, "start_height", Type::Uint64 as u8, &start_height.to_le_bytes());
    }
    field(&mut encoded, "status", Type::String as u8, b"\x08OK");
    encoded
}

pub(crate) fn compressed(counts: &[u64]) -> Vec<u8> {
    let mut encoded = Vec::new();
    for count in counts {
        VarInt::write(count, &mut encoded).expect("writing to a Vec cannot fail");
    }
    encoded
}
