use alloy::consensus::SignableTransaction as _;
use alloy::primitives::{Address, U256};
use jelly_core::{AddressError, Amount, AssetId, ChainId, SendAmount, TxRequest, UnsignedTx};
use tokio::join;

use super::EvmAdapter;
use crate::address;
use crate::client::Preflight;
use crate::error::EvmError;
use crate::fee::{FeeMarket, FeePair, GasLimit, GasSource, Overrides, StackFees};
use crate::ledger::{Outgoing, Tracked};
use crate::payload::{self, Shape};
use crate::rpc::CallObject;
use crate::send::{self, Plan};
use crate::token::{TokenHolding, TokenMeta, TokenTable};

const TARGET: &str = "jelly::evm::adapter";

#[derive(Debug, Clone)]
pub(super) struct Draft {
    pub(super) from_address_id: i64,
    /// Refused only once the sender resolves, so an unknown sender is named first.
    pub(super) to: Result<Address, AddressError>,
    pub(super) asset: AssetId,
    pub(super) token: Option<TokenMeta>,
    pub(super) amount: SendAmount,
    /// Keeps a sped-up send-max from adding coin that came in since.
    pub(super) at_most: Option<Amount>,
    pub(super) overrides: Overrides,
    pub(super) is_cancel: bool,
    /// For a replacement whose own estimate reverts.
    pub(super) original_gas_limit: Option<u64>,
}

impl Draft {
    pub(super) fn of(
        request: &TxRequest,
        chain: ChainId,
        tokens: &TokenTable,
    ) -> Result<Self, EvmError> {
        Ok(Self {
            from_address_id: request.sole_source().ok_or(EvmError::NotOneSource)?,
            to: address::parse(chain, &request.to),
            asset: request.asset,
            token: tokens.of_asset(request.asset)?,
            amount: request.amount,
            at_most: None,
            overrides: Overrides::of(request)?,
            is_cancel: false,
            original_gas_limit: None,
        })
    }
}

impl EvmAdapter {
    fn sender(&self, address_id: i64) -> Result<Address, EvmError> {
        self.ensure_readable()?;
        self.watch_set()
            .iter()
            .find(|entry| entry.address_id == address_id)
            .map(|entry| entry.owner)
            .ok_or(EvmError::NotWatched { address_id })
    }

    /// Quotes and builds share this, so the user approves the numbers the build is
    /// priced with.
    pub(super) async fn resolve(&self, draft: &Draft) -> Result<Plan, EvmError> {
        let overrides = &draft.overrides;
        let from = self.sender(draft.from_address_id)?;
        let to = draft.to.map_err(EvmError::InvalidAddress)?;
        let token = draft.token;
        if let Some(token) = token {
            // The data would call the token's contract instead of paying `to`.
            if overrides.calldata.is_some() {
                return Err(EvmError::DataWithToken { chain: self.params.chain });
            }
            if token.address() == to {
                return Err(EvmError::OwnContract);
            }
        }
        let check_scale = async {
            if let Some(token) = token
                && token.is_custom()
                && draft.original_gas_limit.is_none()
            {
                let facts = self.client.token_facts(token.address()).await?;
                if facts.is_none_or(|facts| facts.decimals != token.decimals()) {
                    return Err(EvmError::Rescaled);
                }
            }
            Ok(())
        };
        // Not `try_join!`, because a contract that is gone fails the balance read too, and only the
        // check says what to do about it.
        let (checked, preflight) =
            join!(check_scale, self.preflight(from, token, overrides.pins_the_fee()));
        checked?;
        let (read, market) = preflight?;

        let (nonce, missing_nonce, replaces, outgoing, waits_for) = {
            let ledger = self.ledger.lock();
            let mined_nonce = read.mined_nonce;
            let nonce = overrides.nonce.unwrap_or_else(|| ledger.next_nonce(from, read.nonce));
            let first_free = ledger.next_nonce(from, mined_nonce);
            let missing_nonce =
                (overrides.nonce.is_none() && first_free < nonce).then_some(first_free);
            // Nothing may stand in the way of a cancel, which only lowers what the sends take.
            let outgoing = if draft.is_cancel {
                Outgoing::default()
            } else {
                ledger.outgoing(from, draft.asset, mined_nonce, read.nonce, nonce)?
            };
            let replaces = ledger.replacement_floor(from, nonce)?;
            // The node asked can trail the one that gave the receipt of another send at this nonce.
            let has_landed = ledger
                .outbound(from, None)
                .any(|(entry, _)| entry.nonce == nonce && entry.landing.is_some());
            if replaces.is_some() && (nonce < mined_nonce || has_landed) {
                return Err(EvmError::NonceUsed { nonce });
            }
            let waits_for = replaces.and_then(|_| ledger.waits_for(from, nonce, mined_nonce));
            (nonce, missing_nonce, replaces, outgoing, waits_for)
        };
        let native_wei = read.native_balance_wei.saturating_sub(outgoing.native_wei);
        let holding = read.token.map(|holding| TokenHolding {
            balance: holding.balance.saturating_sub(outgoing.token_units),
            ..holding
        });
        // Only a request pinning both halves lacks a market, so the zero is never read.
        let automatic = market.map_or(FeePair::ZERO, |market| market.level(overrides.level));
        let pair = overrides.pair(automatic, replaces)?;
        if let Some(floor) = replaces
            && !pair.clears(floor)
        {
            return Err(EvmError::ReplacementUnderpriced {
                nonce,
                min_max_fee_per_gas: floor.max_fee_per_gas(),
                min_priority_fee_per_gas: floor.max_priority_fee_per_gas(),
            });
        }

        let calldata = overrides.calldata.clone();
        // A recipient's code can spend more gas on a payment than on nothing, so
        // send-max estimates with the whole balance.
        let provisional = match draft.amount {
            SendAmount::Max => holding.map_or(native_wei, |holding| holding.balance),
            SendAmount::Exact { value } => value.base_units(),
        };
        // An estimate of a transfer the balance can't cover only says that it fails.
        if overrides.gas_limit.is_none()
            && let Some(holding) = holding
        {
            send::check_token_funding(draft.asset, provisional, holding)?;
        }
        let shape = Shape::of(token, to, provisional, calldata.as_ref());
        let (gas, gas_warning) = self.gas_limit(draft, from, &shape, native_wei).await?;
        // The provisional amount is never below the real one, so the sized
        // transaction is never shorter and its L1 fee is an upper bound.
        let stack_fees = if self.params.has_l1_data_fee {
            let sized = payload::transaction(self.params, nonce, gas.limit(), pair, &shape);
            self.client.stack_fees(sized.payload_len_for_signature(), gas).await?
        } else {
            StackFees::default()
        };
        let native_wei =
            native_wei.saturating_sub(stack_fees.max_wei()?.saturating_mul(outgoing.sends));

        let amount = match draft.amount {
            SendAmount::Max => {
                let everything = send::send_max_amount(
                    draft.asset,
                    native_wei,
                    holding,
                    pair,
                    gas.limit(),
                    stack_fees,
                )?;
                draft.at_most.map_or(everything, |at_most| everything.min(at_most))
            }
            SendAmount::Exact { value } => value,
        };

        Ok(Plan {
            params: self.params,
            from,
            to,
            asset: draft.asset,
            token: holding,
            amount,
            should_send_max: draft.amount == SendAmount::Max,
            reduced_from: draft.at_most.filter(|at_most| amount < *at_most),
            nonce,
            is_nonce_pinned: overrides.nonce.is_some(),
            missing_nonce,
            waits_for,
            market,
            fee: pair,
            gas,
            gas_warning,
            calldata,
            native_balance_wei: native_wei,
            replaces,
            is_cancel: draft.is_cancel,
            stack_fees,
        })
    }

    /// A pinned price needs the market only for its expected fee, so this reads the fee
    /// history outside the batch. A node that won't serve it then costs the estimate,
    /// not the send.
    async fn preflight(
        &self,
        from: Address,
        token: Option<TokenMeta>,
        is_fee_pinned: bool,
    ) -> Result<(Preflight, Option<FeeMarket>), EvmError> {
        let blocks = self.params.fee_history_blocks;
        if !is_fee_pinned {
            let read = self.client.preflight(from, token, Some(blocks)).await?;
            let market = read
                .fees
                .as_ref()
                .map(|history| FeeMarket::from_history(history, self.params))
                .transpose()?;
            return Ok((read, market));
        }
        let (read, history) =
            join!(self.client.preflight(from, token, None), self.client.fee_history(blocks));
        let market = history.and_then(|history| FeeMarket::from_history(&history, self.params));
        if let Err(error) = &market {
            tracing::warn!(
                target: TARGET,
                %error,
                "the fee history is unreadable; a pinned price is quoted at its worst case"
            );
        }
        Ok((read?, market.ok()))
    }

    /// The value is clamped to the balance because some providers won't estimate a
    /// transfer larger than the sender holds.
    async fn gas_limit(
        &self,
        draft: &Draft,
        from: Address,
        shape: &Shape,
        native_balance_wei: u128,
    ) -> Result<(GasLimit, Option<String>), EvmError> {
        let call = CallObject {
            from: Some(from),
            to: shape.to,
            value: (shape.value > 0).then(|| U256::from(shape.value.min(native_balance_wei))),
            input: shape.input.clone(),
        };
        let by_hand = draft.overrides.gas_limit;
        let estimate = self.client.estimate_gas(&call).await;
        let warning = match (by_hand, &estimate) {
            (Some(limit), Ok(needed)) if limit < *needed => Some(format!(
                "The network expects this to need {needed} gas. With a limit of {limit}, it is likely to fail and still cost its fee."
            )),
            (_, Err(EvmError::Reverted { .. })) => Some(String::from(
                "The network expects this transaction to fail. It would still cost its fee.",
            )),
            _ => None,
        };
        let gas = match (by_hand, estimate) {
            (Some(limit), _) => GasLimit::new(limit, GasSource::UserOverride, self.params),
            (None, Err(EvmError::Reverted { .. })) => {
                let limit = draft.original_gas_limit.ok_or(EvmError::WouldFail)?;
                GasLimit::new(limit, GasSource::Estimated, self.params)
            }
            (None, estimate) => GasLimit::estimated(estimate?, draft.token.is_some(), self.params),
        }?;
        Ok((gas, warning))
    }

    pub(super) async fn prepare(&self, draft: &Draft) -> Result<UnsignedTx, EvmError> {
        let _building = self.building.lock().await;
        let plan = self.resolve(draft).await?;
        let unsigned = send::build(&plan, &self.tokens)?;
        self.ledger.lock().hold(Tracked::held(plan.intent(), plan.nonce, plan.fee));
        Ok(unsigned)
    }
}
