const HISTORY_PAGE_SIZE: u32 = 1_000;
pub(crate) const TXS_PER_PAGE: usize = 50;

/// The query stays apart from the path because `jelly_net` merges it with any query in the
/// endpoint's URL.
#[derive(Debug, Clone, Copy)]
pub enum Route<'a> {
    Status,
    BlockHash(u32),
    Block(u32),
    Tx(&'a str),
    Unspent(&'a str),
    History {
        address: &'a str,
        page: u32,
    },
    /// The history of [`Route::History`], newest first, as whole transactions.
    HistoryTxs {
        address: &'a str,
        page: usize,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Target {
    pub(crate) path: String,
    pub(crate) query: String,
}

impl Route<'_> {
    pub(crate) fn target(self) -> Target {
        let (path, query) = match self {
            Self::Status => (String::from("api/v2"), String::new()),
            Self::BlockHash(height) => (format!("api/v2/block-index/{height}"), String::new()),
            // A server that knows `pageSize` leaves out the other transactions of the block.
            Self::Block(height) => (format!("api/v2/block/{height}"), String::from("pageSize=1")),
            Self::Tx(txid) => (format!("api/v2/tx/{txid}"), String::new()),
            Self::Unspent(address) => {
                (format!("api/v2/utxo/{address}"), String::from("confirmed=false"))
            }
            Self::History { address, page } => (
                format!("api/v2/address/{address}"),
                format!("details=txids&page={page}&pageSize={HISTORY_PAGE_SIZE}"),
            ),
            Self::HistoryTxs { address, page } => (
                format!("api/v2/address/{address}"),
                format!("details=txs&page={page}&pageSize={TXS_PER_PAGE}"),
            ),
        };
        Target { path, query }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::OWNER;

    #[test]
    fn every_route_is_the_blockbook_path_and_query_it_names() {
        let txid = "ab".repeat(32);
        for (route, path, query) in [
            (Route::Status, String::from("api/v2"), ""),
            (Route::BlockHash(0), String::from("api/v2/block-index/0"), ""),
            (Route::Block(3_514_158), String::from("api/v2/block/3514158"), "pageSize=1"),
            (Route::Tx(&txid), format!("api/v2/tx/{txid}"), ""),
            (Route::Unspent(OWNER), format!("api/v2/utxo/{OWNER}"), "confirmed=false"),
            (
                Route::History { address: OWNER, page: 2 },
                format!("api/v2/address/{OWNER}"),
                "details=txids&page=2&pageSize=1000",
            ),
            (
                Route::HistoryTxs { address: OWNER, page: 3 },
                format!("api/v2/address/{OWNER}"),
                "details=txs&page=3&pageSize=50",
            ),
        ] {
            assert_eq!(route.target(), Target { path, query: query.to_owned() }, "{route:?}");
        }
    }
}
