use std::future::ready;

use alloy::eips::eip7702::constants::EIP7702_DELEGATION_DESIGNATOR;
use alloy::primitives::Address;
use jelly_core::AddressControl;

use super::balances::Sheets;
use super::{Carried, PassInputs, READ_BATCH, TARGET};
use crate::error::EvmError;
use crate::watched::Watched;

/// EIP-7702 raises the nonce of an account to set or clear its delegation, so the code can only
/// have changed once the nonce did.
pub(super) async fn observe_control(
    inputs: &PassInputs<'_>,
    watched: &[Watched],
    sheets: &Sheets,
    carried: &mut Carried,
) {
    let PassInputs { client, clock, events, .. } = *inputs;
    let Carried { control, coded_nonces, .. } = carried;
    let mut moved = Vec::new();
    for (entry, sheet) in watched.iter().zip(&sheets.rows) {
        let id = entry.address_id;
        let Some(nonce) = sheet.nonce else { continue };
        if nonce == 0 {
            control.observe(id, AddressControl::Sole, ready(None), clock, events).await;
        } else if coded_nonces.get(&id) != Some(&nonce) && control.is_due(id, clock) {
            moved.push((entry, nonce));
        }
    }
    for entries in moved.chunks(READ_BATCH) {
        let owners: Vec<Address> = entries.iter().map(|(entry, _)| entry.owner).collect();
        // The nonce can come from a node that is ahead of the one that answers here. Only one with
        // the block of the nonce knows which code came with it.
        let read = inputs.in_time(client.codes(&owners, Some(sheets.height), None)).await;
        let Some((codes, endpoint)) = read.and_then(readable) else {
            for (entry, _) in entries {
                control.put_off(entry.address_id, clock);
            }
            continue;
        };
        for (&(entry, nonce), code) in entries.iter().zip(codes) {
            // At its newest block, because the others can trail the first by a few all the time.
            let second = async {
                let owner = [entry.owner];
                let read = inputs.in_time(client.codes(&owner, None, Some(&endpoint))).await;
                let (codes, other) = read.and_then(readable)?;
                (other != endpoint).then(|| control_of(&codes[0]))
            };
            let seen = control_of(&code);
            if control.observe(entry.address_id, seen, second, clock, events).await {
                coded_nonces.insert(entry.address_id, nonce);
            }
        }
    }
}

fn readable<T>(read: Result<T, EvmError>) -> Option<T> {
    read.inspect_err(|error| {
        tracing::debug!(target: TARGET, %error, "the code of an address is unread");
    })
    .ok()
}

/// The contract a delegation names can move the coins of the address, whose own key still can. A
/// wallet the user upgraded to a smart account looks the same.
fn control_of(code: &[u8]) -> AddressControl {
    let is_delegated = code
        .strip_prefix(&EIP7702_DELEGATION_DESIGNATOR)
        .is_some_and(|delegate| delegate.len() == Address::len_bytes());
    if is_delegated { AddressControl::Shared } else { AddressControl::Sole }
}

#[cfg(test)]
mod tests {
    use alloy::primitives::hex;

    use super::*;

    #[test]
    fn only_a_designator_and_an_address_are_a_delegation() {
        for (code, expected) in [
            ("ef010063c0c19a282a1b52b07dd5a65b58948a07dae32b", AddressControl::Shared),
            ("", AddressControl::Sole),
            ("ef0100", AddressControl::Sole),
            ("ef010063c0c19a282a1b52b07dd5a65b58948a07dae3", AddressControl::Sole),
            ("ef010063c0c19a282a1b52b07dd5a65b58948a07dae32b00", AddressControl::Sole),
            ("ef010163c0c19a282a1b52b07dd5a65b58948a07dae32b", AddressControl::Sole),
            (
                "1234567890123456789012345678901234567890123456789012345678901234567890",
                AddressControl::Sole,
            ),
        ] {
            assert_eq!(control_of(&hex::decode(code).unwrap()), expected, "{code}");
        }
    }
}
