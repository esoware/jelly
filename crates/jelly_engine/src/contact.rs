use std::collections::BTreeMap;

use jelly_core::{ChainId, CoreError, clean_reference};
use jelly_store::{ContactEdit, ContactRow, NewContact, PartyMatch};
use serde::Serialize;

use crate::WalletEngine;

#[cfg_attr(feature = "ipc", derive(specta::Type))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ContactRecord {
    pub id: i64,
    pub chain: ChainId,
    /// The chain's canonical spelling, without the tag that an XRP X-address carries.
    pub address: String,
    /// The destination tag or comment that its owner needs with every payment.
    pub reference: Option<String>,
    pub name: String,
    pub note: Option<String>,
}

/// A contact, or an address of the wallet itself.
#[cfg_attr(feature = "ipc", derive(specta::Type))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct KnownParty {
    /// Of the contact, or else the label of the wallet's own address.
    pub name: Option<String>,
    pub is_own: bool,
}

/// By address in history's spelling.
#[derive(Debug, Default)]
pub(crate) struct Parties {
    by_chain: BTreeMap<ChainId, BTreeMap<String, Party>>,
}

#[derive(Debug, Default)]
struct Party {
    is_own: bool,
    /// Of the wallet's own address.
    label: Option<String>,
    /// Names by reference, since many people can share an exchange's address. An empty reference
    /// stands for every one without a contact of its own.
    contacts: BTreeMap<String, String>,
}

impl Parties {
    fn at(&mut self, chain: ChainId, address: String) -> &mut Party {
        self.by_chain.entry(chain).or_default().entry(address).or_default()
    }

    pub(crate) fn find(
        &self,
        chain: ChainId,
        address: &str,
        reference: Option<&str>,
    ) -> Option<KnownParty> {
        let Party { is_own, label, contacts } = self.by_chain.get(&chain)?.get(address)?;
        let contact = contacts.get(reference.unwrap_or_default()).or_else(|| contacts.get(""));
        let name = contact.or(label.as_ref()).cloned();
        (name.is_some() || *is_own).then_some(KnownParty { name, is_own: *is_own })
    }

    /// Holds the name that [`Parties::find`] gives each against `text`.
    pub(crate) fn matches(&self, text: &str) -> Vec<PartyMatch> {
        let text = text.to_lowercase();
        let mut matches = Vec::new();
        for (&chain, addresses) in &self.by_chain {
            for (address, Party { label, contacts, .. }) in addresses {
                let label = label.as_ref().filter(|_| !contacts.contains_key(""));
                let label = label.map(|name| ("", name));
                let names = contacts.iter().map(|(reference, name)| (reference.as_str(), name));
                matches.extend(names.chain(label).map(|(reference, name)| PartyMatch {
                    chain,
                    address: address.clone(),
                    reference: reference.to_owned(),
                    is_match: name.to_lowercase().contains(&text),
                }));
            }
        }
        matches
    }
}

struct Payee {
    address: String,
    reference: String,
}

impl WalletEngine {
    pub async fn list_contacts(&self) -> Result<Vec<ContactRecord>, CoreError> {
        let session = self.require_session().await?;
        let rows = self.inner.store.list_contacts(session.wallet_id()).await?;
        Ok(rows.into_iter().map(|row| self.contact_record(row)).collect())
    }

    /// `None` reads those of every chain.
    pub(crate) async fn parties(
        &self,
        wallet_id: i64,
        chain: Option<ChainId>,
    ) -> Result<Parties, CoreError> {
        let mut parties = Parties::default();
        let mut contacts = self.inner.store.list_contacts(wallet_id).await?;
        contacts.retain(|row| chain.is_none_or(|chain| chain == row.chain));
        for row in contacts {
            let ContactRecord { chain, address, reference, name, .. } = self.contact_record(row);
            let address = self.inner.table.entry(chain).listed_spelling(&address);
            parties.at(chain, address).contacts.insert(reference.unwrap_or_default(), name);
        }
        for row in self.inner.store.list_addresses(wallet_id, chain).await? {
            let party = parties.at(row.chain, row.address);
            party.is_own = true;
            party.label = row.label;
        }
        Ok(parties)
    }

    pub async fn add_contact(
        &self,
        chain: ChainId,
        address: &str,
        reference: Option<&str>,
        name: &str,
        note: Option<&str>,
    ) -> Result<ContactRecord, CoreError> {
        let session = self.require_session().await?;
        let Payee { address, reference } = self.contact_payee(chain, address, reference)?;
        let new = NewContact {
            wallet_id: session.wallet_id(),
            chain,
            address,
            reference,
            name: contact_name(name)?,
            note: contact_note(note),
        };
        let row = self.inner.store.insert_contact(new).await?;
        Ok(self.contact_record(row))
    }

    pub async fn update_contact(
        &self,
        contact_id: i64,
        address: &str,
        reference: Option<&str>,
        name: &str,
        note: Option<&str>,
    ) -> Result<ContactRecord, CoreError> {
        let session = self.require_session().await?;
        let wallet_id = session.wallet_id();
        let current = self.inner.store.get_contact(wallet_id, contact_id).await?;
        let Payee { address, reference } = self.contact_payee(current.chain, address, reference)?;
        let edit =
            ContactEdit { address, reference, name: contact_name(name)?, note: contact_note(note) };
        let row = self.inner.store.update_contact(wallet_id, contact_id, edit).await?;
        Ok(self.contact_record(row))
    }

    pub async fn delete_contact(&self, contact_id: i64) -> Result<(), CoreError> {
        let session = self.require_session().await?;
        Ok(self.inner.store.delete_contact(session.wallet_id(), contact_id).await?)
    }

    /// An XRP tag is a part of the address, as in 0.5.0.
    fn contact_payee(
        &self,
        chain: ChainId,
        address: &str,
        reference: Option<&str>,
    ) -> Result<Payee, CoreError> {
        let request = self.inner.table.payment_request(chain, address)?;
        let typed = reference.map(clean_reference).filter(|text| !text.is_empty());
        let linked = request.destination_tag.map(|tag| tag.to_string()).or(request.comment);
        let reference = typed.or(linked).unwrap_or_default();
        if reference.is_empty() || !self.inner.table.spec(chain).has_destination_tags {
            return Ok(Payee { address: request.address, reference });
        }
        let tag = reference
            .parse()
            .map_err(|_| CoreError::invalid_input("Enter the tag as a whole number."))?;
        let tagged = self.inner.table.entry(chain).tagged_address(&request.address, tag);
        Ok(Payee { address: tagged.unwrap_or(request.address), reference: String::new() })
    }

    fn contact_record(&self, row: ContactRow) -> ContactRecord {
        let ContactRow { id, chain, address, reference, name, note } = row;
        let tagged = if self.inner.table.spec(chain).has_destination_tags {
            let request = self.inner.table.payment_request(chain, &address).ok();
            request.and_then(|request| Some((request.address, request.destination_tag?)))
        } else {
            None
        };
        let (address, reference) = match tagged {
            Some((address, tag)) => (address, Some(tag.to_string())),
            None => (address, (!reference.is_empty()).then_some(reference)),
        };
        ContactRecord { id, chain, address, reference, name, note }
    }
}

fn contact_name(name: &str) -> Result<String, CoreError> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err(CoreError::invalid_input("Enter a name for this contact."));
    }
    Ok(trimmed.to_owned())
}

fn contact_note(note: Option<&str>) -> Option<String> {
    note.map(str::trim).filter(|text| !text.is_empty()).map(str::to_owned)
}
