use std::sync::atomic::Ordering;

use alloy::consensus::SignableTransaction as _;
use alloy::primitives::{Address, U256};
use jelly_core::{
    AddressError, Amount, AssetId, ChainId, CustomFee, SendAmount, TxRequest, UnsignedTx,
    duration_millis,
};
use tokio::join;

use super::EvmAdapter;
use crate::address;
use crate::client::Preflight;
use crate::error::EvmError;
use crate::fee::{FeeMarket, FeePair, GasDoubt, GasLimit, GasSource, Overrides};
use crate::ledger::{Outgoing, Tracked};
use crate::payload::{self, Shape};
use crate::rpc::CallObject;
use crate::send::{self, Plan, Purpose};
use crate::sync;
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
    pub(super) purpose: Purpose,
    /// For a replacement whose own estimate reverts. A cancel fits in it too, since no transaction
    /// carries less gas than a plain transfer costs.
    pub(super) original_gas_limit: Option<u64>,
}

struct Weighed {
    gas: GasLimit,
    gas_doubt: Option<GasDoubt>,
    data_fee_wei: u128,
}

impl Draft {
    pub(super) fn of(
        request: &TxRequest,
        chain: ChainId,
        tokens: &TokenTable,
    ) -> Result<Self, EvmError> {
        let token = tokens.of_asset(request.asset)?;
        let overrides = Overrides::of(request)?;
        if token.is_some() && overrides.calldata.is_some() {
            return Err(EvmError::DataWithToken { chain });
        }
        Ok(Self {
            from_address_id: request.sole_source().ok_or(EvmError::NotOneSource)?,
            to: address::parse(chain, &request.to),
            asset: request.asset,
            token,
            amount: request.amount,
            at_most: None,
            overrides,
            purpose: Purpose::Send,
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
        if token.is_some_and(|token| token.address() == to) {
            return Err(EvmError::OwnContract);
        }

        let (read, market) = self.preflight(from, draft).await?;

        let ttl_millis = duration_millis(self.config.reservation_ttl);
        let (nonce, next_nonce, position, replaces, outgoing) = {
            let mut ledger = self.ledger.lock();
            ledger.expire_held(self.clock.elapsed_millis(), ttl_millis);
            let next_nonce = ledger.next_nonce(from, read.counts);
            let nonce = overrides.nonce.unwrap_or(next_nonce);
            // Nothing may stand in the way of a cancel, which only lowers what the sends take.
            let outgoing = match draft.purpose {
                Purpose::Cancel => Outgoing::default(),
                Purpose::Send | Purpose::SpeedUp => {
                    ledger.outgoing(from, draft.asset, read.counts, nonce)?
                }
            };
            let position = ledger.position(from, nonce, read.counts.mined);
            (nonce, next_nonce, position, ledger.replacement_floor(from, nonce)?, outgoing)
        };
        if position.is_used && draft.purpose != Purpose::Send {
            return Err(EvmError::NonceUsed { nonce });
        }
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
            let min_max_fee_per_gas = floor.max_fee_per_gas();
            return Err(if self.params.custom_fee == Some(CustomFee::GasPrice) {
                EvmError::GasPriceUnderpriced { nonce, min_gas_price_wei: min_max_fee_per_gas }
            } else {
                let min_priority_fee_per_gas = floor.max_priority_fee_per_gas();
                EvmError::ReplacementUnderpriced {
                    nonce,
                    min_max_fee_per_gas,
                    min_priority_fee_per_gas,
                }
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
        // Neither the gas limit nor the provisional amount is below the real one, so the sized
        // transaction is never shorter and its L1 fee is an upper bound.
        let unsigned_tx_size = self.params.has_l1_data_fee.then(|| {
            let most_gas = overrides.gas_limit.or(self.params.max_tx_gas).unwrap_or(u64::MAX);
            payload::transaction(self.params, nonce, most_gas, pair, &shape)
                .payload_len_for_signature()
        });
        let Weighed { gas, gas_doubt, data_fee_wei } =
            self.weigh(draft, from, &shape, unsigned_tx_size, native_wei).await?;
        let native_wei = native_wei.saturating_sub(data_fee_wei.saturating_mul(outgoing.sends));

        let amount = match draft.amount {
            SendAmount::Max => {
                let everything = send::send_max_amount(
                    draft.asset,
                    native_wei,
                    holding,
                    pair,
                    gas.limit(),
                    data_fee_wei,
                    read.operator_fee,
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
            next_nonce,
            position,
            market,
            fee: pair,
            gas,
            gas_doubt,
            calldata,
            native_balance_wei: native_wei,
            has_old_tip: self.has_old_tip.load(Ordering::Acquire),
            replaces,
            purpose: draft.purpose,
            data_fee_wei,
            operator_fee: read.operator_fee,
        })
    }

    /// A pinned price needs the market only for its expected fee, so this reads the fee
    /// history outside the batch. A node that won't serve it then costs the estimate,
    /// not the send.
    async fn preflight(
        &self,
        from: Address,
        draft: &Draft,
    ) -> Result<(Preflight, Option<FeeMarket>), EvmError> {
        let judged = self.judged_nonce(draft.from_address_id).await;
        let client = &self.client;
        let read = |blocks| client.preflight(from, judged, draft.token, blocks);
        let blocks = self.params.fee_history_blocks;
        if !draft.overrides.pins_the_fee() {
            let read = read(Some(blocks)).await?;
            let market = read
                .fees
                .as_ref()
                .map(|history| FeeMarket::from_history(history, self.params))
                .transpose()?;
            return Ok((read, market));
        }
        let (read, history) = join!(read(None), client.fee_history(blocks));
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

    /// Zero when there is none, or it can't be read.
    async fn judged_nonce(&self, address_id: i64) -> u64 {
        let cursors = sync::load_cursors(self.cursors.as_ref(), &[address_id]).await;
        cursors.ok().and_then(|cursors| cursors.get(&address_id)?.native_nonce).unwrap_or(0)
    }

    /// The value is clamped to the balance because some providers won't estimate a
    /// transfer larger than the sender holds.
    async fn weigh(
        &self,
        draft: &Draft,
        from: Address,
        shape: &Shape,
        unsigned_tx_size: Option<usize>,
        native_balance_wei: u128,
    ) -> Result<Weighed, EvmError> {
        let by_hand = draft
            .overrides
            .gas_limit
            .map(|limit| GasLimit::new(limit, GasSource::UserOverride, self.params))
            .transpose()?;
        let call = CallObject {
            from: Some(from),
            to: shape.to,
            value: (shape.value > 0).then(|| U256::from(shape.value.min(native_balance_wei))),
            input: shape.input.clone(),
        };
        let error = match self.client.estimate(&call, unsigned_tx_size).await {
            Ok((estimate, data_fee_wei)) => {
                let is_short = |gas: GasLimit| gas.limit() < estimate;
                return Ok(Weighed {
                    gas: match by_hand {
                        Some(gas) => gas,
                        None => GasLimit::estimated(estimate, draft.token.is_some(), self.params)?,
                    },
                    gas_doubt: by_hand
                        .filter(|gas| is_short(*gas))
                        .map(|_| GasDoubt::Short { estimate }),
                    data_fee_wei,
                });
            }
            Err(error) => error,
        };
        let has_reverted = matches!(error, EvmError::Reverted { .. });
        let gas = match by_hand {
            // The user's limit doesn't hang on a node that can't say more.
            Some(gas) => gas,
            None if has_reverted => {
                let limit = draft.original_gas_limit.ok_or(EvmError::WouldFail)?;
                GasLimit::new(limit, GasSource::Original, self.params)?
            }
            None => return Err(error),
        };
        let data_fee_wei = match unsigned_tx_size {
            Some(size) => self.client.l1_fee_upper_bound(size).await?,
            None => 0,
        };
        Ok(Weighed { gas, gas_doubt: has_reverted.then_some(GasDoubt::Reverts), data_fee_wei })
    }

    pub(super) async fn prepare(&self, draft: &Draft) -> Result<UnsignedTx, EvmError> {
        let _building = self.building.lock().await;
        let plan = self.resolve(draft).await?;
        let unsigned = send::build(&plan, &self.tokens)?;
        self.ledger.lock().hold(Tracked::held(
            plan.intent(),
            plan.nonce,
            plan.fee,
            self.clock.elapsed_millis(),
        ));
        Ok(unsigned)
    }
}
