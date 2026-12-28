use rusqlite::params;

use crate::error::StoreError;
use crate::history::{Lead, TxGroup, group_direction};
use crate::sql::{self, statements};
use crate::store::Reader;

statements! {
    /// Switched-off chains and hidden tokens included, since a list for bookkeeping has to add up.
    MINED =
        concat!(
            "SELECT t.chain AS chain, t.asset AS asset, t.txid AS txid, ",
            group_direction!(),
            " AS direction \
             FROM txs t \
             WHERE t.wallet_id = ?1 \
               AND NOT EXISTS (SELECT 1 FROM txs e INDEXED BY idx_txs_chain_txid \
                 WHERE e.chain = t.chain AND e.txid = t.txid AND e.wallet_id = t.wallet_id \
                   AND e.asset = t.asset AND (e.sort_time, e.id) < (t.sort_time, t.id)) \
               AND EXISTS (SELECT 1 FROM txs m INDEXED BY idx_txs_chain_txid \
                 WHERE m.chain = t.chain AND m.txid = t.txid AND m.wallet_id = t.wallet_id \
                   AND m.asset = t.asset AND m.height IS NOT NULL) \
             ORDER BY t.sort_time ASC, t.id ASC",
        );
}

impl Reader<'_> {
    /// Oldest first.
    pub(crate) fn list_mined_groups(&self, wallet_id: i64) -> Result<Vec<TxGroup>, StoreError> {
        let leads = sql::all(self.connection, MINED, params![wallet_id], Lead::map)?;
        self.groups(wallet_id, leads)
    }
}
