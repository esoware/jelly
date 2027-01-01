use jelly_core::{Amount, SendAmount, TxPayload, TxRequest, UnsignedTx, random_bytes};
use monero_address::MoneroAddress;
use monero_interface::FeeRate;
use monero_wallet::OutputWithDecoys;
use monero_wallet::ringct::RctType;
use monero_wallet::send::{Change, SendError, SignableTransaction};
use zeroize::Zeroizing;

use crate::account::MoneroAccount;
use crate::address::parse_recipient;
use crate::balance::MoneroBalance;
use crate::config::MoneroConfig;
use crate::decoys::RingMaker;
use crate::error::MoneroError;
use crate::fee::{self, Chosen, MoneroPriority};
use crate::params::ASSET;
use crate::payload::UnsignedPayload;
use crate::preview;
use crate::state::OwnedOutput;
use crate::subaddress::Subaddress;
use crate::watched::Watched;

/// A quote and a build share this parse, so a bad request fails at the quote.
#[derive(Debug)]
pub(crate) struct Request {
    pub recipient: MoneroAddress,
    pub subaddress: Subaddress,
    pub fee: Chosen,
    /// `None` for a sweep.
    pub target_piconero: Option<u64>,
}

impl Request {
    pub(crate) fn parse(request: &TxRequest, watched: &Watched) -> Result<Self, MoneroError> {
        if request.asset != ASSET {
            return Err(MoneroError::ForeignAsset { asset: request.asset });
        }
        let address_id = request.sole_source().ok_or(MoneroError::NotOneSource)?;
        let subaddress =
            watched.subaddress_of(address_id).ok_or(MoneroError::NotWatched { address_id })?;
        let recipient = parse_recipient(&request.to)?;
        let fee = Chosen::try_from(&request.fee)?;
        let target_piconero = match request.amount {
            SendAmount::Max => None,
            SendAmount::Exact { value } => {
                Some(u64::try_from(value.base_units()).map_err(|_| MoneroError::AmountTooLarge)?)
            }
        };
        Ok(Self { recipient, subaddress, fee, target_piconero })
    }

    /// The coins to spend, in turn, from `spendable`, which comes largest first. A sweep empties the
    /// chosen address, and a payment takes that address's coins first.
    pub(crate) fn coins<'a>(
        &self,
        mut spendable: Vec<&'a OwnedOutput>,
        rate: FeeRate,
        max_inputs: usize,
    ) -> Vec<&'a OwnedOutput> {
        let is_own = |coin: &&OwnedOutput| coin.subaddress() == self.subaddress;
        spendable.retain(|coin| fee::is_worth_spending(coin.amount(), rate));
        let Some(target_piconero) = self.target_piconero else {
            spendable.retain(is_own);
            return spendable;
        };
        let mut chosen: Vec<&OwnedOutput> = Vec::new();
        for should_be_own in [true, false] {
            let mut close = Vec::new();
            for coin in spendable.iter().copied().filter(|coin| is_own(coin) == should_be_own) {
                if chosen.len() >= max_inputs {
                    break;
                }
                // Rings around two outputs of one time are the plainest sign of a real spend.
                if chosen.iter().all(|known| known.height().abs_diff(coin.height()) >= 10) {
                    chosen.push(coin);
                } else {
                    close.push(coin);
                }
            }
            chosen.append(&mut close);
        }
        chosen.truncate(max_inputs);
        let held: u128 = chosen.iter().map(|coin| u128::from(coin.amount())).sum();
        let fee = fee::estimate_fee(rate, chosen.len()).base_units();
        let needed = u128::from(target_piconero) + fee;
        // With too many small ones first, only the largest can fit into one transaction.
        if held < needed { spendable } else { chosen }
    }
}

/// No `Debug`, because the candidates carry their key offsets.
pub(crate) struct Plan {
    pub recipient: MoneroAddress,
    pub from: String,
    pub subaddress: Subaddress,
    /// `None` for a sweep.
    pub target_piconero: Option<u64>,
    /// `None` for a custom rate.
    pub priority: Option<MoneroPriority>,
    pub rate: FeeRate,
    /// In the order to spend them.
    pub candidates: Vec<OwnedOutput>,
    /// What the coins past the most inputs hold.
    pub left_out: Amount,
    pub balance: MoneroBalance,
    pub scan_gap: u64,
}

/// No `Debug`, because the signable transaction carries the outgoing view key.
pub(crate) struct Built {
    pub signable: SignableTransaction,
    pub input_count: usize,
    pub input_sum_piconero: u64,
    pub sent_piconero: u64,
    pub fee_piconero: u64,
    pub change_piconero: u64,
}

pub(crate) async fn build(
    rings: &RingMaker<'_>,
    config: &MoneroConfig,
    account: &MoneroAccount,
    plan: &Plan,
) -> Result<UnsignedTx, MoneroError> {
    let wanted = fee::inputs_for(
        plan.candidates.iter().map(OwnedOutput::amount),
        plan.target_piconero,
        plan.rate,
    );
    // Refused here, before a node hears of a ring.
    let held = total_of(&plan.candidates, wanted);
    let target = u128::from(plan.target_piconero.unwrap_or_default());
    let with_fee = target + fee::estimate_fee(plan.rate, wanted).base_units();
    if held < with_fee {
        if held + plan.left_out.base_units() >= with_fee {
            return Err(MoneroError::TooManyInputs { maximum: config.max_inputs });
        }
        let spendable = plan.balance.spendable().base_units();
        let (needed, available) = match plan.target_piconero {
            Some(_) if spendable < target => (target, spendable),
            Some(_) if spendable < with_fee => (with_fee, spendable),
            // Coins that cost more to spend than they hold can add up to more than is needed.
            Some(_) | None => (with_fee, held),
        };
        return Err(MoneroError::InsufficientFunds {
            asset: ASSET,
            needed: Amount::from_base_units(needed),
            available: Amount::from_base_units(available),
        });
    }

    let built = assemble(rings, config, account, plan, wanted).await?;
    let distribution = rings.distribution;
    let preview = preview::of(plan, &built, distribution.height());
    let payload = TxPayload::new(UnsignedPayload {
        signable: built.signable,
        public_spend: account.public_spend(),
        build_height: distribution.height(),
        subaddress: plan.subaddress,
        endpoint: distribution.endpoint().to_owned(),
    });
    Ok(UnsignedTx { preview, payload, replaces: None })
}

async fn assemble(
    rings: &RingMaker<'_>,
    config: &MoneroConfig,
    account: &MoneroAccount,
    plan: &Plan,
    mut wanted: usize,
) -> Result<Built, MoneroError> {
    let change =
        Change::new(account.view_pair().clone(), plan.subaddress.account_primary().index());
    // The outgoing view key seeds the ephemeral secrets, and anyone holding it can
    // identify the transaction. The loop below only re-prices one build, and at most
    // one attempt becomes a transaction.
    let outgoing_view_key =
        random_bytes::<32>().map_err(|source| MoneroError::Entropy { source })?;
    let max_inputs = plan.candidates.len();
    let mut inputs: Vec<OutputWithDecoys> = Vec::with_capacity(wanted);

    loop {
        if inputs.len() < wanted {
            inputs.extend(rings.make(&plan.candidates[inputs.len()..wanted]).await?);
        }
        let input_sum = u64::try_from(total_of(&plan.candidates, wanted))
            .map_err(|_| MoneroError::AmountTooLarge)?;
        match resolve_sweep(&inputs, plan, input_sum, &change, &outgoing_view_key) {
            Ok(signable) => {
                let fee = signable.necessary_fee();
                let sent = plan.target_piconero.unwrap_or(input_sum - fee);
                return Ok(Built {
                    signable,
                    input_count: wanted,
                    input_sum_piconero: input_sum,
                    sent_piconero: sent,
                    fee_piconero: fee,
                    change_piconero: input_sum - sent - fee,
                });
            }
            Err(SendError::NotEnoughFunds { .. }) if wanted < max_inputs => {
                wanted += 1;
            }
            Err(SendError::NotEnoughFunds { inputs, necessary_fee, .. }) => {
                if !plan.left_out.is_zero() {
                    return Err(MoneroError::TooManyInputs { maximum: config.max_inputs });
                }
                return Err(MoneroError::InsufficientFunds {
                    asset: ASSET,
                    needed: Amount::from_base_units(
                        u128::from(plan.target_piconero.unwrap_or_default())
                            + u128::from(necessary_fee.unwrap_or_default()),
                    ),
                    available: Amount::from(inputs),
                });
            }
            Err(other) => return Err(MoneroError::Build(other)),
        }
    }
}

/// The weight doesn't depend on the amounts, which are encrypted and fixed size, so one
/// correction settles a sweep.
fn resolve_sweep(
    inputs: &[OutputWithDecoys],
    plan: &Plan,
    input_sum: u64,
    change: &Change,
    outgoing_view_key: &Zeroizing<[u8; 32]>,
) -> Result<SignableTransaction, SendError> {
    let build_signable = |value: u64| {
        SignableTransaction::new(
            RctType::ClsagBulletproofPlus,
            outgoing_view_key.clone(),
            inputs.to_vec(),
            vec![(plan.recipient, value)],
            change.clone(),
            Vec::new(),
            plan.rate,
        )
    };

    if let Some(value) = plan.target_piconero {
        return build_signable(value);
    }

    // One piconero is a valid placeholder exactly when the inputs can pay a fee, which
    // is when a sweep is possible.
    let fee = build_signable(1)?.necessary_fee();
    build_signable(input_sum - fee)
}

fn total_of(candidates: &[OwnedOutput], count: usize) -> u128 {
    candidates.iter().take(count).map(|candidate| u128::from(candidate.amount())).sum()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::{account, recorded_outputs};

    /// wallet2's `one_out_of_N` test, in `tests/unit_tests/output_selection.cpp`, and the first
    /// picks of its `order` test.
    #[test]
    fn coins_unlikely_to_share_a_past_are_taken_first() {
        let request = Request {
            recipient: parse_recipient(&account().address(0, 0)).expect("an address"),
            subaddress: Subaddress::PRIMARY,
            fee: Chosen::Rate(1),
            target_piconero: Some(12_000),
        };
        let rate = FeeRate::new(1, 1).expect("a rate");
        let coin = recorded_outputs().swap_remove(0);
        let one_out_of_n = [1_000, 1_000, 1_000, 1_000, 1_000, 1_000, 700, 1_000, 1_000, 1_000];
        for (heights, expected) in
            [(&one_out_of_n[..], [1_000, 700]), (&[700, 700, 704, 716, 701], [700, 716])]
        {
            let at = |&height| {
                OwnedOutput::new(coin.output().clone(), height, 0, coin.key_image(), None)
            };
            let coins: Vec<OwnedOutput> = heights.iter().map(at).collect();
            let chosen = request.coins(coins.iter().collect(), rate, 140);
            let first: Vec<u64> = chosen.iter().take(2).map(|coin| coin.height()).collect();
            assert_eq!(first, expected);
        }
    }
}
