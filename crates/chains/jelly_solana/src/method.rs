use jelly_core::wire_enum;

wire_enum! {
    pub enum Method {
        GetGenesisHash => "getGenesisHash",
        GetFirstAvailableBlock => "getFirstAvailableBlock",
        GetEpochInfo => "getEpochInfo",
        GetBlockHeight => "getBlockHeight",
        GetBalance => "getBalance",
        GetAccountInfo => "getAccountInfo",
        GetLatestBlockhash => "getLatestBlockhash",
        GetMinimumBalanceForRentExemption => "getMinimumBalanceForRentExemption",
        GetRecentPrioritizationFees => "getRecentPrioritizationFees",
        GetSignaturesForAddress => "getSignaturesForAddress",
        GetSignatureStatuses => "getSignatureStatuses",
        GetTransaction => "getTransaction",
        SimulateTransaction => "simulateTransaction",
        SendTransaction => "sendTransaction",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_method_round_trips_through_its_name() {
        for method in Method::ALL {
            assert_eq!(Method::parse(method.as_str()), Some(method));
            assert!(method.as_str().starts_with(|c: char| c.is_ascii_lowercase()), "{method}");
        }
    }
}
