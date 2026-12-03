jelly_core::wire_enum! {
    pub enum Method {
        GetMasterchainInfo => "getMasterchainInfo",
        GetAddressInformation => "getAddressInformation",
        RunGet => "runGetMethod",
        EstimateFee => "estimateFee",
        GetTransactions => "getTransactions",
        SendBoc => "sendBoc",
    }
}
