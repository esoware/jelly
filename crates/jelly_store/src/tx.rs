use jelly_core::{Amount, AssetId, ChainId, TxDetection, TxId, TxOutcome, TxRecord, TxRetraction};
use rusqlite::params;

use crate::address::AddressOwner;
use crate::codec::{self, Column};
use crate::error::{Classify as _, StoreError};
use crate::sql::{self, statements};
use crate::store::{Reader, Writer};
use crate::wallet::WALLET;

pub(crate) const TX: &str = "transaction";

macro_rules! merged_columns {
    () => {
        "(direction, outcome, detection, amount, fee, rent, counterparty, pays_for, height, \
          timestamp, has_stand_in_height, replaced_txid, reference)"
    };
}

/// In the order of `merged_columns`.
macro_rules! merged {
    () => {
        "(CASE WHEN detection = 'full' AND ?19 THEN direction ELSE excluded.direction END, \
          CASE excluded.outcome WHEN 'unknown' THEN outcome ELSE excluded.outcome END, \
          CASE WHEN detection = 'full' THEN detection ELSE excluded.detection END, \
          CASE WHEN detection = 'full' AND ?19 THEN amount ELSE excluded.amount END, \
          CASE WHEN ?17 THEN excluded.fee ELSE COALESCE(excluded.fee, fee) END, \
          COALESCE(excluded.rent, rent), \
          CASE WHEN detection = 'full' AND ?19 THEN counterparty \
            ELSE COALESCE(excluded.counterparty, counterparty) END, \
          CASE WHEN ?20 THEN COALESCE(excluded.pays_for, pays_for) END, \
          CASE WHEN ?18 THEN excluded.height \
            WHEN ?21 THEN COALESCE(height, excluded.height) \
            ELSE COALESCE(excluded.height, height) END, \
          CASE WHEN ?18 AND height IS NOT NULL THEN excluded.timestamp \
            ELSE COALESCE(excluded.timestamp, timestamp) END, \
          CASE WHEN ?18 OR (excluded.height IS NOT NULL AND (height IS NULL OR NOT ?21)) \
            THEN excluded.has_stand_in_height ELSE has_stand_in_height END, \
          COALESCE(excluded.replaced_txid, replaced_txid), \
          COALESCE(excluded.reference, reference))"
    };
}

statements! {
    /// `?17` marks a record read from the whole transaction, so one without a fee takes a stored
    /// one away.
    ///
    /// `?18` marks a UTXO mempool sighting, which clears a stale mined position and block time but
    /// keeps an unmined row's first-seen time.
    ///
    /// `?19` marks a record that yields to a stored full row, `?20` one that can be a speed-up, and
    /// `?21` one whose height only stands in for a block the provider didn't name.
    ///
    /// `?22` marks a send known only from being broadcast. It names the whole amount and an
    /// estimated fee under one address, so it changes nothing a pass has already read.
    ///
    /// A record that would change nothing writes nothing.
    UPSERT =
        concat!(
            "INSERT INTO txs \
               (wallet_id, address_id, chain, asset, txid, direction, outcome, detection, amount, \
                fee, rent, counterparty, pays_for, height, timestamp, created_at, \
                has_stand_in_height, replaced_txid, reference) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, \
               ?21, ?23, ?24) \
             ON CONFLICT (address_id, asset, txid) DO UPDATE SET ",
            merged_columns!(),
            " = ",
            merged!(),
            " WHERE NOT (?22 AND detection = 'full' \
                 AND (outcome <> 'unknown' OR height IS NOT NULL)) \
               AND ",
            merged_columns!(),
            " IS NOT ",
            merged!(),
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

pub(crate) const HEIGHT: Column = Column::new(TX, "height");
const NOTE_CHAIN: Column = Column::new("transaction note", "chain");

/// What the user wrote about a transaction. It outlives the address the transaction was filed
/// under.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TxNoteRow {
    pub txid: TxId,
    pub note: String,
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
        let height = codec::optional_u64_to_db(record.height, HEIGHT)?;
        // On other chains, a record without a height is one whose block isn't known yet. It can't
        // undo a mined position.
        let is_mempool_sighting =
            record.is_whole && record.height.is_none() && owner.chain.is_utxo();
        // A reverted call logged no transfer to yield to.
        let should_yield = record.detection == TxDetection::BalanceDelta
            || (record.is_from_call && record.outcome != TxOutcome::Failed);
        let is_only_broadcast = record.detection == TxDetection::Full
            && record.outcome == TxOutcome::Unknown
            && record.height.is_none()
            && !record.is_whole
            && !record.is_from_call;
        let asset = record.asset.key();
        let is_known: bool = sql::required(
            self.connection,
            EXISTS,
            params![owner.chain.as_str(), record.txid.value(), owner.wallet_id, asset],
            |row| row.get(0).map_err(StoreError::from),
            "an existence check returned no row",
        )?;
        let written = sql::run(
            self.connection,
            UPSERT,
            params![
                owner.wallet_id,
                record.address_id,
                owner.chain.as_str(),
                asset,
                record.txid.value(),
                record.direction.as_str(),
                record.outcome.as_str(),
                record.detection.as_str(),
                codec::amount_to_blob(record.amount),
                record.fee.map(codec::amount_to_blob),
                record.rent.map(codec::amount_to_blob),
                record.counterparty,
                record.pays_for.as_ref().map(TxId::value),
                height,
                record.timestamp,
                self.now_unix_secs,
                record.is_whole,
                is_mempool_sighting,
                should_yield,
                record.can_be_speed_up,
                record.has_stand_in_height,
                is_only_broadcast,
                record.replaced.as_ref().map(TxId::value),
                record.reference,
            ],
        )?;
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
        } else if written + replaced + dropped > 0 {
            TxWrite::Updated
        } else {
            TxWrite::Unchanged
        })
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
