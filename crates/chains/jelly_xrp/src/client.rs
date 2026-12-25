use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use jelly_core::Clock;
use jelly_net::NetError;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::config::MAX_DROPS;
use crate::error::XrpError;
use crate::method::Method;
use crate::node::{NewestLedger, XrpNode, covers_range};
use crate::payload::Payment;
use crate::record::{ledger_index, transaction_hash};

const LSF_REQUIRE_DEST_TAG: u32 = 0x0002_0000;
const LSF_DISABLE_MASTER: u32 = 0x0010_0000;
const LSF_DEPOSIT_AUTH: u32 = 0x0100_0000;
const REFERENCE_FEE_DROPS: u64 = 10;
const DELETION_SEQUENCE_GAP: u32 = 256;
// The servers behind one address can be this far apart while all of them are current.
const MAX_LEDGER_LAG: u64 = 2;
// rippled won't delete an account that owns over 1000 objects. A page holds at most 400 and counts
// the objects its filter leaves out.
const OBJECT_PAGE_LIMITS: [u32; 3] = [400, 400, 200];
const HISTORY_PAGE_LIMIT: u32 = 200;
// rippled raises a lower limit to this.
const MIN_HISTORY_PAGE_LIMIT: u32 = 10;

pub(crate) const NODE_BEHIND: XrpError =
    XrpError::Invalid("The XRP node is not up to date. Try again shortly.");

#[derive(Debug)]
pub(crate) struct XrpClient {
    node: Arc<dyn XrpNode>,
    newest_ledger: NewestLedger,
    reached_ledger: AtomicU32,
    history_page_limit: AtomicU32,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct NetworkFee {
    pub(crate) normal_drops: u64,
    pub(crate) minimum_drops: u64,
}

#[derive(Debug, Deserialize)]
pub(crate) struct Ledger {
    pub(crate) seq: u32,
    hash: String,
    pub(crate) reserve_base: u64,
    pub(crate) reserve_inc: u64,
    pub(crate) close_time: i64,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct AccountRoot {
    account: String,
    balance: String,
    pub(crate) sequence: u32,
    owner_count: u32,
    flags: u32,
    #[serde(rename = "FirstNFTokenSequence")]
    first_nftoken_sequence: Option<u32>,
    #[serde(rename = "MintedNFTokens")]
    minted_nftokens: Option<u32>,
    #[serde(rename = "BurnedNFTokens")]
    burned_nftokens: Option<u32>,
    /// rippled sets at most one of the three, on an account no key controls.
    #[serde(rename = "AMMID", alias = "VaultID", alias = "LoanBrokerID")]
    pseudo_account_id: Option<String>,
}

impl AccountRoot {
    pub(crate) const fn has_disabled_master_key(&self) -> bool {
        self.flags & LSF_DISABLE_MASTER != 0
    }

    pub(crate) const fn is_destination_tag_required(&self) -> bool {
        self.flags & LSF_REQUIRE_DEST_TAG != 0
    }

    pub(crate) const fn is_deposit_auth_required(&self) -> bool {
        self.flags & LSF_DEPOSIT_AUTH != 0
    }

    pub(crate) const fn is_pseudo_account(&self) -> bool {
        self.pseudo_account_id.is_some()
    }

    /// An NFT someone else holds is in no object list of its issuer.
    pub(crate) fn has_unburned_nfts(&self) -> bool {
        self.minted_nftokens.unwrap_or(0) != self.burned_nftokens.unwrap_or(0)
    }

    /// rippled fails `AccountDelete` with `tecTOO_SOON` while the Sequence, or
    /// `FirstNFTokenSequence` plus `MintedNFTokens`, is within [`DELETION_SEQUENCE_GAP`] ledgers of
    /// the ledger that applies it. That ledger follows `ledger`, so this errs toward refusing.
    pub(crate) fn is_too_new_to_delete(&self, ledger: &Ledger) -> bool {
        let nft_sequence = u64::from(self.first_nftoken_sequence.unwrap_or(0))
            + u64::from(self.minted_nftokens.unwrap_or(0));
        u64::from(self.sequence).max(nft_sequence) + u64::from(DELETION_SEQUENCE_GAP)
            >= u64::from(ledger.seq)
    }

    pub(crate) fn balance_drops(&self) -> Result<u64, XrpError> {
        parse_drops(&self.balance)
    }

    pub(crate) fn reserve_drops(&self, ledger: &Ledger) -> Result<u64, XrpError> {
        ledger
            .reserve_inc
            .checked_mul(u64::from(self.owner_count))
            .and_then(|increment| ledger.reserve_base.checked_add(increment))
            .ok_or(XrpError::Protocol)
    }
}

#[derive(Debug)]
pub(crate) struct HistoryPage {
    pub(crate) rows: Vec<Value>,
    pub(crate) marker: Option<Value>,
}

#[derive(Debug)]
pub(crate) enum TxLookup {
    Validated(Value),
    NotFound { has_searched_all: bool },
    Unvalidated,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Submission {
    Accepted,
    Unresolved,
}

impl Submission {
    fn classify(engine_result: &str) -> Self {
        // tec results apply and charge only the fee.
        // tefALREADY means rippled already holds this payment.
        if matches!(engine_result, "tesSUCCESS" | "terQUEUED" | "tefALREADY")
            || engine_result.starts_with("tec")
        {
            Self::Accepted
        } else {
            Self::Unresolved
        }
    }
}

pub(crate) fn parse_drops(text: &str) -> Result<u64, XrpError> {
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(XrpError::Protocol);
    }
    let amount = text.parse::<u64>().map_err(|_| XrpError::Protocol)?;
    if amount > MAX_DROPS {
        return Err(XrpError::Protocol);
    }
    Ok(amount)
}

fn decode<T: DeserializeOwned>(value: &Value) -> Result<T, XrpError> {
    T::deserialize(value).map_err(|_| XrpError::Protocol)
}

fn drops_at(result: &Value, pointer: &str) -> Result<u64, XrpError> {
    parse_drops(result.pointer(pointer).and_then(Value::as_str).ok_or(XrpError::Protocol)?)
}

impl XrpClient {
    pub(crate) fn new(node: Arc<dyn XrpNode>) -> Self {
        Self {
            node,
            newest_ledger: NewestLedger::default(),
            reached_ledger: AtomicU32::new(0),
            history_page_limit: AtomicU32::new(HISTORY_PAGE_LIMIT),
        }
    }

    pub(crate) fn mark_reached(&self, seq: u32) {
        self.reached_ledger.fetch_max(seq, Ordering::Relaxed);
    }

    pub(crate) async fn ledger(&self) -> Result<Ledger, XrpError> {
        let result = self.node.call(Method::ServerState, json!({})).await?;
        let ledger: Ledger =
            decode(result.pointer("/state/validated_ledger").ok_or(XrpError::Protocol)?)?;
        if ledger.seq == 0
            || ledger.reserve_base == 0
            || ledger.reserve_base > MAX_DROPS
            || ledger.reserve_inc > MAX_DROPS
            || ledger.hash.len() != 64
        {
            return Err(XrpError::Protocol);
        }
        Ok(ledger)
    }

    /// Refuses one that lacks a payment the wallet saw land, since the next payment would get the
    /// same sequence.
    pub(crate) async fn newest_ledger(&self, clock: &dyn Clock) -> Result<Ledger, XrpError> {
        let ledger = self.ledger().await?;
        let seq = u64::from(ledger.seq);
        let is_current = self.newest_ledger.admit(seq, ledger.close_time, clock.now_secs()?)
            || self.newest_ledger.seq().saturating_sub(seq) <= MAX_LEDGER_LAG;
        if !is_current || ledger.seq < self.reached_ledger.load(Ordering::Relaxed) {
            return Err(NODE_BEHIND);
        }
        Ok(ledger)
    }

    pub(crate) async fn account(
        &self,
        address: &str,
        ledger: &Ledger,
    ) -> Result<Option<AccountRoot>, XrpError> {
        let result = self
            .node
            .call(
                Method::AccountInfo,
                json!({"account": address, "ledger_hash": ledger.hash, "strict": true}),
            )
            .await?;
        if result["error"] == "actNotFound" {
            return Ok(None);
        }
        if result["validated"] != true {
            return Err(XrpError::Protocol);
        }
        let account: AccountRoot = decode(&result["account_data"])?;
        if account.account != address
            || account.sequence == 0
            || result["ledger_index"] != u64::from(ledger.seq)
        {
            return Err(XrpError::Protocol);
        }
        Ok(Some(account))
    }

    pub(crate) async fn is_deposit_authorized(
        &self,
        from: &str,
        recipient: &AccountRoot,
        ledger: &Ledger,
    ) -> Result<bool, XrpError> {
        let params = json!({
            "source_account": from, "destination_account": recipient.account,
            "ledger_hash": ledger.hash,
        });
        let authorization = self.node.call(Method::DepositAuthorized, params).await?;
        Ok(authorization["deposit_authorized"] == true)
    }

    pub(crate) async fn has_deletion_blockers(
        &self,
        address: &str,
        ledger: &Ledger,
    ) -> Result<bool, XrpError> {
        let mut marker: Option<Value> = None;
        for limit in OBJECT_PAGE_LIMITS {
            let mut params = json!({
                "account": address, "ledger_hash": ledger.hash,
                "deletion_blockers_only": true, "limit": limit,
            });
            if let Some(marker) = marker.take() {
                params["marker"] = marker;
            }
            let mut result = self.node.call(Method::AccountObjects, params).await?;
            if result["validated"] != true || result["account"] != address {
                return Err(XrpError::Protocol);
            }
            let objects = result["account_objects"].as_array().ok_or(XrpError::Protocol)?;
            if !objects.is_empty() {
                return Ok(true);
            }
            marker = result.get_mut("marker").map(Value::take).filter(|value| !value.is_null());
            if marker.is_none() {
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub(crate) async fn network_fee(&self) -> Result<NetworkFee, XrpError> {
        let result = self.node.call(Method::Fee, json!({})).await?;
        let minimum_drops = drops_at(&result, "/drops/minimum_fee")?.max(REFERENCE_FEE_DROPS);
        let normal_drops = drops_at(&result, "/drops/open_ledger_fee")?.max(minimum_drops);
        Ok(NetworkFee { normal_drops, minimum_drops })
    }

    pub(crate) async fn history(
        &self,
        address: &str,
        first_ledger: u32,
        last_ledger: u32,
        marker: Option<&Value>,
    ) -> Result<HistoryPage, XrpError> {
        let mut params = json!({
            "account": address, "ledger_index_min": first_ledger,
            "ledger_index_max": last_ledger, "forward": true, "binary": false,
        });
        if let Some(marker) = marker {
            params["marker"] = marker.clone();
        }
        let mut result = loop {
            let limit = self.history_page_limit.load(Ordering::Relaxed);
            params["limit"] = limit.into();
            match self.node.call(Method::AccountTx, params.clone()).await {
                Err(XrpError::Net(NetError::TooLarge { .. })) if limit > MIN_HISTORY_PAGE_LIMIT => {
                    let narrower = (limit / 4).max(MIN_HISTORY_PAGE_LIMIT);
                    self.history_page_limit.store(narrower, Ordering::Relaxed);
                }
                answered => {
                    let answered = answered?;
                    let wider = (limit * 2).min(HISTORY_PAGE_LIMIT);
                    self.history_page_limit.store(wider, Ordering::Relaxed);
                    break answered;
                }
            }
        };
        if !covers_range(&params, &result) || result["account"] != address {
            return Err(XrpError::Protocol);
        }
        let Some(Value::Array(rows)) = result.get_mut("transactions").map(Value::take) else {
            return Err(XrpError::Protocol);
        };
        let marker = result.get_mut("marker").map(Value::take).filter(|value| !value.is_null());
        Ok(HistoryPage { rows, marker })
    }

    /// The payment's row, or `None` once a server that holds every ledger it could be in has listed
    /// them without it.
    pub(crate) async fn applied_row(
        &self,
        payment: &Payment,
        hash: &str,
    ) -> Result<Option<Value>, XrpError> {
        let mut first_ledger = payment.first_ledger;
        loop {
            let page = self.history(&payment.from, first_ledger, payment.last_ledger, None).await?;
            let reached_ledger = page.rows.last().map(ledger_index).transpose()?;
            for row in page.rows {
                if transaction_hash(&row)?.eq_ignore_ascii_case(hash) {
                    return Ok(Some(row));
                }
            }
            if page.marker.is_none() {
                return Ok(None);
            }
            // Resuming from a marker can skip a row, as `Cursor::mark_read` explains.
            first_ledger = reached_ledger
                .filter(|reached| (first_ledger + 1..=payment.last_ledger).contains(reached))
                .ok_or(XrpError::Protocol)?;
        }
    }

    /// rippled's `searched_all` covers only `first_ledger..=last_ledger`.
    pub(crate) async fn tx(
        &self,
        hash: &str,
        first_ledger: u32,
        last_ledger: u32,
    ) -> Result<TxLookup, XrpError> {
        let params = json!({
            "transaction": hash,
            "binary": false,
            "min_ledger": first_ledger,
            "max_ledger": last_ledger,
        });
        let result = self.node.call(Method::Tx, params).await?;
        if result["validated"] == true {
            if result["hash"].as_str().is_none_or(|found| !found.eq_ignore_ascii_case(hash)) {
                return Err(XrpError::Protocol);
            }
            return Ok(TxLookup::Validated(result));
        }
        if result["error"] == "txnNotFound" {
            return Ok(TxLookup::NotFound { has_searched_all: result["searched_all"] == true });
        }
        Ok(TxLookup::Unvalidated)
    }

    pub(crate) async fn submit(&self, blob: &str) -> Result<Submission, XrpError> {
        let result = self.node.broadcast(blob).await?;
        let engine_result = result["engine_result"].as_str().ok_or(XrpError::Protocol)?;
        Ok(Submission::classify(engine_result))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ledger() -> Ledger {
        Ledger {
            seq: 90_000_000,
            hash: "AB".repeat(32),
            reserve_base: 1_000_000,
            reserve_inc: 200_000,
            close_time: 0,
        }
    }

    fn account(fields: &Value) -> AccountRoot {
        let mut root = json!({"Account":"rfxdLwsZnoespnTDDb1Xhvbc8EFNdztaoq","Balance":"10000000",
            "Sequence":7,"OwnerCount":0,"Flags":0});
        root.as_object_mut().unwrap().extend(fields.as_object().unwrap().clone());
        decode(&root).unwrap()
    }

    #[test]
    fn an_account_is_too_new_to_delete_near_its_sequence_or_the_nfts_it_minted() {
        assert!(!account(&json!({})).is_too_new_to_delete(&ledger()));
        assert!(account(&json!({"Sequence": 89_999_744})).is_too_new_to_delete(&ledger()));
        assert!(!account(&json!({"Sequence": 89_999_743})).is_too_new_to_delete(&ledger()));
        let minter = json!({"FirstNFTokenSequence": 89_999_000, "MintedNFTokens": 744});
        assert!(account(&minter).is_too_new_to_delete(&ledger()));
        let older = json!({"FirstNFTokenSequence": 89_999_000, "MintedNFTokens": 743});
        assert!(!account(&older).is_too_new_to_delete(&ledger()));
    }

    #[test]
    fn a_submission_applied_queued_or_already_held_is_accepted_and_any_other_is_unresolved() {
        for engine_result in ["tesSUCCESS", "tecHAS_OBLIGATIONS", "terQUEUED", "tefALREADY"] {
            assert_eq!(
                Submission::classify(engine_result),
                Submission::Accepted,
                "{engine_result}"
            );
        }
        for engine_result in ["telINSUF_FEE_P", "terPRE_SEQ", "tefPAST_SEQ"] {
            assert_eq!(
                Submission::classify(engine_result),
                Submission::Unresolved,
                "{engine_result}"
            );
        }
    }
}
