use jelly_core::wire_enum;

wire_enum! {
    /// No `get_balance`, since balances come from verified unspents.
    pub enum Method {
        ServerVersion => "server.version",
        Ping => "server.ping",
        HeadersSubscribe => "blockchain.headers.subscribe",
        ScripthashSubscribe => "blockchain.scripthash.subscribe",
        BlockHeader => "blockchain.block.header",
        GetHistory => "blockchain.scripthash.get_history",
        ListUnspent => "blockchain.scripthash.listunspent",
        GetTransaction => "blockchain.transaction.get",
        GetMerkle => "blockchain.transaction.get_merkle",
        TxidFromPosition => "blockchain.transaction.id_from_pos",
        Broadcast => "blockchain.transaction.broadcast",
        EstimateFee => "blockchain.estimatefee",
        /// Protocol 1.6 replaced it with `mempool.get_info`.
        RelayFee => "blockchain.relayfee",
        FeeHistogram => "mempool.get_fee_histogram",
        MempoolInfo => "mempool.get_info",
    }
}
