use jelly_core::{
    Amount, AssetId, ChainId, TxCall, TxDetection, TxId, TxOutcome, TxRecord, TxRetraction,
};
use rusqlite::params;

use crate::address::ADDRESS;
use crate::codec::{self, Column};
use crate::error::StoreError;
use crate::sql::{self, statements};
use crate::store::Writer;

pub(crate) const TX: &str = "transaction";

/// Takes each column a stored row can change, with what it changes to. A record that changes none
/// writes nothing, and the statement counts no row.
macro_rules! upsert {
    ($first:literal = $first_merged:literal $(, $column:literal = $merged:literal)* $(,)?) => {
        concat!(
            "INSERT INTO txs \
               (wallet_id, address_id, chain, asset, txid, direction, outcome, detection, amount, \
                fee, rent, counterparty, pays_for, height, timestamp, created_at, \
                has_stand_in_height, replaced_txid, is_cancel, reference, call) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?21, \
                ?23, ?24, ?25, ?26) \
             ON CONFLICT (address_id, asset, txid) DO UPDATE SET ",
            $first, " = ", $first_merged,
            $(", ", $column, " = ", $merged,)*
            " WHERE NOT (?22 AND detection = 'full' \
                AND (outcome <> 'unknown' OR height IS NOT NULL)) \
                AND (",
            $first, " IS NOT (", $first_merged, ")",
            $(" OR ", $column, " IS NOT (", $merged, ")",)*
            ")"
        )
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
    /// A failed or replaced transaction is read as moving nothing. The row says how much was meant
    /// to.
    UPSERT =
        upsert!(
            "direction" = "CASE WHEN detection = 'full' AND ?19 THEN direction \
               ELSE excluded.direction END",
            "outcome" = "CASE excluded.outcome WHEN 'unknown' THEN outcome \
               ELSE excluded.outcome END",
            "detection" = "CASE WHEN detection = 'full' THEN detection \
               ELSE excluded.detection END",
            "amount" = "CASE WHEN detection = 'full' AND (?19 \
                 OR excluded.outcome IN ('failed','replaced') AND excluded.amount = zeroblob(16)) \
               THEN amount ELSE excluded.amount END",
            "fee" = "CASE WHEN ?17 THEN excluded.fee ELSE COALESCE(excluded.fee, fee) END",
            "rent" = "COALESCE(excluded.rent, rent)",
            "counterparty" = "CASE WHEN detection = 'full' AND ?19 THEN counterparty \
               ELSE COALESCE(excluded.counterparty, counterparty) END",
            "pays_for" = "CASE WHEN ?20 THEN COALESCE(excluded.pays_for, pays_for) END",
            "height" = "CASE WHEN ?18 THEN excluded.height \
               WHEN ?21 THEN COALESCE(height, excluded.height) \
               ELSE COALESCE(excluded.height, height) END",
            "timestamp" = "CASE WHEN ?18 AND height IS NOT NULL THEN excluded.timestamp \
               ELSE COALESCE(excluded.timestamp, timestamp) END",
            "has_stand_in_height" = "CASE \
               WHEN excluded.height IS NULL OR ?21 AND height IS NOT NULL THEN has_stand_in_height \
               ELSE ?21 END",
            "replaced_txid" = "COALESCE(excluded.replaced_txid, replaced_txid)",
            "is_cancel" = "is_cancel OR excluded.is_cancel",
            "reference" = "COALESCE(excluded.reference, reference)",
            "call" = "COALESCE(excluded.call, call)",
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

    /// Writes take the wallet and chain from the address row, never from the caller.
    OWNER =
        "SELECT a.wallet_id AS wallet_id, a.chain AS chain, \
           EXISTS (SELECT 1 FROM txs t INDEXED BY idx_txs_chain_txid \
             WHERE t.chain = a.chain AND t.txid = ?2 AND t.wallet_id = a.wallet_id \
               AND t.asset = ?3) AS is_known \
         FROM addresses a WHERE a.id = ?1";

    RETRACT = "DELETE FROM txs WHERE address_id = ?1 AND asset = ?2 AND txid = ?3";

    /// A revert goes with the block that ran it. A send that failed without a block stays failed.
    CLEAR_INCLUSION =
        "UPDATE txs INDEXED BY idx_txs_chain_txid SET height = NULL, timestamp = NULL, \
           outcome = CASE WHEN outcome = 'failed' AND height IS NOT NULL THEN 'unknown' \
             ELSE outcome END \
         WHERE chain = ?1 AND txid = ?2 AND wallet_id = ?3";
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

struct Owner {
    wallet_id: i64,
    chain: ChainId,
    /// Whether any address of the wallet has a row of the transaction and the asset.
    is_known: bool,
}

pub(crate) const HEIGHT: Column = Column::new(TX, "height");
const OWNER_CHAIN: Column = Column::new(ADDRESS, "chain");

impl Writer<'_> {
    /// Keyed, like every write of a sync result, so reading a range again after a lost one is safe.
    pub fn put_tx(&self, record: &TxRecord) -> Result<TxWrite, StoreError> {
        let asset = record.asset.key();
        let txid = record.txid.value();
        let Owner { wallet_id, chain, is_known } = sql::optional(
            self.connection,
            OWNER,
            params![record.address_id, txid, asset],
            |row| {
                Ok(Owner {
                    wallet_id: row.get("wallet_id")?,
                    chain: codec::wire(row, OWNER_CHAIN, ChainId::parse)?,
                    is_known: row.get("is_known")?,
                })
            },
        )?
        .ok_or_else(|| StoreError::not_found(ADDRESS, record.address_id))?;
        if record.asset.chain() != chain {
            return Err(StoreError::Rejected {
                entity: TX,
                constraint: String::from("the asset and the address belong to different chains"),
            });
        }
        let height = codec::optional_u64_to_db(record.height, HEIGHT)?;
        // On other chains, a record without a height is one whose block isn't known yet. It can't
        // undo a mined position.
        let is_mempool_sighting = record.is_whole && record.height.is_none() && chain.is_utxo();
        // A reverted call logged no transfer to yield to.
        let should_yield = record.detection == TxDetection::BalanceDelta
            || (record.is_from_call && record.outcome != TxOutcome::Failed);
        let changed = sql::run(
            self.connection,
            UPSERT,
            params![
                wallet_id,
                record.address_id,
                chain.as_str(),
                asset,
                txid,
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
                record.is_only_broadcast(),
                record.replaced.as_ref().map(|replaced| replaced.txid.value()),
                record.replaced.as_ref().is_some_and(|replaced| replaced.is_canceled),
                record.reference,
                record.call.map(TxCall::as_str),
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
            Some(contract) => self.token_at(wallet_id, chain, contract)?,
            None => None,
        };
        let dropped = match carried {
            Some(token) => sql::run(
                self.connection,
                DROP_REDUNDANT_NATIVE,
                params![
                    txid,
                    record.address_id,
                    AssetId::Native(chain).key(),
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
        } else if changed + replaced + dropped == 0 {
            TxWrite::Unchanged
        } else {
            TxWrite::Updated
        })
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
