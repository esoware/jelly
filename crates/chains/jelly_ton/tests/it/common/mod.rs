use jelly_core::test_util::JsonChange;
use std::collections::VecDeque;
use std::sync::Arc;

use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use jelly_core::{
    Amount, AssetId, ChainAdapter as _, ChainError, ChainId, ChainSyncProgress, Clock as _,
    CursorBytes, CursorScope, CursorStore, CustomToken, Deadline, KeyMaterial, ReservationSlot,
    ScriptKind, Token, TokenId, TxRequest, WatchedAddress,
    test_util::{
        FakeClock, FakeEventSink, MemoryCursorStore, TxRequestBuilder, WatchedAddressBuilder,
    },
};
use jelly_keypair::Ed25519Key;
use jelly_net::{NetError, PublicLink};
use jelly_ton::{ENTRY, Method, TonAdapter, TonError, TonNode};
use parking_lot::Mutex;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use tokio::sync::Notify;
use tonlib_core::cell::dict::predefined_writers::val_writer_ref_cell;
use tonlib_core::cell::{ArcCell, Cell, CellBuilder, TonCellError};
use tonlib_core::tlb_types::block::coins::{CurrencyCollection, Grams};
use tonlib_core::tlb_types::block::message::{CommonMsgInfo, IntMsgInfo, Message};
use tonlib_core::tlb_types::primitives::either::{EitherRef, EitherRefLayout};
use tonlib_core::tlb_types::tep::jetton::JettonTransferMessage;
use tonlib_core::tlb_types::tlb::TLB as _;
use tonlib_core::types::TonAddress;
use tonlib_core::wallet::mnemonic::KeyPair;
use tonlib_core::wallet::ton_wallet::TonWallet;
use tonlib_core::wallet::version_helper::VersionHelper;
use tonlib_core::wallet::versioned::v3::WalletDataV3;
use tonlib_core::wallet::versioned::v4::WalletDataV4;
use tonlib_core::wallet::versioned::v5::{WalletDataV5, WalletExtMsgBodyV5};
use tonlib_core::wallet::wallet_version::WalletVersion;

pub(crate) const SECRET: &str = "3570e35f54cfb843f2cfaf2b8cae7ceeb7b32225d7dbbd86f611056d74d9073e";
pub(crate) const BUSY: &str = "Wait for the pending TON payment to finish before sending again.";
pub(crate) const RECIPIENT: &str = "EQBe6DtCpJZe8M4t-crMXe93JlEYgSl30S5OUuMSLOfeQfBu";
pub(crate) const HISTORY_PUBKEY: [u8; 32] = [
    0x51, 0xea, 0x5f, 0xaa, 0x86, 0x26, 0x52, 0x17, 0x2a, 0x96, 0x92, 0x54, 0xf0, 0x3f, 0x45, 0x7e,
    0x30, 0x5a, 0x12, 0x05, 0x64, 0xb2, 0xb6, 0xfb, 0xb7, 0xb4, 0x21, 0x5f, 0xb3, 0x5e, 0x20, 0x02,
];
pub(crate) const HISTORY_OWNER: &str = "UQDv2YSmlrlLH3hLNOVxC8FcQf4F9eGNs4vb2zKma4txo6i3";
/// wallet-core's test key, whose V5R1 wallet holds USDT on mainnet.
pub(crate) const USDT_SECRET: &str =
    "502d60b0f3327382e7d0585b789f1db9aa04907fe5cddc5c28818ec163ebf4ba";
pub(crate) const USDT_OWNER: &str = "UQCh41gQP1A4I0lnAn6yAfitDAIYpXG6UFIXqeSz1TVxNOJ_";
pub(crate) const USDT_WALLET: &str = "EQDg4AjfaxQBVsUFueenkKlHLhhYWrcBvCEzbEgfrT0nxuGC";
pub(crate) const ZERO_HASH: &str = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";

/// The mainnet content cell of Notcoin, which keeps its nine decimals on chain and links to its
/// labels.
pub(crate) const NOT_CONTENT: &str = include_str!("../../fixtures/not_content.txt");

/// For a jetton the user added.
pub(crate) const ADDED_SEED: u8 = 9;

const JETTONS: [TokenId; 3] = [TokenId::UsdtJetton, TokenId::XautJetton, TokenId::EnaJetton];

/// The hash and depth of the code its wallets run.
const USDT_WALLET_CODE: (&str, u16) =
    ("89468f02c78e570802e39979c8516fc38df07ea76a48357e0536f2ba7b3ee37b", 0);
const OTHER_WALLET_CODE: (&str, u16) =
    ("fda348fb56e6fca2cf790dde7878d89739b59d073fc115b88ba829ebb5eab68e", 5);

pub(crate) const TELEGRAM_CODE: &str = "te6cckEBAQEAGgAAMP8AIJgh10mDCLnyQN+Ahfgz0O0eIO1T2WlCfjk=";

#[derive(Debug)]
pub(crate) struct FakeJetton {
    pub(crate) token: Token,
    pub(crate) wallet: TonAddress,
    pub(crate) has_wallets: bool,
    /// No endpoint takes a call to its master.
    pub(crate) is_unreachable: bool,
    pub(crate) status: String,
    pub(crate) balance: u128,
    pub(crate) owner: Option<TonAddress>,
    pub(crate) position: Value,
    pub(crate) pages: VecDeque<Value>,
    /// Of its wallets.
    pub(crate) code: String,
}

#[derive(Debug)]
pub(crate) struct State {
    pub(crate) tip: u64,
    pub(crate) sender: TonAddress,
    pub(crate) version: ScriptKind,
    pub(crate) balance_nanogram: u64,
    pub(crate) seqno: u32,
    pub(crate) account_status: String,
    pub(crate) recipient_status: String,
    pub(crate) is_signature_allowed: bool,
    /// The key a Telegram wallet's owner changed to.
    pub(crate) telegram_key: Option<[u8; 32]>,
    pub(crate) has_submission_error: bool,
    /// No endpoint can be offered a payment.
    pub(crate) is_unreachable: bool,
    pub(crate) change: Option<JsonChange>,
    /// Refuses what no test prepared, where the fake usually calls it a mistake in the test.
    pub(crate) is_lenient: bool,
    pub(crate) gate: Option<Arc<Gate>>,
    /// How far the node's time is behind the computer's.
    pub(crate) lag_secs: i64,
    /// TON Center's open-source server writes the balance of an account that never existed as the
    /// number 0.
    pub(crate) has_number_for_zero: bool,
    pub(crate) fees: Value,
    pub(crate) position: Value,
    pub(crate) pages: VecDeque<Value>,
    /// A node without an archive refuses an older position with `lt not in db`.
    pub(crate) oldest_lt: u64,
    pub(crate) jettons: Vec<FakeJetton>,
    pub(crate) used: Vec<TonAddress>,
    /// Accounts no endpoint answers about.
    pub(crate) unreadable: Vec<TonAddress>,
    /// Accounts whose answers lack a balance.
    pub(crate) malformed: Vec<TonAddress>,
    /// The code of other active accounts.
    pub(crate) contracts: Vec<(TonAddress, String)>,
    pub(crate) calls: Vec<(Method, Value)>,
    pub(crate) submissions: Vec<String>,
    pub(crate) content: Option<String>,
    pub(crate) document: Option<String>,
    pub(crate) links: Vec<PublicLink>,
}

impl Default for State {
    fn default() -> Self {
        let sender = TonAddress::from_base64_url(watched().address.value())
            .expect("the watched address is user-friendly");
        let jettons = JETTONS.map(|token| FakeJetton::listed(token, &sender)).into();
        Self {
            tip: 100,
            sender,
            version: ScriptKind::TonV5r1,
            balance_nanogram: 5_000_000_000,
            seqno: 1,
            account_status: String::from("active"),
            recipient_status: String::from("active"),
            is_signature_allowed: true,
            telegram_key: None,
            has_submission_error: false,
            is_unreachable: false,
            change: None,
            is_lenient: false,
            gate: None,
            lag_secs: 0,
            has_number_for_zero: false,
            fees: json!({"in_fwd_fee":100_000,"storage_fee":"10","gas_fee":200_000,"fwd_fee":100_000}),
            position: json!({"lt":"0","hash":ZERO_HASH}),
            pages: VecDeque::new(),
            oldest_lt: 0,
            jettons,
            used: Vec::new(),
            unreadable: Vec::new(),
            malformed: Vec::new(),
            contracts: Vec::new(),
            calls: Vec::new(),
            submissions: Vec::new(),
            content: Some(NOT_CONTENT.to_owned()),
            document: None,
            links: Vec::new(),
        }
    }
}

impl FakeJetton {
    pub(crate) fn new(token: Token, seed: u8) -> Self {
        Self {
            token,
            wallet: TonAddress::new(0, [seed; 32].into()),
            has_wallets: true,
            is_unreachable: false,
            status: String::from("uninitialized"),
            balance: 0,
            owner: None,
            position: json!({"lt":"0","hash":ZERO_HASH}),
            pages: VecDeque::new(),
            code: encoded(CellBuilder::new().store_byte(seed).expect("a byte fits")),
        }
    }

    fn listed(token: TokenId, owner: &TonAddress) -> Self {
        Self { wallet: jetton_wallet_of(token, owner), ..Self::new(token.into(), 1) }
    }
}

impl State {
    pub(crate) fn jetton(&mut self, token: impl Into<Token>) -> &mut FakeJetton {
        let token = token.into();
        self.jettons.iter_mut().find(|jetton| jetton.token == token).expect("the node serves it")
    }

    fn balance(&self, nanogram: u64) -> Value {
        if nanogram == 0 && self.has_number_for_zero {
            json!(0)
        } else {
            json!(nanogram.to_string())
        }
    }

    fn sender_account(&self, sync_utime: i64) -> Value {
        let pubkey = Ed25519Key::try_from(&key()).expect("the key is ed25519").public_bytes();
        let wallet_of = |version| {
            TonWallet::new(version, KeyPair { public_key: pubkey.to_vec(), secret_key: Vec::new() })
                .expect("a 32-byte key builds a wallet")
        };
        let (wallet, data) = match self.version {
            ScriptKind::TonV5r1 => {
                let wallet = wallet_of(WalletVersion::V5R1);
                let mut data = WalletDataV5::new(wallet.wallet_id, pubkey.into());
                data.seqno = self.seqno;
                data.signature_allowed = self.is_signature_allowed;
                (wallet, data.to_boc(true))
            }
            ScriptKind::TonV4r2 => {
                let wallet = wallet_of(WalletVersion::V4R2);
                let mut data = WalletDataV4::new(wallet.wallet_id, pubkey.into());
                data.seqno = self.seqno;
                (wallet, data.to_boc(true))
            }
            ScriptKind::TonTelegram => {
                let mut data = CellBuilder::new();
                data.store_u8(8, 0).expect("a revision fits");
                data.store_u32(32, self.seqno).expect("a sequence number fits");
                data.store_i32(32, 0x7fff_7f11).expect("a wallet id fits");
                data.store_slice(self.telegram_key.as_ref().unwrap_or(&pubkey))
                    .expect("a key fits");
                return self.account(TELEGRAM_CODE, &encoded(&mut data), sync_utime);
            }
            ScriptKind::TonV3r2 | ScriptKind::TonV3r1 => {
                let wallet = wallet_of(if self.version == ScriptKind::TonV3r2 {
                    WalletVersion::V3R2
                } else {
                    WalletVersion::V3R1
                });
                let mut data = WalletDataV3::new(wallet.wallet_id, pubkey.into());
                data.seqno = self.seqno;
                (wallet, data.to_boc(true))
            }
            ScriptKind::P2tr | ScriptKind::P2wpkh | ScriptKind::P2shP2wpkh | ScriptKind::P2pkh => {
                panic!("{} is no TON wallet version", self.version)
            }
        };
        let code = VersionHelper::get_code(wallet.version).expect("every wallet version has code");
        let code = STANDARD.encode(code.to_boc(true).expect("the code serializes"));
        let data = STANDARD.encode(data.expect("the data serializes"));
        self.account(&code, &data, sync_utime)
    }

    fn account(&self, code: &str, data: &str, sync_utime: i64) -> Value {
        json!({"balance":self.balance(self.balance_nanogram), "state":self.account_status,
            "code":code,"data":data,"block_id":{"seqno":self.tip},
            "sync_utime":sync_utime,"last_transaction_id":self.position})
    }
}

pub(crate) fn address_param(params: &Value, field: &str) -> TonAddress {
    let text = params[field].as_str().expect("the call names an address");
    TonAddress::from_base64_url(text)
        .or_else(|_| TonAddress::from_hex_str(text))
        .expect("the address parses")
}

fn cell(address: &TonAddress) -> Value {
    let mut builder = CellBuilder::new();
    builder.store_address(address).expect("a cell holds an address");
    json!(["cell", {"bytes": encoded(&mut builder)}])
}

/// The cell as a node writes it, a bag of cells in base64.
pub(crate) fn encoded(builder: &mut CellBuilder) -> String {
    let boc = builder.build().and_then(|cell| cell.to_boc(false)).expect("the cell serializes");
    STANDARD.encode(boc)
}

pub(crate) fn outbound(
    from: &TonAddress,
    to: &TonAddress,
    nanogram: u32,
    body: ArcCell,
    (lt, unix_secs): (u64, u32),
) -> Result<ArcCell, TonCellError> {
    let info = CommonMsgInfo::Int(IntMsgInfo {
        ihr_disabled: true,
        bounce: false,
        bounced: false,
        src: from.to_msg_address(),
        dest: to.to_msg_address(),
        value: CurrencyCollection::new(nanogram.into()),
        ihr_fee: Grams::new(0u32.into()),
        fwd_fee: Grams::new(0u32.into()),
        created_lt: lt,
        created_at: unix_secs,
    });
    Message::new(info, body).to_cell().map(Cell::to_arc)
}

pub(crate) fn v5_message(raw: &[u8]) -> (Message, u8) {
    let message = Message::from_boc(raw).expect("a signed message parses");
    let body = WalletExtMsgBodyV5::from_cell(&message.body.value).expect("a V5R1 body parses");
    let internal = Message::from_cell(&body.msgs[0]).expect("an internal message parses");
    (internal, body.msgs_modes[0])
}

pub(crate) fn transfer(owner: &TonAddress, units: u32) -> Result<ArcCell, TonCellError> {
    let recipient = TonAddress::from_base64_url(RECIPIENT).expect("the recipient parses");
    let transfer = JettonTransferMessage {
        query_id: 1,
        amount: units.into(),
        destination: recipient.to_msg_address(),
        response_destination: owner.to_msg_address(),
        custom_payload: None,
        forward_ton_amount: 1u32.into(),
        forward_payload: EitherRef {
            value: Cell::default().to_arc(),
            layout: EitherRefLayout::Native,
        },
    };
    transfer.to_cell().map(Cell::to_arc)
}

/// How a wallet's transaction went after it accepted the message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Ending {
    Done,
    Aborted,
    /// The only action failed, and mode 2 passed over it.
    Skipped,
}

pub(crate) fn row(
    owner: &TonAddress,
    inbound: &ArcCell,
    outbound: Vec<ArcCell>,
    previous: &Value,
    (lt, unix_secs): (u64, u32),
    ending: Ending,
) -> Result<Value, TonCellError> {
    let previous_lt = previous["lt"].as_str().and_then(|lt| lt.parse().ok()).expect("an lt");
    let previous_hash = previous["hash"].as_str().expect("a hash");
    let previous_hash = STANDARD.decode(previous_hash).expect("the hash is base64");
    let count = u16::try_from(outbound.len()).expect("a wallet sends at most 255 messages");
    let mut messages = CellBuilder::new();
    messages.store_ref_cell_optional(Some(inbound))?.store_dict(
        15,
        val_writer_ref_cell,
        (0u16..).zip(outbound).collect(),
    )?;
    // `trans_ord$0000` with no phase but a skipped compute and the action, then `aborted`, no
    // bounce, and `destroyed`.
    let mut description = CellBuilder::new();
    description.store_u16(10, 0)?.store_bit(ending == Ending::Skipped)?;
    if ending == Ending::Skipped {
        // `success` and `valid`, no fees, code 0, and of one action none special, one skipped, and
        // no message created.
        let mut action = CellBuilder::new();
        action.store_u8(6, 0b11_0000)?.store_u32(32, 0)?.store_bit(false)?;
        for count in [1, 0, 1, 0] {
            action.store_u16(16, count)?;
        }
        description.store_child(action.build()?)?;
    }
    description.store_bit(ending == Ending::Aborted)?.store_u8(2, 0)?;
    let mut transaction = CellBuilder::new();
    transaction
        .store_u8(4, 7)?
        .store_tonhash(&owner.hash_part)?
        .store_u64(64, lt)?
        .store_slice(&previous_hash)?
        .store_u64(64, previous_lt)?
        .store_u32(32, unix_secs)?
        .store_u16(15, count)?
        .store_u8(4, 0)?
        .store_child(messages.build()?)?
        .store_coins(&0u32.into())?
        .store_bit(false)?
        .store_child(Cell::default())?
        .store_child(description.build()?)?;
    let cell = transaction.build()?;
    Ok(json!({
        "utime": unix_secs,
        "data": STANDARD.encode(cell.to_boc(false)?),
        "transaction_id": {"lt": lt.to_string(), "hash": STANDARD.encode(cell.cell_hash().as_slice())},
    }))
}

/// Replays a mainnet wallet's USDT history as `token`'s. For a jetton the user added, the history
/// has its jetton wallet at [`ADDED_SEED`]'s address, with every hash worked out again.
pub(crate) fn replay_usdt(node: &Node, token: impl Into<Token>) {
    let token = token.into();
    let rows = |text: &str| serde_json::from_str::<Vec<Value>>(text).expect("a recorded page");
    let (wallet, wallet_rows, jetton_rows) = if token == TokenId::UsdtJetton.into() {
        (
            TonAddress::from_base64_url(USDT_WALLET).expect("a recorded wallet"),
            rows(include_str!("../../fixtures/usdt_owner.json")),
            rows(include_str!("../../fixtures/usdt_wallet.json")),
        )
    } else {
        (
            TonAddress::new(0, [ADDED_SEED; 32].into()),
            rows(include_str!("../../fixtures/added_owner.json")),
            rows(include_str!("../../fixtures/added_wallet.json")),
        )
    };
    let mut state = node.state.lock();
    state.position = wallet_rows[0]["transaction_id"].clone();
    state.pages = [json!(wallet_rows)].into();
    let jetton = state.jetton(token);
    jetton.wallet = wallet;
    jetton.status = String::from("active");
    jetton.position = jetton_rows[0]["transaction_id"].clone();
    jetton.pages = [json!(jetton_rows)].into();
}

fn stack_owner(params: &Value) -> TonAddress {
    let encoded =
        params.pointer("/stack/0/1").and_then(Value::as_str).expect("the stack holds a slice");
    let bytes = STANDARD.decode(encoded).expect("the slice is base64");
    Cell::from_boc(&bytes)
        .expect("the slice is a BOC")
        .parser()
        .load_address()
        .expect("the slice holds an address")
}

/// A listed jetton's wallet is the one mainnet derives, and any other's is made up.
pub(crate) fn jetton_wallet_of(token: impl Into<Token>, owner: &TonAddress) -> TonAddress {
    let token = token.into();
    let (code_hash, code_depth) = match token {
        Token::Listed(TokenId::UsdtJetton) => USDT_WALLET_CODE,
        Token::Listed(_) => OTHER_WALLET_CODE,
        Token::Custom(_) => {
            let mut hash = owner.hash_part.clone();
            hash.as_mut_slice()[0] ^= ADDED_SEED;
            return TonAddress::new(0, hash);
        }
    };
    let master = TonAddress::from_base64_url(token.contract()).expect("a master parses");
    let mut data = CellBuilder::new();
    let data = data
        .store_byte(0)
        .and_then(|data| data.store_address(owner)?.store_address(&master)?.build())
        .expect("a wallet's data fits one cell");
    // A `StateInit` with that code and data, hashed as a cell with two references.
    let hash: [u8; 32] = Sha256::new()
        .chain_update([2, 1, 0b0011_0100])
        .chain_update(code_depth.to_be_bytes())
        .chain_update([0, 0])
        .chain_update(hex::decode(code_hash).expect("the hash is hex"))
        .chain_update(data.cell_hash().as_slice())
        .finalize()
        .into();
    TonAddress::new(0, hash.into())
}

fn run_result(stack: &Value, tip: u64) -> Value {
    json!({"stack": stack, "exit_code": 0, "block_id": {"seqno": tip}})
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
            clock: Arc::new(FakeClock::new(1_723_469_363_000)),
            cursors: Arc::new(MemoryCursorStore::new()),
        })
    }

    pub(crate) fn adapter_over(self: &Arc<Self>, cursors: Arc<dyn CursorStore>) -> TonAdapter {
        self.build(&[], cursors)
    }

    fn build(
        self: &Arc<Self>,
        tokens: &[CustomToken],
        cursors: Arc<dyn CursorStore>,
    ) -> TonAdapter {
        TonAdapter::new(
            Arc::<Self>::clone(self),
            cursors,
            Arc::<FakeClock>::clone(&self.clock),
            tokens.to_vec(),
        )
    }

    pub(crate) async fn adapter(self: &Arc<Self>) -> TonAdapter {
        self.try_adapter().await.expect("the default wallet is admitted")
    }

    pub(crate) async fn try_adapter(self: &Arc<Self>) -> Result<TonAdapter, ChainError> {
        self.watch(&[], watched()).await
    }

    pub(crate) async fn adapter_watching(self: &Arc<Self>, watched: WatchedAddress) -> TonAdapter {
        self.adapter_carrying(&[], watched).await
    }

    pub(crate) async fn adapter_carrying(
        self: &Arc<Self>,
        tokens: &[CustomToken],
        watched: WatchedAddress,
    ) -> TonAdapter {
        self.watch(tokens, watched).await.expect("the watched wallet is admitted")
    }

    async fn watch(
        self: &Arc<Self>,
        tokens: &[CustomToken],
        watched: WatchedAddress,
    ) -> Result<TonAdapter, ChainError> {
        {
            let mut state = self.state.lock();
            let sender = TonAddress::from_base64_url(watched.address.value())
                .expect("the watched address is user-friendly");
            for jetton in &mut state.jettons {
                if matches!(jetton.token, Token::Listed(_)) {
                    jetton.wallet = jetton_wallet_of(jetton.token, &sender);
                }
            }
            state.sender = sender;
        }
        let adapter = self.build(tokens, Arc::<MemoryCursorStore>::clone(&self.cursors));
        adapter.set_watch_set(&[watched]).await?;
        Ok(adapter)
    }

    pub(crate) fn count(&self, method: Method) -> usize {
        self.state.lock().calls.iter().filter(|(called, _)| *called == method).count()
    }

    pub(crate) async fn saved_sends(&self) -> Option<CursorBytes> {
        self.cursors
            .load_reservation(CursorScope::Address(1), ReservationSlot::TonSends)
            .await
            .expect("the store reads")
    }
}

impl Node {
    fn answer(&self, method: Method, params: &Value) -> Result<Value, TonError> {
        let mut state = self.state.lock();
        state.calls.push((method, params.clone()));
        match method {
            Method::GetMasterchainInfo => Ok(json!({"last":{"seqno":state.tip},"init":{
                "root_hash":"F6OpKZKqvqeFp6CQmFomXNMfMj2EnaUSOXN+Mh+wVWk=",
                "file_hash":"XplPz01CXAps5qeSWUtxcyBfdAo5zVb1N979KLSKD24="}})),
            Method::GetAddressInformation => {
                let address = address_param(params, "address");
                let sync_utime = self.clock.now_secs()? - state.lag_secs;
                if state.malformed.contains(&address) {
                    return Ok(json!({"state": "active", "block_id": {"seqno": state.tip}}));
                }
                if state.unreadable.contains(&address) {
                    let operation = method.as_str();
                    return Err(NetError::NoneReady { chain: ChainId::Ton, operation }.into());
                }
                if address == state.sender {
                    return Ok(state.sender_account(sync_utime));
                }
                if let Some(jetton) = state.jettons.iter().find(|jetton| jetton.wallet == address) {
                    let nanogram = if jetton.status == "active" { 50_000_000 } else { 0 };
                    return Ok(json!({"balance":state.balance(nanogram),"state":jetton.status,
                        "code":"","data":"","block_id":{"seqno":state.tip},
                        "sync_utime":sync_utime,"last_transaction_id":jetton.position}));
                }
                let recipient =
                    TonAddress::from_base64_url(RECIPIENT).expect("the recipient is user-friendly");
                let code = state.contracts.iter().find(|(contract, _)| *contract == address);
                let code = code.map(|(_, code)| code.as_str());
                let (status, nanogram, lt) = if code.is_some() || state.used.contains(&address) {
                    ("active", 1, "5")
                } else if address == recipient {
                    (state.recipient_status.as_str(), 0, "0")
                } else {
                    ("uninitialized", 0, "0")
                };
                Ok(
                    json!({"balance":state.balance(nanogram),"state":status,"code":code.unwrap_or_default(),"data":"",
                    "block_id":{"seqno":state.tip},"sync_utime":sync_utime,
                    "last_transaction_id":{"lt":lt,"hash":ZERO_HASH}}),
                )
            }
            Method::RunGet => {
                let address = address_param(params, "address");
                match params["method"].as_str() {
                    Some("get_wallet_address") => {
                        let jetton = state
                            .jettons
                            .iter()
                            .find(|jetton| {
                                TonAddress::from_base64_url(jetton.token.contract())
                                    .expect("a master address is user-friendly")
                                    == address
                            })
                            .ok_or(TonError::Protocol)?;
                        if jetton.is_unreachable {
                            let operation = method.as_str();
                            return Err(
                                NetError::NoneReady { chain: ChainId::Ton, operation }.into()
                            );
                        }
                        if !jetton.has_wallets {
                            return Ok(json!({"stack": [], "exit_code": 11,
                                "block_id": {"seqno": state.tip}}));
                        }
                        let owner = stack_owner(params);
                        let wallet = if owner == state.sender {
                            jetton.wallet.clone()
                        } else {
                            jetton_wallet_of(jetton.token, &owner)
                        };
                        Ok(run_result(&json!([cell(&wallet)]), state.tip))
                    }
                    Some("get_wallet_data") => {
                        let jetton = state
                            .jettons
                            .iter()
                            .find(|jetton| jetton.wallet == address && jetton.status == "active");
                        let Some(jetton) = jetton else {
                            return Ok(json!({"stack": [], "exit_code": -13,
                                "block_id": {"seqno": state.tip}}));
                        };
                        let master = TonAddress::from_base64_url(jetton.token.contract())
                            .expect("a master address is user-friendly");
                        let owner = jetton.owner.clone().unwrap_or_else(|| state.sender.clone());
                        let stack = json!([
                            ["num", format!("0x{:x}", jetton.balance)],
                            cell(&owner),
                            cell(&master),
                            ["cell", {"bytes": jetton.code}],
                        ]);
                        Ok(run_result(&stack, state.tip))
                    }
                    Some("get_jetton_data") => {
                        let Some(content) = state.content.as_ref() else {
                            return Ok(json!({"stack": [["num", "0x19e2d"]], "exit_code": 11,
                                "block_id": {"seqno": state.tip}}));
                        };
                        let stack = json!([
                            ["num", "0x1"],
                            ["num", "-0x1"],
                            cell(&state.sender),
                            ["cell", {"bytes": content}],
                        ]);
                        Ok(run_result(&stack, state.tip))
                    }
                    other => panic!("the fake runs no get method {other:?}"),
                }
            }
            Method::EstimateFee => Ok(json!({"source_fees":state.fees})),
            Method::GetTransactions => {
                let address = address_param(params, "address");
                let lt: u64 = params["lt"]
                    .as_str()
                    .and_then(|lt| lt.parse().ok())
                    .expect("the call names a position");
                if lt < state.oldest_lt {
                    return Err(TonError::Protocol);
                }
                let is_lenient = state.is_lenient;
                let pages = if address == state.sender {
                    &mut state.pages
                } else {
                    let known = state.jettons.iter_mut().find(|jetton| jetton.wallet == address);
                    match known {
                        None if is_lenient => return Err(TonError::Protocol),
                        known => &mut known.expect("only a known wallet's history is read").pages,
                    }
                };
                match pages.pop_front() {
                    None if is_lenient => Err(TonError::Protocol),
                    page => Ok(page.expect("the test queued every page the walk reads")),
                }
            }
            Method::SendBoc => panic!("a BOC is sent through broadcast"),
        }
    }
}

#[async_trait]
impl TonNode for Node {
    async fn call(&self, method: Method, params: Value) -> Result<Value, TonError> {
        let answer = self.answer(method, &params)?;
        Ok(JsonChange::answer(&mut self.state.lock().change, answer))
    }

    async fn broadcast(&self, boc: &str) -> Result<(), TonError> {
        let saved = self.saved_sends().await.expect("a send is reserved before it is broadcast");
        assert!(
            saved.with_bytes(|bytes| String::from_utf8_lossy(bytes).contains(boc)),
            "a send is reserved before it is broadcast"
        );
        let gate = self.state.lock().gate.clone();
        if let Some(gate) = gate {
            gate.reached.notify_one();
            gate.open.notified().await;
        }
        let mut state = self.state.lock();
        if state.is_unreachable {
            return Err(NetError::NoEndpoints { chain: ChainId::Ton }.into());
        }
        state.submissions.push(boc.to_owned());
        if state.has_submission_error {
            return Err(TonError::Protocol);
        }
        Ok(())
    }

    async fn metadata(&self, link: &PublicLink) -> Result<Vec<u8>, TonError> {
        let mut state = self.state.lock();
        state.links.push(link.clone());
        state.document.clone().map(String::into_bytes).ok_or(TonError::Protocol)
    }
}

pub(crate) async fn three_passes(
    adapter: &TonAdapter,
    events: &FakeEventSink,
) -> Vec<Result<ChainSyncProgress, ChainError>> {
    let mut outcomes = Vec::new();
    for _ in 0..3 {
        outcomes.push(adapter.sync(Deadline::NEVER, events).await);
    }
    outcomes
}

pub(crate) fn key_of(secret: &str) -> KeyMaterial {
    ENTRY.import_key(secret, None).expect("the secret imports").material
}

pub(crate) fn key() -> KeyMaterial {
    key_of(SECRET)
}

pub(crate) fn watched_as(secret: &str, version: ScriptKind) -> WatchedAddress {
    let key = key_of(secret);
    let address = ENTRY.address(&key, Some(version)).expect("every TON version has an address");
    let mut watched = WatchedAddressBuilder::new(1, ChainId::Ton, &address).build();
    watched.pubkey = Some(Ed25519Key::try_from(&key).expect("the key is ed25519").public_bytes());
    watched
}

pub(crate) fn watched() -> WatchedAddress {
    watched_as(SECRET, ScriptKind::TonV5r1)
}

pub(crate) fn history_watched() -> WatchedAddress {
    let mut watched = WatchedAddressBuilder::new(1, ChainId::Ton, HISTORY_OWNER).build();
    watched.pubkey = Some(HISTORY_PUBKEY);
    watched
}

pub(crate) fn request() -> TxRequest {
    let amount = Amount::from_base_units(10);
    TxRequestBuilder::new(1, RECIPIENT, AssetId::Native(ChainId::Ton), amount).build()
}

pub(crate) fn jetton_request(token: impl Into<Token>, units: u128) -> TxRequest {
    let amount = Amount::from_base_units(units);
    TxRequestBuilder::new(1, RECIPIENT, AssetId::Token(token.into()), amount).build()
}
