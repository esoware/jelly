use jelly_core::{ChainId, CoreError};
use jelly_store::{ContactEdit, ContactRow, NewContact};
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

const MAX_REFERENCE_BYTES: usize = 1024;

impl WalletEngine {
    pub async fn list_contacts(&self) -> Result<Vec<ContactRecord>, CoreError> {
        let session = self.require_session().await?;
        let rows = self.inner.store.list_contacts(session.wallet_id()).await?;
        Ok(rows.into_iter().map(|row| self.contact_record(row)).collect())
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
        let (address, reference) = self.contact_payee(chain, address, reference)?;
        let new = NewContact {
            wallet_id: session.wallet_id(),
            chain,
            address,
            reference,
            name: contact_name(name)?,
            note: trimmed_note(note),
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
        let (address, reference) = self.contact_payee(current.chain, address, reference)?;
        let edit =
            ContactEdit { address, reference, name: contact_name(name)?, note: trimmed_note(note) };
        let row = self.inner.store.update_contact(wallet_id, contact_id, edit).await?;
        Ok(self.contact_record(row))
    }

    pub async fn delete_contact(&self, contact_id: i64) -> Result<(), CoreError> {
        let session = self.require_session().await?;
        Ok(self.inner.store.delete_contact(session.wallet_id(), contact_id).await?)
    }

    /// The address and the reference to store. On XRP the two are one X-address.
    fn contact_payee(
        &self,
        chain: ChainId,
        address: &str,
        reference: Option<&str>,
    ) -> Result<(String, String), CoreError> {
        let table = self.inner.table;
        let spec = table.spec(chain);
        let request = table.payment_request(chain, address)?;
        let typed = reference.map(str::trim).filter(|text| !text.is_empty());
        if typed.is_some() && !spec.has_destination_tags && !spec.has_comments {
            return Err(CoreError::invalid_input("This chain has no destination tag or comment."));
        }
        let carried = request.destination_tag.map(|tag| tag.to_string()).or(request.comment);
        if carried.as_deref().zip(typed).is_some_and(|(carried, typed)| carried != typed) {
            return Err(CoreError::invalid_input(
                "The address already includes another destination tag or comment. Clear one of them.",
            ));
        }
        let reference = carried.or_else(|| typed.map(str::to_owned)).unwrap_or_default();
        if reference.len() > MAX_REFERENCE_BYTES {
            return Err(CoreError::invalid_input("Use a comment of at most 1024 bytes."));
        }
        if !spec.has_destination_tags || reference.is_empty() {
            return Ok((request.address, reference));
        }
        let is_digits = reference.bytes().all(|byte| byte.is_ascii_digit());
        let tag = is_digits.then(|| reference.parse().ok()).flatten().ok_or_else(|| {
            CoreError::invalid_input(format!("Enter a whole number from 0 to {}.", u32::MAX))
        })?;
        let tagged = table.entry(chain).tagged_address(&request.address, tag);
        let tagged = tagged.ok_or_else(|| {
            CoreError::internal_without_source("a chain with tags has no address that carries one")
        })?;
        Ok((tagged, String::new()))
    }

    pub(crate) fn contact_record(&self, row: ContactRow) -> ContactRecord {
        let ContactRow { id, chain, address, reference, name, note } = row;
        let request = self.inner.table.payment_request(chain, &address).ok();
        let tagged = request.and_then(|request| Some((request.address, request.destination_tag?)));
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

pub(crate) fn trimmed_note(note: Option<&str>) -> Option<String> {
    note.map(str::trim).filter(|text| !text.is_empty()).map(str::to_owned)
}
