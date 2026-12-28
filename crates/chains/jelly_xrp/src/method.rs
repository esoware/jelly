jelly_core::wire_enum! {
    pub enum Method {
        ServerInfo => "server_info",
        ServerState => "server_state",
        AccountInfo => "account_info",
        AccountObjects => "account_objects",
        AccountTx => "account_tx",
        DepositAuthorized => "deposit_authorized",
        Fee => "fee",
        LedgerEntry => "ledger_entry",
        Tx => "tx",
        Submit => "submit",
    }
}
