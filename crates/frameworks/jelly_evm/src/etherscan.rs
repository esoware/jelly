use std::fmt;
use std::sync::Arc;

use alloy::primitives::Address;
use async_trait::async_trait;
use jelly_core::{Clock, Deadline, EndpointLabel, SecretText, wire_enum};
use jelly_net::{HttpEndpoint, HttpRequest, NetError, Outcome, Pool};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::value::RawValue;
use tokio::time::timeout;
use zeroize::Zeroizing;

use crate::error::EvmError;
use crate::history::{HistoryApi, HistoryPage, InternalRow, NativeRow, TokenRow};
use crate::node::REQUEST_TIMEOUT;
use crate::params::EvmParams;

const TARGET: &str = "jelly::evm::history";

/// The free tier refuses `page * offset` above 10000.
const MAX_ROWS: usize = 10_000;

/// Calldata makes a row any size, so a page too large to read is asked for again in smaller ones.
/// Each size divides the one before it, which keeps a page boundary at every row count read.
const PAGE_SIZES: [usize; 7] = [1_000, 500, 250, 125, 25, 5, 1];

/// A thousand plain transfers are around 600 KB.
const MAX_PAGE_BYTES: usize = 4 * 1024 * 1024;

/// A `status` of `0` isn't always a failure. An empty history comes back as an empty
/// array or as a string result saying there are no transactions.
#[derive(Debug, Deserialize)]
struct Response<'a> {
    #[serde(default)]
    status: String,
    #[serde(default)]
    message: String,
    #[serde(borrow, default)]
    result: Option<&'a RawValue>,
}

#[derive(Debug)]
pub(crate) struct Page<T> {
    pub(crate) rows: Vec<T>,
    /// Every row the service sent, readable or not. This decides whether another page
    /// follows.
    pub(crate) served: usize,
}

pub(crate) fn read_page<T: DeserializeOwned>(body: &str) -> Result<Page<T>, EvmError> {
    let response: Response<'_> = serde_json::from_str(body).map_err(|source| {
        EvmError::HistoryShape { line: source.line(), column: source.column() }
    })?;
    let Some(result) = response.result else {
        return Err(EvmError::HistoryRefused(HistoryRefusal::classify(&response.message)));
    };
    if let Ok(raw_rows) = serde_json::from_str::<Vec<&RawValue>>(result.get()) {
        let served = raw_rows.len();
        let mut rows = Vec::with_capacity(served);
        for raw in raw_rows {
            if let Ok(row) = serde_json::from_str::<T>(raw.get()) {
                rows.push(row);
            }
        }
        let skipped = served - rows.len();
        if skipped > 0 {
            tracing::warn!(
                target: TARGET,
                skipped,
                "history rows this build cannot read were left out"
            );
        }
        return Ok(Page { rows, served });
    }
    let detail: String = serde_json::from_str(result.get()).map_err(|source| {
        EvmError::HistoryShape { line: source.line(), column: source.column() }
    })?;
    if response.status == "0" && response.message.to_ascii_lowercase().contains("no transactions") {
        return Ok(Page { rows: Vec::new(), served: 0 });
    }
    Err(EvmError::HistoryRefused(HistoryRefusal::classify(&format!(
        "{} {detail}",
        response.message
    ))))
}

/// A closed set instead of the service's text, so no third-party text is kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, thiserror::Error)]
pub enum HistoryRefusal {
    #[error("the api key was rejected")]
    InvalidKey,
    #[error("the api key's plan does not cover this network")]
    ChainNotCovered,
    #[error("the api key is over its rate limit")]
    RateLimited,
    #[error("the service is too busy to answer")]
    Busy,
    #[error("the service refused the query")]
    BadQuery,
    #[error("the service reported a failure it did not explain")]
    Unclassified,
}

impl HistoryRefusal {
    /// Key checks come first, because a message naming the key is about the key even
    /// when it mentions a rate.
    fn classify(detail: &str) -> Self {
        let text = detail.to_ascii_lowercase();
        if text.contains("invalid api key") || text.contains("missing api key") {
            Self::InvalidKey
        } else if text.contains("not supported for this chain") {
            Self::ChainNotCovered
        } else if text.contains("rate limit") || text.contains("too many") {
            Self::RateLimited
        } else if text.contains("too busy") || text.contains("try again later") {
            Self::Busy
        } else if ["invalid", "error!", "query timeout"].iter().any(|part| text.contains(part)) {
            Self::BadQuery
        } else {
            Self::Unclassified
        }
    }
}

wire_enum! {
    enum Action {
        TxList => "txlist",
        TxListInternal => "txlistinternal",
        TokenTx => "tokentx",
    }
}

/// Etherscan v2 serves every chain from one host, selected by `chainid`. A keyless
/// service such as Routescan's serves one network per URL and ignores `chainid`.
///
/// The key rides in the query string, so only the redacted label may reach an error,
/// log or event.
pub struct EtherscanHistory {
    pool: Arc<Pool<HttpEndpoint>>,
    api_key: Option<SecretText>,
    chain_id: u64,
}

/// The key is never printed.
impl fmt::Debug for EtherscanHistory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EtherscanHistory")
            .field("chain_id", &self.chain_id)
            .field("has_key", &self.api_key.is_some())
            .finish_non_exhaustive()
    }
}

impl EtherscanHistory {
    /// The v2 API refuses every request without a key.
    pub fn new(
        pool: Arc<Pool<HttpEndpoint>>,
        api_key: &str,
        params: &EvmParams,
    ) -> Result<Self, EvmError> {
        let api_key = api_key.trim();
        if api_key.is_empty() {
            return Err(EvmError::HistoryKeyMissing);
        }
        Ok(Self {
            pool,
            api_key: Some(SecretText::new(api_key.to_owned())),
            chain_id: params.chain_id,
        })
    }

    pub const fn keyless(pool: Arc<Pool<HttpEndpoint>>, params: &EvmParams) -> Self {
        Self { pool, api_key: None, chain_id: params.chain_id }
    }

    async fn paged<T: DeserializeOwned + Send>(
        &self,
        action: Action,
        address: Address,
        start_block: u64,
        deadline: Deadline,
        clock: &dyn Clock,
    ) -> Result<HistoryPage<T>, EvmError> {
        let mut rows: Vec<T> = Vec::new();
        let mut served = 0;
        let mut size = PAGE_SIZES[0];
        while served < MAX_ROWS && !deadline.is_expired(clock) {
            let fetch = self.fetch(action, address, start_block, served / size + 1, size);
            // The pool may wait out a rate limit for longer than the pass has left.
            let left = deadline.remaining(clock).saturating_add(REQUEST_TIMEOUT);
            let answer = timeout(left, fetch).await.unwrap_or_else(|_| {
                let (chain, operation) = (self.pool.chain(), action.as_str());
                Err(EvmError::Net(NetError::NoneReady { chain, operation }))
            });
            let (found, bytes) = match answer {
                Ok(answer) => answer,
                Err(error) => {
                    let smaller = PAGE_SIZES.into_iter().find(|smaller| *smaller < size);
                    if let Some(smaller) = smaller
                        && matches!(error, EvmError::Net(NetError::TooLarge { .. }))
                    {
                        size = smaller;
                        continue;
                    }
                    if served == 0 {
                        return Err(error);
                    }
                    tracing::debug!(
                        target: TARGET,
                        %error,
                        served,
                        "a history read stopped at a failed page; the pages before it are kept"
                    );
                    break;
                }
            };
            rows.extend(found.rows);
            served += found.served;
            if found.served < size {
                return Ok(HistoryPage::complete(rows));
            }
            // Sized by this page's rows with room for them to double, so pages grow back once the
            // large rows are behind, without asking again for one just over the limit.
            let row_bytes = bytes / found.served;
            size = PAGE_SIZES
                .into_iter()
                .find(|next| served.is_multiple_of(*next) && 2 * next * row_bytes <= MAX_PAGE_BYTES)
                .unwrap_or(1);
        }
        Ok(HistoryPage::truncated(rows))
    }

    /// Also the answer's size in bytes.
    async fn fetch<T: DeserializeOwned + Send>(
        &self,
        action: Action,
        address: Address,
        start_block: u64,
        page: usize,
        size: usize,
    ) -> Result<(Page<T>, usize), EvmError> {
        // No `endblock`, because any fixed ceiling is one a fast chain eventually passes.
        let mut query = Zeroizing::new(format!(
            "chainid={}&module=account&action={action}&address={address}&startblock={start_block}\
             &page={page}&offset={size}&sort=asc",
            self.chain_id
        ));
        if let Some(api_key) = &self.api_key {
            query.push_str("&apikey=");
            api_key.with_str(|key| query.push_str(key));
        }
        self.pool
            .call(action.as_str(), classify, move |endpoint| {
                let query = query.clone();
                async move {
                    let body = endpoint
                        .send_query(
                            "",
                            &query,
                            HttpRequest::get(REQUEST_TIMEOUT).with_max_bytes(MAX_PAGE_BYTES),
                        )
                        .await?
                        .into_body()?;
                    match read_page(&body) {
                        Ok(page) => Ok(Ok((page, body.len()))),
                        Err(error) => match unanswered(&error, endpoint.label()) {
                            Some(failure) => Err(failure),
                            None => Ok(Err(error)),
                        },
                    }
                }
            })
            .await
            .map_err(EvmError::Net)?
    }
}

/// The service reports its rate limit and its outages with HTTP 200, which the pool would count as
/// an answer.
fn unanswered(error: &EvmError, endpoint: &EndpointLabel) -> Option<NetError> {
    if matches!(error, EvmError::HistoryRefused(HistoryRefusal::RateLimited | HistoryRefusal::Busy))
    {
        return Some(NetError::RateLimited { endpoint: endpoint.clone(), retry_after: None });
    }
    matches!(error, EvmError::HistoryShape { .. })
        .then(|| NetError::protocol(endpoint, "the history answer cannot be read"))
}

#[async_trait]
impl HistoryApi for EtherscanHistory {
    async fn native(
        &self,
        address: Address,
        start_block: u64,
        deadline: Deadline,
        clock: &dyn Clock,
    ) -> Result<HistoryPage<NativeRow>, EvmError> {
        self.paged(Action::TxList, address, start_block, deadline, clock).await
    }

    async fn tokens(
        &self,
        address: Address,
        start_block: u64,
        deadline: Deadline,
        clock: &dyn Clock,
    ) -> Result<HistoryPage<TokenRow>, EvmError> {
        self.paged(Action::TokenTx, address, start_block, deadline, clock).await
    }

    async fn internal(
        &self,
        address: Address,
        start_block: u64,
        deadline: Deadline,
        clock: &dyn Clock,
    ) -> Result<HistoryPage<InternalRow>, EvmError> {
        self.paged(Action::TxListInternal, address, start_block, deadline, clock).await
    }
}

const fn classify(error: &NetError) -> Outcome {
    match *error {
        NetError::Status { status: 400 | 401 | 403 | 404, .. } | NetError::TooLarge { .. } => {
            Outcome::Fail
        }
        NetError::Endpoint { .. }
        | NetError::Timeout { .. }
        | NetError::Protocol { .. }
        | NetError::Status { .. }
        | NetError::RateLimited { .. }
        | NetError::Rpc { .. }
        | NetError::PassedOver { .. }
        | NetError::WrongNetwork { .. }
        | NetError::NoEndpoints { .. }
        | NetError::NoneReady { .. }
        | NetError::AllFailed { .. }
        | NetError::InvalidUrl { .. }
        | NetError::Defaults { .. }
        | NetError::Config { .. } => Outcome::Rotate,
    }
}

#[cfg(test)]
mod tests {
    use jelly_core::test_util::endpoint;

    use super::*;

    const RECORDED: &str = include_str!("../tests/fixtures/etherscan.json");
    const ETH: u128 = 1_000_000_000_000_000_000;
    const OWNER: &str = "0xd8dA6BF26964aF9D7eEd9e03E53415D37aA96045";
    const USDT: &str = "0xdAC17F958D2ee523a2206206994597C13D831ec7";

    fn body(key: &str) -> String {
        let file: serde_json::Value = serde_json::from_str(RECORDED).expect("the fixture is json");
        file.get(key).expect("the fixture has that key").to_string()
    }

    fn address(text: &str) -> Address {
        text.parse().expect("an address")
    }

    #[test]
    fn only_the_statuses_every_host_would_repeat_stop_the_rotation() {
        let label = endpoint();
        for status in [400, 401, 403, 404] {
            let error = NetError::Status { endpoint: label.clone(), status };
            assert_eq!(classify(&error), Outcome::Fail, "{status}");
        }
        assert_eq!(classify(&NetError::Status { endpoint: label, status: 500 }), Outcome::Rotate);
    }

    #[test]
    fn each_page_size_divides_the_one_before_it_and_the_row_limit() {
        assert!(PAGE_SIZES.iter().all(|size| MAX_ROWS.is_multiple_of(*size)));
        assert!(PAGE_SIZES.windows(2).all(|pair| pair[0].is_multiple_of(pair[1])));
    }

    #[test]
    fn a_recorded_native_page_decodes_field_for_field() {
        let rows: Vec<NativeRow> = read_page(&body("txlist")).unwrap().rows;
        assert_eq!(rows.len(), 3);
        let first = &rows[0];
        assert_eq!(first.block_number, 18_000_000);
        assert_eq!(first.timestamp, 1_692_000_000);
        assert_eq!(first.value, ETH);
        assert_eq!(first.gas_used, Some(21_000));
        assert_eq!(first.gas_price, Some(20_000_000_000));
        assert!(!first.is_failed);
        assert_eq!(first.from, address("0x5041ed759Dd4aFc3a72b8192C143F72f4724081A"));
        assert_eq!(first.to, Some(address(OWNER)));

        let token_call = &rows[1];
        assert_eq!(token_call.to, Some(address(USDT)));
        assert_eq!(token_call.value, 0, "a token transfer moves no coin");

        let failed = &rows[2];
        assert!(failed.is_failed, "the service marks it with isError 1");
        assert_eq!(failed.block_number, 18_000_005);

        let page = HistoryPage::truncated(rows);
        assert_eq!(page.highest_block(), Some(18_000_005), "the highest row the read returned");
        assert!(page.is_truncated());
        assert_eq!(HistoryPage::<NativeRow>::complete(Vec::new()).highest_block(), None);
    }

    #[test]
    fn a_recorded_token_page_drops_only_what_it_cannot_read() {
        let rows: Vec<TokenRow> = read_page(&body("tokentx")).unwrap().rows;
        assert_eq!(rows.len(), 3, "the row whose value is not a number is dropped");
        let first = &rows[0];
        assert_eq!(first.value, 2_500_000);
        assert_eq!(first.contract_address.to_string(), USDT);
        assert_eq!(first.gas_used, Some(63_000));
    }

    #[test]
    fn a_row_this_build_cannot_read_still_counts_toward_a_full_page() {
        let page = read_page::<TokenRow>(&body("tokentx")).unwrap();
        assert_eq!(page.rows.len(), 3);
        assert_eq!(page.served, 4, "the service sent the unreadable row, so the page is not short");
    }

    #[test]
    fn a_contract_creation_has_no_recipient() {
        let rows: Vec<NativeRow> = read_page(&body("contract_creation")).unwrap().rows;
        assert_eq!(rows[0].to, None);
    }

    #[test]
    fn an_empty_history_is_an_answer_in_either_shape() {
        for key in ["empty", "empty_as_string"] {
            let rows: Vec<NativeRow> = read_page(&body(key)).unwrap().rows;
            assert!(rows.is_empty(), "{key}");
        }
    }

    #[test]
    fn a_refusal_becomes_a_closed_vocabulary_and_keeps_none_of_the_services_text() {
        let refused = read_page::<NativeRow>(&body("bad_key")).expect_err("a refused key");
        assert!(
            matches!(refused, EvmError::HistoryRefused(HistoryRefusal::InvalidKey)),
            "{refused:?}"
        );
        let rendered = format!("{refused} {refused:?}");
        assert!(!rendered.contains("NOTOK"), "{rendered}");
        assert!(!rendered.contains("Invalid API Key"), "{rendered}");

        let limited = read_page::<NativeRow>(&body("rate_limited")).expect_err("a rate limit");
        assert!(matches!(limited, EvmError::HistoryRefused(HistoryRefusal::RateLimited)));
        assert!(
            limited.to_string().contains("rate limit"),
            "a person is told to wait rather than to fix a key: {limited}"
        );
    }

    #[test]
    fn every_history_refusal_wording_classifies_and_says_which_it_is() {
        let recorded = [
            ("Invalid API Key", HistoryRefusal::InvalidKey),
            ("Missing API Key", HistoryRefusal::InvalidKey),
            (
                "Too many invalid api key attempts, please try again later",
                HistoryRefusal::InvalidKey,
            ),
            ("Max rate limit reached, please use API Key", HistoryRefusal::RateLimited),
            ("Max calls per sec rate limit reached (5/sec)", HistoryRefusal::RateLimited),
            // Etherscan's documented answer to a free key on a paid-only chain.
            (
                "NOTOK Free API access is not supported for this chain. Please upgrade your api \
                 plan for full chain coverage.",
                HistoryRefusal::ChainNotCovered,
            ),
            (
                "Unexpected err, timeout occurred or server too busy. Please try again later",
                HistoryRefusal::Busy,
            ),
            ("Error! Invalid address format", HistoryRefusal::BadQuery),
            (
                "Query Timeout occured. Please select a smaller result dataset",
                HistoryRefusal::BadQuery,
            ),
            ("something new", HistoryRefusal::Unclassified),
        ];
        for (detail, expected) in recorded {
            assert_eq!(HistoryRefusal::classify(detail), expected, "{detail}");
        }
        for refusal in [
            HistoryRefusal::InvalidKey,
            HistoryRefusal::ChainNotCovered,
            HistoryRefusal::RateLimited,
            HistoryRefusal::Busy,
            HistoryRefusal::BadQuery,
            HistoryRefusal::Unclassified,
        ] {
            assert!(!refusal.to_string().is_empty(), "{refusal:?} says what happened");
        }
    }

    /// The free plan stopped covering BNB Smart Chain.
    #[test]
    fn a_free_key_asked_about_a_paid_chain_is_told_the_plan_does_not_cover_it() {
        let refused =
            read_page::<NativeRow>(&body("free_tier_chain")).expect_err("a chain the plan lacks");
        assert!(
            matches!(refused, EvmError::HistoryRefused(HistoryRefusal::ChainNotCovered)),
            "{refused:?}"
        );
        let rendered = format!("{refused} {refused:?}");
        assert!(!rendered.contains("Free API access"), "{rendered}");
    }

    #[test]
    fn a_body_that_is_not_the_response_shape_reports_a_position_and_no_text() {
        let error = read_page::<NativeRow>("<html>502 bad gateway</html>").expect_err("not json");
        assert!(matches!(error, EvmError::HistoryShape { .. }), "{error:?}");
        let rendered = format!("{error} {error:?}");
        assert!(!rendered.contains("html"), "{rendered}");
        assert!(!rendered.contains("gateway"), "{rendered}");
    }

    #[test]
    fn a_recorded_internal_page_decodes_field_for_field() {
        let rows: Vec<InternalRow> = read_page(&body("txlistinternal")).unwrap().rows;
        assert_eq!(rows.len(), 4);
        let refund = &rows[0];
        let refunded: NativeRow = read_page(&body("txlist_refund")).unwrap().rows.remove(0);
        assert_eq!(refund.hash, refunded.hash, "a call shares its transaction's hash");
        assert_eq!(refund.to, Some(address(OWNER)));
        assert_eq!(refund.value, 300_000_000_000_000_000);
        assert!(!refund.is_context_call && !refund.is_failed);
        assert_eq!(rows[2].to, None, "a created contract is no named recipient");
        assert!(rows[3].is_failed, "the service marks it with isError 1");
    }

    #[test]
    fn a_call_in_its_callers_context_moves_no_coin() {
        let rows: Vec<InternalRow> = read_page(&body("context_calls")).unwrap().rows;
        let borrowed: Vec<bool> = rows.iter().map(|row| row.is_context_call).collect();
        assert_eq!(borrowed, vec![true, true, true, false], "{rows:?}");
    }
}
