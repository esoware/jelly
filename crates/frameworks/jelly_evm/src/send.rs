use alloy::primitives::{Address, B256, Bytes};
use jelly_core::{
    Amount, AssetId, FeeQuote, LevelFee, RetryPolicy, SignedTx, TxPayload, UnsignedTx,
};

use crate::client::EvmClient;
use crate::error::EvmError;
use crate::fee::{FeeMarket, FeePair, GasLimit, StackFees};
use crate::params::EvmParams;
use crate::payload::{self, EvmPayload, Intent, Shape};
use crate::token::{TokenHolding, TokenTable};
use crate::{preview, units};

const TARGET: &str = "jelly::evm::send";

#[derive(Debug, Clone)]
pub(crate) struct Plan {
    pub(crate) params: &'static EvmParams,
    pub(crate) from: Address,
    pub(crate) to: Address,
    pub(crate) asset: AssetId,
    pub(crate) token: Option<TokenHolding>,
    pub(crate) amount: Amount,
    pub(crate) should_send_max: bool,
    pub(crate) reduced_from: Option<Amount>,
    pub(crate) nonce: u64,
    pub(crate) is_nonce_pinned: bool,
    /// A lower nonce that is free as far as this wallet knows, though the node counts past it.
    pub(crate) missing_nonce: Option<u64>,
    /// The nonce of an earlier send that a replacement can't confirm before.
    pub(crate) waits_for: Option<u64>,
    pub(crate) market: Option<FeeMarket>,
    pub(crate) fee: FeePair,
    pub(crate) gas: GasLimit,
    pub(crate) gas_warning: Option<String>,
    pub(crate) calldata: Option<Bytes>,
    pub(crate) native_balance_wei: u128,
    /// The floor to clear when this build reuses a nonce slot.
    pub(crate) replaces: Option<FeePair>,
    pub(crate) is_cancel: bool,
    pub(crate) stack_fees: StackFees,
}

impl Plan {
    pub(crate) const fn intent(&self) -> Intent {
        Intent {
            from: self.from,
            asset: self.asset,
            to: self.to,
            amount: self.amount,
            is_send_max: self.should_send_max && self.token.is_none(),
        }
    }

    pub(crate) fn worst_case_fee_wei(&self) -> Result<u128, EvmError> {
        reserved_wei(self.fee, self.gas.limit(), self.stack_fees)
    }

    pub(crate) fn expected_fee_wei(&self) -> Result<u128, EvmError> {
        self.expected_fee_wei_at(self.fee)
    }

    fn expected_fee_wei_at(&self, pair: FeePair) -> Result<u128, EvmError> {
        let (gas_wei, stack_wei) = match self.market {
            Some(market) => (
                pair.expected_cost_wei(self.gas.expected(), market.base_fee_per_gas())?,
                self.stack_fees.expected_wei()?,
            ),
            None => (pair.max_cost_wei(self.gas.limit())?, self.stack_fees.max_wei()?),
        };
        gas_wei.checked_add(stack_wei).ok_or(EvmError::FeeOverflow { field: "expected fee" })
    }

    pub(crate) fn native_cost_wei(&self) -> Result<u128, EvmError> {
        let fee_wei = self.worst_case_fee_wei()?;
        if self.token.is_some() {
            return Ok(fee_wei);
        }
        self.amount
            .base_units()
            .checked_add(fee_wei)
            .ok_or(EvmError::FeeOverflow { field: "total cost" })
    }

    /// Each level is raised to the slot's floor as a build at that level would be, so
    /// picking one costs what its row says.
    pub(crate) fn quote(&self) -> Result<FeeQuote, EvmError> {
        let mut levels = Vec::new();
        if let Some(market) = self.market {
            for (level, pair) in market.levels() {
                let pair = match self.replaces {
                    Some(floor) => pair.raised_to(floor),
                    None => pair,
                };
                let fee_wei = self.expected_fee_wei_at(pair)?;
                let fee = Amount::from_base_units(fee_wei);
                levels.push(LevelFee { level, fee, target_blocks: None });
            }
        }
        Ok(FeeQuote {
            fee: Amount::from_base_units(self.expected_fee_wei()?),
            custom: Some(self.fee.custom(self.gas.limit())),
            max_amount: self.should_send_max.then_some(self.amount),
            levels,
        })
    }
}

pub(crate) fn send_max_amount(
    asset: AssetId,
    native_balance_wei: u128,
    token: Option<TokenHolding>,
    fee: FeePair,
    gas_limit: u64,
    stack_fees: StackFees,
) -> Result<Amount, EvmError> {
    if let Some(holding) = token {
        return Ok(Amount::from_base_units(holding.balance));
    }
    let reserved = reserved_wei(fee, gas_limit, stack_fees)?;
    native_balance_wei
        .checked_sub(reserved)
        .map(Amount::from_base_units)
        .ok_or_else(|| insufficient(asset, reserved, native_balance_wei))
}

/// L1 prices can rise between the oracle read and inclusion.
const DATA_FEE_HEADROOM_PCT: u64 = 200;

/// An OP Stack node refuses a transaction whose sender can't pay the gas, the data fee, and the
/// operator fee together.
fn reserved_wei(fee: FeePair, gas_limit: u64, stack_fees: StackFees) -> Result<u128, EvmError> {
    let l1_data_wei =
        units::scale_pct("L1 data fee", stack_fees.l1_data_wei, DATA_FEE_HEADROOM_PCT)?;
    let stack_wei = StackFees { l1_data_wei, ..stack_fees }.max_wei()?;
    fee.max_cost_wei(gas_limit)?
        .checked_add(stack_wei)
        .ok_or(EvmError::FeeOverflow { field: "max total fee" })
}

pub(crate) fn build(plan: &Plan, tokens: &TokenTable) -> Result<UnsignedTx, EvmError> {
    let worst_case_fee_wei = plan.worst_case_fee_wei()?;
    check_funding(plan)?;

    let token = plan.token.map(|holding| holding.token);
    let shape = Shape::of(token, plan.to, plan.amount.base_units(), plan.calldata.as_ref());
    let tx = payload::transaction(plan.params, plan.nonce, plan.gas.limit(), plan.fee, &shape);
    let built = EvmPayload::new(tx, plan.intent());
    let preview = preview::of(plan, &built, tokens, worst_case_fee_wei)?;
    Ok(UnsignedTx { preview, payload: TxPayload::new(built), replaces: None })
}

fn check_funding(plan: &Plan) -> Result<(), EvmError> {
    if let Some(holding) = plan.token {
        check_token_funding(plan.asset, plan.amount.base_units(), holding)?;
    }
    let needed_wei = plan.native_cost_wei()?;
    if needed_wei > plan.native_balance_wei {
        return Err(insufficient(plan.params.native(), needed_wei, plan.native_balance_wei));
    }
    Ok(())
}

pub(crate) const fn check_token_funding(
    asset: AssetId,
    wanted: u128,
    holding: TokenHolding,
) -> Result<(), EvmError> {
    if wanted > holding.balance {
        return Err(insufficient(asset, wanted, holding.balance));
    }
    Ok(())
}

const fn insufficient(asset: AssetId, needed: u128, available: u128) -> EvmError {
    EvmError::InsufficientFunds {
        asset,
        needed: Amount::from_base_units(needed),
        available: Amount::from_base_units(available),
    }
}

pub(crate) fn payload_of<'a>(
    tx: &'a UnsignedTx,
    params: &EvmParams,
) -> Result<&'a EvmPayload, EvmError> {
    let chain = tx.chain();
    if chain != params.chain {
        return Err(EvmError::ForeignChain { chain });
    }
    let payload: &EvmPayload = tx.payload.read().ok_or(EvmError::Payload)?;
    let chain_id = payload.tx().chain_id;
    if chain_id != params.chain_id {
        return Err(EvmError::ForeignChainId { chain_id });
    }
    Ok(payload)
}

/// An endpoint's echoed hash isn't trusted, because a different one would break
/// receipt lookup and replacement.
pub(crate) async fn deliver(client: &EvmClient, tx: &SignedTx, txid: B256) -> Result<(), EvmError> {
    match client.send_raw(tx.raw.as_bytes()).await {
        Ok(hash) => {
            if hash != txid {
                tracing::warn!(
                    target: TARGET,
                    "the endpoint echoed a transaction hash other than the one it was sent"
                );
            }
            Ok(())
        }
        Err(EvmError::Rejected(rejection)) if rejection.retry == RetryPolicy::AlreadyLanded => {
            Ok(())
        }
        // A gateway can deliver a payment and pass on the refusal of its own second copy.
        Err(EvmError::Rejected(_))
            if client.receipts(&[txid]).await.is_ok_and(|found| found[0].is_some()) =>
        {
            Ok(())
        }
        Err(other) => Err(other),
    }
}

#[cfg(test)]
mod tests {
    use jelly_core::{ChainId, FeeLevel};

    use super::*;
    use crate::fee::{GasSource, OperatorFee};
    use crate::fixtures::{ETHEREUM, address};
    use crate::rpc::FeeHistory;

    const GWEI: u128 = 1_000_000_000;

    fn plan(market: Option<FeeMarket>, fee: FeePair) -> Plan {
        Plan {
            params: &ETHEREUM,
            from: address(1),
            to: address(2),
            asset: AssetId::Native(ChainId::Ethereum),
            token: None,
            amount: Amount::from_base_units(GWEI),
            should_send_max: false,
            reduced_from: None,
            nonce: 7,
            is_nonce_pinned: false,
            missing_nonce: None,
            waits_for: None,
            market,
            fee,
            gas: GasLimit::new(21_000, GasSource::UserOverride, &ETHEREUM).expect("a limit"),
            gas_warning: None,
            calldata: None,
            native_balance_wei: 5 * GWEI,
            replaces: None,
            is_cancel: false,
            stack_fees: StackFees::default(),
        }
    }

    #[test]
    fn a_quote_prices_every_level_at_the_plans_gas_and_stack_fees() {
        let history: FeeHistory = serde_json::from_str(
            r#"{"baseFeePerGas":["0x2540be400","0x2540be400"],
                "reward":[["0x3b9aca00","0x77359400","0xb2d05e00"]]}"#,
        )
        .expect("the recorded answer decodes");
        let market = FeeMarket::from_history(&history, &ETHEREUM).expect("a market");
        let stack_fees =
            StackFees { l1_data_wei: 2, operator: OperatorFee { expected_wei: 3, max_wei: 9 } };
        let quote = Plan { stack_fees, ..plan(Some(market), market.level(FeeLevel::Fast)) }
            .quote()
            .expect("a quote");
        let levels: Vec<FeeLevel> = quote.levels.iter().map(|level| level.level).collect();
        assert_eq!(levels, FeeLevel::ALL);
        for row in &quote.levels {
            let tip = market.level(row.level).max_priority_fee_per_gas();
            assert_eq!(row.fee.base_units(), (10 * GWEI + tip) * 21_000 + 5, "{}", row.level);
        }
        assert_eq!(
            quote.levels.last().map(|row| row.fee),
            Some(quote.fee),
            "the level the plan pays is the one it quotes"
        );

        let floor = FeePair::new(50 * GWEI, 5 * GWEI).expect("a pair");
        let replacing = Plan { replaces: Some(floor), ..plan(Some(market), floor) };
        for row in replacing.quote().expect("a quote").levels {
            assert_eq!(
                row.fee.base_units(),
                (10 * GWEI + 5 * GWEI) * 21_000,
                "{} is raised to the slot's floor",
                row.level
            );
        }
    }
}
