use jelly_core::{Clock, FeeSelection, SendAmount, TxRequest};

use crate::address::{XrpDestination, classic_address};
use crate::client::{AccountRoot, Ledger, NetworkFee, XrpClient};
use crate::config::{MAX_DELETION_FEE_DROPS, MAX_FEE_DROPS, VALIDITY_LEDGERS, XRP};
use crate::error::XrpError;
use crate::node::is_current;
use crate::payload::{Payment, SendKind};
use crate::state::States;
use crate::watched::Watched;

const CHOOSE_SOURCE: &str = "Choose an XRP source address.";

pub(crate) struct Resolved {
    pub(crate) source_id: i64,
    pub(crate) payment: Payment,
    pub(crate) normal_fee_drops: Option<u64>,
}

fn chosen_fee_drops(selection: &FeeSelection) -> Result<Option<u64>, XrpError> {
    match *selection {
        FeeSelection::Level { .. } => Ok(None),
        FeeSelection::Total { fee } => {
            u64::try_from(fee.base_units()).map(Some).map_err(|_| XrpError::FeeAboveMaximum)
        }
        FeeSelection::Rate { .. } | FeeSelection::Evm { .. } | FeeSelection::Solana { .. } => {
            Err(XrpError::Invalid("Choose an XRP fee level or a fee in XRP."))
        }
    }
}

const fn payment_fee_drops(
    network: NetworkFee,
    chosen_drops: Option<u64>,
) -> Result<u64, XrpError> {
    match chosen_drops {
        None if network.normal_drops > MAX_FEE_DROPS => {
            Err(XrpError::Invalid("The XRP network fee is unusually high. Try again later."))
        }
        None => Ok(network.normal_drops),
        Some(fee_drops) if fee_drops < network.minimum_drops => {
            Err(XrpError::FeeBelowMinimum { fee_drops, minimum_drops: network.minimum_drops })
        }
        Some(fee_drops) if fee_drops > MAX_FEE_DROPS => Err(XrpError::FeeAboveMaximum),
        Some(fee_drops) => Ok(fee_drops),
    }
}

pub(crate) async fn resolve(
    client: &XrpClient,
    states: &States,
    clock: &dyn Clock,
    watched: &[Watched],
    request: &TxRequest,
) -> Result<Resolved, XrpError> {
    states.sends.ensure_readable()?;
    if request.asset != XRP {
        return Err(XrpError::Invalid("Choose XRP."));
    }
    let chosen_drops = chosen_fee_drops(&request.fee)?;
    let source_id = request.sole_source().ok_or(XrpError::Invalid(CHOOSE_SOURCE))?;
    let from = watched
        .iter()
        .find(|entry| entry.address_id == source_id)
        .map(|entry| entry.address.clone())
        .ok_or(XrpError::Invalid(CHOOSE_SOURCE))?;
    let XrpDestination { account: destination, tag: embedded_tag } =
        XrpDestination::parse(&request.to).map_err(|_| {
            XrpError::Invalid("Enter a valid XRP mainnet address or payment request.")
        })?;
    if let (Some(embedded), Some(explicit)) = (embedded_tag, request.destination_tag)
        && embedded != explicit
    {
        return Err(XrpError::Invalid("The address and destination tag do not match."));
    }
    // rippled reads the zero account as a missing destination.
    if destination == [0; 20] {
        return Err(XrpError::Invalid("The XRP Ledger accepts no payments to this address."));
    }
    let destination_tag = embedded_tag.or(request.destination_tag);
    let to = classic_address(&destination);
    if from == to {
        return Err(XrpError::Invalid("Choose a different XRP recipient address."));
    }
    let ledger = client.newest_ledger(clock).await?;
    if !is_current(ledger.close_time, clock.now_secs()?) {
        return Err(XrpError::Invalid(
            "The newest XRP ledger your endpoints report does not match this computer's clock. \
             Check the clock, or try another endpoint.",
        ));
    }
    if states.sends.is_held(source_id) {
        return Err(XrpError::Busy);
    }
    let kind = send_kind(request)?;
    let (sender, recipient) =
        tokio::try_join!(client.account(&from, &ledger), client.account(&to, &ledger))?;
    let sender = sender.ok_or(XrpError::Invalid("Fund this XRP account before sending."))?;
    if sender.has_disabled_master_key() {
        return Err(XrpError::Invalid(
            "This XRP account has disabled its master key and cannot send from Jelly.",
        ));
    }
    let (fee_drops, normal_fee_drops, reserve_drops) = match kind {
        SendKind::Payment => {
            let network = client.network_fee().await?;
            let fee_drops = payment_fee_drops(network, chosen_drops)?;
            let normal_drops = Some(network.normal_drops).filter(|drops| *drops <= MAX_FEE_DROPS);
            (fee_drops, normal_drops, sender.reserve_drops(&ledger)?)
        }
        SendKind::AccountDelete => {
            let recipient = recipient.is_some().then_some(to.as_str());
            check_deletable(client, &from, &sender, recipient, &ledger).await?;
            (ledger.reserve_inc, Some(ledger.reserve_inc), 0)
        }
    };
    let balance_drops = sender.balance_drops()?;
    let available_drops = balance_drops.saturating_sub(reserve_drops);
    let amount_drops = match request.amount {
        SendAmount::Exact { value } => u64::try_from(value.base_units())
            .map_err(|_| XrpError::Invalid("The XRP amount is too large."))?,
        SendAmount::Max => available_drops.saturating_sub(fee_drops),
    };
    let needed_drops = amount_drops
        .checked_add(fee_drops)
        .ok_or(XrpError::Invalid("The XRP amount is too large."))?;
    if needed_drops > available_drops || amount_drops == 0 {
        let needed_drops = needed_drops.max(fee_drops + 1);
        return Err(if needed_drops > balance_drops {
            XrpError::Funds { needed_drops, available_drops: balance_drops }
        } else {
            let sendable_drops = available_drops.saturating_sub(fee_drops);
            XrpError::Reserve { reserve_drops, sendable_drops }
        });
    }
    if recipient.is_none() && amount_drops < ledger.reserve_base {
        return Err(XrpError::Invalid(
            "The payment is below the reserve needed to activate the recipient's XRP account.",
        ));
    }
    let payment = Payment {
        kind,
        from,
        to,
        destination_tag,
        amount_drops,
        fee_drops,
        sequence: sender.sequence,
        first_ledger: ledger.seq.checked_add(1).ok_or(XrpError::Protocol)?,
        last_ledger: ledger.seq.checked_add(VALIDITY_LEDGERS).ok_or(XrpError::Protocol)?,
        reserve_drops,
        base_reserve_drops: ledger.reserve_base,
        is_activation: recipient.is_none(),
        is_unwanted: recipient.as_ref().is_some_and(AccountRoot::is_xrp_unwanted),
    };
    payment.validate()?;
    if let Some(recipient) = &recipient {
        check_recipient(client, &payment, recipient, &ledger).await?;
    }
    Ok(Resolved { source_id, payment, normal_fee_drops })
}

fn send_kind(request: &TxRequest) -> Result<SendKind, XrpError> {
    if !request.should_delete_account {
        return Ok(SendKind::Payment);
    }
    if request.amount != SendAmount::Max {
        return Err(XrpError::Invalid(
            "An account deletion sends the whole balance. Choose the maximum amount.",
        ));
    }
    if !matches!(request.fee, FeeSelection::Level { .. }) {
        return Err(XrpError::Invalid(
            "An account deletion pays the owner reserve as its fee, so it takes no custom fee.",
        ));
    }
    Ok(SendKind::AccountDelete)
}

async fn check_recipient(
    client: &XrpClient,
    payment: &Payment,
    recipient: &AccountRoot,
    ledger: &Ledger,
) -> Result<(), XrpError> {
    if recipient.is_destination_tag_required() && payment.destination_tag.is_none() {
        return Err(XrpError::Invalid("This recipient requires a destination tag."));
    }
    // rippled lets any `Payment` refill a drained account, but never a pseudo-account.
    let is_refill = matches!(payment.kind, SendKind::Payment)
        && !recipient.is_pseudo_account()
        && payment.amount_drops.max(recipient.balance_drops()?) <= ledger.reserve_base;
    if recipient.is_deposit_auth_required()
        && !is_refill
        && !client.is_deposit_authorized(&payment.from, recipient, ledger).await?
    {
        return Err(XrpError::Invalid(
            "This recipient has not authorized deposits from your XRP account.",
        ));
    }
    Ok(())
}

/// A failed `AccountDelete` still charges its fee, the whole owner reserve.
async fn check_deletable(
    client: &XrpClient,
    from: &str,
    sender: &AccountRoot,
    recipient: Option<&str>,
    ledger: &Ledger,
) -> Result<(), XrpError> {
    if recipient.is_none() {
        return Err(XrpError::Invalid(
            "An account deletion can only pay an XRP account that already exists.",
        ));
    }
    if sender.has_sponsored_others() {
        return Err(XrpError::Invalid(
            "This XRP account sponsors the reserves of others. All of those sponsorships must end before it can be deleted.",
        ));
    }
    if sender.sponsor().is_some_and(|sponsor| recipient != Some(sponsor)) {
        return Err(XrpError::Invalid(
            "Another account sponsors the reserve of this XRP account, so it can be deleted only to that sponsor.",
        ));
    }
    if sender.has_unburned_nfts() {
        return Err(XrpError::Invalid(
            "NFTs issued by this XRP account still exist. All of them must be burned before it can be deleted.",
        ));
    }
    if sender.is_too_new_to_delete(ledger) {
        return Err(XrpError::Invalid(
            "This XRP account is too new to delete. Try again in about 20 minutes.",
        ));
    }
    if ledger.reserve_inc == 0 {
        return Err(XrpError::Protocol);
    }
    if ledger.reserve_inc > MAX_DELETION_FEE_DROPS {
        return Err(XrpError::Invalid(
            "The XRP account deletion fee is unusually high. Try again later.",
        ));
    }
    if client.has_deletion_blockers(from, ledger).await? {
        return Err(XrpError::Invalid(
            "This XRP account holds trust lines, escrows, payment channels, checks, or other objects that must be removed before it can be deleted.",
        ));
    }
    Ok(())
}
