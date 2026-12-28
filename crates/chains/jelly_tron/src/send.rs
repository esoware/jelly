use std::time::Duration;

use jelly_core::{
    Amount, AssetId, Clock, FeeQuote, FeeSelection, SendAmount, Token, TxPayload, TxRequest,
    UnsignedTx,
};

use tokio::join;

use crate::abi;
use crate::address;
use crate::client::TronClient;
use crate::config::{TRX, TronConfig};
use crate::error::TronError;
use crate::fee::{self, Charge, OriginShare, TxCost};
use crate::params::ChainParams;
use crate::payload::TronPayload;
use crate::preview;
use crate::raw::{self, Header};
use crate::rpc::{Head, Resources};
use crate::state::States;
use crate::token::TokenTable;
use crate::watched::Watched;

const TARGET: &str = "jelly::tron::send";

/// Holds only what the bytes can't state. The rest is read back through
/// [`crate::payload::Facts`].
#[derive(Debug, Clone)]
pub(crate) struct Plan {
    /// How long after the head it was built at the send stays valid.
    pub(crate) window: Duration,
    /// Read only for a TRX transfer, since many a contract holds tokens for its users.
    pub(crate) is_to_contract: bool,
    /// Read only for a token build. A TRX transfer activates the recipient instead.
    pub(crate) is_to_inactive: bool,
    pub(crate) has_open_send: bool,
    pub(crate) params: ChainParams,
    pub(crate) cost: TxCost,
    pub(crate) payload: TronPayload,
}

impl Plan {
    pub(crate) fn unsigned(&self, tokens: &TokenTable) -> Result<UnsignedTx, TronError> {
        let facts = self.payload.facts(tokens)?;
        Ok(UnsignedTx {
            preview: preview::of(self, &facts, tokens),
            payload: TxPayload::new(self.payload.clone()),
            replaces: None,
        })
    }

    pub(crate) fn quote(
        &self,
        amount: SendAmount,
        tokens: &TokenTable,
    ) -> Result<FeeQuote, TronError> {
        let max_amount = match amount {
            SendAmount::Max => Some(self.payload.facts(tokens)?.amount),
            SendAmount::Exact { .. } => None,
        };
        Ok(FeeQuote {
            fee: Amount::from(self.cost.burn_sun),
            custom: None,
            max_amount,
            levels: Vec::new(),
        })
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Inputs<'a> {
    pub(crate) client: &'a TronClient,
    pub(crate) config: &'a TronConfig,
    pub(crate) params: ChainParams,
    pub(crate) tokens: &'a TokenTable,
    pub(crate) clock: &'a dyn Clock,
    pub(crate) states: &'a States,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Purpose {
    /// Never signed, so it saves the read of a reference block and claims no timestamp.
    Quote,
    Build,
}

/// The reads are sequential because the endpoint pacer admits only a small burst.
pub(crate) async fn resolve(
    inputs: &Inputs<'_>,
    request: &TxRequest,
    sender: &Watched,
    purpose: Purpose,
) -> Result<Plan, TronError> {
    let token = inputs.tokens.of_asset(request.asset)?;
    if !matches!(request.fee, FeeSelection::Level { .. }) {
        return Err(TronError::ForeignFeeSelection);
    }

    let to = address::Body::parse("recipient", &request.to)?;
    // java-tron's `TransferActuator` refuses a TRX transfer to its owner. A TRC-20 one is an
    // ordinary call.
    if token.is_none() && to == sender.body {
        return Err(TronError::TrxToSelf);
    }

    let client = inputs.client;
    if let Some(Token::Custom(custom)) = token
        && !inputs.states.is_checked(custom)
    {
        if !client.is_scaled_as_added(custom).await? {
            return Err(TronError::Rescaled);
        }
        inputs.states.mark_checked(custom);
    }
    let now_millis = inputs.clock.now_millis().ok().and_then(|now| i64::try_from(now).ok());
    let head = match now_millis {
        Some(now_millis) => client.head_near(now_millis).await?,
        None => client.newest_head(None).await?,
    };
    let resources = client.resources(&sender.address, &head).await?;
    let account = client.account(&sender.address, &head).await?;
    if !account.can_sign_alone(&sender.body) {
        return Err(TronError::KeyCannotSignAlone);
    }
    let window = inputs.config.expiration;
    let expiration_millis = head.block.millis_after(window)?;
    let header = match purpose {
        Purpose::Quote => Header::naming(&head.block, expiration_millis),
        Purpose::Build => {
            let mut header =
                Header::naming(&client.reference_block(&head).await, expiration_millis);
            header.timestamp_millis = inputs.states.claim_timestamp(header.timestamp_millis);
            header
        }
    };

    let common = Common {
        asset: request.asset,
        from: sender.body,
        to,
        amount: request.amount,
        params: inputs.params,
        resources,
        trx_balance_sun: account.balance_sun(),
        has_open_send: inputs.states.has_open_send(sender.address_id, head.block.timestamp_millis),
        head,
        window,
    };
    match token {
        None => native_transfer(client, &common, header).await,
        Some(token) => {
            let is_to_inactive = async {
                purpose == Purpose::Build
                    && client
                        .account(&common.to.to_string(), &common.head)
                        .await
                        .is_ok_and(|recipient| !recipient.is_activated())
            };
            let (plan, is_to_inactive) =
                join!(token_transfer(client, &common, header, token), is_to_inactive);
            Ok(Plan { is_to_inactive, ..plan? })
        }
    }
}

#[derive(Debug)]
struct Common {
    asset: AssetId,
    from: address::Body,
    to: address::Body,
    amount: SendAmount,
    params: ChainParams,
    resources: Resources,
    trx_balance_sun: u64,
    has_open_send: bool,
    head: Head,
    window: Duration,
}

impl Common {
    const fn plan(&self, cost: TxCost, raw_data: Vec<u8>) -> Plan {
        let payload = TronPayload::new(raw_data);
        Plan {
            window: self.window,
            is_to_contract: false,
            is_to_inactive: false,
            has_open_send: self.has_open_send,
            params: self.params,
            cost,
            payload,
        }
    }
}

async fn native_transfer(
    client: &TronClient,
    common: &Common,
    header: Header,
) -> Result<Plan, TronError> {
    let recipient = client.account(&common.to.to_string(), &common.head).await?;
    let charge = Charge {
        is_activation: !recipient.is_activated(),
        energy: None,
        params: common.params,
        resources: common.resources,
    };

    let built = match common.amount {
        SendAmount::Max => settle_send_max(common, &header, &charge)?,
        SendAmount::Exact { value } => {
            if value.is_zero() {
                return Err(TronError::AmountZero);
            }
            let amount_sun =
                u64::try_from(value.base_units()).map_err(|_| TronError::AmountTooLarge)?;
            let raw = raw::transfer(&header, &common.from, &common.to, amount_sun)?;
            let cost = charge.of(&raw)?;
            Built { amount_sun, raw, cost }
        }
    };

    let needed = u128::from(built.amount_sun) + u128::from(built.cost.burn_sun);
    if needed > u128::from(common.trx_balance_sun) {
        return Err(TronError::InsufficientFunds {
            asset: common.asset,
            needed: Amount::from_base_units(needed),
            available: Amount::from(common.trx_balance_sun),
        });
    }
    let is_to_contract = recipient.is_contract();
    Ok(Plan { is_to_contract, ..common.plan(built.cost, built.raw) })
}

async fn token_transfer(
    client: &TronClient,
    common: &Common,
    header: Header,
    token: Token,
) -> Result<Plan, TronError> {
    let held = client.token_balance(&common.from, token, &common.head).await?;
    let amount = match common.amount {
        SendAmount::Max => held,
        SendAmount::Exact { value } => value,
    };
    if amount.is_zero() {
        return Err(TronError::AmountZero);
    }
    if amount > held {
        return Err(TronError::InsufficientFunds {
            asset: common.asset,
            needed: amount,
            available: held,
        });
    }

    // A recipient that holds none of the token costs about twice the energy, for a fresh
    // storage slot.
    let energy =
        client.measure_transfer(&common.from, token, &common.to, amount, &common.head).await?;
    // The share only lowers the quoted burn and the balance check ignores it, so none is safe.
    let origin = client.origin_share(&common.from, token, &common.head).await.unwrap_or_else(|error| {
        tracing::debug!(
            target: TARGET,
            %error,
            "the deployer's energy share is unknown, so the quote charges the caller for all of it"
        );
        OriginShare::NONE
    });
    let fee_limit_sun = i64::try_from(fee::suggested_fee_limit(energy.needed, &common.params)?)
        .expect("at most the network maximum, an i64");
    let header = Header { fee_limit_sun, ..header };

    let charge = Charge {
        // A TRC-20 transfer never activates the recipient, since the balance lives in contract
        // storage.
        is_activation: false,
        energy: Some((energy, origin)),
        params: common.params,
        resources: common.resources,
    };
    let calldata = abi::encode_transfer(&common.to, amount.base_units());
    let raw = raw::trigger(
        &header,
        &common.from,
        &address::Body::parse("token contract", token.contract())?,
        calldata,
    );
    let cost = charge.of(&raw)?;

    let padded_sun = cost.padded_burn_sun(&common.params)?;
    if padded_sun > common.trx_balance_sun {
        return Err(TronError::InsufficientFunds {
            asset: TRX,
            needed: Amount::from(padded_sun),
            available: Amount::from(common.trx_balance_sun),
        });
    }
    Ok(common.plan(cost, raw))
}

#[derive(Debug)]
struct Built {
    amount_sun: u64,
    raw: Vec<u8>,
    cost: TxCost,
}

/// Every amount of one varint width costs the same, and a wider one never costs less.
///
/// Each width is priced separately, since a pool can cover a narrower transfer whole and leave
/// a wider one to burn in full.
fn settle_send_max(common: &Common, header: &Header, charge: &Charge) -> Result<Built, TronError> {
    let balance = common.trx_balance_sun;
    let build = |amount_sun: u64| -> Result<Built, TronError> {
        let raw = raw::transfer(header, &common.from, &common.to, amount_sun)?;
        let cost = charge.of(&raw)?;
        Ok(Built { amount_sun, raw, cost })
    };

    let mut widest = balance;
    loop {
        let priced = build(widest)?;
        let burn = priced.cost.burn_sun;
        // A varint carries seven bits a byte, and a zero amount is never sent.
        let narrowest = 1u64 << (widest.max(1).ilog2() / 7 * 7);
        if let Some(affordable) = balance.checked_sub(burn).filter(|amount| *amount >= narrowest) {
            return if affordable >= widest { Ok(priced) } else { build(affordable) };
        }
        if narrowest == 1 {
            return Err(TronError::InsufficientFunds {
                asset: common.asset,
                needed: Amount::from_base_units(u128::from(burn) + 1),
                available: Amount::from(balance),
            });
        }
        widest = narrowest - 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fee::BandwidthSource;
    use crate::fixtures::{body, head, header, resources};
    use crate::test_util::{OWNER, RECIPIENT};

    fn common(balance: u64, resources: Resources) -> Common {
        Common {
            asset: TRX,
            from: body(OWNER),
            to: body(RECIPIENT),
            amount: SendAmount::Max,
            params: ChainParams::FALLBACK,
            resources,
            trx_balance_sun: balance,
            has_open_send: false,
            head: head(),
            window: Duration::from_secs(600),
        }
    }

    fn charge(common: &Common, is_activation: bool) -> Charge {
        Charge { is_activation, energy: None, params: common.params, resources: common.resources }
    }

    #[test]
    fn send_max_on_a_covered_pool_sends_the_whole_balance() {
        let common = common(100_000_000, resources(0, 0, 0));
        let settled =
            settle_send_max(&common, &header(), &charge(&common, false)).expect("it settles");
        assert_eq!(settled.cost.bandwidth.source, BandwidthSource::Free);
        assert_eq!(settled.cost.burn_sun, 0);
        assert_eq!(settled.amount_sun, 100_000_000, "nothing burns, so nothing is held back");
    }

    #[test]
    fn send_max_settles_near_a_varint_boundary_without_ever_overspending() {
        let price = ChainParams::FALLBACK.bandwidth_price_sun;
        for balance in [
            266_000,
            266_001,
            267_000,
            300_000,
            16_383_999,
            16_384_000,
            2_097_152_000,
            100_000_000,
            1_000_000_000,
        ] {
            let common = common(balance, resources(600, 0, 0));
            let settled =
                settle_send_max(&common, &header(), &charge(&common, false)).expect("it settles");
            let spent = u128::from(settled.amount_sun) + u128::from(settled.cost.burn_sun);
            assert!(spent <= u128::from(balance), "overspent at {balance}");
            let left = u128::from(balance) - spent;
            assert!(left <= u128::from(price), "left {left} behind at {balance}");
        }
    }

    #[test]
    fn a_balance_that_cannot_pay_its_own_bandwidth_is_refused() {
        let common = common(1_000, resources(600, 0, 0));
        let error = settle_send_max(&common, &header(), &charge(&common, false))
            .expect_err("a transfer that cannot pay for itself");
        assert!(matches!(error, TronError::InsufficientFunds { .. }), "{error:?}");
    }

    #[test]
    fn send_max_settles_on_an_amount_the_free_allowance_covers_when_a_wider_one_would_burn() {
        // 2^28 is the first amount with a five-byte varint.
        const BOUNDARY: u64 = 268_435_456;
        let points = |amount: u64| {
            let raw = raw::transfer(&header(), &body(OWNER), &body(RECIPIENT), amount)
                .expect("a transfer builds");
            raw::bandwidth_points(&raw)
        };
        let short_points = points(BOUNDARY - 1);
        assert!(points(BOUNDARY) > short_points, "the wider amount costs one more byte");
        let balance = BOUNDARY + 500;
        let common = common(balance, resources(600 - short_points, 0, 0));

        let settled =
            settle_send_max(&common, &header(), &charge(&common, false)).expect("it settles");
        let spent = u128::from(settled.amount_sun) + u128::from(settled.cost.burn_sun);
        let left = u128::from(balance) - spent;
        let price = u128::from(ChainParams::FALLBACK.bandwidth_price_sun);
        assert!(
            left <= price,
            "expected send-max to leave at most one byte's bandwidth cost ({price} sun) behind, \
             because {} sun fits the free allowance and costs nothing, but it sent {} sun with a \
             {} sun burn and left {left} sun behind",
            BOUNDARY - 1,
            settled.amount_sun,
            settled.cost.burn_sun
        );
    }

    #[test]
    fn send_max_on_an_activation_leaves_exactly_the_flat_charge_behind() {
        let common = common(100_000_000, resources(600, 0, 0));
        let settled =
            settle_send_max(&common, &header(), &charge(&common, true)).expect("it settles");
        assert_eq!(settled.cost.burn_sun, 1_100_000);
        assert_eq!(settled.amount_sun, 98_900_000);
    }
}
