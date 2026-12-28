use std::iter;
use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use jelly_core::{AddressControl, AssetId, EndpointLabel, FailureKind};
use jelly_net::{NetError, WsSubscription};
use solana_message::VersionedMessage;
use solana_pubkey::Pubkey;
use solana_signature::Signature;
use solana_system_interface::program::ID as SYSTEM_PROGRAM;
use solana_transaction::versioned::VersionedTransaction;

use crate::broadcast::{Attempt, BroadcastReply};
use crate::config::{NATIVE, SolanaConfig};
use crate::cursor::{PageRequest, SignaturePage};
use crate::error::SolanaError;
use crate::method::Method;
use crate::node::{Answered, RpcCall, SolanaNode};
use crate::pending::{Listing, Tracked};
use crate::route::{Leg, Route};
use crate::rpc::{
    AccountQuery, BlockhashInfo, Commitment, Contextual, DataSlice, Encoding, EpochInfo, PageQuery,
    PrioritizationFee, RawAccount, SendQuery, SignatureRow, SignatureStatus, SimulateQuery,
    Simulation, StatusQuery, TransactionRow, TxQuery,
};
use crate::token::{Destination, SolanaToken, has_permanent_delegate};

const TARGET: &str = "jelly::solana::client";
const MAX_STATUS_SIGNATURES: usize = 256;

/// Mainnet has never rolled back a `confirmed` block.
const READ_COMMITMENT: Commitment = Commitment::Confirmed;

/// History is stored for good, so it waits for rooted blocks.
const HISTORY_COMMITMENT: Commitment = Commitment::Finalized;

const ACCOUNT_QUERY: AccountQuery = AccountQuery {
    encoding: Encoding::Base64,
    commitment: READ_COMMITMENT,
    min_context_slot: None,
    data_slice: None,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Source {
    Any,
    /// Public nodes with the whole ledger rate limit hard, so ask one only where a pruned node
    /// can't answer.
    Archive,
}

/// Skipped slots make these diverge. Blockhash expiry counts block height, never slots.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Tip {
    pub(crate) slot: u64,
    pub(crate) block_height: u64,
}

impl Tip {
    /// A slot no earlier than the first block past `block_height`, once the tip is past it. A slot
    /// holds at most one block.
    pub(crate) fn slot_past(self, block_height: u64) -> Option<u64> {
        let blocks_past = self.block_height.checked_sub(block_height).filter(|past| *past > 0)?;
        Some(self.slot.saturating_sub(blocks_past - 1))
    }
}

/// A node behind the tip has no status for a later block. The nodes behind one endpoint don't all
/// have the same tip, so only the slot of the answer itself says what its silence covers.
#[derive(Debug, Clone)]
pub(crate) struct StatusReading {
    pub(crate) status: Option<SignatureStatus>,
    pub(crate) slot: u64,
    pub(crate) endpoint: EndpointLabel,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct TokenHolding {
    pub(crate) token: SolanaToken,
    pub(crate) balance: Option<u64>,
}

#[derive(Debug, Clone)]
pub(crate) struct Holdings {
    pub(crate) lamports: u64,
    pub(crate) control: AddressControl,
    /// That said both.
    pub(crate) endpoint: EndpointLabel,
    pub(crate) tokens: Vec<TokenHolding>,
    /// In accounts that aren't the associated one.
    pub(crate) others: Vec<OtherHolding>,
}

#[derive(Debug, Clone)]
pub(crate) struct OtherHolding {
    pub(crate) token: SolanaToken,
    pub(crate) account: String,
    pub(crate) balance: Option<u64>,
}

impl Holdings {
    pub(crate) fn total(&self, holding: &TokenHolding) -> u64 {
        let others = self.others.iter().filter(|other| other.token == holding.token);
        others.fold(holding.balance.unwrap_or(0), |total, other| {
            total.saturating_add(other.balance.unwrap_or(0))
        })
    }
}

/// `spendable` is the sent asset's, so a native send's is its `lamports`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Balances {
    pub(crate) lamports: u64,
    pub(crate) spendable: u64,
}

#[derive(Debug, Clone)]
pub(crate) struct BuildReads {
    pub(crate) blockhash: BlockhashInfo,
    pub(crate) lamports: u64,
    /// Less what the sends the balances don't show yet will take.
    pub(crate) available: Balances,
    pub(crate) recipient_program: Option<Pubkey>,
    pub(crate) recipient_data_bytes: u32,
    pub(crate) destination: Option<Destination>,
    pub(crate) has_permanent_delegate: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Simulated {
    /// With what it used, so far as the node says.
    Ran {
        units: Option<u64>,
        loaded_data_bytes: Option<u32>,
    },
    Failed,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct OptionalReads {
    /// The minimum for an account without data.
    pub(crate) rent_lamports: Option<u64>,
    pub(crate) fee_samples: Vec<PrioritizationFee>,
}

#[derive(Debug)]
pub(crate) struct SolanaClient {
    node: Arc<dyn SolanaNode>,
    batch_size: usize,
}

impl SolanaClient {
    pub(crate) const fn new(node: Arc<dyn SolanaNode>, config: &SolanaConfig) -> Self {
        Self { node, batch_size: config.max_batch as usize }
    }

    pub(crate) const fn batch_size(&self) -> usize {
        self.batch_size
    }

    pub(crate) fn owners_per_batch(&self, tokens: &[SolanaToken]) -> usize {
        (self.batch_size / (tokens.len() + 1)).max(1)
    }

    pub(crate) async fn tip(&self, least_slot: u64) -> Result<Tip, SolanaError> {
        self.tip_from(&RpcCall::epoch_info(READ_COMMITMENT, least_slot)).await
    }

    pub(crate) async fn finalized_tip(
        &self,
        least_slot: u64,
        but: Option<&EndpointLabel>,
    ) -> Result<Tip, SolanaError> {
        self.tip_from(&RpcCall::epoch_info(HISTORY_COMMITMENT, least_slot).but(but)).await
    }

    async fn tip_from(&self, call: &RpcCall) -> Result<Tip, SolanaError> {
        let info: EpochInfo = self.node.call(call).await?.decode(Method::GetEpochInfo)?;
        Ok(Tip { slot: info.absolute_slot, block_height: info.block_height })
    }

    /// Reads token accounts by address, because public endpoints refuse
    /// `getTokenAccountsByOwner` without a key.
    pub(crate) async fn holdings(
        &self,
        owners: &[Pubkey],
        tokens: &[SolanaToken],
        least_slot: u64,
    ) -> Result<Vec<Holdings>, SolanaError> {
        let reads: Vec<(&Pubkey, Option<SolanaToken>)> = owners
            .iter()
            .flat_map(|owner| {
                iter::once(None)
                    .chain(tokens.iter().copied().map(Some))
                    .map(move |token| (owner, token))
            })
            .collect();
        let mut holdings: Vec<Holdings> = Vec::with_capacity(owners.len());
        for reads in reads.chunks(self.batch_size) {
            let calls: Vec<RpcCall> = reads
                .iter()
                .map(|(owner, token)| match token {
                    None => wallet_call(owner, least_slot),
                    Some(token) => {
                        account_call_at(&token.account_of(owner).to_string(), least_slot)
                    }
                })
                .collect();
            let answered = self.node.batch(&calls).await?;
            for (at, &(owner, token)) in reads.iter().enumerate() {
                let Some(token) = token else {
                    let wallet = account_at(&answered, at)?;
                    let tokens = Vec::with_capacity(tokens.len());
                    holdings.push(Holdings {
                        lamports: wallet.as_ref().map_or(0, |wallet| wallet.lamports),
                        control: control_of(wallet.as_ref()),
                        endpoint: answered.endpoint_at(at).clone(),
                        tokens,
                        others: Vec::new(),
                    });
                    continue;
                };
                let account = account_at(&answered, at)?;
                let balance = token.balance_of(owner, account.as_ref())?;
                let owned = holdings.last_mut().expect("an owner's coin is read first");
                owned.tokens.push(TokenHolding { token, balance });
            }
        }
        Ok(holdings)
    }

    /// `None` where nobody but `first` may be asked.
    pub(crate) async fn control_from_another(
        &self,
        owner: &Pubkey,
        least_slot: u64,
        first: &EndpointLabel,
    ) -> Result<Option<AddressControl>, SolanaError> {
        let answered = self.node.call(&wallet_call(owner, least_slot).but(Some(first))).await?;
        let wallet = account_at(&answered, 0)?;
        Ok((answered.endpoint() != first).then(|| control_of(wallet.as_ref())))
    }

    pub(crate) async fn other_holdings(
        &self,
        owner: &Pubkey,
        accounts: Vec<(SolanaToken, String)>,
        least_slot: u64,
    ) -> Result<Vec<OtherHolding>, SolanaError> {
        let mut holdings = Vec::with_capacity(accounts.len());
        for accounts in accounts.chunks(self.batch_size) {
            let calls: Vec<RpcCall> =
                accounts.iter().map(|(_, account)| account_call_at(account, least_slot)).collect();
            let answered = self.node.batch(&calls).await?;
            for (index, (token, account)) in accounts.iter().enumerate() {
                let balance = token.balance_in_other(owner, account_at(&answered, index)?.as_ref());
                holdings.push(OtherHolding { token: *token, account: account.clone(), balance });
            }
        }
        Ok(holdings)
    }

    pub(crate) async fn accounts(
        &self,
        addresses: &[Pubkey],
    ) -> Result<Vec<Option<RawAccount>>, SolanaError> {
        let mut accounts = Vec::with_capacity(addresses.len());
        for addresses in addresses.chunks(self.batch_size) {
            let calls: Vec<RpcCall> = addresses.iter().map(account_call).collect();
            let answered = self.node.batch(&calls).await?;
            for index in 0..calls.len() {
                accounts.push(account_at(&answered, index)?);
            }
        }
        Ok(accounts)
    }

    pub(crate) async fn build_reads(
        &self,
        route: &Route,
        block_height: u64,
        sends: &[Tracked],
    ) -> Result<BuildReads, SolanaError> {
        let mut calls = vec![
            RpcCall::blockhash(READ_COMMITMENT, block_height),
            account_call(&route.payer),
            account_call(&route.recipient),
        ];
        if let Leg::Token { token, source, destination } = route.leg {
            calls.push(account_call(&destination));
            calls.push(account_call(&source));
            if token.is_token_2022() {
                calls.push(account_call(&token.mint()));
            }
        }
        let statuses_index = calls.len();
        if !sends.is_empty() {
            let signatures: Vec<&str> = sends.iter().map(|send| send.signature.as_str()).collect();
            calls.push(statuses_call(&signatures, None));
        }
        calls.push(RpcCall::block_height(READ_COMMITMENT));
        let answered = self.node.batch(&calls).await?;

        let blockhash: Contextual<BlockhashInfo> =
            answered.decode_at(0, Method::GetLatestBlockhash)?;
        let statuses = if sends.is_empty() {
            Vec::new()
        } else {
            statuses_at(&answered, statuses_index, sends.len())?.value
        };
        // Each read can come from another node, so only the slots tell whether it has a send.
        let available = |balance: u64, asset: AssetId, read_slot: u64| {
            sends
                .iter()
                .zip(&statuses)
                .filter(|(_, status)| {
                    !status
                        .as_ref()
                        .is_some_and(|status| status.is_settled() && status.slot <= read_slot)
                })
                .fold(balance, |left, (send, _)| left.saturating_sub(send.spends(asset)))
        };
        let payer: Contextual<Option<RawAccount>> =
            answered.decode_at(1, Method::GetAccountInfo)?;
        let lamports = payer_lamports(payer.value.as_ref())?;
        let available_lamports = available(lamports, NATIVE, payer.context.slot);
        let recipient = account_at(&answered, 2)?;
        let mint = match route.leg {
            Leg::Token { token, .. } if token.is_token_2022() => {
                let mint = account_at(&answered, 5)?.ok_or(SolanaError::TokenConfiguration)?;
                token.validate_mint(&mint)?;
                Some(mint)
            }
            Leg::Native | Leg::Token { .. } => None,
        };
        let (spendable, destination) = match route.leg {
            Leg::Native => (available_lamports, None),
            Leg::Token { token, destination: associated, .. } => {
                let associated_account = account_at(&answered, 3)?;
                let source: Contextual<Option<RawAccount>> =
                    answered.decode_at(4, Method::GetAccountInfo)?;
                let balance = token.spendable_by(&route.payer, source.value.as_ref())?;
                let spendable = available(balance, token.asset(), source.context.slot);
                let destination = token.destination(
                    route.recipient,
                    recipient.as_ref(),
                    associated,
                    associated_account.as_ref(),
                    route.memo.is_some(),
                )?;
                (spendable, Some(destination))
            }
        };
        Ok(BuildReads {
            blockhash: blockhash.value,
            lamports,
            available: Balances { lamports: available_lamports, spendable },
            recipient_program: recipient.as_ref().map(|account| account.owner),
            recipient_data_bytes: recipient
                .and_then(|account| u32::try_from(account.data?.len()).ok())
                .unwrap_or(0),
            destination,
            has_permanent_delegate: mint.as_ref().is_some_and(has_permanent_delegate),
        })
    }

    /// A failure here only degrades the estimate. Fee samples are read even for a custom fee,
    /// because a quote prices every level.
    pub(crate) async fn optional_reads(&self, route: &Route) -> OptionalReads {
        let calls = [
            RpcCall::new(Method::GetMinimumBalanceForRentExemption, &(0,)),
            RpcCall::new(Method::GetRecentPrioritizationFees, &(route.writable_accounts(),)),
        ];
        let answered = match self.node.batch(&calls).await {
            Ok(answered) => answered,
            Err(error) => {
                tracing::debug!(
                    target: TARGET,
                    %error,
                    "a rent or fee sample was unavailable; compiled figures are used and the \
                     preview says so"
                );
                return OptionalReads::default();
            }
        };
        OptionalReads {
            rent_lamports: answered.decode_at(0, Method::GetMinimumBalanceForRentExemption).ok(),
            fee_samples: answered
                .decode_at(1, Method::GetRecentPrioritizationFees)
                .unwrap_or_default(),
        }
    }

    pub(crate) async fn simulate(
        &self,
        message: &VersionedMessage,
    ) -> Result<Simulated, SolanaError> {
        let encoded = BASE64.encode(unsigned_wire(message));
        let call = RpcCall::new(
            Method::SimulateTransaction,
            &(
                encoded,
                SimulateQuery {
                    encoding: Encoding::Base64,
                    sig_verify: false,
                    replace_recent_blockhash: true,
                    commitment: READ_COMMITMENT,
                },
            ),
        );
        let answered = self.node.call(&call).await?;
        let result: Contextual<Simulation> = answered.decode(Method::SimulateTransaction)?;
        if result.value.err.is_some() {
            return Ok(Simulated::Failed);
        }
        Ok(Simulated::Ran {
            units: result.value.units_consumed.filter(|units| *units > 0),
            loaded_data_bytes: result.value.loaded_accounts_data_size.filter(|bytes| *bytes > 0),
        })
    }

    /// Applies `until` locally, because a provider can reject one it no longer indexes.
    ///
    /// The first available block counts only for pages from the node that reported it, since a
    /// pruned one ends a history early without saying so. Whether a page needs it shows only once
    /// the page is back, so every ordinary batch asks. An archive keeps slot zero, so its batches
    /// don't. A node that doesn't serve the call leaves its pages without one.
    pub(crate) async fn signature_pages(
        &self,
        requests: &[(&str, PageRequest)],
        least_slot: u64,
        source: Source,
    ) -> Result<Vec<SignaturePage>, SolanaError> {
        let mut calls = Vec::with_capacity(requests.len() + 1);
        for (address, page) in requests {
            calls.push(signatures_call(address, page.limit, page.before.as_deref(), least_slot));
        }
        let (answered, first_slot) = match source {
            Source::Any => {
                calls.push(first_block_call());
                let answered = self.node.batch(&calls).await?;
                let first_slot: Option<u64> =
                    answered.decode_at(requests.len(), Method::GetFirstAvailableBlock)?;
                (answered, first_slot)
            }
            Source::Archive => (self.node.archive(&calls).await?, Some(0)),
        };
        let mut pages = Vec::with_capacity(requests.len());
        for (index, (_, page)) in requests.iter().enumerate() {
            let rows: Option<Vec<SignatureRow>> =
                answered.decode_at(index, Method::GetSignaturesForAddress)?;
            pages.push(match (rows, source) {
                (Some(rows), Source::Archive) => SignaturePage::new(rows, page, first_slot),
                (Some(rows), Source::Any) => {
                    let is_own_slot = answered.is_same_endpoint(index, requests.len());
                    SignaturePage::new(rows, page, first_slot.filter(|_| is_own_slot))
                }
                (None, Source::Any) => SignaturePage::unanchored(page),
                (None, Source::Archive) => SignaturePage::below_false_anchor(page),
            });
        }
        Ok(pages)
    }

    /// Not `getSignatureStatuses`, because Agave answers `null` for a signature past its ledger and
    /// for one its long-term storage failed to look up. Listing reports that failure.
    ///
    /// `through_slot` is the slot the listing has to be complete up to. The nodes behind one
    /// endpoint don't all keep the same ledger, so the first slot counts only as far as the reads on
    /// both sides of the listing agree.
    pub(crate) async fn listing(
        &self,
        entry: &Tracked,
        tip: Tip,
        through_slot: u64,
        source: Source,
        but: Option<&EndpointLabel>,
    ) -> Result<Listing, SolanaError> {
        let limit = SolanaConfig::MAX_SIGNATURE_PAGE;
        let calls = [
            first_block_call().but(but),
            signatures_call(&entry.payer, limit, None, through_slot),
            first_block_call(),
        ];
        let answered = match source {
            Source::Any => self.node.batch_from_one(&calls).await?,
            Source::Archive => self.node.archive(&calls).await?,
        };
        let first_slot_at =
            |index| answered.decode_at::<Option<u64>>(index, Method::GetFirstAvailableBlock);
        let (before, after) = (first_slot_at(0)?, first_slot_at(2)?);
        Ok(Listing {
            tip,
            rows: answered.decode_at(1, Method::GetSignaturesForAddress)?,
            first_slot: before.zip(after).map(|(before, after)| before.max(after)),
        })
    }

    pub(crate) async fn statuses(
        &self,
        signatures: &[&str],
        least_slot: u64,
    ) -> Result<Vec<StatusReading>, SolanaError> {
        let mut found = Vec::with_capacity(signatures.len());
        for group in signatures.chunks(MAX_STATUS_SIGNATURES) {
            let answered = self.node.call(&statuses_call(group, Some(least_slot))).await?;
            let read = statuses_at(&answered, 0, group.len())?;
            let slot = read.context.slot;
            let endpoint = answered.endpoint();
            found.extend(read.value.into_iter().map(|status| StatusReading {
                status,
                slot,
                endpoint: endpoint.clone(),
            }));
        }
        Ok(found)
    }

    pub(crate) async fn status_from_another(
        &self,
        signature: &str,
        least_slot: u64,
        but: &EndpointLabel,
    ) -> Result<Option<SignatureStatus>, SolanaError> {
        let call = statuses_call(&[signature], Some(least_slot)).but(Some(but));
        let read = statuses_at(&self.node.call(&call).await?, 0, 1)?;
        Ok(read.value.into_iter().next().flatten())
    }

    pub(crate) async fn send_transaction(
        &self,
        raw: &[u8],
        attempt: Attempt<'_>,
    ) -> Result<BroadcastReply, SolanaError> {
        let (skip_preflight, had_by) = match attempt {
            Attempt::First => (false, &[][..]),
            Attempt::Rebroadcast { had_by } => (true, had_by),
        };
        let query = SendQuery {
            encoding: Encoding::Base64,
            skip_preflight,
            preflight_commitment: READ_COMMITMENT,
        };
        let call = RpcCall::new(Method::SendTransaction, &(BASE64.encode(raw), query));
        self.node.broadcast(&call.had_by(had_by)).await
    }

    /// `None` from a node that hasn't rooted it, or has none.
    ///
    /// Not batched, because public endpoints refuse a batch with more than one `getTransaction`.
    ///
    /// A v1 answer adds only an unread `transactionConfig` and names every account inline. Its
    /// `meta.fee` already includes the priority fee.
    pub(crate) async fn transaction(
        &self,
        row: &SignatureRow,
        source: Source,
    ) -> Result<Option<TransactionRow>, SolanaError> {
        let query = TxQuery {
            encoding: Encoding::JsonParsed,
            commitment: HISTORY_COMMITMENT,
            max_supported_transaction_version: 1,
            min_context_slot: (source == Source::Any).then_some(row.slot),
        };
        let call = RpcCall::new(Method::GetTransaction, &(&row.signature, query));
        let answered = match source {
            Source::Any => self.node.call(&call).await,
            Source::Archive => self.node.archive(&[call]).await,
        };
        match answered {
            Err(SolanaError::Net(NetError::AllFailed { ref attempts, .. }))
                if source == Source::Any
                    && attempts.iter().any(|attempt| attempt.kind == FailureKind::MissingData) =>
            {
                Ok(None)
            }
            answered => answered?.decode(Method::GetTransaction),
        }
    }
}

pub(crate) fn account_subscription(account: &Pubkey) -> WsSubscription {
    WsSubscription::new("accountSubscribe", serde_json::json!([account.to_string(), ACCOUNT_QUERY]))
}

fn account_call_at(account: &str, least_slot: u64) -> RpcCall {
    let query = AccountQuery { min_context_slot: Some(least_slot), ..ACCOUNT_QUERY };
    RpcCall::new(Method::GetAccountInfo, &(account, query))
}

fn account_call(account: &Pubkey) -> RpcCall {
    RpcCall::new(Method::GetAccountInfo, &(account.to_string(), ACCOUNT_QUERY))
}

/// One byte tells whether there is any data.
fn wallet_call(owner: &Pubkey, least_slot: u64) -> RpcCall {
    let query = AccountQuery {
        min_context_slot: Some(least_slot),
        data_slice: Some(DataSlice { offset: 0, length: 1 }),
        ..ACCOUNT_QUERY
    };
    RpcCall::new(Method::GetAccountInfo, &(owner.to_string(), query))
}

/// The network takes a fee only from an account the system program owns, and moves SOL only out of
/// one without data. A phishing site can have the owner sign either away.
fn is_wallet(account: &RawAccount) -> bool {
    let has_data = account.data.as_ref().is_some_and(|data| !data.is_empty());
    account.owner == SYSTEM_PROGRAM && !has_data
}

fn control_of(account: Option<&RawAccount>) -> AddressControl {
    if account.is_none_or(is_wallet) { AddressControl::Sole } else { AddressControl::Lost }
}

fn signatures_call(address: &str, limit: u32, before: Option<&str>, least_slot: u64) -> RpcCall {
    let min_context_slot = Some(least_slot);
    let query = PageQuery { limit, commitment: HISTORY_COMMITMENT, before, min_context_slot };
    RpcCall::new(Method::GetSignaturesForAddress, &(address, query))
}

fn statuses_call(signatures: &[&str], min_context_slot: Option<u64>) -> RpcCall {
    let query = StatusQuery { search_transaction_history: true, min_context_slot };
    RpcCall::new(Method::GetSignatureStatuses, &(signatures, query))
}

fn first_block_call() -> RpcCall {
    RpcCall::new(Method::GetFirstAvailableBlock, &[(); 0])
}

fn payer_lamports(account: Option<&RawAccount>) -> Result<u64, SolanaError> {
    match account {
        None => Ok(0),
        Some(account) if is_wallet(account) => Ok(account.lamports),
        Some(_) => Err(SolanaError::PayerNotAWallet),
    }
}

fn account_at(answered: &Answered, index: usize) -> Result<Option<RawAccount>, SolanaError> {
    let account: Contextual<Option<RawAccount>> =
        answered.decode_at(index, Method::GetAccountInfo)?;
    Ok(account.value)
}

fn statuses_at(
    answered: &Answered,
    index: usize,
    asked: usize,
) -> Result<Contextual<Vec<Option<SignatureStatus>>>, SolanaError> {
    let statuses: Contextual<Vec<Option<SignatureStatus>>> =
        answered.decode_at(index, Method::GetSignatureStatuses)?;
    if statuses.value.len() != asked {
        return Err(SolanaError::BatchLength {
            endpoint: answered.endpoint().clone(),
            method: Method::GetSignatureStatuses,
            asked,
            answered: statuses.value.len(),
        });
    }
    Ok(statuses)
}

fn unsigned_wire(message: &VersionedMessage) -> Vec<u8> {
    let transaction =
        VersionedTransaction { signatures: vec![Signature::default()], message: message.clone() };
    wincode::serialize(&transaction).expect("a transaction serializes into a vec")
}

#[cfg(test)]
mod tests {
    use solana_compute_budget_interface::ComputeBudgetInstruction;
    use solana_hash::Hash;
    use solana_message::Message;

    use super::*;
    use crate::fixtures::OWNER;

    #[test]
    fn a_simulation_payload_carries_one_placeholder_signature() {
        let instruction = ComputeBudgetInstruction::set_compute_unit_limit(1_000);
        let compiled = Message::new_with_blockhash(&[instruction], Some(&OWNER), &Hash::default());
        let message = VersionedMessage::Legacy(compiled);
        let bytes = unsigned_wire(&message);
        // One signature in a shortvec, then the message.
        assert_eq!(bytes[0], 1);
        assert_eq!(bytes[1..65], [0; 64]);
        assert_eq!(bytes[65..], message.serialize());
    }
}
