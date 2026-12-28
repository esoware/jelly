use jelly_core::wire_enum;

wire_enum! {
    pub enum Method {
        ChainId => "eth_chainId",
        BlockNumber => "eth_blockNumber",
        GetBlockByNumber => "eth_getBlockByNumber",
        GetBalance => "eth_getBalance",
        GetCode => "eth_getCode",
        GetTransactionCount => "eth_getTransactionCount",
        Call => "eth_call",
        EstimateGas => "eth_estimateGas",
        FeeHistory => "eth_feeHistory",
        GetLogs => "eth_getLogs",
        GetTransactionReceipt => "eth_getTransactionReceipt",
        GetTransactionByHash => "eth_getTransactionByHash",
        SendRawTransaction => "eth_sendRawTransaction",
    }
}
