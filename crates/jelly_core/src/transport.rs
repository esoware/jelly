use crate::wire_enum;

wire_enum! {
    #[cfg_attr(feature = "ipc", derive(specta::Type))]
    pub enum Transport {
        ElectrumSsl => "electrum_ssl",
        HttpJsonrpc => "http_jsonrpc",
        WsJsonrpc => "ws_jsonrpc",
        MoneroRpc => "monero_rpc",
        TronHttp => "tron_http",
        Blockbook => "blockbook",
        /// mempool.space-style REST API.
        FeeApi => "fee_api",
        /// Etherscan-style REST API.
        HistoryApi => "history_api",
    }
}
