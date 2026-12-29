use jelly_core::{
    Amount, FeeLevel, FeeQuote, FeeSelection, LevelFee, SendAmount, TxPayload, TxRequest,
    UnsignedTx,
};
use solana_hash::Hash;
use solana_pubkey::Pubkey;

use crate::client::{Balances, SolanaClient};
use crate::config::{NATIVE, SolanaConfig};
use crate::error::SolanaError;
use crate::fee::{self, ComputeUnits, Pricing};
use crate::payload::SolanaPayload;
use crate::pending::BLOCKHASH_BLOCKS;
use crate::preview::sol_text;
use crate::rent::RentQuote;
use crate::route::{Leg, Route};
use crate::rpc::Simulation;
use crate::state::States;
use crate::token::TokenTable;
use crate::watched::Watched;
use crate::{address, preview, sign};

const TARGET: &str = "jelly::solana::send";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Chosen {
    Level(FeeLevel),
    Lamports(u64),
}

fn chosen_priority_fee(selection: &FeeSelection) -> Result<Chosen, SolanaError> {
    match *selection {
        FeeSelection::Level { level } => Ok(Chosen::Level(level)),
        FeeSelection::Solana { ref priority_fee_lamports } => {
            let lamports = priority_fee_lamports
                .trim()
                .parse::<u64>()
                .map_err(|_| SolanaError::NotAnInteger { field: "the priority fee in lamports" })?;
            if lamports > fee::MAX_CHOSEN_PRIORITY_FEE_LAMPORTS {
                return Err(SolanaError::PriorityFeeAboveMaximum);
            }
            Ok(Chosen::Lamports(lamports))
        }
        FeeSelection::Rate { .. } | FeeSelection::Evm { .. } | FeeSelection::Total { .. } => {
            Err(SolanaError::ForeignFeeSelection)
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Inputs<'a> {
    pub(crate) client: &'a SolanaClient,
    pub(crate) config: &'a SolanaConfig,
    pub(crate) states: &'a States,
    pub(crate) watched: &'a [Watched],
    pub(crate) tokens: &'a TokenTable,
}

pub(crate) async fn resolve(inputs: &Inputs<'_>, request: &TxRequest) -> Result<Plan, SolanaError> {
    let token = inputs.tokens.of_asset(inputs.client, request.asset).await?;
    let chosen_fee = chosen_priority_fee(&request.fee)?;
    let address_id = request.sole_source().ok_or(SolanaError::NotOneSource)?;
    let payer = sender(inputs, address_id)?;
    let recipient = address::parse("recipient", &request.to)?;

    let mut route = match token {
        None => Route::native(payer, recipient),
        Some(token) => Route::token(payer, recipient, token),
    };
    route.memo = request.comment.clone().filter(|comment| !comment.is_empty());
    let sampled_accounts = route.writable_accounts();
    let block_height = inputs.states.block_height();
    // Before the balance, so one that a pass settles in between isn't missed.
    let sends = inputs.states.in_flight(address_id);
    let (reads, optional) = tokio::join!(
        inputs.client.build_reads(&route, block_height, &sends),
        inputs.client.optional_reads(&route)
    );
    let reads = reads?;
    match (&mut route.leg, reads.destination) {
        (Leg::Token { destination, .. }, Some(found)) => {
            *destination = found.account;
            route.has_destination_account = found.is_open;
        }
        (Leg::Native | Leg::Token { .. }, _) => {
            route.has_destination_account = reads.recipient_program.is_some();
        }
    }
    // A recipient that is itself the token account to credit wasn't in the fee sample.
    let optional = if route.writable_accounts() == sampled_accounts {
        optional
    } else {
        inputs.client.optional_reads(&route).await
    };

    let account_rent = RentQuote::new(0, optional.account_rent_lamports);
    let token_account_rent = token
        .filter(|_| route.is_account_creation())
        .map(|token| RentQuote::new(token.account_bytes(), optional.token_account_rent_lamports));

    let probe = probe_amount(request, route.leg, reads.lamports, reads.available.spendable);
    let (units, has_failed_simulation) = compute_units(inputs.client, &route, probe).await?;
    let market = FeeLevel::ALL.map(|level| {
        Pricing::sampled(
            &optional.fee_samples,
            level,
            units.limit(),
            inputs.config.max_level_priority_fee_lamports,
        )
    });
    let pricing = match chosen_fee {
        Chosen::Lamports(lamports) => Pricing::chosen(lamports, units.limit()),
        Chosen::Level(level) => level.pick(market),
    };
    let amount = match request.amount {
        SendAmount::Max => send_max_amount(route.leg, &reads.available, pricing, units)?,
        SendAmount::Exact { value } => {
            u64::try_from(value.base_units()).map_err(|_| SolanaError::AmountTooLarge)?
        }
    };

    Ok(Plan {
        route,
        amount,
        should_send_max: request.amount == SendAmount::Max,
        units,
        has_failed_simulation,
        pricing,
        market,
        blockhash: reads.blockhash.blockhash,
        // One endpoint's word, and too low a height calls a payment dead that can still land.
        expiry_height: reads
            .blockhash
            .last_valid_block_height
            .max(block_height.saturating_add(BLOCKHASH_BLOCKS)),
        lamports: reads.lamports,
        available: reads.available,
        account_rent,
        token_account_rent,
        recipient_program: reads.recipient_program,
    })
}

/// A Solana account may be drained to exactly zero, so a native send-max is the balance
/// less the fee.
fn send_max_amount(
    leg: Leg,
    balances: &Balances,
    pricing: Pricing,
    units: ComputeUnits,
) -> Result<u64, SolanaError> {
    if let Leg::Token { .. } = leg {
        return Ok(balances.spendable);
    }
    let fee = pricing.fee(units)?;
    balances.lamports.checked_sub(fee).ok_or_else(|| SolanaError::InsufficientFunds {
        asset: NATIVE,
        needed: Amount::from(fee),
        available: Amount::from(balances.lamports),
    })
}

fn sender(inputs: &Inputs<'_>, address_id: i64) -> Result<Pubkey, SolanaError> {
    inputs.states.sends.ensure_readable().map_err(SolanaError::Cursor)?;
    inputs
        .watched
        .iter()
        .find(|entry| entry.address_id == address_id)
        .map(|entry| entry.owner)
        .ok_or(SolanaError::NotWatched { address_id })
}

/// With whether the test run failed. The review only warns of it, since the node may not have seen
/// money that just arrived.
async fn compute_units(
    client: &SolanaClient,
    route: &Route,
    probe: u64,
) -> Result<(ComputeUnits, bool), SolanaError> {
    // The simulation replaces the blockhash, so the probe carries none.
    let message = route.compile(probe, ComputeUnits::MAX, 0, Hash::default());
    let (consumed, has_failed) = match client.simulate(&message).await {
        // Only for a fee payer the system program doesn't own, which no signature can change.
        Ok(Simulation { err: Some(failure), .. }) if failure.name() == "InvalidAccountForFee" => {
            return Err(SolanaError::PayerNotAWallet);
        }
        Ok(simulation) if simulation.err.is_some() => (None, true),
        Ok(simulation) => (simulation.units_consumed, false),
        Err(error) => {
            tracing::warn!(
                target: TARGET,
                %error,
                "a compute unit measurement failed; the compiled limit is used and the \
                 preview says so"
            );
            (None, false)
        }
    };
    let measured = consumed.filter(|units| *units > 0).map(ComputeUnits::measured);
    let compiled = || ComputeUnits::compiled(route.shape(), route.memo.as_deref());
    Ok((measured.and_then(Result::ok).unwrap_or_else(compiled), has_failed))
}

/// The amount of the payment, so that a failure is about the payment.
///
/// Pending sends haven't landed in it, so a native send-max is simulated at the whole balance.
fn probe_amount(request: &TxRequest, leg: Leg, lamports: u64, spendable: u64) -> u64 {
    let wanted = match (request.amount, leg) {
        (SendAmount::Exact { value }, _) => {
            u64::try_from(value.base_units()).unwrap_or(u64::MAX).min(spendable)
        }
        (SendAmount::Max, Leg::Native) => lamports.saturating_sub(fee::LAMPORTS_PER_SIGNATURE),
        (SendAmount::Max, Leg::Token { .. }) => spendable,
    };
    wanted.max(1)
}

#[derive(Debug, Clone)]
pub(crate) struct Plan {
    pub(crate) route: Route,
    pub(crate) amount: u64,
    pub(crate) should_send_max: bool,
    pub(crate) units: ComputeUnits,
    pub(crate) has_failed_simulation: bool,
    pub(crate) pricing: Pricing,
    /// In [`FeeLevel::ALL`] order.
    pub(crate) market: [Pricing; 3],
    pub(crate) blockhash: Hash,
    pub(crate) expiry_height: u64,
    pub(crate) lamports: u64,
    pub(crate) available: Balances,
    pub(crate) account_rent: RentQuote,
    pub(crate) token_account_rent: Option<RentQuote>,
    pub(crate) recipient_program: Option<Pubkey>,
}

impl Plan {
    pub(crate) fn fee(&self) -> Result<u64, SolanaError> {
        self.pricing.fee(self.units)
    }

    pub(crate) fn priority_fee(&self) -> Result<u64, SolanaError> {
        fee::priority_fee(self.pricing.micro_lamports_per_unit, self.units.limit())
            .ok_or(SolanaError::Overflow { what: "the priority fee" })
    }

    pub(crate) fn quote(&self) -> Result<FeeQuote, SolanaError> {
        let fee = self.fee()?;
        let max_amount = self.should_send_max.then(|| Amount::from(self.amount));
        let levels = FeeLevel::ALL
            .into_iter()
            .zip(self.market)
            .map(|(level, pricing)| {
                pricing.fee(self.units).map(|lamports| LevelFee {
                    level,
                    fee: Amount::from(lamports),
                    target_blocks: None,
                })
            })
            .collect::<Result<_, _>>()?;
        Ok(FeeQuote {
            fee: Amount::from(fee),
            custom: Some(FeeSelection::Solana {
                priority_fee_lamports: self.priority_fee()?.to_string(),
            }),
            max_amount,
            levels,
        })
    }

    fn deposit(&self) -> u64 {
        self.token_account_rent.map_or(0, RentQuote::lamports)
    }

    pub(crate) fn lamports_out(&self) -> Result<u64, SolanaError> {
        let mut total = self
            .fee()?
            .checked_add(self.deposit())
            .ok_or(SolanaError::Overflow { what: "the total cost" })?;
        if matches!(self.route.leg, Leg::Native) {
            total = total
                .checked_add(self.amount)
                .ok_or(SolanaError::Overflow { what: "the total cost" })?;
        }
        Ok(total)
    }

    /// Why the network would refuse what the transfer leaves in either account.
    pub(crate) fn rent_shortfall(&self, remainder: u64) -> Option<String> {
        let minimum = self.account_rent.lamports();
        let is_new_account =
            matches!(self.route.leg, Leg::Native) && !self.route.has_destination_account;
        // An account that is below it already may go on to spend.
        if remainder > 0 && remainder < minimum && self.lamports >= minimum {
            Some(format!(
                "This leaves {}, below the {} rent minimum. The network will reject this transfer.",
                sol_text(remainder),
                sol_text(minimum)
            ))
        } else if is_new_account && self.amount < minimum {
            Some(format!(
                "The recipient needs a new account. The network will reject {} because it is below the {} rent minimum.",
                sol_text(self.amount),
                sol_text(minimum)
            ))
        } else {
            None
        }
    }

    /// The same payment at the same fee, in other bytes.
    fn vary(&mut self) -> Result<(), SolanaError> {
        let priority_fee = self.priority_fee()?;
        self.units = self.units.one_more();
        self.pricing = self.pricing.spread(priority_fee, self.units.limit());
        Ok(())
    }

    fn payload(&self) -> SolanaPayload {
        let message = self.route.compile(
            self.amount,
            self.units,
            self.pricing.micro_lamports_per_unit,
            self.blockhash,
        );
        SolanaPayload {
            message_bytes: message.serialize(),
            message,
            payer: self.route.payer,
            expiry_height: self.expiry_height,
            asset: self.route.leg.asset(),
            amount: self.amount,
            recipient: self.route.recipient.to_string(),
        }
    }
}

fn check_affordable(plan: &Plan) -> Result<u64, SolanaError> {
    if plan.amount == 0 {
        return Err(SolanaError::AmountZero);
    }
    if let Leg::Token { token, .. } = plan.route.leg {
        let held = plan.available.spendable;
        if plan.amount > held {
            return Err(SolanaError::InsufficientFunds {
                asset: token.asset(),
                needed: Amount::from(plan.amount),
                available: Amount::from(held),
            });
        }
    }
    let needed = plan.lamports_out()?;
    let remainder = plan.available.lamports.checked_sub(needed).ok_or_else(|| {
        SolanaError::InsufficientFunds {
            asset: NATIVE,
            needed: Amount::from(needed),
            available: Amount::from(plan.available.lamports),
        }
    })?;
    match plan.rent_shortfall(remainder) {
        Some(refusal) if !plan.account_rent.is_ceiling() => {
            Err(SolanaError::Invalid(refusal.into()))
        }
        _ => Ok(remainder),
    }
}

pub(crate) fn build(mut plan: Plan, states: &States) -> Result<UnsignedTx, SolanaError> {
    let remainder = check_affordable(&plan)?;
    let mut payload = plan.payload();
    while !states.claim_message(&payload.message_bytes, plan.expiry_height) {
        plan.vary()?;
        payload = plan.payload();
    }
    sign::check_size(sign::signed_size(payload.message_bytes.len()))?;
    let preview = preview::of(&plan, &payload, remainder)?;
    Ok(UnsignedTx { preview, payload: TxPayload::new(payload), replaces: None })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fee_selection_from_another_chain_is_refused_and_a_chosen_fee_is_read() {
        for level in FeeLevel::ALL {
            assert_eq!(
                chosen_priority_fee(&FeeSelection::Level { level }).expect("a level"),
                Chosen::Level(level)
            );
        }
        let chosen = |text: &str| {
            chosen_priority_fee(&FeeSelection::Solana { priority_fee_lamports: text.to_owned() })
        };
        assert_eq!(chosen(" 7 ").expect("a chosen fee"), Chosen::Lamports(7));
        assert_eq!(chosen("0").expect("no priority fee at all"), Chosen::Lamports(0));
        assert_eq!(chosen("1000000000").expect("one SOL"), Chosen::Lamports(1_000_000_000));
        assert!(matches!(chosen("1000000001"), Err(SolanaError::PriorityFeeAboveMaximum)));
        assert!(matches!(chosen("1.5"), Err(SolanaError::NotAnInteger { .. })));
        assert!(matches!(
            chosen_priority_fee(&FeeSelection::Rate { rate: String::from("3") }),
            Err(SolanaError::ForeignFeeSelection)
        ));
    }
}
