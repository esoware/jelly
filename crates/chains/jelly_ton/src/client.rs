use std::sync::Arc;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use jelly_core::{Amount, Clock, CustomToken, RawTx, Token, TokenFacts};
use jelly_net::{NetError, PublicLink};
use serde::de::{DeserializeOwned, Error as _};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Value, json};
use tonlib_core::TonHash;
use tonlib_core::cell::{ArcCell, Cell, CellBuilder, TonCellError};
use tonlib_core::tlb_types::tlb::TLB as _;
use tonlib_core::types::TonAddress;
use tonlib_core::wallet::versioned::v3::WalletDataV3;
use tonlib_core::wallet::versioned::v4::WalletDataV4;
use tonlib_core::wallet::versioned::v5::WalletDataV5;

use crate::address::non_bounceable;
use crate::boc;
use crate::content::{Content, is_metadata};
use crate::error::TonError;
use crate::jetton::master;
use crate::message;
use crate::method::Method;
use crate::node::{TonNode, block_of, newest_block};
use crate::payload::Payment;
use crate::sign::with_signature;
use crate::tx::AccountTx;
use crate::wallet::{Version, ton_wallet};

const TRANSACTIONS_PAGE_LIMIT: u32 = 32;
const MAX_NODE_LAG_SECONDS: i64 = 120;
const MAX_NODE_LEAD_SECONDS: i64 = 60;

const UNREAD_TOKEN: TonError =
    TonError::Invalid("Jelly could not read this token's details. Try again later.");
const UNREADABLE_TOKEN: TonError = TonError::Invalid(
    "This token keeps its details where Jelly cannot read them, so it cannot be added.",
);
/// Its owner can change a Telegram wallet's key, and its address stays the same.
const CHANGED_KEY: TonError = TonError::Invalid(
    "This Telegram wallet has a new signing key, so Jelly cannot send from it with the key it \
     holds. Send from Telegram instead.",
);
pub(crate) const UNREASONABLE_FEE: TonError =
    TonError::Invalid("The TON fee estimate is not reasonable. Try again later.");

/// What a jetton wallet says of itself.
#[derive(Debug)]
pub(crate) struct JettonData {
    pub(crate) balance: Amount,
    code_hash: Option<TonHash>,
}

impl JettonData {
    /// Whether `account` is another wallet of the same jetton.
    pub(crate) fn has_code_of(&self, account: &Account) -> bool {
        let code_hash = || {
            let code = boc::root(&base64_bytes(&account.code).ok()?).ok()?;
            Some(code.as_ref().cell_hash())
        };
        self.code_hash.is_some() && self.code_hash == code_hash()
    }
}

#[derive(Debug)]
pub(crate) struct TonClient {
    node: Arc<dyn TonNode>,
}

/// In the node's shape, which the sync cursor also stores.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Position {
    #[serde(serialize_with = "serialize_lt", deserialize_with = "deserialize_lt")]
    pub(crate) lt: u64,
    #[serde(serialize_with = "serialize_hash", deserialize_with = "deserialize_hash")]
    pub(crate) hash: [u8; 32],
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's serialize_with passes the field by reference"
)]
fn serialize_lt<S: Serializer>(lt: &u64, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.collect_str(lt)
}

fn deserialize_lt<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u64, D::Error> {
    let text = String::deserialize(deserializer)?;
    decimal_u64(&text).map_err(|_| D::Error::custom("a logical time is not a decimal u64"))
}

fn serialize_hash<S: Serializer>(hash: &[u8; 32], serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&STANDARD.encode(hash))
}

fn deserialize_hash<'de, D: Deserializer<'de>>(deserializer: D) -> Result<[u8; 32], D::Error> {
    let text = String::deserialize(deserializer)?;
    STANDARD
        .decode(text)
        .ok()
        .and_then(|bytes| <[u8; 32]>::try_from(bytes).ok())
        .ok_or_else(|| D::Error::custom("a transaction hash is not 32 bytes of base64"))
}

jelly_core::wire_enum! {
    pub(crate) enum AccountState {
        Active => "active",
        #[serde(alias = "uninit")]
        Uninitialized => "uninitialized",
        Frozen => "frozen",
    }
}

#[derive(Debug, Clone, Copy)]
struct Nanogram(u64);

/// TON Center's own servers disagree on whether an amount is a string or a number.
#[derive(Deserialize)]
#[serde(untagged)]
enum WireAmount {
    Text(String),
    Number(u64),
}

impl<'de> Deserialize<'de> for Nanogram {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match WireAmount::deserialize(deserializer)? {
            WireAmount::Text(text) => decimal_u64(&text)
                .map(Self)
                .map_err(|_| D::Error::custom("an amount is not a decimal u64")),
            WireAmount::Number(nanogram) => Ok(Self(nanogram)),
        }
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct Account {
    balance: Nanogram,
    code: String,
    data: String,
    pub(crate) state: AccountState,
    pub(crate) sync_utime: u32,
    pub(crate) last_transaction_id: Position,
}

impl Account {
    pub(crate) fn is_timely(&self, clock: &dyn Clock) -> bool {
        clock.now_secs().is_ok_and(|now_unix_secs| {
            let lag_seconds = now_unix_secs - i64::from(self.sync_utime);
            (-MAX_NODE_LEAD_SECONDS..=MAX_NODE_LAG_SECONDS).contains(&lag_seconds)
        })
    }

    pub(crate) fn seen_utime(&self, clock: &dyn Clock) -> u32 {
        let latest = clock.now_secs().ok().and_then(|now_unix_secs| {
            u32::try_from(now_unix_secs.saturating_add(MAX_NODE_LEAD_SECONDS)).ok()
        });
        latest.map_or(self.sync_utime, |latest| self.sync_utime.min(latest))
    }

    pub(crate) const fn balance_nanogram(&self) -> u64 {
        self.balance.0
    }

    /// The wallet takes only the next number, so the payment can no longer land. Without a newer
    /// transaction, nothing can have used the number.
    pub(crate) fn has_used_sequence_of(&self, payment: &Payment) -> bool {
        self.last_transaction_id.lt > payment.before_lt
            && self
                .sequence(&payment.pubkey, payment.version)
                .is_ok_and(|(next_seqno, _)| next_seqno > payment.seqno)
    }

    fn has_changed_key(&self, address: &TonAddress) -> bool {
        let cell = |text: &str| boc::root(&base64_bytes(text)?);
        let (Ok(code), Ok(data)) = (cell(&self.code), cell(&self.data)) else { return false };
        let Ok((_, _, public_key)) = telegram_data(&data) else { return false };
        let of_key = ton_wallet(&public_key.into(), Version::Telegram);
        code.as_ref().cell_hash() == of_key.code.as_ref().cell_hash() && of_key.address != *address
    }

    /// The next seqno, and whether the payment deploys the wallet.
    pub(crate) fn sequence(
        &self,
        pubkey: &[u8; 32],
        version: Version,
    ) -> Result<(u32, bool), TonError> {
        match self.state {
            AccountState::Uninitialized => Ok((0, true)),
            AccountState::Active => {
                let mismatch = TonError::Invalid(match version {
                    Version::V5r1 => "This TON account does not match an enabled V5R1 wallet.",
                    Version::V4r2 => "This TON account does not match a V4R2 wallet.",
                    Version::Telegram => "This TON account does not match a Telegram wallet.",
                    Version::V3r2 => "This TON account does not match a V3R2 wallet.",
                    Version::V3r1 => "This TON account does not match a V3R1 wallet.",
                });
                let wallet = ton_wallet(pubkey, version);
                let code = boc::root(&base64_bytes(&self.code)?)?;
                if code.as_ref().cell_hash() != wallet.code.as_ref().cell_hash() {
                    return Err(mismatch);
                }
                let data = boc::root(&base64_bytes(&self.data)?)?;
                let read = match version {
                    Version::V5r1 => WalletDataV5::from_cell(&data).map(|data| {
                        (data.seqno, data.wallet_id, data.public_key, data.signature_allowed)
                    }),
                    Version::V4r2 => WalletDataV4::from_cell(&data)
                        .map(|data| (data.seqno, data.wallet_id, data.public_key, true)),
                    Version::Telegram => telegram_data(&data)
                        .map(|(seqno, wallet_id, public_key)| (seqno, wallet_id, public_key, true)),
                    Version::V3r2 | Version::V3r1 => WalletDataV3::from_cell(&data)
                        .map(|data| (data.seqno, data.wallet_id, data.public_key, true)),
                };
                let Ok((seqno, wallet_id, public_key, is_enabled)) = read else {
                    return Err(mismatch);
                };
                let is_same_key = public_key.as_slice() == pubkey;
                if version == Version::Telegram && wallet_id == wallet.id && !is_same_key {
                    return Err(CHANGED_KEY);
                }
                if !is_same_key || wallet_id != wallet.id || !is_enabled {
                    return Err(mismatch);
                }
                Ok((seqno, false))
            }
            AccountState::Frozen => {
                Err(TonError::Invalid("This TON wallet is frozen and cannot send from Jelly."))
            }
        }
    }
}

/// The sequence number, the wallet's id, and the key it takes. A later revision of the contract may
/// only add fields after these, as its `MIGRATION.md` says.
fn telegram_data(data: &Cell) -> Result<(u32, i32, TonHash), TonCellError> {
    let mut data = data.parser();
    data.load_u8(8)?;
    Ok((data.load_u32(32)?, data.load_i32(32)?, data.load_tonhash()?))
}

/// tonlib's `fees`, for the account that sends the message.
#[derive(Debug, Deserialize)]
struct SourceFees {
    #[serde(rename = "in_fwd_fee")]
    delivery: Nanogram,
    #[serde(rename = "storage_fee")]
    storage: Nanogram,
    #[serde(rename = "gas_fee")]
    gas: Nanogram,
    #[serde(rename = "fwd_fee")]
    forward: Nanogram,
}

pub(crate) fn base64_bytes(text: &str) -> Result<Vec<u8>, TonError> {
    STANDARD.decode(text).map_err(|_| TonError::Protocol)
}

fn decimal_u64(text: &str) -> Result<u64, TonError> {
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(TonError::Protocol);
    }
    text.parse().map_err(|_| TonError::Protocol)
}

fn decode<T: DeserializeOwned>(value: Value) -> Result<T, TonError> {
    serde_json::from_value(value).map_err(|_| TonError::Protocol)
}

fn account_at(result: Value, tip: u64) -> Result<Account, TonError> {
    if result.pointer("/block_id/seqno").and_then(Value::as_u64) != Some(tip) {
        return Err(TonError::Protocol);
    }
    decode(result)
}

fn address_slice(address: &TonAddress) -> Result<String, TonError> {
    let mut builder = CellBuilder::new();
    builder.store_address(address)?;
    Ok(STANDARD.encode(builder.build()?.to_boc(false)?))
}

fn stack_cell(entry: Option<&Value>) -> Result<ArcCell, TonError> {
    let entry = entry.and_then(Value::as_array).ok_or(TonError::Protocol)?;
    if !matches!(entry.first().and_then(Value::as_str), Some("cell" | "slice")) {
        return Err(TonError::Protocol);
    }
    let bytes = entry
        .get(1)
        .and_then(|object| object.get("bytes"))
        .and_then(Value::as_str)
        .ok_or(TonError::Protocol)?;
    boc::root(&base64_bytes(bytes)?)
}

fn stack_address(entry: Option<&Value>) -> Result<TonAddress, TonError> {
    Ok(stack_cell(entry)?.parser().load_address()?)
}

fn stack_number(entry: Option<&Value>) -> Result<u128, TonError> {
    let entry = entry.and_then(Value::as_array).ok_or(TonError::Protocol)?;
    if entry.first().and_then(Value::as_str) != Some("num") {
        return Err(TonError::Protocol);
    }
    let text = entry.get(1).and_then(Value::as_str).ok_or(TonError::Protocol)?;
    let digits = text.strip_prefix("0x").ok_or(TonError::Protocol)?;
    u128::from_str_radix(digits, 16).map_err(|_| TonError::Protocol)
}

/// Whether an endpoint's answer says what `method` asks for, so the pool can ask another. What a
/// contract answers is no fault of the endpoint, nor is a transaction this build can't read.
pub(crate) fn is_readable(method: Method, params: &Value, answer: &Value) -> bool {
    let block = block_of(answer);
    let is_at_block =
        block.is_some() && (params["seqno"].is_null() || params["seqno"].as_u64() == block);
    match method {
        Method::GetMasterchainInfo => newest_block(answer).is_some(),
        Method::GetAddressInformation => is_at_block && Account::deserialize(answer).is_ok(),
        Method::RunGet => {
            is_at_block
                && match answer["exit_code"].as_i64() {
                    Some(0) => answer["stack"].is_array(),
                    Some(_) => true,
                    None => false,
                }
        }
        Method::EstimateFee => SourceFees::deserialize(&answer["source_fees"]).is_ok(),
        Method::GetTransactions => Position::deserialize(params).is_ok_and(|position| {
            Vec::<AccountTx>::deserialize(answer)
                .is_ok_and(|rows| rows.first().is_some_and(|row| row.transaction_id == position))
        }),
        Method::SendBoc => true,
    }
}

impl TonClient {
    pub(crate) fn new(node: Arc<dyn TonNode>) -> Self {
        Self { node }
    }

    pub(crate) async fn tip(&self) -> Result<u64, TonError> {
        let info = self.node.call(Method::GetMasterchainInfo, json!({})).await?;
        newest_block(&info).ok_or(TonError::Protocol)
    }

    /// Falls back to an account `is_usable` refuses.
    pub(crate) async fn head(
        &self,
        address: &TonAddress,
        is_usable: impl Fn(u64, &Account) -> bool + Send + Sync,
    ) -> Result<(u64, Account), TonError> {
        let is_usable = |tip: u64, account: &Value| {
            account_at(account.clone(), tip).is_ok_and(|account| is_usable(tip, &account))
        };
        let (tip, account) = self.node.head(&non_bounceable(address), &is_usable).await?;
        Ok((tip, account_at(account, tip)?))
    }

    pub(crate) async fn account(
        &self,
        address: &TonAddress,
        tip: u64,
    ) -> Result<Account, TonError> {
        let params = json!({
            "address": non_bounceable(address),
            "seqno": tip,
        });
        account_at(self.node.call(Method::GetAddressInformation, params).await?, tip)
    }

    /// `None` for a Telegram wallet whose key was changed, which the key its address comes from
    /// can't spend from.
    pub(crate) async fn is_used(&self, address: &TonAddress) -> Result<Option<bool>, TonError> {
        let params = json!({"address": non_bounceable(address)});
        let account: Account =
            decode(self.node.call(Method::GetAddressInformation, params).await?)?;
        if account.has_changed_key(address) {
            return Ok(None);
        }
        let is_used = account.balance_nanogram() > 0
            || account.state != AccountState::Uninitialized
            || account.last_transaction_id.lt > 0;
        Ok(Some(is_used))
    }

    async fn run_get_method(
        &self,
        address: &TonAddress,
        method: &'static str,
        stack: Value,
        tip: Option<u64>,
    ) -> Result<Vec<Value>, TonError> {
        let mut params = json!({
            "address": address.to_base64_url_flags(false, false),
            "method": method,
            "stack": stack,
        });
        if let Some(tip) = tip {
            params["seqno"] = json!(tip);
        }
        let mut result = self.node.call(Method::RunGet, params).await?;
        let is_at_tip = tip.is_none_or(|tip| {
            result.pointer("/block_id/seqno").and_then(Value::as_u64) == Some(tip)
        });
        if !is_at_tip {
            return Err(TonError::Protocol);
        }
        match result["exit_code"].as_i64() {
            Some(0) => {}
            Some(_) => return Err(TonError::MethodFailed),
            None => return Err(TonError::Protocol),
        }
        match result.get_mut("stack").map(Value::take) {
            Some(Value::Array(stack)) => Ok(stack),
            _ => Err(TonError::Protocol),
        }
    }

    /// A scale that the issuer's document keeps passes unread, since a visit would tell the issuer
    /// of a payment.
    pub(crate) async fn is_scaled_as_added(&self, token: CustomToken) -> Result<bool, TonError> {
        let master = master(token.into())?;
        let stack = self.run_get_method(&master, "get_jetton_data", json!([]), None).await?;
        let content = Content::read(&*stack_cell(stack.get(3))?);
        Ok(content.is_some_and(|content| {
            let is_linked = content.uri.is_some() && !content.has_decimals();
            is_linked || content.decimals() == Some(token.decimals())
        }))
    }

    pub(crate) async fn token_facts(
        &self,
        master: &TonAddress,
    ) -> Result<Option<TokenFacts>, TonError> {
        let stack = match self.run_get_method(master, "get_jetton_data", json!([]), None).await {
            Ok(stack) => stack,
            Err(TonError::MethodFailed) => return Ok(None),
            Err(error) => return Err(error),
        };
        let content = stack_cell(stack.get(3))?;
        let Some(mut content) = Content::read(&content) else {
            return Ok(None);
        };
        let link = content.uri.as_deref().and_then(PublicLink::parse);
        // Labels are a courtesy, but a guessed scale would misstate every amount.
        let has_scale = if content.has_decimals() {
            content.decimals().is_some()
        } else {
            content.uri.is_none() || link.is_some()
        };
        if !has_scale {
            return Err(UNREADABLE_TOKEN);
        }
        let document = async {
            match &link {
                Some(link) if !content.is_whole() => self.document(link).await,
                Some(_) | None => None,
            }
        };
        let (document, wallet) = tokio::join!(document, self.wallet_address(master, master, None));
        match document {
            Some(document) => content.fill(&document),
            None if content.uri.is_some() && !content.has_decimals() => return Err(UNREAD_TOKEN),
            None => {}
        }
        let decimals = content.decimals().ok_or(UNREAD_TOKEN)?;
        // A wallet can only follow a jetton that names each owner's wallet.
        match wallet {
            Ok(_) => {}
            Err(TonError::MethodFailed) => return Ok(None),
            Err(error) => return Err(error),
        }
        let Content { name, symbol, is_mintless, .. } = content;
        let facts = TokenFacts::new(decimals, name.as_deref(), symbol.as_deref());
        Ok(Some(TokenFacts { is_mintless, ..facts }))
    }

    async fn document(&self, link: &PublicLink) -> Option<Value> {
        let bytes = self.node.metadata(link).await.ok()?;
        serde_json::from_slice(&bytes).ok().filter(is_metadata)
    }

    pub(crate) async fn jetton_wallet_address(
        &self,
        token: Token,
        owner: &TonAddress,
        tip: u64,
    ) -> Result<TonAddress, TonError> {
        self.wallet_address(&master(token)?, owner, Some(tip)).await
    }

    async fn wallet_address(
        &self,
        master: &TonAddress,
        owner: &TonAddress,
        tip: Option<u64>,
    ) -> Result<TonAddress, TonError> {
        let stack = json!([["tvm.Slice", address_slice(owner)?]]);
        let result = self.run_get_method(master, "get_wallet_address", stack, tip).await?;
        stack_address(result.first()).map_err(|_| TonError::MethodFailed)
    }

    pub(crate) async fn jetton_data(
        &self,
        wallet: &TonAddress,
        owner: &TonAddress,
        token: Token,
        tip: u64,
    ) -> Result<JettonData, TonError> {
        let master = master(token)?;
        let result = self.run_get_method(wallet, "get_wallet_data", json!([]), Some(tip)).await?;
        let read = || {
            let balance = stack_number(result.first())?;
            let is_named =
                stack_address(result.get(1))? == *owner && stack_address(result.get(2))? == master;
            is_named.then_some(balance).ok_or(TonError::Protocol)
        };
        let balance = read().map_err(|_| TonError::MethodFailed)?;
        Ok(JettonData {
            balance: Amount::from_base_units(balance),
            code_hash: stack_cell(result.get(3)).ok().map(|code| code.as_ref().cell_hash()),
        })
    }

    pub(crate) async fn estimate_fee_nanogram(&self, payment: &Payment) -> Result<u64, TonError> {
        let wallet = ton_wallet(&payment.pubkey, payment.version);
        let signed = with_signature(payment.version, &message::body(payment)?, &[0; 64])?;
        let (init_code, init_data) = if payment.is_deploy {
            (STANDARD.encode(wallet.code.to_boc(true)?), STANDARD.encode(wallet.data.to_boc(true)?))
        } else {
            (String::new(), String::new())
        };
        let params = json!({
            "address": payment.from,
            "body": STANDARD.encode(signed.to_boc(true)?),
            "init_code": init_code,
            "init_data": init_data,
            "ignore_chksig": true,
        });
        let mut result = self.node.call(Method::EstimateFee, params).await?;
        let fees: SourceFees = decode(result["source_fees"].take())?;
        let SourceFees { delivery, storage, gas, forward } = fees;
        // tonlib leaves these out of a run the wallet refused, and reports no error.
        if gas.0 == 0 || forward.0 == 0 {
            return Err(UNREASONABLE_FEE);
        }
        [delivery, storage, gas, forward]
            .into_iter()
            .try_fold(0u64, |total, Nanogram(fee)| total.checked_add(fee))
            .ok_or(TonError::Protocol)
    }

    /// Newest first, from `position` down. The node named `position`, so an empty page is
    /// refused.
    ///
    /// A page can be too large: mainnet's `size_limits_config` lets one message hold 256 KiB.
    pub(crate) async fn transactions(
        &self,
        address: &TonAddress,
        position: &Position,
    ) -> Result<Vec<AccountTx>, TonError> {
        let mut limit = TRANSACTIONS_PAGE_LIMIT;
        let page = loop {
            let params = json!({
                "address": non_bounceable(address),
                "lt": position.lt.to_string(),
                "hash": STANDARD.encode(position.hash),
                "limit": limit,
                "archival": true,
            });
            match self.node.call(Method::GetTransactions, params).await {
                Err(TonError::Net(NetError::TooLarge { .. })) if limit > 1 => {
                    limit = (limit / 4).max(1);
                }
                page => break page?,
            }
        };
        let rows: Vec<AccountTx> = decode(page)?;
        if rows.is_empty() {
            return Err(TonError::Protocol);
        }
        Ok(rows)
    }

    pub(crate) async fn broadcast(&self, raw: &RawTx) -> Result<(), TonError> {
        self.node.broadcast(&STANDARD.encode(raw.as_bytes())).await
    }
}

#[cfg(test)]
mod tests {
    use jelly_core::{SystemClock, Transport};
    use jelly_net::{
        HttpClient,
        test_util::{LoopbackHttp, http_pool},
    };

    use super::*;
    use crate::config::CHAIN;
    use crate::node::PooledNode;
    use crate::spacing::Spacing;

    fn fixture(text: &str) -> Vec<Value> {
        let result: Value = serde_json::from_str(text).unwrap();
        result["stack"].as_array().unwrap().clone()
    }

    #[test]
    fn real_get_method_results_read_as_the_wallet_and_its_data() {
        // toncenter's runGetMethod answers for the USDT master and the jetton wallet it names for
        // this owner.
        let owner = TonAddress::from_base64_url("UQCh41gQP1A4I0lnAn6yAfitDAIYpXG6UFIXqeSz1TVxNOJ_")
            .unwrap();
        let master =
            TonAddress::from_base64_url("EQCxE6mUtQJKFnGfaROTKOt1lZbDiiX1kCixRv7Nw2Id_sDs")
                .unwrap();
        let wallet = fixture(include_str!("../tests/fixtures/usdt_wallet_address.json"));
        assert_eq!(
            stack_address(wallet.first()).unwrap(),
            TonAddress::from_base64_url("EQDg4AjfaxQBVsUFueenkKlHLhhYWrcBvCEzbEgfrT0nxuGC")
                .unwrap()
        );
        let data = fixture(include_str!("../tests/fixtures/usdt_wallet_data.json"));
        assert_eq!(stack_number(data.first()).unwrap(), 0);
        assert_eq!(stack_address(data.get(1)).unwrap(), owner);
        assert_eq!(stack_address(data.get(2)).unwrap(), master);
    }

    /// TON Center's answer for the Telegram wallet of BIP-39's test phrase, whose key was changed.
    fn telegram_account() -> Account {
        serde_json::from_str(include_str!("../tests/fixtures/telegram_wallet_account.json"))
            .unwrap()
    }

    fn key_bytes(text: &str) -> [u8; 32] {
        hex::decode(text).unwrap().try_into().unwrap()
    }

    #[test]
    fn a_real_telegram_wallet_gives_its_sequence_to_its_present_key_alone() {
        let present = key_bytes("661108dcf3ef873b05d89c0d1193e5cd89e95326519b783f5f45b16a66e6647a");
        let of_phrase =
            key_bytes("7952e94118f34607c75e23258dd9220d66ccac5a3ee074125c25068e8107bfbf");
        let account = telegram_account();
        let address = ton_wallet(&of_phrase, Version::Telegram).address;
        assert!(account.has_changed_key(&address));
        assert_eq!(account.sequence(&present, Version::Telegram).unwrap(), (3, false));
        let error = account.sequence(&of_phrase, Version::Telegram).unwrap_err();
        assert!(
            matches!(error, TonError::Invalid(message) if message.contains("new signing key")),
            "{error:?}"
        );
        let error = account.sequence(&present, Version::V3r2).unwrap_err();
        assert!(matches!(error, TonError::Invalid(message) if message.contains("V3R2")));
    }

    #[test]
    fn a_later_revision_of_the_telegram_wallet_still_gives_its_sequence() {
        let account = |wallet_id: i32| {
            let mut data = CellBuilder::new();
            data.store_u8(8, 1).unwrap().store_u32(32, 9).unwrap();
            data.store_i32(32, wallet_id).unwrap().store_slice(&[7; 32]).unwrap();
            data.store_bit(true).unwrap();
            let data = STANDARD.encode(data.build().unwrap().to_boc(true).unwrap());
            Account { data, ..telegram_account() }
        };
        let sequence = account(0x7fff_7f11).sequence(&[7; 32], Version::Telegram);
        assert_eq!(sequence.unwrap(), (9, false));
        let error = account(0x7fff_7ffd).sequence(&[7; 32], Version::Telegram).unwrap_err();
        assert!(matches!(error, TonError::Invalid(message) if message.contains("does not match")));
    }

    #[test]
    fn the_owner_argument_is_one_address_in_a_slice() {
        let owner = TonAddress::from_base64_url("UQCh41gQP1A4I0lnAn6yAfitDAIYpXG6UFIXqeSz1TVxNOJ_")
            .unwrap();
        let cell =
            Cell::from_boc(&STANDARD.decode(address_slice(&owner).unwrap()).unwrap()).unwrap();
        assert_eq!(cell.bit_len(), 267);
        assert_eq!(cell.parser().load_address().unwrap(), owner);
    }

    #[test]
    fn an_anycast_bit_never_shifts_the_account_that_is_read() {
        // `addr_std$10`, the anycast bit, workchain 0, and a hash, with no rewrite prefix.
        let mut builder = CellBuilder::new();
        builder.store_u8(2, 0b10).unwrap().store_bit(true).unwrap();
        builder.store_u8(8, 0).unwrap().store_slice(&[0x42; 32]).unwrap();
        let boc = builder.build().unwrap().to_boc(false).unwrap();
        let entry = json!(["cell", {"bytes": STANDARD.encode(boc)}]);
        stack_address(Some(&entry)).unwrap_err();

        // With one, five bits of depth and that many of the account's first bits.
        let mut builder = CellBuilder::new();
        builder.store_u8(2, 0b10).unwrap().store_bit(true).unwrap();
        builder.store_u8(5, 8).unwrap().store_u8(8, 0x7f).unwrap();
        builder.store_u8(8, 0).unwrap().store_slice(&[0x42; 32]).unwrap();
        let boc = builder.build().unwrap().to_boc(false).unwrap();
        let entry = json!(["cell", {"bytes": STANDARD.encode(boc)}]);
        let mut rewritten = [0x42; 32];
        rewritten[0] = 0x7f;
        assert_eq!(stack_address(Some(&entry)).unwrap(), TonAddress::new(0, rewritten.into()));
    }

    #[test]
    fn only_a_num_entry_in_non_negative_hex_reads_as_a_number() {
        for text in ["-0x1", "12", "0xzz"] {
            stack_number(Some(&json!(["num", text]))).unwrap_err();
        }
        assert_eq!(stack_number(Some(&json!(["num", "0xd2"]))).unwrap(), 210);
        stack_number(Some(&json!(["cell", "0x1"]))).unwrap_err();
    }

    #[tokio::test]
    async fn bug_a_page_of_the_largest_messages_the_network_allows_is_read() {
        // `size_limits_config` allows a message of 2^21 bits, and TON Center writes the body twice.
        let body = "A".repeat((1 << 21) / 6);
        let position = Position { lt: 9, hash: [0; 32] };
        let row = json!({
            "utime": 1,
            "data": body,
            "transaction_id": position,
            "in_msg": {"msg_data": {"body": body}},
        });
        let server = LoopbackHttp::start(move |request| {
            let call: Value = serde_json::from_str(&request.body).expect("a json request");
            let limit = call["params"]["limit"].as_u64().and_then(|limit| limit.try_into().ok());
            let page = vec![&row; limit.expect("the call limits its page")];
            ("200 OK", json!({"ok": true, "result": page}).to_string())
        })
        .await
        .expect("a loopback server");
        let http = HttpClient::new(None).expect("an http client");
        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        let pool = http_pool(CHAIN, Transport::HttpJsonrpc, Arc::clone(&clock), &[server.url()]);
        let spacing = Arc::new(Spacing::new(clock));
        let client = TonClient::new(Arc::new(PooledNode::new(pool, http, spacing)));

        let page = client.transactions(&TonAddress::NULL, &position).await;
        assert!(page.is_ok(), "the walk can never get past this page: {page:?}");
    }
}
