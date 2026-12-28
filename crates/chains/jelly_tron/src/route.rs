use jelly_core::{EndpointLabel, wire_enum};
use serde::Serialize;

use crate::abi;
use crate::address;
use crate::cursor::{Position, Stream};
use crate::rpc::Head;

wire_enum! {
    /// A full-node route is spelled as its java-tron method, which ends its `/wallet` path.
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
}

/// The most rows a `/v1` history page holds.
const MAX_PAGE_ROWS: u32 = 200;

pub(crate) const HISTORY_PAGE_ROWS: u32 = 50;

/// The largest transaction java-tron accepts, 512,000 bytes, comes back twice in hex. The logs of a
/// receipt have no limit but the energy they cost.
pub(crate) const MAX_RESPONSE_BYTES: usize = 4_194_304;

/// java-tron's `ChainConstant.BLOCK_SIZE` is 2,000,000 bytes. `TronGrid` writes each twice in hex.
const MAX_BLOCK_ROWS_BYTES: usize = 10_485_760;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Wanted {
    Anything,
    Head {
        oldest_millis: i64,
        newest_millis: i64,
    },
    /// A node answers `{}` for a transaction in a block it has dropped, as for one it never saw.
    Transaction,
}

/// Path and query stay separate, since an endpoint's URL may carry a query holding an API key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    route: Route,
    path: String,
    query: String,
    body: Option<String>,
    wanted: Wanted,
    first: Option<EndpointLabel>,
    but: Option<EndpointLabel>,
    max_response_bytes: usize,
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

    pub(crate) const fn wanted(&self) -> Wanted {
        self.wanted
    }

    pub(crate) const fn first(&self) -> Option<&EndpointLabel> {
        self.first.as_ref()
    }

    /// Asks the endpoint that reported the head first, since any other can be behind it.
    pub(crate) fn at(mut self, head: &Head) -> Self {
        self.first = Some(head.endpoint.clone());
        self
    }

    pub(crate) const fn left_out(&self) -> Option<&EndpointLabel> {
        self.but.as_ref()
    }

    /// Asks an endpoint other than one that has given its word already, unless there is none or the
    /// user pinned one.
    pub(crate) fn but(mut self, endpoint: &EndpointLabel) -> Self {
        self.but = Some(endpoint.clone());
        self
    }

    pub(crate) const fn max_response_bytes(&self) -> usize {
        self.max_response_bytes
    }

    pub(crate) const fn wanting(mut self, wanted: Wanted) -> Self {
        self.wanted = wanted;
        self
    }

    fn wallet(route: Route, body: String) -> Self {
        Self {
            route,
            path: format!("/wallet/{}", route.as_str()),
            query: String::new(),
            body: Some(body),
            wanted: Wanted::Anything,
            first: None,
            but: None,
            max_response_bytes: MAX_RESPONSE_BYTES,
        }
    }

    fn wallet_json(route: Route, body: &impl Serialize) -> Self {
        let body =
            serde_json::to_string(body).expect("a body of strings and bools always serializes");
        Self::wallet(route, body)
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
            wanted: Wanted::Anything,
            first: None,
            but: None,
            max_response_bytes: MAX_RESPONSE_BYTES,
        }
    }

    /// `getnowblock` returns every transaction, about half a megabyte on mainnet. Without
    /// `id_or_num`, `getblock` answers the head block.
    pub(crate) fn now_block() -> Self {
        Self::wallet_json(Route::NowBlock, &HeaderOnly { id_or_num: None, detail: false })
    }

    pub(crate) fn block(number: u64) -> Self {
        let body = HeaderOnly { id_or_num: Some(number.to_string()), detail: false };
        Self::wallet_json(Route::NowBlock, &body)
    }

    pub(crate) fn chain_parameters() -> Self {
        Self::wallet_json(Route::ChainParameters, &serde_json::Map::new())
    }

    pub(crate) fn account(address: &str) -> Self {
        Self::wallet_json(Route::Account, &ByAddress { address, visible: true })
    }

    pub(crate) fn account_resource(address: &str) -> Self {
        Self::wallet_json(Route::AccountResource, &ByAddress { address, visible: true })
    }

    fn constant_call(
        owner: &address::Body,
        contract: &str,
        signature: &'static str,
        parameter: String,
    ) -> Self {
        Self::wallet_json(
            Route::ConstantContract,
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

    /// For a view that takes no arguments and answers alike whoever asks.
    pub(crate) fn token_view(contract: &address::Body, signature: &'static str) -> Self {
        Self::constant_call(contract, &contract.to_string(), signature, String::new())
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
        Self::wallet_json(Route::Contract, &VisibleValue { value: address, visible: true })
    }

    pub(crate) fn transaction_by_id(txid: &str) -> Self {
        Self::wallet_json(Route::TransactionById, &ById { value: txid })
    }

    pub(crate) fn transaction_info_by_id(txid: &str) -> Self {
        Self::wallet_json(Route::TransactionInfoById, &ById { value: txid })
    }

    pub(crate) fn broadcast_hex(signed: &[u8]) -> Self {
        Self::wallet_json(
            Route::BroadcastHex,
            &BroadcastHexBody { transaction: hex::encode(signed) },
        )
    }

    pub(crate) fn broadcast_json(body: String) -> Self {
        Self::wallet(Route::BroadcastTransaction, body)
    }

    pub(crate) fn history(stream: Stream, address: &str, position: &Position) -> Self {
        let &Position { ref fingerprint, reached_millis, timed_rows } = position;
        let rows = timed_rows.unwrap_or(HISTORY_PAGE_ROWS);
        let mut query = format!("limit={rows}&order_by=block_timestamp,desc");
        if timed_rows.is_some()
            && let Some(until_millis) = reached_millis
        {
            // Inclusive, so no row that shares the time is passed over.
            query.push_str("&max_timestamp=");
            query.push_str(&until_millis.to_string());
        }
        Self::indexer(stream, address, query, fingerprint.as_deref())
    }

    /// Blocks are three seconds apart, so a millisecond either side holds only this block
    /// whether the indexer's bounds are inclusive or not.
    pub(crate) fn sent_at(address: &str, timestamp_millis: i64, fingerprint: Option<&str>) -> Self {
        let query = format!(
            "only_from=true&min_timestamp={}&max_timestamp={}&limit={MAX_PAGE_ROWS}",
            timestamp_millis.saturating_sub(1),
            timestamp_millis.saturating_add(1)
        );
        Self {
            max_response_bytes: MAX_BLOCK_ROWS_BYTES,
            ..Self::indexer(Stream::Native, address, query, fingerprint)
        }
    }
}

#[derive(Debug, Serialize)]
struct HeaderOnly {
    #[serde(skip_serializing_if = "Option::is_none")]
    id_or_num: Option<String>,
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
    fn every_full_node_request_posts_to_the_wallet_path_of_its_java_tron_method() {
        let owner = body(OWNER);
        for (request, path) in [
            (Request::now_block(), "/wallet/getblock"),
            (Request::account(OWNER), "/wallet/getaccount"),
            (Request::account_resource(OWNER), "/wallet/getaccountresource"),
            (Request::chain_parameters(), "/wallet/getchainparameters"),
            (Request::balance_of(&owner, OWNER), "/wallet/triggerconstantcontract"),
            (
                Request::measure_transfer(&owner, OWNER, &owner, 1),
                "/wallet/triggerconstantcontract",
            ),
            (Request::contract(OWNER), "/wallet/getcontract"),
            (Request::transaction_by_id("aa"), "/wallet/gettransactionbyid"),
            (Request::transaction_info_by_id("aa"), "/wallet/gettransactioninfobyid"),
            (Request::broadcast_hex(&[1]), "/wallet/broadcasthex"),
            (Request::broadcast_json(String::from("{}")), "/wallet/broadcasttransaction"),
        ] {
            assert!(!request.route().is_indexer(), "{}", request.route());
            assert_eq!(request.path(), path, "{}", request.route());
            assert_eq!(request.query(), "", "{}", request.route());
            assert!(request.body().is_some(), "{}", request.route());
        }
    }

    #[test]
    fn a_transaction_read_by_id_fits_at_the_largest_size_java_tron_accepts() {
        let answer_bytes = 512_000 * 4;
        assert!(Request::transaction_by_id("aa").max_response_bytes() > answer_bytes);
    }

    #[test]
    fn a_wallet_request_carries_the_visible_flag_so_addresses_stay_base58() {
        let request = Request::account("TQLCsShbQNXMTVCjprY64qZmEA4rBarpQp");
        assert_eq!(
            request.body(),
            Some(r#"{"address":"TQLCsShbQNXMTVCjprY64qZmEA4rBarpQp","visible":true}"#)
        );
    }

    #[test]
    fn a_constant_call_names_its_owner_in_base58_and_carries_the_bare_arguments() {
        let request = Request::balance_of(&body(OWNER), TokenId::UsdtTrc20.contract());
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
        assert_eq!(request.body(), Some("{}"));
    }

    #[test]
    fn a_history_request_keeps_its_arguments_out_of_the_path() {
        let first = Request::history(Stream::Native, "TQLC", &Position::default());
        assert_eq!(first.body(), None, "a history page is a GET");
        assert_eq!(first.path(), "/v1/accounts/TQLC/transactions");
        assert_eq!(first.query(), "limit=50&order_by=block_timestamp,desc");
        assert!(!first.path().contains('?'), "{}", first.path());

        let position = Position::from("Fp1".to_owned());
        let next = Request::history(Stream::Token, "TQLC", &position);
        assert_eq!(next.path(), "/v1/accounts/TQLC/transactions/trc20");
        assert_eq!(next.query(), "limit=50&order_by=block_timestamp,desc&fingerprint=Fp1");
    }

    #[test]
    fn internal_transfers_page_like_the_other_streams_and_a_parent_is_read_by_its_block() {
        let position = Position::from("Fp1".to_owned());
        let page = Request::history(Stream::Internal, "TQLC", &position);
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
        assert_eq!(request.body(), Some(r#"{"detail":false}"#));
        let request = Request::block(85_304_894);
        assert_eq!(request.body(), Some(r#"{"id_or_num":"85304894","detail":false}"#));
    }
}
