use std::cmp::Reverse;

use jelly_core::{ChainId, ChainTable, CoreError, TxPreview, TxWarning, TxWarningKind};
use jelly_store::{AddressRow, SeenParty};
use serde::Serialize;

use crate::WalletEngine;
use crate::contact::ContactRecord;
use crate::tx::reference_of;

/// As many characters as most lists show of each end, and as an attacker can match cheaply.
const MATCHED_CHARS: usize = 4;

/// A contact, or an address of the wallet itself.
#[cfg_attr(feature = "ipc", derive(specta::Type))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct KnownParty {
    /// Of the contact, or else the label of the wallet's own address.
    pub name: Option<String>,
    pub is_own: bool,
}

/// Whom a payment under review goes to.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Payee {
    pub(crate) party: Option<KnownParty>,
    pub(crate) is_first_payment: bool,
}

/// An address that another one can be taken for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Original {
    pub(crate) address: String,
    relation: Relation,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Relation {
    Contact(String),
    Own,
    Paid,
    Payer,
}

impl Original {
    pub(crate) fn warning(&self) -> TxWarning {
        let address = &self.address;
        let known = match &self.relation {
            Relation::Contact(name) => format!("the address of your contact {name}, {address}"),
            Relation::Own => format!("your own address {address}"),
            Relation::Paid => format!("{address}, which you paid before"),
            Relation::Payer => format!("{address}, which paid you before"),
        };
        TxWarning::new(
            TxWarningKind::AmbiguousAddress,
            format!(
                "The recipient is another address than {known}, but both start and end alike. \
                 Scammers create such addresses. Compare every character before you send."
            ),
        )
    }
}

/// Who the open wallet's payments go to and come from, as far as it can tell.
pub(crate) struct Parties<'a> {
    engine: &'a WalletEngine,
    wallet_id: i64,
    /// Each address in history's spelling.
    contacts: Vec<ContactRecord>,
    own: Vec<AddressRow>,
}

impl WalletEngine {
    pub(crate) async fn parties(&self, wallet_id: i64) -> Result<Parties<'_>, CoreError> {
        let table = self.inner.table;
        let mut contacts: Vec<ContactRecord> = self
            .inner
            .store
            .list_contacts(wallet_id)
            .await?
            .into_iter()
            .map(|row| self.contact_record(row))
            .collect();
        for contact in &mut contacts {
            contact.address = table.entry(contact.chain).listed_spelling(&contact.address);
        }
        let own = self.inner.store.list_addresses(wallet_id, None).await?;
        Ok(Parties { engine: self, wallet_id, contacts, own })
    }
}

impl Parties<'_> {
    fn table(&self) -> &'static ChainTable {
        self.engine.inner.table
    }

    /// `reference` is the tag or comment of a payment to `address`, and `None` when it is not known
    /// or meant for someone else.
    pub(crate) fn known(
        &self,
        chain: ChainId,
        address: &str,
        reference: Option<&str>,
    ) -> Option<KnownParty> {
        let address = self.table().entry(chain).listed_spelling(address);
        let own = self.own.iter().find(|row| row.chain == chain && row.address == address);
        let saved: Vec<&ContactRecord> = self
            .contacts
            .iter()
            .filter(|contact| contact.chain == chain && contact.address == address)
            .collect();
        // Many people can share the address of an exchange, each with a tag of their own.
        let with =
            |wanted: Option<&str>| saved.iter().find(|row| row.reference.as_deref() == wanted);
        let contact = match (reference, saved.as_slice()) {
            (None, [only]) => Some(only),
            (None, _) => with(None),
            (Some(_), _) => with(reference).or_else(|| with(None)),
        };
        let name = contact
            .map(|contact| contact.name.clone())
            .or_else(|| own.and_then(|row| row.label.clone()));
        (name.is_some() || own.is_some()).then_some(KnownParty { name, is_own: own.is_some() })
    }

    pub(crate) async fn payee(&self, preview: &TxPreview) -> Result<Payee, CoreError> {
        let &TxPreview { chain, ref to, .. } = preview;
        let reference = reference_of(self.table().spec(chain), preview);
        let party = self.known(chain, to, reference.as_deref());
        let address = self.table().entry(chain).listed_spelling(to);
        let states = self.engine.inner.store.list_chain_states(self.wallet_id).await?;
        // An unread part of the history can hold an earlier payment.
        let is_history_known =
            states.iter().any(|state| state.chain == chain && state.is_history_complete);
        let seen = self.seen_like(chain, &address).await?;
        let was_paid = seen.iter().any(|row| row.address == address && row.has_been_sent_to);
        let is_own = party.as_ref().is_some_and(|party| party.is_own);
        Ok(Payee { party, is_first_payment: is_history_known && !was_paid && !is_own })
    }

    /// The user chose where such a payment went, whether or not a block has it yet.
    pub(crate) async fn has_sent_to(
        &self,
        chain: ChainId,
        address: &str,
    ) -> Result<bool, CoreError> {
        let address = self.table().entry(chain).listed_spelling(address);
        let seen = self.seen_like(chain, &address).await?;
        Ok(seen.iter().any(|row| row.address == address && row.has_been_sent_to))
    }

    /// The address that `address` can be taken for, which sent a payment or is about to get one.
    ///
    /// It is none for a contact, an own address, and one that a mined payment went to. Of two others
    /// that look alike, the one seen first is the original. A recipient is also compared with every
    /// address that was paid, whenever that was.
    pub(crate) async fn original_of(
        &self,
        chain: ChainId,
        address: &str,
        is_recipient: bool,
    ) -> Result<Option<Original>, CoreError> {
        let table = self.table();
        let family = table.spec(chain).address_family;
        let address = table.entry(chain).listed_spelling(address);
        let is_in_family = |other: ChainId| table.spec(other).address_family == family;
        let mut known: Vec<(&str, Relation)> = Vec::new();
        for contact in self.contacts.iter().filter(|contact| is_in_family(contact.chain)) {
            known.push((&contact.address, Relation::Contact(contact.name.clone())));
        }
        for row in self.own.iter().filter(|row| is_in_family(row.chain)) {
            known.push((&row.address, Relation::Own));
        }
        let seen = self.seen_like(chain, &address).await?;
        let is_same = |row: &&SeenParty| row.address == address;
        if known.iter().any(|(trusted, _)| *trusted == address)
            || seen.iter().filter(is_same).any(|row| row.is_paid)
        {
            return Ok(None);
        }
        let first_seen =
            seen.iter().filter(is_same).filter_map(|row| row.first_mined_unix_secs).min();
        for row in &seen {
            let Some(first_mined) = row.first_mined_unix_secs else { continue };
            let is_earlier = first_seen.is_none_or(|first_seen| first_mined < first_seen);
            if is_earlier || (is_recipient && row.is_paid) {
                let relation = if row.is_paid { Relation::Paid } else { Relation::Payer };
                known.push((&row.address, relation));
            }
        }
        let prefixes = table.spec(chain).address_prefixes;
        let closest = known
            .into_iter()
            .filter(|(known, _)| *known != address)
            .filter_map(|(known, relation)| {
                Some((matched_chars(prefixes, &address, known)?, known, relation))
            })
            .min_by_key(|(matched, ..)| Reverse(*matched));
        Ok(closest.map(|(_, known, relation)| Original { address: known.to_owned(), relation }))
    }

    /// The other side of every payment, where the address ends like `address`.
    async fn seen_like(&self, chain: ChainId, address: &str) -> Result<Vec<SeenParty>, CoreError> {
        let table = self.table();
        let family = table.spec(chain).address_family;
        let store = &self.engine.inner.store;
        let mut seen = store.seen_parties(self.wallet_id, address.to_owned()).await?;
        seen.retain(|row| table.spec(row.chain).address_family == family);
        Ok(seen)
    }
}

/// How many characters two different addresses share at their ends, if each end shares enough to
/// mislead. Case is ignored, since people overlook it.
fn matched_chars(prefixes: &[&str], left: &str, right: &str) -> Option<usize> {
    let body = |address| {
        let bodies = prefixes.iter().filter_map(|prefix| str::strip_prefix(address, prefix));
        bodies.min_by_key(|body| body.len()).unwrap_or(address)
    };
    let (left, right): (&str, &str) = (body(left), body(right));
    let is_alike = |(left, right): &(u8, u8)| left.eq_ignore_ascii_case(right);
    let head = left.bytes().zip(right.bytes()).take_while(is_alike).count();
    let tail = left.bytes().rev().zip(right.bytes().rev()).take_while(is_alike).count();
    (head >= MATCHED_CHARS && tail >= MATCHED_CHARS).then_some(head + tail)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// From `metamask-core/packages/phishing-controller/src/address-poisoning.test.ts`.
    #[test]
    fn four_characters_at_each_end_make_a_lookalike() {
        const KNOWN: &str = "0x1234bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb5678";
        for (candidate, matched) in [
            ("0x1234aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa5678", Some(8)),
            ("0x1234AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA5678", Some(8)),
            ("0x1234bbbbaaaaaaaaaaaaaaaaaaaaaaaaaaaa5678", Some(12)),
            ("0x123aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa5678", None),
            ("0x1234aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa678", None),
        ] {
            assert_eq!(matched_chars(&["0x"], candidate, KNOWN), matched, "{candidate}");
        }
    }

    #[test]
    fn what_every_address_of_a_chain_starts_with_matches_nothing() {
        let (left, right) = (
            "bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4",
            "bc1qaaaad6qejxtdg4y5r3zarvary0c5xw7kv8f3t4",
        );
        assert_eq!(matched_chars(&["bc1q"], left, right), None);
        assert!(matched_chars(&[], left, right).is_some());
    }
}
