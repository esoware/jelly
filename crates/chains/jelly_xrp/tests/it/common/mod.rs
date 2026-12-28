use std::collections::VecDeque;
use std::sync::Arc;

use async_trait::async_trait;
use jelly_core::{
    Amount, AssetId, ChainAdapter as _, ChainError, ChainId, Clock as _, CursorScope, CursorStore,
    EndpointAttempt, FailureKind, KeyKind, KeyMaterial, ReservationSlot, SendAmount, TxRequest,
    WatchedAddress,
    test_util::{
        FakeClock, MemoryCursorStore, TxRequestBuilder, WatchedAddressBuilder, endpoint,
        key_material_of,
    },
};
use jelly_net::NetError;
use jelly_xrp::{Method, XrpAdapter, XrpError, XrpNode};
use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio::sync::Notify;

pub(crate) const OWNER: &str = "rfxdLwsZnoespnTDDb1Xhvbc8EFNdztaoq";
pub(crate) const RECIPIENT: &str = "rU893viamSnsfP3zjzM2KPxjqZjXSXK6VF";
const SECRET: &str = "a5576c0f63da10e584568c8d134569ff44017b0a249eb70657127ae04f38cc77";
pub(crate) const BUSY: &str = "Wait for the pending XRP payment to finish before sending again.";
const RIPPLE_EPOCH_UNIX_SECONDS: i64 = 946_684_800;
pub(crate) const LSF_REQUIRE_DEST_TAG: u32 = 0x0002_0000;
pub(crate) const LSF_DISALLOW_XRP: u32 = 0x0008_0000;
pub(crate) const LSF_DISABLE_MASTER: u32 = 0x0010_0000;
pub(crate) const LSF_DEPOSIT_AUTH: u32 = 0x0100_0000;

#[derive(Debug)]
pub(crate) struct Recipient {
    pub(crate) flags: u32,
    pub(crate) is_funded: bool,
    pub(crate) is_authorized: bool,
    pub(crate) balance_drops: u64,
    pub(crate) amm_id: Option<String>,
}

#[derive(Debug)]
pub(crate) struct Sender {
    pub(crate) flags: u32,
    pub(crate) sequence: u32,
    pub(crate) is_funded: bool,
    pub(crate) minted_nftokens: Option<u32>,
    /// The last ledger that changed the account.
    pub(crate) previous_ledger: Option<u32>,
    pub(crate) sponsor: Option<String>,
    pub(crate) sponsoring_owner_count: Option<u32>,
    pub(crate) sponsoring_account_count: Option<u32>,
}

#[derive(Debug)]
pub(crate) struct State {
    pub(crate) balance_drops: u64,
    pub(crate) reserve_base: u64,
    pub(crate) reserve_inc: u64,
    pub(crate) owner_count: u32,
    pub(crate) sender: Sender,
    pub(crate) object_pages: VecDeque<Value>,
    pub(crate) recipient: Recipient,
    pub(crate) is_validated: bool,
    pub(crate) has_no_endpoint_ready: bool,
    pub(crate) has_timeouts: bool,
    pub(crate) fee: String,
    pub(crate) ledger: u32,
    pub(crate) has_submission_error: bool,
    /// No endpoint can be offered a payment.
    pub(crate) is_unreachable: bool,
    pub(crate) gate: Option<Arc<Gate>>,
    /// How far the newest ledger is behind the computer's clock.
    pub(crate) lag_secs: i64,
    pub(crate) has_history_error: bool,
    pub(crate) engine_result: String,
    /// The oldest ledger the servers keep.
    pub(crate) first_ledger: u32,
    pub(crate) tx: Option<Value>,
    pub(crate) pages: VecDeque<Value>,
    pub(crate) calls: Vec<(Method, Value)>,
    pub(crate) submissions: Vec<String>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            balance_drops: 10_000_000,
            reserve_base: 1_000_000,
            reserve_inc: 200_000,
            owner_count: 2,
            sender: Sender {
                flags: 0,
                sequence: 7,
                is_funded: true,
                minted_nftokens: None,
                previous_ledger: None,
                sponsor: None,
                sponsoring_owner_count: None,
                sponsoring_account_count: None,
            },
            object_pages: VecDeque::new(),
            recipient: Recipient {
                flags: 0,
                is_funded: true,
                is_authorized: false,
                balance_drops: 10_000_000,
                amm_id: None,
            },
            is_validated: true,
            has_no_endpoint_ready: false,
            has_timeouts: false,
            fee: String::from("10"),
            ledger: 90_000_000,
            has_submission_error: false,
            is_unreachable: false,
            gate: None,
            lag_secs: 0,
            has_history_error: false,
            engine_result: String::from("tesSUCCESS"),
            first_ledger: 0,
            tx: None,
            pages: VecDeque::new(),
            calls: Vec::new(),
            submissions: Vec::new(),
        }
    }
}

/// Holds each submission back until the test opens it.
#[derive(Debug, Default)]
pub(crate) struct Gate {
    pub(crate) reached: Notify,
    pub(crate) open: Notify,
}

#[derive(Debug)]
pub(crate) struct Node {
    pub(crate) state: Mutex<State>,
    pub(crate) clock: Arc<FakeClock>,
    pub(crate) cursors: Arc<MemoryCursorStore>,
}

impl Node {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(State::default()),
            clock: Arc::new(FakeClock::default()),
            cursors: Arc::new(MemoryCursorStore::new()),
        })
    }

    pub(crate) fn adapter_over(self: &Arc<Self>, cursors: Arc<dyn CursorStore>) -> XrpAdapter {
        XrpAdapter::new(Arc::<Self>::clone(self), cursors, Arc::<FakeClock>::clone(&self.clock))
    }

    pub(crate) async fn adapter(self: &Arc<Self>) -> XrpAdapter {
        self.try_adapter().await.expect("the owner is admitted")
    }

    pub(crate) async fn try_adapter(self: &Arc<Self>) -> Result<XrpAdapter, ChainError> {
        let adapter = self.adapter_over(Arc::<MemoryCursorStore>::clone(&self.cursors));
        adapter.set_watch_set(&[watched()]).await?;
        Ok(adapter)
    }

    pub(crate) fn calls_to(&self, method: Method) -> Vec<Value> {
        self.state
            .lock()
            .calls
            .iter()
            .filter(|(called, _)| *called == method)
            .map(|(_, params)| params.clone())
            .collect()
    }
}

#[async_trait]
impl XrpNode for Node {
    async fn call(&self, method: Method, params: Value) -> Result<Value, XrpError> {
        let mut state = self.state.lock();
        state.calls.push((method, params.clone()));
        match method {
            Method::ServerState => {
                let now_unix_secs = self.clock.now_secs()?;
                Ok(json!({"state":{"validated_ledger":{
                    "seq":state.ledger, "hash":"AB".repeat(32), "reserve_base":state.reserve_base,
                    "reserve_inc":state.reserve_inc,
                    "close_time":now_unix_secs - state.lag_secs - RIPPLE_EPOCH_UNIX_SECONDS,
                }}}))
            }
            Method::AccountInfo if state.has_timeouts => {
                let attempt = EndpointAttempt::new(endpoint(), FailureKind::Timeout, "");
                Err(all_failed(method, attempt))
            }
            Method::AccountInfo if state.has_no_endpoint_ready => {
                Err(NetError::NoneReady { chain: ChainId::Xrp, operation: method.as_str() }.into())
            }
            Method::AccountInfo => {
                let is_sender = params["account"] == OWNER;
                if (!is_sender && !state.recipient.is_funded)
                    || (is_sender && !state.sender.is_funded)
                {
                    return Ok(json!({"error":"actNotFound","status":"error"}));
                }
                let sequence = if is_sender { state.sender.sequence } else { 7 };
                let balance_drops =
                    if is_sender { state.balance_drops } else { state.recipient.balance_drops };
                Ok(
                    json!({"validated":state.is_validated,"ledger_index":state.ledger,"account_data":{
                        "Account":params["account"],"Balance":balance_drops.to_string(),"Sequence":sequence,
                        "OwnerCount":if is_sender {state.owner_count} else {0},
                        "Flags":if is_sender {state.sender.flags} else {state.recipient.flags},
                        "PreviousTxnLgrSeq":if is_sender {state.sender.previous_ledger} else {None},
                        "Sponsor":if is_sender {state.sender.sponsor.as_deref()} else {None},
                        "SponsoringOwnerCount":
                            if is_sender {state.sender.sponsoring_owner_count} else {None},
                        "SponsoringAccountCount":
                            if is_sender {state.sender.sponsoring_account_count} else {None},
                        "MintedNFTokens":if is_sender {state.sender.minted_nftokens} else {None},
                        "AMMID":if is_sender {None} else {state.recipient.amm_id.as_deref()},
                    }}),
                )
            }
            Method::Fee => Ok(json!({"drops":{"minimum_fee":"10","open_ledger_fee":state.fee}})),
            Method::DepositAuthorized => {
                Ok(json!({"deposit_authorized":state.recipient.is_authorized}))
            }
            // rippled's `limit` counts the objects `deletion_blockers_only` leaves out.
            Method::AccountObjects => Ok(state.object_pages.pop_front().unwrap_or_else(|| {
                let first = params["marker"].as_u64().unwrap_or(0);
                let next = first + params["limit"].as_u64().expect("the request limits its page");
                let marker = (next < u64::from(state.owner_count)).then_some(next);
                json!({"account":params["account"],"account_objects":[],"validated":true,
                    "marker":marker})
            })),
            Method::Tx => Ok(state
                .tx
                .clone()
                .unwrap_or_else(|| json!({"error":"txnNotFound","searched_all":false}))),
            Method::AccountTx => {
                if state.has_history_error {
                    let attempt = EndpointAttempt::new(endpoint(), FailureKind::Timeout, "");
                    return Err(all_failed(method, attempt));
                }
                let ledger = |name: &str| params[name].as_u64().expect("the range is named");
                let first_ledger = u64::from(state.first_ledger);
                if ledger("ledger_index_max") < first_ledger {
                    let attempt = EndpointAttempt::new(endpoint(), FailureKind::MissingData, "");
                    return Err(all_failed(method, attempt));
                }
                Ok(state.pages.pop_front().unwrap_or_else(|| {
                    json!({
                        "account":params["account"],"validated":true,"transactions":[],
                        "ledger_index_min":ledger("ledger_index_min").max(first_ledger),
                        "ledger_index_max":params["ledger_index_max"],
                    })
                }))
            }
            Method::ServerInfo | Method::LedgerEntry | Method::Submit => {
                panic!("the adapter sends no {} call", method.as_str())
            }
        }
    }

    async fn broadcast(&self, blob: &str, _should_fail_hard: bool) -> Result<Value, XrpError> {
        let gate = self.state.lock().gate.clone();
        if let Some(gate) = gate {
            gate.reached.notify_one();
            gate.open.notified().await;
        }
        {
            let mut state = self.state.lock();
            if state.is_unreachable {
                return Err(NetError::NoEndpoints { chain: ChainId::Xrp }.into());
            }
            state.submissions.push(blob.to_owned());
        }
        let saved = self
            .cursors
            .load_reservation(CursorScope::Address(1), ReservationSlot::XrpSends)
            .await
            .expect("the store reads")
            .expect("a send is reserved before it is submitted");
        assert!(
            saved.with_bytes(|bytes| String::from_utf8_lossy(bytes).contains(blob)),
            "a send is reserved before it is submitted"
        );
        let state = self.state.lock();
        if state.has_submission_error {
            return Err(XrpError::Protocol);
        }
        Ok(json!({"engine_result":state.engine_result}))
    }
}

pub(crate) fn all_failed(method: Method, attempt: EndpointAttempt) -> XrpError {
    let operation = method.as_str();
    let attempts = vec![attempt];
    NetError::AllFailed { chain: ChainId::Xrp, operation, attempts, has_sent: true }.into()
}

pub(crate) fn key() -> KeyMaterial {
    key_material_of(KeyKind::Secp256k1, hex::decode(SECRET).expect("the secret is hex"))
}

pub(crate) fn watched() -> WatchedAddress {
    WatchedAddressBuilder::new(1, ChainId::Xrp, OWNER).build()
}

pub(crate) fn request() -> TxRequest {
    let amount = Amount::from_base_units(2_000_000);
    TxRequestBuilder::new(1, RECIPIENT, AssetId::Native(ChainId::Xrp), amount).build()
}

pub(crate) fn deletion() -> TxRequest {
    TxRequest { should_delete_account: true, amount: SendAmount::Max, ..request() }
}

pub(crate) fn transaction(hash: &str, result: &str, before_drops: u64, after_drops: u64) -> Value {
    json!({"validated":true,"ledger_index":90_000_001,"hash":hash,"Account":OWNER,"Destination":RECIPIENT,
    "Amount":"2000000","Fee":"10","date":800_000_000,"meta":{
        "TransactionResult":result,"AffectedNodes":[{"ModifiedNode":{
            "LedgerEntryType":"AccountRoot","FinalFields":{"Account":OWNER,"Balance":after_drops.to_string()},
            "PreviousFields":{"Balance":before_drops.to_string()},
        }}],
    }})
}
