use jelly_core::{Amount, AssetId, TokenId, TxDetection, TxDirection, TxId, TxOutcome, TxRecord};
use rusqlite::params;

use crate::address::AddressOwner;
use crate::codec::{self, Column};
use crate::error::{Classify as _, StoreError};
use crate::sql::{self, statements};
use crate::store::Writer;

pub(crate) const TX: &str = "transaction";
const UNIQUE_COLUMNS: &str = "address_id, asset, txid";

statements! {
    /// `?17` marks a UTXO mempool sighting, which clears a stale mined position and block
    /// time but keeps an unmined row's first-seen time.
    UPSERT =
        "INSERT INTO txs \
           (wallet_id, address_id, chain, asset, txid, direction, outcome, detection, amount, \
            fee, rent, counterparty, pays_for, height, timestamp, created_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16) \
         ON CONFLICT (address_id, asset, txid) DO UPDATE SET \
           direction = CASE WHEN detection = 'full' AND excluded.detection = 'balance_delta' \
             THEN direction ELSE excluded.direction END, \
           outcome = CASE excluded.outcome WHEN 'unknown' THEN outcome \
             ELSE excluded.outcome END, \
           detection = CASE WHEN detection = 'full' THEN detection ELSE excluded.detection END, \
           amount = CASE WHEN detection = 'full' AND excluded.detection = 'balance_delta' \
             THEN amount ELSE excluded.amount END, \
           fee = COALESCE(excluded.fee, fee), \
           rent = COALESCE(excluded.rent, rent), \
           counterparty = CASE WHEN detection = 'full' AND excluded.detection = 'balance_delta' \
             THEN counterparty ELSE COALESCE(excluded.counterparty, counterparty) END, \
           pays_for = COALESCE(excluded.pays_for, pays_for), \
           height = CASE WHEN ?17 THEN excluded.height ELSE COALESCE(excluded.height, height) END, \
           timestamp = CASE WHEN ?17 AND height IS NOT NULL THEN excluded.timestamp \
             ELSE COALESCE(excluded.timestamp, timestamp) END";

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
    /// found for.
    ///
    /// A transaction that moved the balance by as much in the same direction replaces the
    /// placeholder with the lowest height at or above its own. A change waits ten minutes for
    /// its transaction before it becomes a placeholder, so one recorded five minutes or more
    /// after the transaction stands for another change.
    ///
    /// A transaction replaces one placeholder at most, however often it is written again.
    DROP_PLACEHOLDER =
        "DELETE FROM txs WHERE id = (SELECT p.id FROM txs p \
           WHERE p.address_id = ?1 AND p.asset = ?2 AND p.direction = ?3 AND p.amount = ?4 \
             AND p.height >= ?5 AND p.detection = 'balance_delta' AND p.outcome = 'unknown' \
             AND p.created_at < 300 + (SELECT created_at FROM txs \
               WHERE address_id = ?1 AND asset = ?2 AND txid = ?6 \
                 AND has_replaced_placeholder = 0) \
           ORDER BY p.height, p.id LIMIT 1)";

    MARK_REPLACED =
        "UPDATE txs SET has_replaced_placeholder = 1 \
         WHERE address_id = ?1 AND asset = ?2 AND txid = ?3";

    EXISTS =
        "SELECT EXISTS (SELECT 1 FROM txs \
           WHERE chain = ?1 AND txid = ?2 AND wallet_id = ?3 AND asset = ?4)";

    CLEAR_INCLUSION =
        "UPDATE txs SET height = NULL, timestamp = NULL WHERE chain = ?1 AND txid = ?2";
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TxWrite {
    /// New to the wallet, not just to this address.
    Inserted,
    /// Includes a native call row that a token row made redundant.
    Updated,
}

pub(crate) const HEIGHT: Column = Column::new(TX, "height");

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
        // UTXO sync reports a decoded mempool transaction as successful. A local broadcast
        // reports an unknown outcome, so it can't undo a mined position.
        let is_mempool_sighting = owner.chain.is_utxo()
            && record.height.is_none()
            && record.outcome == TxOutcome::Success
            && record.detection == TxDetection::Full;
        let asset = record.asset.key();
        let is_known: bool = sql::required(
            self.connection,
            EXISTS,
            params![owner.chain.as_str(), record.txid.value(), owner.wallet_id, asset],
            |row| row.get(0).map_err(StoreError::from),
            "an existence check returned no row",
        )?;
        sql::run(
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
                is_mempool_sighting,
            ],
        )
        .constrained(TX, UNIQUE_COLUMNS)?;
        let moved = match record.direction {
            TxDirection::Incoming => Some(record.amount),
            TxDirection::Outgoing => record.amount.checked_add(record.fee.unwrap_or(Amount::ZERO)),
            TxDirection::SelfTransfer => None,
        };
        if record.detection == TxDetection::Full
            && let Some(moved) = moved
            && let Some(height) = height
        {
            let dropped = sql::run(
                self.connection,
                DROP_PLACEHOLDER,
                params![
                    record.address_id,
                    asset,
                    record.direction.as_str(),
                    codec::amount_to_blob(moved),
                    height,
                    record.txid.value(),
                ],
            )?;
            if dropped > 0 {
                sql::run(
                    self.connection,
                    MARK_REPLACED,
                    params![record.address_id, asset, record.txid.value()],
                )?;
            }
        }
        let called = match record.asset {
            AssetId::Native(_) => TokenId::ALL.into_iter().find(|token| {
                token.chain() == owner.chain
                    && record.counterparty.as_deref() == Some(token.contract())
            }),
            AssetId::Token(token) => Some(token),
        };
        let dropped = match called {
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
        Ok(if is_known || is_redundant { TxWrite::Updated } else { TxWrite::Inserted })
    }

    /// A reorg is chain-wide, so this clears every wallet's rows of `txid`.
    pub fn clear_tx_inclusion(&self, txid: &TxId) -> Result<(), StoreError> {
        sql::run(self.connection, CLEAR_INCLUSION, params![txid.chain().as_str(), txid.value()])?;
        Ok(())
    }
}
