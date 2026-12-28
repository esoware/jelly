use jelly_core::{
    Amount, AssetId, ChainId, TxCall, TxDetection, TxDirection, TxHeight, TxId, TxOutcome,
    TxRecord, TxRetraction,
};
use rusqlite::types::Value;
use rusqlite::{Row, params, params_from_iter};

use crate::address::AddressOwner;
use crate::codec::{self, Column};
use crate::error::{Classify as _, StoreError};
use crate::merge::Facts;
use crate::sql::{self, statements};
use crate::store::{Reader, Writer};
use crate::wallet::WALLET;

pub(crate) const TX: &str = "transaction";

macro_rules! facts {
    () => {
        "direction, outcome, detection, amount, fee, rent, counterparty, pays_for, height, \
         has_stand_in_height, timestamp, replaced_txid, is_cancel, reference, call"
    };
}

statements! {
    FIND =
        concat!(
            "SELECT ",
            facts!(),
            " FROM txs WHERE address_id = ?1 AND asset = ?2 AND txid = ?3",
        );

    INSERT =
        concat!(
            "INSERT INTO txs (address_id, asset, txid, ",
            facts!(),
            ", wallet_id, chain, created_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, \
               ?17, ?18, ?19, ?20, ?21)",
        );

    UPDATE =
        concat!(
            "UPDATE txs SET (",
            facts!(),
            ") = (?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18) \
             WHERE address_id = ?1 AND asset = ?2 AND txid = ?3",
        );

    /// EVM indexers list the owner's call to a token contract as its own native transaction,
    /// even when the call reverted. The token row already says all the native row does.
    ///
    /// The fees needn't match. On the OP Stack, an indexed row with no receipt fee prices
    /// only the gas, not the L1 data fee.
    DROP_REDUNDANT_NATIVE =
        "DELETE FROM txs \
         WHERE txid = ?1 AND address_id = ?2 AND asset = ?3 AND amount = ?4 \
           AND counterparty = ?6 \
           AND EXISTS (SELECT 1 FROM txs k \
             WHERE k.txid = ?1 AND k.address_id = ?2 AND k.asset = ?5 AND k.fee IS NOT NULL)";

    /// A balance delta of unknown outcome is a placeholder for a change no transaction was
    /// found for. Only a placeholder goes, so a record can't name a transaction away.
    DROP_PLACEHOLDER =
        "DELETE FROM txs \
         WHERE address_id = ?1 AND asset = ?2 AND txid = ?3 \
           AND detection = 'balance_delta' AND outcome = 'unknown'";

    EXISTS =
        "SELECT EXISTS (SELECT 1 FROM txs \
           WHERE chain = ?1 AND txid = ?2 AND wallet_id = ?3 AND asset = ?4)";

    RETRACT = "DELETE FROM txs WHERE address_id = ?1 AND asset = ?2 AND txid = ?3";

    /// A revert goes with the block that ran it. A send that failed without a block stays failed.
    CLEAR_INCLUSION =
        "UPDATE txs SET height = NULL, timestamp = NULL, has_stand_in_height = 0, \
           outcome = CASE WHEN outcome = 'failed' AND height IS NOT NULL THEN 'unknown' \
             ELSE outcome END \
         WHERE chain = ?1 AND txid = ?2 AND wallet_id = ?3";

    SET_NOTE =
        "INSERT INTO tx_notes (wallet_id, chain, txid, note) VALUES (?1, ?2, ?3, ?4) \
         ON CONFLICT (wallet_id, chain, txid) DO UPDATE SET note = excluded.note";

    DELETE_NOTE = "DELETE FROM tx_notes WHERE wallet_id = ?1 AND chain = ?2 AND txid = ?3";

    COPY_NOTE =
        "INSERT INTO tx_notes (wallet_id, chain, txid, note) \
         SELECT wallet_id, chain, ?4, note FROM tx_notes \
         WHERE wallet_id = ?1 AND chain = ?2 AND txid = ?3 \
         ON CONFLICT (wallet_id, chain, txid) DO NOTHING";

    /// The primary key supplies this order.
    LIST_NOTES =
        "SELECT chain, txid, note FROM tx_notes WHERE wallet_id = ?1 ORDER BY chain ASC, txid ASC";
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TxWrite {
    /// New to the wallet, not just to this address.
    Inserted,
    /// Includes a native call row that a token row made redundant.
    Updated,
    /// The history already said all of it.
    Unchanged,
}

pub(crate) const DIRECTION: Column = Column::new(TX, "direction");
pub(crate) const OUTCOME: Column = Column::new(TX, "outcome");
pub(crate) const DETECTION: Column = Column::new(TX, "detection");
pub(crate) const AMOUNT: Column = Column::new(TX, "amount");
pub(crate) const FEE: Column = Column::new(TX, "fee");
pub(crate) const RENT: Column = Column::new(TX, "rent");
pub(crate) const HEIGHT: Column = Column::new(TX, "height");
pub(crate) const CALL: Column = Column::new(TX, "call");
const NOTE_CHAIN: Column = Column::new("transaction note", "chain");

/// What the user wrote about a transaction. It outlives the address the transaction was filed
/// under.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TxNoteRow {
    pub txid: TxId,
    pub note: String,
}

fn facts(row: &Row<'_>) -> Result<Facts, StoreError> {
    let height = codec::optional_int(row, HEIGHT)?;
    let is_stand_in = row.get("has_stand_in_height")?;
    Ok(Facts {
        direction: codec::wire(row, DIRECTION, TxDirection::parse)?,
        outcome: codec::wire(row, OUTCOME, TxOutcome::parse)?,
        detection: codec::wire(row, DETECTION, TxDetection::parse)?,
        amount: codec::amount(row, AMOUNT)?,
        fee: codec::optional_amount(row, FEE)?,
        rent: codec::optional_amount(row, RENT)?,
        counterparty: row.get("counterparty")?,
        pays_for: row.get("pays_for")?,
        height: match height {
            None => TxHeight::Unknown,
            Some(height) if is_stand_in => TxHeight::StandIn(height),
            Some(height) => TxHeight::Block(height),
        },
        timestamp_unix_secs: row.get("timestamp")?,
        replaced_txid: row.get("replaced_txid")?,
        is_cancel: row.get("is_cancel")?,
        reference: row.get("reference")?,
        call: codec::optional_wire(row, CALL, TxCall::parse)?,
    })
}

impl Reader<'_> {
    pub(crate) fn list_tx_notes(&self, wallet_id: i64) -> Result<Vec<TxNoteRow>, StoreError> {
        sql::all(self.connection, LIST_NOTES, params![wallet_id], |row| {
            let chain = codec::wire(row, NOTE_CHAIN, ChainId::parse)?;
            let txid: String = row.get("txid")?;
            Ok(TxNoteRow { txid: TxId::new(chain, txid), note: row.get("note")? })
        })
    }
}

impl Writer<'_> {
    pub(crate) fn put_tx(
        &self,
        record: &TxRecord,
        owner: AddressOwner,
    ) -> Result<TxWrite, StoreError> {
        if record.asset.chain() != owner.chain {
            return Err(StoreError::Rejected {
                entity: TX,
                constraint: String::from("the asset and the address belong to different chains"),
            });
        }
        let asset = record.asset.key();
        let key = params![record.address_id, asset, record.txid.value()];
        let (is_known, is_written) =
            if let Some(stored) = sql::optional(self.connection, FIND, key, facts)? {
                let merged = stored.merged(record);
                let has_changed = merged != stored;
                if has_changed {
                    self.write_facts(UPDATE, record, &merged, [])?;
                }
                (true, has_changed)
            } else {
                let is_known: bool = sql::required(
                    self.connection,
                    EXISTS,
                    params![owner.chain.as_str(), record.txid.value(), owner.wallet_id, asset],
                    |row| row.get(0).map_err(StoreError::from),
                    "an existence check returned no row",
                )?;
                let place = [
                    Value::from(owner.wallet_id),
                    Value::from(owner.chain.as_str().to_owned()),
                    Value::from(self.now_unix_secs),
                ];
                self.write_facts(INSERT, record, &Facts::of(record), place)?;
                (is_known, true)
            };
        // Either of the two can still confirm, so the note stays on both.
        if let Some(original) = &record.replaced {
            let notes = [original.txid.value(), record.txid.value()];
            sql::run(
                self.connection,
                COPY_NOTE,
                params![owner.wallet_id, owner.chain.as_str(), notes[0], notes[1]],
            )?;
        }
        let replaced = match &record.replaces {
            Some(placeholder) => sql::run(
                self.connection,
                DROP_PLACEHOLDER,
                params![record.address_id, asset, placeholder.value()],
            )?,
            None => 0,
        };
        let contract = match record.asset {
            AssetId::Native(_) => record.counterparty.as_deref(),
            AssetId::Token(ref token) => Some(token.contract()),
        };
        // A removed token's row is hidden, so the native row is all that shows.
        let carried = match contract {
            Some(contract) => self.token_at(owner.wallet_id, owner.chain, contract)?,
            None => None,
        };
        let dropped = match carried {
            Some(token) => sql::run(
                self.connection,
                DROP_REDUNDANT_NATIVE,
                params![
                    record.txid.value(),
                    record.address_id,
                    AssetId::Native(owner.chain).key(),
                    codec::amount_to_blob(Amount::ZERO),
                    AssetId::Token(token).key(),
                    token.contract(),
                ],
            )?,
            None => 0,
        };
        let is_redundant = matches!(record.asset, AssetId::Native(_)) && dropped > 0;
        Ok(if !is_known && !is_redundant {
            TxWrite::Inserted
        } else if is_written || replaced + dropped > 0 {
            TxWrite::Updated
        } else {
            TxWrite::Unchanged
        })
    }

    fn write_facts<const N: usize>(
        &self,
        sql: &str,
        record: &TxRecord,
        facts: &Facts,
        rest: [Value; N],
    ) -> Result<(), StoreError> {
        let amount = |amount: Amount| Value::from(codec::amount_to_blob(amount).to_vec());
        let key = [
            Value::from(record.address_id),
            Value::from(record.asset.key()),
            Value::from(record.txid.value().to_owned()),
        ];
        let facts = [
            Value::from(facts.direction.as_str().to_owned()),
            Value::from(facts.outcome.as_str().to_owned()),
            Value::from(facts.detection.as_str().to_owned()),
            amount(facts.amount),
            Value::from(facts.fee.map(|fee| codec::amount_to_blob(fee).to_vec())),
            Value::from(facts.rent.map(|rent| codec::amount_to_blob(rent).to_vec())),
            Value::from(facts.counterparty.clone()),
            Value::from(facts.pays_for.clone()),
            Value::from(codec::optional_u64_to_db(facts.height.value(), HEIGHT)?),
            Value::from(matches!(facts.height, TxHeight::StandIn(_))),
            Value::from(facts.timestamp_unix_secs),
            Value::from(facts.replaced_txid.clone()),
            Value::from(facts.is_cancel),
            Value::from(facts.reference.clone()),
            Value::from(facts.call.map(|call| call.as_str().to_owned())),
        ];
        let values = key.into_iter().chain(facts).chain(rest);
        sql::run(self.connection, sql, params_from_iter(values))?;
        Ok(())
    }

    /// `None` takes the note away.
    pub(crate) fn set_tx_note(
        &self,
        wallet_id: i64,
        txid: &TxId,
        note: Option<&str>,
    ) -> Result<(), StoreError> {
        let chain = txid.chain().as_str();
        match note {
            Some(note) => {
                let values = params![wallet_id, chain, txid.value(), note];
                sql::run(self.connection, SET_NOTE, values).referring_to(WALLET, wallet_id)?;
            }
            None => {
                sql::run(self.connection, DELETE_NOTE, params![wallet_id, chain, txid.value()])?;
            }
        }
        Ok(())
    }

    pub fn retract_native_tx(&self, retraction: &TxRetraction) -> Result<bool, StoreError> {
        let TxRetraction { address_id, txid } = retraction;
        let native = AssetId::Native(txid.chain()).key();
        let deleted =
            sql::run(self.connection, RETRACT, params![address_id, native, txid.value()])?;
        Ok(deleted > 0)
    }

    /// Another wallet's own cursors find the blocks a reorg took from it.
    pub fn clear_tx_inclusion(&self, wallet_id: i64, txid: &TxId) -> Result<(), StoreError> {
        sql::run(
            self.connection,
            CLEAR_INCLUSION,
            params![txid.chain().as_str(), txid.value(), wallet_id],
        )?;
        Ok(())
    }
}
