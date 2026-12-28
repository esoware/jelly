use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use jelly_core::{AddressControl, Clock, RawTx};
use jelly_net::NetError;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::config::MAX_DROPS;
use crate::error::{XrpError, is_missing_everywhere};
use crate::method::Method;
use crate::node::{NewestLedger, XrpNode, printable_code};
use crate::payload::{Payment, SendKind};
use crate::record::{ledger_index, transaction_hash};

const TARGET: &str = "jelly::xrp::client";
const LSF_REQUIRE_DEST_TAG: u32 = 0x0002_0000;
const LSF_DISALLOW_XRP: u32 = 0x0008_0000;
const LSF_DISABLE_MASTER: u32 = 0x0010_0000;
const LSF_DEPOSIT_AUTH: u32 = 0x0100_0000;
const REFERENCE_FEE_DROPS: u64 = 10;
const DELETION_SEQUENCE_GAP: u32 = 256;
// Up-to-date servers behind one address can be this far apart.
const MAX_LEDGER_LAG: u64 = 2;
// AccountDelete's 1000-object limit, in pages of at most 400 that count filtered-out objects.
const OBJECT_PAGE_LIMITS: [u32; 3] = [400, 400, 200];
const HISTORY_PAGE_LIMIT: u32 = 200;
// rippled raises a lower limit to this.
const MIN_HISTORY_PAGE_LIMIT: u32 = 10;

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
    /// The last ledger in which a transaction changed the account.
    #[serde(rename = "PreviousTxnLgrSeq")]
    pub(crate) previous_ledger: Option<u32>,
    #[serde(rename = "FirstNFTokenSequence")]
    first_nftoken_sequence: Option<u32>,
    #[serde(rename = "MintedNFTokens")]
    minted_nftokens: Option<u32>,
    #[serde(rename = "BurnedNFTokens")]
    burned_nftokens: Option<u32>,
    regular_key: Option<String>,
    /// Pays this account's own reserve.
    sponsor: Option<String>,
    #[serde(default)]
    sponsored_owner_count: u32,
    sponsoring_owner_count: Option<u32>,
    sponsoring_account_count: Option<u32>,
    #[serde(rename = "signer_lists", default)]
    signer_lists: Vec<SignerList>,
    /// rippled sets at most one of the three, on an account no key controls.
    #[serde(rename = "AMMID", alias = "VaultID", alias = "LoanBrokerID")]
    pseudo_account_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct SignerList {
    signer_quorum: u32,
    signer_entries: Vec<SignerEntry>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct SignerEntry {
    signer_entry: Signer,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Signer {
    account: String,
    signer_weight: u32,
}

impl SignerList {
    fn is_met_by_others(&self, is_own: impl Fn(&str) -> bool) -> bool {
        let signers = self.signer_entries.iter().map(|entry| &entry.signer_entry);
        let others = signers.filter(|signer| !is_own(&signer.account));
        let weight: u64 = others.map(|signer| u64::from(signer.signer_weight)).sum();
        weight > 0 && weight >= u64::from(self.signer_quorum)
    }
}

impl AccountRoot {
    pub(crate) const fn has_disabled_master_key(&self) -> bool {
        self.flags & LSF_DISABLE_MASTER != 0
    }

    /// `is_own` names the accounts whose keys the wallet holds.
    pub(crate) fn control(&self, is_own: impl Fn(&str) -> bool) -> AddressControl {
        if self.has_disabled_master_key() {
            AddressControl::Lost
        } else if self.regular_key.as_deref().is_some_and(|key| !is_own(key))
            || self.signer_lists.iter().any(|list| list.is_met_by_others(&is_own))
        {
            AddressControl::Shared
        } else {
            AddressControl::Sole
        }
    }

    pub(crate) const fn is_destination_tag_required(&self) -> bool {
        self.flags & LSF_REQUIRE_DEST_TAG != 0
    }

    /// The ledger delivers XRP to it all the same and leaves this to wallets.
    pub(crate) const fn is_xrp_unwanted(&self) -> bool {
        self.flags & LSF_DISALLOW_XRP != 0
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

    pub(crate) fn sponsor(&self) -> Option<&str> {
        self.sponsor.as_deref()
    }

    pub(crate) fn has_sponsored_others(&self) -> bool {
        self.sponsoring_owner_count.unwrap_or(0) > 0
            || self.sponsoring_account_count.unwrap_or(0) > 0
    }

    /// <https://xls.xrpl.org/xls/XLS-0068-sponsored-fees-and-reserves.html>, section 3.4.5. The
    /// amendment is open for voting, and no account has its fields before it passes.
    pub(crate) fn reserve_drops(&self, ledger: &Ledger) -> Result<u64, XrpError> {
        let accounts = u64::from(self.sponsor.is_none())
            + u64::from(self.sponsoring_account_count.unwrap_or(0));
        let objects = (u64::from(self.owner_count)
            + u64::from(self.sponsoring_owner_count.unwrap_or(0)))
        .checked_sub(u64::from(self.sponsored_owner_count));
        objects
            .and_then(|objects| ledger.reserve_inc.checked_mul(objects))
            .zip(ledger.reserve_base.checked_mul(accounts))
            .and_then(|(for_objects, for_accounts)| for_objects.checked_add(for_accounts))
            .ok_or(XrpError::Protocol)
    }
}

#[derive(Debug)]
pub(crate) struct HistoryPage {
    pub(crate) rows: Vec<Value>,
    pub(crate) marker: Option<Value>,
    /// Later than the one asked for when no server keeps the ledgers before it.
    pub(crate) first_ledger: u32,
}

#[derive(Debug)]
pub(crate) enum TxLookup {
    Validated(Value),
    NotFound,
    Unvalidated,
}

/// What the validated ledgers a payment can land in say about it.
#[derive(Debug)]
pub(crate) enum Verdict {
    Applied(Value),
    NeverApplied,
    /// No server keeps them any more.
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Submission {
    Accepted,
    Unresolved,
}

impl Submission {
    fn classify(engine_result: &str, kind: SendKind) -> Self {
        // tec results apply and charge only the fee. A deletion is submitted with `fail_hard`,
        // under which the server drops it instead.
        // tefALREADY means rippled already holds this payment.
        let is_charged = engine_result.starts_with("tec") && matches!(kind, SendKind::Payment);
        if matches!(engine_result, "tesSUCCESS" | "terQUEUED" | "tefALREADY") || is_charged {
            Self::Accepted
        } else {
            Self::Unresolved
        }
    }
}

pub(crate) fn parse_drops(text: &str) -> Result<u64, XrpError> {
    if !text.bytes().all(|byte| byte.is_ascii_digit()) {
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

/// Whether a server's answer says what `method` asks for, so the pool can ask another. The range of
/// a history is judged apart.
pub(crate) fn is_readable(method: Method, params: &Value, result: &Value) -> bool {
    let is_of_account = || result["account"] == params["account"];
    match method {
        Method::ServerState => read_ledger(result).is_ok(),
        Method::AccountInfo => {
            let is_same = |root: AccountRoot| params["account"] == root.account.as_str();
            result["error"] == "actNotFound"
                || (result["validated"] == true
                    && decode(&result["account_data"]).is_ok_and(is_same))
        }
        Method::AccountObjects => {
            result["validated"] == true && is_of_account() && result["account_objects"].is_array()
        }
        Method::AccountTx => is_of_account() && result["transactions"].is_array(),
        Method::DepositAuthorized => result["deposit_authorized"].is_boolean(),
        Method::Fee => NetworkFee::read(result).is_ok(),
        Method::ServerInfo | Method::LedgerEntry | Method::Tx | Method::Submit => true,
    }
}

/// Version 1 of the API answers with the signer lists inside `account_data`.
fn account_params(address: &str, ledger: &Ledger) -> Value {
    json!({"account": address, "ledger_hash": ledger.hash, "strict": true, "signer_lists": true})
}

fn read_account(
    result: &Value,
    address: &str,
    ledger: &Ledger,
) -> Result<Option<AccountRoot>, XrpError> {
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

fn read_ledger(result: &Value) -> Result<Ledger, XrpError> {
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

impl NetworkFee {
    fn read(result: &Value) -> Result<Self, XrpError> {
        let minimum_drops = drops_at(result, "/drops/minimum_fee")?.max(REFERENCE_FEE_DROPS);
        let normal_drops = drops_at(result, "/drops/open_ledger_fee")?.max(minimum_drops);
        Ok(Self { normal_drops, minimum_drops })
    }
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
        read_ledger(&self.node.call(Method::ServerState, json!({})).await?)
    }

    /// A ledger older than a landed payment would give the next one the same sequence.
    pub(crate) async fn newest_ledger(&self, clock: &dyn Clock) -> Result<Ledger, XrpError> {
        let ledger = self.ledger().await?;
        let seq = u64::from(ledger.seq);
        let is_current = self.newest_ledger.admit(seq, ledger.close_time, clock.now_secs()?)
            || self.newest_ledger.seq().saturating_sub(seq) <= MAX_LEDGER_LAG;
        if !is_current || ledger.seq < self.reached_ledger.load(Ordering::Relaxed) {
            return Err(XrpError::Invalid("The XRP node is not up to date. Try again shortly."));
        }
        Ok(ledger)
    }

    pub(crate) async fn account(
        &self,
        address: &str,
        ledger: &Ledger,
    ) -> Result<Option<AccountRoot>, XrpError> {
        let result = self.node.call(Method::AccountInfo, account_params(address, ledger)).await?;
        read_account(&result, address, ledger)
    }

    /// As two servers have it at the same ledger, and `None` where there is only one to ask.
    pub(crate) async fn account_on_two(
        &self,
        address: &str,
        ledger: &Ledger,
    ) -> Result<Option<[Option<AccountRoot>; 2]>, XrpError> {
        let params = account_params(address, ledger);
        let Some([first, second]) = self.node.call_two(Method::AccountInfo, params).await? else {
            return Ok(None);
        };
        let read = |result: &Value| read_account(result, address, ledger);
        Ok(Some([read(&first)?, read(&second)?]))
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
        NetworkFee::read(&self.node.call(Method::Fee, json!({})).await?)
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
        if result["account"] != address {
            return Err(XrpError::Protocol);
        }
        let Some(Value::Array(rows)) = result.get_mut("transactions").map(Value::take) else {
            return Err(XrpError::Protocol);
        };
        let marker = result.get_mut("marker").map(Value::take).filter(|value| !value.is_null());
        let first_ledger = decode(&result["ledger_index_min"])?;
        Ok(HistoryPage { rows, marker, first_ledger })
    }

    /// Call once the last ledger the payment can land in is validated.
    pub(crate) async fn verdict(&self, payment: &Payment, hash: &str) -> Result<Verdict, XrpError> {
        let mut first_ledger = payment.first_ledger;
        loop {
            let listed = self.history(&payment.from, first_ledger, payment.last_ledger, None).await;
            let page = match listed {
                Err(XrpError::Net(error)) if is_missing_everywhere(&error) => {
                    return Ok(Verdict::Unknown);
                }
                listed => listed?,
            };
            let reached_ledger = page.rows.last().map(ledger_index).transpose()?;
            for row in page.rows {
                if transaction_hash(&row)?.eq_ignore_ascii_case(hash) {
                    return Ok(Verdict::Applied(row));
                }
            }
            if page.first_ledger > first_ledger {
                return Ok(Verdict::Unknown);
            }
            if page.marker.is_none() {
                return Ok(Verdict::NeverApplied);
            }
            // Resuming from a marker can skip a row, as `Cursor::mark_read` explains.
            first_ledger = reached_ledger
                .filter(|reached| (first_ledger + 1..=payment.last_ledger).contains(reached))
                .ok_or(XrpError::Protocol)?;
        }
    }

    pub(crate) async fn tx(&self, hash: &str) -> Result<TxLookup, XrpError> {
        let params = json!({"transaction": hash, "binary": false});
        let result = self.node.call(Method::Tx, params).await?;
        if result["validated"] == true {
            if result["hash"].as_str().is_none_or(|found| !found.eq_ignore_ascii_case(hash)) {
                return Err(XrpError::Protocol);
            }
            return Ok(TxLookup::Validated(result));
        }
        if result["error"] == "txnNotFound" {
            return Ok(TxLookup::NotFound);
        }
        Ok(TxLookup::Unvalidated)
    }

    pub(crate) async fn submit(&self, raw: &RawTx, kind: SendKind) -> Result<Submission, XrpError> {
        // A failed deletion burns the owner reserve once it is passed on.
        let should_fail_hard = matches!(kind, SendKind::AccountDelete);
        let blob = hex::encode_upper(raw.as_bytes());
        let result = self.node.broadcast(&blob, should_fail_hard).await?;
        let engine_result = result["engine_result"].as_str().ok_or(XrpError::Protocol)?;
        let submission = Submission::classify(engine_result, kind);
        if submission == Submission::Unresolved {
            // Often no failure. A payment sent again has `tefPAST_SEQ` once it applied.
            let engine_result = printable_code(engine_result);
            tracing::info!(target: TARGET, engine_result, "the XRP submission is unresolved");
        }
        Ok(submission)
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
    fn an_account_is_shared_by_signers_who_need_nobody_else() {
        const OWN: &str = "rfxdLwsZnoespnTDDb1Xhvbc8EFNdztaoq";
        const OTHER: &str = "rU893viamSnsfP3zjzM2KPxjqZjXSXK6VF";
        const THIRD: &str = "rvYAfWj5gh67oV6fW32ZzP3Aw4Eubs59B";
        for (quorum, signers, expected) in [
            (1, &[(OTHER, 1)][..], AddressControl::Shared),
            (2, &[(OTHER, 1), (THIRD, 1)], AddressControl::Shared),
            (2, &[(OTHER, 1), (OWN, 1)], AddressControl::Sole),
            (1, &[(OWN, 1)], AddressControl::Sole),
        ] {
            let entries: Vec<Value> = signers
                .iter()
                .map(|(account, weight)| {
                    json!({"SignerEntry": {"Account": account, "SignerWeight": weight}})
                })
                .collect();
            let listed = json!({"signer_lists": [{"LedgerEntryType": "SignerList",
                "SignerQuorum": quorum, "SignerEntries": entries}]});
            let control = account(&listed).control(|address| address == OWN);
            assert_eq!(control, expected, "{listed}");
        }
        let asked = account_params(OWN, &ledger());
        assert_eq!(asked["signer_lists"], true, "an account without the question has no list");
    }

    #[test]
    fn an_account_is_shared_by_a_regular_key_the_wallet_does_not_hold() {
        const OTHER: &str = "rU893viamSnsfP3zjzM2KPxjqZjXSXK6VF";
        for (fields, is_own, expected) in [
            (json!({}), false, AddressControl::Sole),
            (json!({"RegularKey":OTHER}), false, AddressControl::Shared),
            (json!({"RegularKey":OTHER}), true, AddressControl::Sole),
            (json!({"Flags":LSF_DISABLE_MASTER}), false, AddressControl::Lost),
            (json!({"RegularKey":OTHER,"Flags":LSF_DISABLE_MASTER}), true, AddressControl::Lost),
        ] {
            assert_eq!(account(&fields).control(|_| is_own), expected, "{fields} {is_own}");
        }
    }

    #[test]
    fn an_account_is_too_new_to_delete_near_the_nfts_it_minted() {
        let minter = json!({"FirstNFTokenSequence": 89_999_000, "MintedNFTokens": 744});
        assert!(account(&minter).is_too_new_to_delete(&ledger()));
        let older = json!({"FirstNFTokenSequence": 89_999_000, "MintedNFTokens": 743});
        assert!(!account(&older).is_too_new_to_delete(&ledger()));
    }

    #[test]
    fn sponsorships_move_reserves_between_accounts() {
        // The account of XLS-68's section 3.4.2, whose reserve is four objects and one account.
        let sponsored = account(&json!({"Balance": "100000000", "OwnerCount": 5,
            "Sponsor": "rpovzf6QeFY2WWHZqQJJcTNGC7Wtv3ev95", "SponsoredOwnerCount": 2,
            "SponsoringOwnerCount": 1, "SponsoringAccountCount": 1}));
        assert_eq!(sponsored.reserve_drops(&ledger()).unwrap(), 1_800_000);
        let ordinary = account(&json!({"OwnerCount": 5}));
        assert_eq!(ordinary.reserve_drops(&ledger()).unwrap(), 2_000_000);
        // No ledger counts more sponsored objects than objects.
        let impossible = account(&json!({"OwnerCount": 1, "SponsoredOwnerCount": 2}));
        impossible.reserve_drops(&ledger()).unwrap_err();
    }

    #[test]
    fn a_submission_applied_queued_or_already_held_is_accepted_and_any_other_is_unresolved() {
        for engine_result in ["tesSUCCESS", "tecHAS_OBLIGATIONS", "terQUEUED", "tefALREADY"] {
            assert_eq!(
                Submission::classify(engine_result, SendKind::Payment),
                Submission::Accepted,
                "{engine_result}"
            );
        }
        for engine_result in ["telINSUF_FEE_P", "terPRE_SEQ", "tefPAST_SEQ"] {
            assert_eq!(
                Submission::classify(engine_result, SendKind::Payment),
                Submission::Unresolved,
                "{engine_result}"
            );
        }
        for (engine_result, expected) in
            [("tesSUCCESS", Submission::Accepted), ("tecHAS_OBLIGATIONS", Submission::Unresolved)]
        {
            assert_eq!(Submission::classify(engine_result, SendKind::AccountDelete), expected);
        }
    }
}
