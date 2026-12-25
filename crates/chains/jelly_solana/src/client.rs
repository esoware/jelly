use std::iter;
use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use jelly_core::AssetId;
use jelly_net::WsSubscription;
use solana_message::VersionedMessage;
use solana_pubkey::Pubkey;
use solana_signature::Signature;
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
    AccountQuery, BlockhashInfo, Commitment, CommitmentQuery, Contextual, Encoding, PageQuery,
    PrioritizationFee, RawAccount, SendQuery, SignatureRow, SignatureStatus, SimulateQuery,
    Simulation, StatusQuery, TransactionRow, TxQuery,
};
use crate::token::{Destination, SolanaToken};

const TARGET: &str = "jelly::solana::client";
const MAX_STATUS_SIGNATURES: usize = 256;

/// `finalized` would add about 13 seconds to every number on screen, and mainnet has never
/// rolled back a `confirmed` block.
const READ_COMMITMENT: Commitment = Commitment::Confirmed;

/// History is stored for good, so it waits for rooted blocks.
const HISTORY_COMMITMENT: Commitment = Commitment::Finalized;

const ACCOUNT_QUERY: AccountQuery =
    AccountQuery { encoding: Encoding::Base64, commitment: READ_COMMITMENT };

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

/// An endpoint behind the tip has no status for a later block, so its silence is judged
/// against its own height.
#[derive(Debug, Clone)]
pub(crate) struct StatusReading {
    pub(crate) status: Option<SignatureStatus>,
    pub(crate) block_height: u64,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct TokenHolding {
    pub(crate) token: SolanaToken,
    pub(crate) balance: Option<u64>,
}

#[derive(Debug, Clone)]
pub(crate) struct Holdings {
    pub(crate) lamports: u64,
    pub(crate) tokens: Vec<TokenHolding>,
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
    pub(crate) balances: Balances,
    /// What the sends that `balances` don't show yet take of them.
    pub(crate) in_flight: Balances,
    pub(crate) recipient_program: Option<Pubkey>,
    pub(crate) destination: Option<Destination>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct OptionalReads {
    pub(crate) account_rent_lamports: Option<u64>,
    pub(crate) token_account_rent_lamports: Option<u64>,
    pub(crate) fee_samples: Vec<PrioritizationFee>,
}

#[derive(Debug)]
pub(crate) struct SolanaClient {
    node: Arc<dyn SolanaNode>,
    batch_size: usize,
}

impl SolanaClient {
    pub(crate) fn new(node: Arc<dyn SolanaNode>, config: &SolanaConfig) -> Self {
        Self { node, batch_size: config.batch_size() }
    }

    pub(crate) const fn batch_size(&self) -> usize {
        self.batch_size
    }

    /// A batch holds whole owners unless one alone is past the batch size.
    pub(crate) fn owners_per_batch(&self, tokens: &[SolanaToken]) -> usize {
        (self.batch_size / (tokens.len() + 1)).max(1)
    }

    async fn batch(&self, method: Method, calls: &[RpcCall]) -> Result<Answered, SolanaError> {
        let answered = self.node.batch(calls).await?;
        answered.check_count(method, calls.len())?;
        Ok(answered)
    }

    pub(crate) async fn tip(&self) -> Result<Tip, SolanaError> {
        let query = (CommitmentQuery { commitment: READ_COMMITMENT },);
        let calls =
            [RpcCall::new(Method::GetSlot, &query), RpcCall::new(Method::GetBlockHeight, &query)];
        let answered = self.batch(Method::GetSlot, &calls).await?;
        Ok(Tip {
            slot: answered.decode_at(0, Method::GetSlot)?,
            block_height: answered.decode_at(1, Method::GetBlockHeight)?,
        })
    }

    /// Reads token accounts by address, because public endpoints refuse
    /// `getTokenAccountsByOwner` without a key.
    pub(crate) async fn holdings(
        &self,
        owners: &[Pubkey],
        tokens: &[SolanaToken],
    ) -> Result<Vec<Holdings>, SolanaError> {
        let query = CommitmentQuery { commitment: READ_COMMITMENT };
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
                    None => RpcCall::new(Method::GetBalance, &(owner.to_string(), query)),
                    Some(token) => account_call(&token.account_of(owner)),
                })
                .collect();
            let answered = self.batch(calls[0].method(), &calls).await?;
            for (at, &(owner, token)) in reads.iter().enumerate() {
                let Some(token) = token else {
                    let lamports: Contextual<u64> = answered.decode_at(at, Method::GetBalance)?;
                    let tokens = Vec::with_capacity(tokens.len());
                    holdings.push(Holdings { lamports: lamports.value, tokens });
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

    pub(crate) async fn accounts(
        &self,
        addresses: &[Pubkey],
    ) -> Result<Vec<Option<RawAccount>>, SolanaError> {
        let mut accounts = Vec::with_capacity(addresses.len());
        for addresses in addresses.chunks(self.batch_size) {
            let calls: Vec<RpcCall> = addresses.iter().map(account_call).collect();
            let answered = self.batch(Method::GetAccountInfo, &calls).await?;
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
        let query = CommitmentQuery { commitment: READ_COMMITMENT };
        let mut calls = vec![
            RpcCall::blockhash(READ_COMMITMENT, block_height),
            RpcCall::new(Method::GetBalance, &(route.payer.to_string(), query)),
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
            calls.push(statuses_call(&signatures));
        }
        let answered = self.batch(Method::GetLatestBlockhash, &calls).await?;

        let blockhash: Contextual<BlockhashInfo> =
            answered.decode_at(0, Method::GetLatestBlockhash)?;
        let statuses = if sends.is_empty() {
            Vec::new()
        } else {
            statuses_at(&answered, statuses_index, sends.len())?
        };
        // Each read can come from another node, so only the slots tell whether it has a send.
        let in_flight = |asset: AssetId, read_slot: u64| {
            sends
                .iter()
                .zip(&statuses)
                .filter(|(_, status)| {
                    !status
                        .as_ref()
                        .is_some_and(|status| status.is_settled() && status.slot <= read_slot)
                })
                .fold(0_u64, |total, (send, _)| total.saturating_add(send.spends(asset)))
        };
        let lamports: Contextual<u64> = answered.decode_at(1, Method::GetBalance)?;
        let lamports_in_flight = in_flight(NATIVE, lamports.context.slot);
        let recipient = account_at(&answered, 2)?;
        let (spendable, spendable_in_flight, destination) = match route.leg {
            Leg::Native => (lamports.value, lamports_in_flight, None),
            Leg::Token { token, destination: associated, .. } => {
                let associated_account = account_at(&answered, 3)?;
                let source: Contextual<Option<RawAccount>> =
                    answered.decode_at(4, Method::GetAccountInfo)?;
                if token.is_token_2022() {
                    let mint = account_at(&answered, 5)?;
                    token.validate_mint(mint.as_ref().ok_or(SolanaError::TokenConfiguration)?)?;
                }
                let spendable = token.spendable_by(&route.payer, source.value.as_ref())?;
                let destination = token.destination(
                    route.recipient,
                    recipient.as_ref(),
                    associated,
                    associated_account.as_ref(),
                )?;
                (spendable, in_flight(token.asset(), source.context.slot), Some(destination))
            }
        };
        Ok(BuildReads {
            blockhash: blockhash.value,
            balances: Balances { lamports: lamports.value, spendable },
            in_flight: Balances { lamports: lamports_in_flight, spendable: spendable_in_flight },
            recipient_program: recipient.map(|account| account.owner),
            destination,
        })
    }

    /// A failure here only degrades the estimate. Fee samples are read even for a custom fee,
    /// because a quote prices every level.
    pub(crate) async fn optional_reads(&self, route: &Route) -> OptionalReads {
        let token_account_bytes = match route.leg {
            Leg::Native => None,
            Leg::Token { token, .. } => Some(token.account_bytes()),
        };
        let sizes: Vec<u64> = iter::once(0).chain(token_account_bytes).collect();
        let fee_call =
            RpcCall::new(Method::GetRecentPrioritizationFees, &(route.writable_accounts(),));
        let calls: Vec<RpcCall> = sizes
            .iter()
            .map(|bytes| RpcCall::new(Method::GetMinimumBalanceForRentExemption, &(bytes,)))
            .chain(iter::once(fee_call))
            .collect();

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
        let rent_at = |index: usize| {
            answered.decode_at::<u64>(index, Method::GetMinimumBalanceForRentExemption).ok()
        };
        let fee_samples = answered
            .decode_at::<Vec<PrioritizationFee>>(sizes.len(), Method::GetRecentPrioritizationFees)
            .unwrap_or_default();
        OptionalReads {
            account_rent_lamports: rent_at(0),
            token_account_rent_lamports: token_account_bytes.and_then(|_| rent_at(1)),
            fee_samples,
        }
    }

    pub(crate) async fn simulate(
        &self,
        message: &VersionedMessage,
    ) -> Result<Option<u64>, SolanaError> {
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
        if let Some(failure) = result.value.err {
            // Only for a fee payer the system program doesn't own, which no signature can change.
            if failure.name() == "InvalidAccountForFee" {
                return Err(SolanaError::PayerNotAWallet);
            }
            return Ok(None);
        }
        Ok(result.value.units_consumed.filter(|units| *units > 0))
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
        source: Source,
    ) -> Result<Vec<SignaturePage>, SolanaError> {
        let mut calls = Vec::with_capacity(requests.len() + 1);
        for (address, page) in requests {
            calls.push(signatures_call(address, page.limit, page.before.as_deref()));
        }
        let (answered, first_slot) = match source {
            Source::Any => {
                calls.push(first_block_call());
                let answered = self.batch(Method::GetSignaturesForAddress, &calls).await?;
                let first_slot: Option<u64> =
                    answered.decode_at(requests.len(), Method::GetFirstAvailableBlock)?;
                (answered, first_slot)
            }
            Source::Archive => {
                let answered = self.node.archive(&calls).await?;
                answered.check_count(Method::GetSignaturesForAddress, calls.len())?;
                (answered, Some(0))
            }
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
                (None, Source::Archive) => {
                    return Err(SolanaError::EmptyAnswer {
                        endpoint: answered.endpoint().clone(),
                        method: Method::GetSignaturesForAddress,
                    });
                }
            });
        }
        Ok(pages)
    }

    /// What one node's rooted ledger says of a send, by the signatures it lists for the payer.
    ///
    /// `getSignatureStatuses` can't tell, because Agave answers `null` for a signature past its
    /// ledger and for one its long-term storage failed to look up. Listing reports that failure.
    pub(crate) async fn listing(
        &self,
        entry: &Tracked,
        source: Source,
    ) -> Result<Listing, SolanaError> {
        let query = (CommitmentQuery { commitment: HISTORY_COMMITMENT },);
        let mut calls = vec![
            RpcCall::new(Method::GetSlot, &query),
            RpcCall::new(Method::GetBlockHeight, &query),
            signatures_call(&entry.payer, SolanaConfig::MAX_SIGNATURE_PAGE, None),
        ];
        let answered = match source {
            Source::Any => {
                calls.push(first_block_call());
                self.node.batch_from_one(&calls).await?
            }
            Source::Archive => self.node.archive(&calls).await?,
        };
        answered.check_count(Method::GetSignaturesForAddress, calls.len())?;
        Ok(Listing {
            tip: Tip {
                slot: answered.decode_at(0, Method::GetSlot)?,
                block_height: answered.decode_at(1, Method::GetBlockHeight)?,
            },
            rows: answered.decode_at(2, Method::GetSignaturesForAddress)?,
            first_slot: match source {
                Source::Any => answered.decode_at(3, Method::GetFirstAvailableBlock)?,
                Source::Archive => Some(0),
            },
        })
    }

    /// Reads the block height first in the same batch, so each status comes with a height its
    /// endpoint had already reached.
    pub(crate) async fn statuses(
        &self,
        signatures: &[&str],
    ) -> Result<Vec<StatusReading>, SolanaError> {
        let mut found = Vec::with_capacity(signatures.len());
        for group in signatures.chunks(MAX_STATUS_SIGNATURES) {
            let calls = [
                RpcCall::new(
                    Method::GetBlockHeight,
                    &(CommitmentQuery { commitment: READ_COMMITMENT },),
                ),
                statuses_call(group),
            ];
            let answered = self.node.batch_from_one(&calls).await?;
            answered.check_count(Method::GetSignatureStatuses, calls.len())?;
            let block_height: u64 = answered.decode_at(0, Method::GetBlockHeight)?;
            let statuses = statuses_at(&answered, 1, group.len())?;
            found.extend(statuses.into_iter().map(|status| StatusReading { status, block_height }));
        }
        Ok(found)
    }

    pub(crate) async fn send_transaction(
        &self,
        raw: &[u8],
        attempt: Attempt,
    ) -> Result<BroadcastReply, SolanaError> {
        let call = RpcCall::new(
            Method::SendTransaction,
            &(
                BASE64.encode(raw),
                SendQuery {
                    encoding: Encoding::Base64,
                    skip_preflight: attempt == Attempt::Rebroadcast,
                    preflight_commitment: READ_COMMITMENT,
                },
            ),
        );
        self.node.broadcast(&call).await
    }

    /// Not batched, because public endpoints refuse a batch with more than one `getTransaction`.
    ///
    /// A v1 answer adds only an unread `transactionConfig` and names every account inline. Its
    /// `meta.fee` already includes the priority fee.
    pub(crate) async fn transaction(
        &self,
        signature: &str,
        source: Source,
    ) -> Result<Option<TransactionRow>, SolanaError> {
        let query = TxQuery {
            encoding: Encoding::JsonParsed,
            commitment: HISTORY_COMMITMENT,
            max_supported_transaction_version: 1,
        };
        let call = RpcCall::new(Method::GetTransaction, &(signature, query));
        let answered = match source {
            Source::Any => self.node.call(&call).await?,
            Source::Archive => self.node.archive(&[call]).await?,
        };
        answered.decode(Method::GetTransaction)
    }
}

pub(crate) fn account_subscription(account: &Pubkey) -> WsSubscription {
    WsSubscription::new("accountSubscribe", serde_json::json!([account.to_string(), ACCOUNT_QUERY]))
}

fn account_call(account: &Pubkey) -> RpcCall {
    RpcCall::new(Method::GetAccountInfo, &(account.to_string(), ACCOUNT_QUERY))
}

fn signatures_call(address: &str, limit: u32, before: Option<&str>) -> RpcCall {
    let query = PageQuery { limit, commitment: HISTORY_COMMITMENT, before };
    RpcCall::new(Method::GetSignaturesForAddress, &(address, query))
}

fn statuses_call(signatures: &[&str]) -> RpcCall {
    let query = StatusQuery { search_transaction_history: true };
    RpcCall::new(Method::GetSignatureStatuses, &(signatures, query))
}

fn first_block_call() -> RpcCall {
    RpcCall::new(Method::GetFirstAvailableBlock, &[(); 0])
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
) -> Result<Vec<Option<SignatureStatus>>, SolanaError> {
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
    Ok(statuses.value)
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
    use solana_message::v0;

    use super::*;
    use crate::fixtures::OWNER;

    #[test]
    fn a_simulation_payload_carries_one_placeholder_signature() {
        let instruction = ComputeBudgetInstruction::set_compute_unit_limit(1_000);
        let compiled = v0::Message::try_compile(&OWNER, &[instruction], &[], Hash::default())
            .expect("it compiles");
        let message = VersionedMessage::V0(compiled);
        let bytes = unsigned_wire(&message);
        // One signature in a shortvec, then the message.
        assert_eq!(bytes[0], 1);
        assert_eq!(bytes[1..65], [0; 64]);
        assert_eq!(bytes[65..], message.serialize());
    }
}
