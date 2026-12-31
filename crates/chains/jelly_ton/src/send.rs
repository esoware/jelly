use jelly_core::{
    Amount, AssetId, Clock, ClockError, FeeSelection, SendAmount, Token, TxRequest, random_bytes,
};
use tonlib_core::types::TonAddress;

use crate::address::{TonDestination, non_bounceable};
use crate::client::{Account, AccountState, Sequence, TonClient, UNREASONABLE_FEE};
use crate::config::{CHAIN, MAX_COMMENT_BYTES, MAX_FEE_NANOGRAM};
use crate::error::TonError;
use crate::history::JettonWallet;
use crate::jetton::{attached_nanogram, master};
use crate::payload::{Payment, Transfer};
use crate::recent::{
    Estimate, Head, Holding, KEPT_MILLIS, NamedWallet, ReadAt, Recipient, SOURCE_KEPT_MILLIS,
};
use crate::state::States;
use crate::watched::Watched;

const VALIDITY_SECONDS: i64 = 300;

const CHOOSE_SOURCE: &str = "Choose a TON source address.";
/// Neither a jetton wallet nor a master can send on tokens of its own.
const TOKEN_CONTRACT: TonError = TonError::Invalid(
    "This is the address of a token contract, and tokens sent to it are lost. Enter the \
     recipient's wallet address.",
);

pub(crate) struct Inputs<'a> {
    pub(crate) client: &'a TonClient,
    pub(crate) states: &'a States,
    pub(crate) clock: &'a dyn Clock,
    pub(crate) watched: &'a [Watched],
}

struct Readings<'a> {
    inputs: &'a Inputs<'a>,
    can_reuse: bool,
    has_reused: bool,
}

impl Readings<'_> {
    fn reuse<T>(&mut self, kept: Option<T>) -> Option<T> {
        let kept = kept.filter(|_| self.can_reuse);
        self.has_reused |= kept.is_some();
        kept
    }

    async fn recipient(
        &mut self,
        sender: &Sender<'_>,
        address: &TonAddress,
    ) -> Result<Recipient, TonError> {
        let Inputs { client, states, clock, .. } = *self.inputs;
        let kept = states.recent.lock().recipient.clone();
        let kept = kept
            .filter(|kept| kept.address == *address && kept.read_at.is_within(KEPT_MILLIS, clock));
        if let Some(kept) = self.reuse(kept) {
            return Ok(kept);
        }
        let account = client.account(address, sender.tip).await?;
        let recipient = Recipient {
            address: address.clone(),
            is_active: account.state == AccountState::Active,
            code: account.code,
            read_at: sender.read_at,
        };
        states.recent.lock().recipient = Some(recipient.clone());
        Ok(recipient)
    }
}

struct Sender<'a> {
    source: &'a Watched,
    balance_nanogram: u64,
    before_lt: u64,
    seqno: u32,
    is_deploy: bool,
    valid_until: u32,
    tip: u64,
    read_at: ReadAt,
    known_wallets: Vec<JettonWallet>,
    comment: Option<&'a str>,
}

impl Sender<'_> {
    async fn payment(
        &self,
        readings: &mut Readings<'_>,
        to: String,
        is_max: bool,
        transfer: Transfer,
    ) -> Result<Payment, TonError> {
        let Inputs { client, states, clock, .. } = *readings.inputs;
        let mut payment = Payment {
            from: non_bounceable(&self.source.address),
            to,
            pubkey: self.source.pubkey,
            version: self.source.version,
            fee_nanogram: 1,
            seqno: self.seqno,
            before_lt: self.before_lt,
            valid_until: self.valid_until,
            is_deploy: self.is_deploy,
            is_max,
            transfer,
        };
        let basis = payment.fee_basis();
        let kept = states.recent.lock().estimate.clone();
        let kept =
            kept.filter(|kept| kept.basis == basis && kept.read_at.is_within(KEPT_MILLIS, clock));
        let estimate_nanogram = if let Some(kept) = readings.reuse(kept) {
            kept.fee_nanogram
        } else {
            let fee_nanogram = client.estimate_fee_nanogram(&payment).await?;
            let estimate = Estimate { basis, fee_nanogram, read_at: ReadAt::now(clock) };
            states.recent.lock().estimate = Some(estimate);
            fee_nanogram
        };
        payment.fee_nanogram =
            estimate_nanogram.checked_mul(12).ok_or(TonError::Protocol)? / 10 + 1_000;
        if payment.fee_nanogram > MAX_FEE_NANOGRAM {
            return Err(UNREASONABLE_FEE);
        }
        Ok(payment)
    }
}

/// No refusal rests on a kept reading, so a new one has to say the same.
pub(crate) async fn resolve(
    inputs: &Inputs<'_>,
    request: &TxRequest,
) -> Result<(i64, Payment), TonError> {
    let mut readings = Readings { inputs, can_reuse: true, has_reused: false };
    let tried = attempt(&mut readings, request).await;
    if !readings.has_reused || matches!(tried, Ok(_) | Err(TonError::Net(_))) {
        return tried;
    }
    attempt(&mut Readings { inputs, can_reuse: false, has_reused: false }, request).await
}

async fn attempt(
    readings: &mut Readings<'_>,
    request: &TxRequest,
) -> Result<(i64, Payment), TonError> {
    let Inputs { client, states, clock, watched } = *readings.inputs;
    states.sends.ensure_readable()?;
    if !matches!(request.fee, FeeSelection::Level { .. }) {
        return Err(TonError::Invalid("TON takes no custom fee."));
    }
    let jetton = states.jetton_of(request.asset)?;
    let source_id = request.sole_source().ok_or(TonError::Invalid(CHOOSE_SOURCE))?;
    let source = watched
        .iter()
        .find(|entry| entry.address_id == source_id)
        .ok_or(TonError::Invalid(CHOOSE_SOURCE))?;
    if states.sends.has_any_at(source_id) {
        return Err(TonError::Busy);
    }
    let destination = TonDestination::parse(&request.to)
        .map_err(|_| TonError::Invalid("Enter a valid TON mainnet address or payment request."))?;
    let comment = request.comment.as_deref().filter(|comment| !comment.is_empty());
    if comment.is_some_and(|comment| comment.len() > MAX_COMMENT_BYTES) {
        return Err(TonError::Invalid("Use a comment of at most 1024 bytes."));
    }
    if destination.address == source.address {
        return Err(TonError::Invalid("Choose a different recipient address."));
    }
    // USDT's wallet and TEP-74's reference wallet throw for an owner on another workchain.
    if jetton.is_some() && destination.address.workchain != 0 {
        return Err(TonError::Invalid(
            "A masterchain address cannot receive tokens. Choose another recipient.",
        ));
    }
    if jetton.is_some() {
        for token in states.tokens() {
            if master(token)? == destination.address {
                return Err(TOKEN_CONTRACT);
            }
        }
    }
    let (seen, known_wallets) = states.known(source_id).await?;
    // A state from before the last send would hand out its sequence number again.
    let is_usable = |tip: u64, account: &Account| seen.can_follow(tip, account, clock);
    let kept = states.recent.lock().heads.get(&source_id).cloned();
    let kept = kept.filter(|head| {
        head.read_at.is_within(SOURCE_KEPT_MILLIS, clock) && is_usable(head.tip, &head.account)
    });
    let Head { tip, account, read_at } = if let Some(head) = readings.reuse(kept) {
        head
    } else {
        let (tip, account) = client.head(&source.address, is_usable).await?;
        let head = Head { tip, account, read_at: ReadAt::now(clock) };
        if is_usable(tip, &head.account) {
            states.keep_head(source_id, head.clone());
        }
        head
    };
    let now_unix_secs = clock.now_secs()?;
    if !account.is_timely(clock) {
        return Err(TonError::Invalid(
            "The newest TON block your endpoints report does not match this computer's clock. \
             Check the clock, or try another endpoint.",
        ));
    }
    if !is_usable(tip, &account) {
        return Err(TonError::Invalid("The TON node is not up to date. Try again shortly."));
    }
    let Sequence { next_seqno: seqno, is_deploy } =
        account.sequence(&source.pubkey, source.version)?;
    let expires_at_unix_secs = request.expires_at_unix_secs.unwrap_or(i64::MAX);
    if expires_at_unix_secs <= now_unix_secs {
        return Err(TonError::Invalid(
            "This payment link has expired. Ask the recipient for a new one.",
        ));
    }
    let valid_until = u32::try_from((now_unix_secs + VALIDITY_SECONDS).min(expires_at_unix_secs))
        .map_err(|_| TonError::Clock(ClockError::OutOfRange))?;
    let sender = Sender {
        source,
        balance_nanogram: account.balance_nanogram,
        before_lt: account.last_transaction_id.lt,
        seqno,
        is_deploy,
        valid_until,
        tip,
        read_at,
        known_wallets,
        comment,
    };
    let payment = match jetton {
        None => native_payment(readings, &sender, request.amount, destination).await?,
        Some(token) => {
            jetton_payment(readings, &sender, request.amount, destination, token).await?
        }
    };
    Ok((source_id, payment))
}

async fn native_payment(
    readings: &mut Readings<'_>,
    sender: &Sender<'_>,
    amount: SendAmount,
    destination: TonDestination,
) -> Result<Payment, TonError> {
    let balance_nanogram = sender.balance_nanogram;
    let funds = |needed_nanogram: u64| TonError::Funds {
        asset: AssetId::Native(CHAIN),
        needed: Amount::from(needed_nanogram),
        available: Amount::from(balance_nanogram),
    };
    let amount_nanogram = match amount {
        SendAmount::Exact { value } => u64::try_from(value.base_units())
            .map_err(|_| TonError::Invalid("The Gram amount is too large."))?,
        SendAmount::Max => balance_nanogram,
    };
    if amount_nanogram == 0 || amount_nanogram > balance_nanogram {
        return Err(funds(amount_nanogram.max(1)));
    }
    let TonDestination { address: recipient, is_bounceable: bounce_flag } = destination;
    // A raw address has no bounce flag, so bounce only to a deployed contract. An undeployed
    // account must keep the payment.
    let is_bounceable = if bounce_flag == Some(false) {
        false
    } else {
        let is_active = readings.recipient(sender, &recipient).await?.is_active;
        if bounce_flag == Some(true) && !is_active {
            return Err(TonError::Invalid(
                "This recipient is not active. Ask for its non-bounceable address before sending.",
            ));
        }
        is_active
    };
    let is_max = amount == SendAmount::Max;
    let mut payment = sender
        .payment(
            readings,
            recipient.to_base64_url_flags(!is_bounceable, false),
            is_max,
            Transfer::Native {
                amount_nanogram,
                is_bounceable,
                comment: sender.comment.map(str::to_owned),
            },
        )
        .await?;
    let amount_nanogram = if is_max {
        let remaining_nanogram = balance_nanogram.saturating_sub(payment.fee_nanogram);
        if let Transfer::Native { amount_nanogram: ref mut paid, .. } = payment.transfer {
            *paid = remaining_nanogram;
        }
        remaining_nanogram
    } else {
        amount_nanogram
    };
    let needed_nanogram = amount_nanogram
        .checked_add(payment.fee_nanogram)
        .ok_or(TonError::Internal("a Gram payment total overflowed"))?;
    if amount_nanogram == 0 || needed_nanogram > balance_nanogram {
        return Err(funds(needed_nanogram.max(payment.fee_nanogram + 1)));
    }
    Ok(payment)
}

async fn jetton_payment(
    readings: &mut Readings<'_>,
    sender: &Sender<'_>,
    amount: SendAmount,
    destination: TonDestination,
    token: Token,
) -> Result<Payment, TonError> {
    let Inputs { client, states, clock, .. } = *readings.inputs;
    if matches!(token, Token::Custom(_)) && !states.checked.lock().contains(&token) {
        if client.on_chain_decimals(token).await?.is_some_and(|answer| answer != token.decimals()) {
            return Err(TonError::Invalid(
                "This token's contract answers with other decimals than when you added it. Remove \
                 the token and add it again, or try another endpoint.",
            ));
        }
        states.checked.lock().insert(token);
    }
    let owner = &sender.source.address;
    let key = (sender.source.address_id, token);
    let kept = states.recent.lock().wallets.get(&key).cloned();
    let kept = kept.filter(|kept| kept.read_at.is_within(SOURCE_KEPT_MILLIS, clock));
    let wallet = if let Some(kept) = readings.reuse(kept) {
        kept.address
    } else {
        let address = client.jetton_wallet_address(token, owner, sender.tip).await?;
        let named = NamedWallet { address: address.clone(), read_at: sender.read_at };
        states.recent.lock().wallets.insert(key, named);
        address
    };
    // A payment would spend that token instead.
    if sender.known_wallets.iter().any(|other| other.token != token && other.address == wallet) {
        return Err(TonError::MethodFailed);
    }
    let kept = states.recent.lock().holdings.get(&key).cloned();
    let holding = match readings.reuse(kept.filter(|kept| kept.wallet == wallet)) {
        Some(kept) if kept.read_at.is_within(SOURCE_KEPT_MILLIS, clock) => kept,
        kept => {
            let account = client.account(&wallet, sender.tip).await?;
            let lt = account.last_transaction_id.lt;
            let balance = if account.state == AccountState::Active {
                // A balance changes only in a transaction.
                match kept.filter(|kept| kept.lt == lt) {
                    Some(kept) => kept.balance,
                    None => client.jetton_balance(&wallet, owner, token, sender.tip).await?,
                }
            } else {
                Amount::ZERO
            };
            let read_at = sender.read_at;
            let holding = Holding { wallet, code: account.code, lt, balance, read_at };
            states.keep_holding(sender.source.address_id, token, holding.clone());
            holding
        }
    };
    let value = match amount {
        SendAmount::Exact { value } => value,
        SendAmount::Max => holding.balance,
    };
    if value.is_zero() || value > holding.balance {
        return Err(TonError::Funds {
            asset: AssetId::Token(token),
            needed: value.max(Amount::from_base_units(1)),
            available: holding.balance,
        });
    }
    if readings.recipient(sender, &destination.address).await?.code == holding.code {
        return Err(TOKEN_CONTRACT);
    }
    let query_id = u64::from_be_bytes(
        *random_bytes::<8>()
            .map_err(|_| TonError::Internal("secure random bytes are unavailable"))?,
    );
    let payment = sender
        .payment(
            readings,
            destination.spelling(),
            amount == SendAmount::Max,
            Transfer::Jetton {
                token,
                wallet: holding.wallet.to_hex(),
                amount: value,
                query_id,
                attached_nanogram: attached_nanogram(token),
                comment: sender.comment.map(str::to_owned),
            },
        )
        .await?;
    let needed_nanogram = payment.cost_nanogram();
    if needed_nanogram > sender.balance_nanogram {
        return Err(TonError::Funds {
            asset: AssetId::Native(CHAIN),
            needed: Amount::from(needed_nanogram),
            available: Amount::from(sender.balance_nanogram),
        });
    }
    Ok(payment)
}
