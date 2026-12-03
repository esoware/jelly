use jelly_core::wire_enum;
use serde::Serialize;

use crate::abi;
use crate::address;
use crate::cursor::Stream;

wire_enum! {
    pub enum Route {
        NowBlock => "getblock",
        Account => "getaccount",
        AccountResource => "getaccountresource",
        ChainParameters => "getchainparameters",
        ConstantContract => "triggerconstantcontract",
        Contract => "getcontract",
        TransactionById => "gettransactionbyid",
        TransactionInfoById => "gettransactioninfobyid",
        BroadcastHex => "broadcasthex",
        BroadcastTransaction => "broadcasttransaction",
        NativeHistory => "transactions",
        TokenHistory => "transactions_trc20",
        InternalHistory => "internal_transactions",
    }
}

impl Route {
    pub const fn is_indexer(self) -> bool {
        matches!(self, Self::NativeHistory | Self::TokenHistory | Self::InternalHistory)
    }

    /// The largest transaction java-tron accepts, 512,000 bytes, comes back twice in hex.
    pub(crate) const fn max_response_bytes(self) -> usize {
        if self.is_indexer() || matches!(self, Self::TransactionById) { 4_194_304 } else { 262_144 }
    }
}

/// The most rows a `/v1` history page holds.
const MAX_PAGE_ROWS: u32 = 200;

const HISTORY_PAGE_ROWS: u32 = 50;

/// Path and query stay separate, since an endpoint's URL may carry a query holding an API key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    route: Route,
    path: String,
    query: String,
    body: Option<String>,
}

impl Request {
    pub const fn route(&self) -> Route {
        self.route
    }

    pub fn path(&self) -> &str {
        &self.path
    }

    pub fn query(&self) -> &str {
        &self.query
    }

    pub fn body(&self) -> Option<&str> {
        self.body.as_deref()
    }

    fn post(route: Route, path: &'static str, body: String) -> Self {
        Self { route, path: path.to_owned(), query: String::new(), body: Some(body) }
    }

    fn post_json(route: Route, path: &'static str, body: &impl Serialize) -> Self {
        let body =
            serde_json::to_string(body).expect("a body of strings and bools always serializes");
        Self::post(route, path, body)
    }

    /// The fingerprint goes back verbatim, since `TronGrid` makes it URL-safe.
    fn indexer(
        stream: Stream,
        address: &str,
        mut query: String,
        fingerprint: Option<&str>,
    ) -> Self {
        let list = match stream {
            Stream::Native => "transactions",
            Stream::Token => "transactions/trc20",
            Stream::Internal => "internal-transactions",
        };
        if let Some(cursor) = fingerprint {
            query.push_str("&fingerprint=");
            query.push_str(cursor);
        }
        Self {
            route: stream.route(),
            path: format!("/v1/accounts/{address}/{list}"),
            query,
            body: None,
        }
    }

    /// `getnowblock` returns every transaction, about half a megabyte on mainnet. Without
    /// `id_or_num`, `getblock` answers the head block.
    pub(crate) fn now_block() -> Self {
        Self::post_json(Route::NowBlock, "/wallet/getblock", &HeaderOnly { detail: false })
    }

    pub(crate) fn chain_parameters() -> Self {
        Self::post_json(
            Route::ChainParameters,
            "/wallet/getchainparameters",
            &serde_json::Map::new(),
        )
    }

    pub(crate) fn account(address: &str) -> Self {
        Self::post_json(Route::Account, "/wallet/getaccount", &ByAddress { address, visible: true })
    }

    pub(crate) fn account_resource(address: &str) -> Self {
        Self::post_json(
            Route::AccountResource,
            "/wallet/getaccountresource",
            &ByAddress { address, visible: true },
        )
    }

    fn constant_call(
        owner: &address::Body,
        contract: &str,
        signature: &'static str,
        parameter: String,
    ) -> Self {
        Self::post_json(
            Route::ConstantContract,
            "/wallet/triggerconstantcontract",
            &ConstantCallBody {
                owner_address: &owner.to_string(),
                contract_address: contract,
                function_selector: signature,
                parameter,
                visible: true,
            },
        )
    }

    pub(crate) fn balance_of(owner: &address::Body, contract: &str) -> Self {
        Self::constant_call(owner, contract, abi::BALANCE_OF_SIGNATURE, abi::balance_of_args(owner))
    }

    pub(crate) fn measure_transfer(
        owner: &address::Body,
        contract: &str,
        to: &address::Body,
        amount: u128,
    ) -> Self {
        Self::constant_call(
            owner,
            contract,
            abi::TRANSFER_SIGNATURE,
            abi::transfer_args(to, amount),
        )
    }

    pub(crate) fn contract(address: &str) -> Self {
        Self::post_json(
            Route::Contract,
            "/wallet/getcontract",
            &VisibleValue { value: address, visible: true },
        )
    }

    pub(crate) fn transaction_by_id(txid: &str) -> Self {
        Self::post_json(Route::TransactionById, "/wallet/gettransactionbyid", &ById { value: txid })
    }

    pub(crate) fn transaction_info_by_id(txid: &str) -> Self {
        Self::post_json(
            Route::TransactionInfoById,
            "/wallet/gettransactioninfobyid",
            &ById { value: txid },
        )
    }

    pub(crate) fn broadcast_hex(signed: &[u8]) -> Self {
        Self::post_json(
            Route::BroadcastHex,
            "/wallet/broadcasthex",
            &BroadcastHexBody { transaction: hex::encode(signed) },
        )
    }

    pub(crate) fn broadcast_json(body: String) -> Self {
        Self::post(Route::BroadcastTransaction, "/wallet/broadcasttransaction", body)
    }

    pub(crate) fn history(stream: Stream, address: &str, fingerprint: Option<&str>) -> Self {
        let query = format!("limit={HISTORY_PAGE_ROWS}&order_by=block_timestamp,desc");
        Self::indexer(stream, address, query, fingerprint)
    }

    /// Blocks are three seconds apart, so a millisecond either side holds only this block
    /// whether the indexer's bounds are inclusive or not.
    pub(crate) fn sent_at(address: &str, timestamp_millis: i64, fingerprint: Option<&str>) -> Self {
        let query = format!(
            "only_from=true&min_timestamp={}&max_timestamp={}&limit={MAX_PAGE_ROWS}",
            timestamp_millis.saturating_sub(1),
            timestamp_millis.saturating_add(1)
        );
        Self::indexer(Stream::Native, address, query, fingerprint)
    }
}

#[derive(Debug, Serialize)]
struct HeaderOnly {
    detail: bool,
}

#[derive(Debug, Serialize)]
struct ByAddress<'a> {
    address: &'a str,
    visible: bool,
}

#[derive(Debug, Serialize)]
struct ById<'a> {
    value: &'a str,
}

#[derive(Debug, Serialize)]
struct VisibleValue<'a> {
    value: &'a str,
    visible: bool,
}

#[derive(Debug, Serialize)]
struct BroadcastHexBody {
    transaction: String,
}

#[derive(Debug, Serialize)]
struct ConstantCallBody<'a> {
    owner_address: &'a str,
    contract_address: &'a str,
    function_selector: &'static str,
    parameter: String,
    visible: bool,
}

#[cfg(test)]
mod tests {
    use jelly_core::TokenId;

    use super::*;
    use crate::fixtures::body;
    use crate::test_util::OWNER;

    #[test]
    fn every_route_has_one_spelling_and_a_response_cap() {
        assert_eq!(Route::COUNT, 13);
        for route in Route::ALL {
            assert_eq!(Route::parse(route.as_str()), Some(route), "{route}");
            assert!(route.max_response_bytes() >= 262_144, "{route}");
        }
        let indexer_routes: Vec<Route> =
            Route::ALL.into_iter().filter(|route| route.is_indexer()).collect();
        assert_eq!(
            indexer_routes,
            [Route::NativeHistory, Route::TokenHistory, Route::InternalHistory]
        );
    }

    #[test]
    fn a_transaction_read_by_id_fits_at_the_largest_size_java_tron_accepts() {
        let answer_bytes = 512_000 * 4;
        assert!(Route::TransactionById.max_response_bytes() > answer_bytes);
    }

    #[test]
    fn a_wallet_request_carries_the_visible_flag_so_addresses_stay_base58() {
        let request = Request::account("TQLCsShbQNXMTVCjprY64qZmEA4rBarpQp");
        assert_eq!(request.route(), Route::Account);
        assert_eq!(request.path(), "/wallet/getaccount");
        assert_eq!(request.query(), "", "a /wallet route takes its arguments in the body");
        assert_eq!(
            request.body(),
            Some(r#"{"address":"TQLCsShbQNXMTVCjprY64qZmEA4rBarpQp","visible":true}"#)
        );
    }

    #[test]
    fn a_constant_call_names_its_owner_in_base58_and_carries_the_bare_arguments() {
        let request = Request::balance_of(&body(OWNER), TokenId::UsdtTrc20.contract());
        assert_eq!(request.route(), Route::ConstantContract);
        assert_eq!(request.path(), "/wallet/triggerconstantcontract");
        assert_eq!(
            request.body(),
            Some(
                r#"{"owner_address":"TQLCsShbQNXMTVCjprY64qZmEA4rBarpQp","contract_address":"TR7NHqjeKQxGTCi8q8ZY4pL8otSzgjLj6t","function_selector":"balanceOf(address)","parameter":"0000000000000000000000009d8a62f656a8d1615c1294fd71e9cfb3e4855a4f","visible":true}"#
            )
        );
    }

    #[test]
    fn the_parameter_read_posts_an_empty_object() {
        let request = Request::chain_parameters();
        assert_eq!(request.path(), "/wallet/getchainparameters");
        assert_eq!(request.body(), Some("{}"));
    }

    #[test]
    fn a_history_request_keeps_its_arguments_out_of_the_path() {
        let first = Request::history(Stream::Native, "TQLC", None);
        assert_eq!(first.body(), None, "a history page is a GET");
        assert_eq!(first.path(), "/v1/accounts/TQLC/transactions");
        assert_eq!(first.query(), "limit=50&order_by=block_timestamp,desc");
        assert!(!first.path().contains('?'), "{}", first.path());

        let next = Request::history(Stream::Token, "TQLC", Some("Fp1"));
        assert_eq!(next.path(), "/v1/accounts/TQLC/transactions/trc20");
        assert_eq!(next.query(), "limit=50&order_by=block_timestamp,desc&fingerprint=Fp1");
    }

    #[test]
    fn internal_transfers_page_like_the_other_streams_and_a_parent_is_read_by_its_block() {
        let page = Request::history(Stream::Internal, "TQLC", Some("Fp1"));
        assert_eq!(page.route(), Route::InternalHistory);
        assert_eq!(page.body(), None);
        assert_eq!(page.path(), "/v1/accounts/TQLC/internal-transactions");
        assert_eq!(page.query(), "limit=50&order_by=block_timestamp,desc&fingerprint=Fp1");

        let parent = Request::sent_at("TQLC", 1_786_585_806_000, None);
        assert_eq!(parent.route(), Route::NativeHistory);
        assert_eq!(parent.path(), "/v1/accounts/TQLC/transactions");
        assert_eq!(
            parent.query(),
            "only_from=true&min_timestamp=1786585805999&max_timestamp=1786585806001&limit=200"
        );
    }

    #[test]
    fn the_head_block_is_read_without_its_transactions() {
        let request = Request::now_block();
        assert_eq!(request.route(), Route::NowBlock);
        assert_eq!(request.path(), "/wallet/getblock");
        assert_eq!(request.body(), Some(r#"{"detail":false}"#));
    }
}
