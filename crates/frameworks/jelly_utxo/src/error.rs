use bitcoin::{OutPoint, Txid};
use jelly_core::{
    AddressError, Amount, AssetId, ChainError, ChainId, CoreError, DecimalError, EndpointLabel,
    FailureKind, FeeRate, KeyError, Rejection,
};
use jelly_electrum::ElectrumError;
use jelly_net::{NetError, Outcome};

/// No variant carries a secret, and every endpoint inside is an [`EndpointLabel`], so a
/// `Debug` print is safe to log.
#[derive(Debug, thiserror::Error)]
pub enum UtxoError {
    #[error("insufficient funds: need {needed}, have {available}")]
    InsufficientFunds { needed: Amount, available: Amount },
    #[error("{context} overflowed")]
    Overflow { context: &'static str },
    #[error(
        "The amount of {} exceeds the network's limit of {} in one transaction.",
        chain.format_amount(*value),
        chain.format_amount(*maximum)
    )]
    AboveMaxMoney { value: Amount, maximum: Amount, chain: ChainId },
    #[error(
        "The output of {} is below the network minimum of {}.",
        chain.format_amount(*value),
        chain.format_amount(*threshold)
    )]
    Dust { value: Amount, threshold: Amount, chain: ChainId },
    #[error(
        "The fee rate of {} {unit} is below the network minimum of {} {unit}.",
        rate.format_sat_per_vb(),
        floor.format_sat_per_vb()
    )]
    BelowRelayFloor { rate: FeeRate, floor: FeeRate, unit: &'static str },
    #[error(
        "The fee of {} exceeds Jelly's limit of {}. Choose a lower fee rate.",
        chain.format_amount(*fee),
        chain.format_amount(*ceiling)
    )]
    FeeCeiling { fee: Amount, ceiling: Amount, chain: ChainId },
    #[error(
        "This needs {inputs} coins, more than one transaction can spend. Send a smaller amount, \
         or first send the maximum to your own address to combine coins."
    )]
    TooManyInputs { inputs: usize },
    #[error(
        "{} of the balance comes from payments that are not confirmed yet. Send it once they \
         confirm.",
        chain.format_amount(*amount)
    )]
    Unconfirmed { amount: Amount, chain: ChainId },
    #[error("{} sends cannot be sped up.", chain.display_name())]
    NoBumpMethod { chain: ChainId },
    #[error("Transaction {txid} did not enable fee replacement.")]
    NotReplaceable { txid: Txid },
    #[error(
        "Transaction {txid} already pays {} {unit}. Choose a higher fee rate.",
        old.format_sat_per_vb()
    )]
    RateNotIncreased { txid: Txid, old: FeeRate, unit: &'static str },
    #[error("The transaction has no output for the saved recipient.")]
    RecipientNotFound,
    #[error("Transaction {txid} has no change output, so no second transaction can pay for it.")]
    NoChange { txid: Txid },
    #[error(
        "The change of transaction {txid} is already spent. Speed up the transaction that spends it instead."
    )]
    ChangeSpent { txid: Txid },
    #[error(
        "Transaction {txid} waits on too many unconfirmed transactions for another to be relayed after it."
    )]
    AncestorLimit { txid: Txid },
    #[error("Output {outpoint} is reserved by another transaction awaiting broadcast.")]
    OutpointClaimed { outpoint: OutPoint },
    #[error("Jelly cannot spend this output type.")]
    UnspendableScript,
    #[error("the signing key belongs to a different address")]
    WrongKey,
    #[error("input {index} has no known previous output")]
    MissingPrevout { index: usize },
    #[error("the unsigned transaction payload is malformed: {context}")]
    Payload { context: &'static str },
    #[error("{txid} spends more than its inputs hold")]
    OriginalOverspends { txid: Txid },
    #[error("{context}")]
    Signing { context: &'static str },
    #[error("{height} is not a block height a locktime can name")]
    InvalidTip { height: u32 },
    #[error(transparent)]
    Address(#[from] AddressError),
    #[error(transparent)]
    Key(#[from] KeyError),
    #[error(transparent)]
    Electrum(#[from] ElectrumError),
    #[error(transparent)]
    Net(NetError),
    /// No `From`, so no other [`CoreError`] can be reported as a storage failure.
    #[error("the cursor store failed")]
    Cursor(#[source] CoreError),
    #[error("stored UTXO state is unreadable")]
    UnreadableState,
    #[error("{endpoint}: the answer cannot be used: {source}")]
    Server {
        endpoint: EndpointLabel,
        #[source]
        source: Box<Self>,
    },
    #[error("the server is at block {tip}, behind block {known}, which the wallet has seen")]
    StaleServer { tip: u32, known: u32 },
    #[error("{endpoint}: the server won't serve the history of every address")]
    HistoryRefused { endpoint: EndpointLabel },
    #[error("{message}")]
    RefusedAddress { message: &'static str },
    #[error("{} does not belong to {}", asset.key(), chain.display_name())]
    ForeignAsset { asset: AssetId, chain: ChainId },
    #[error(
        "This is a {} wallet operation, not a {} operation.",
        expected.display_name(),
        found.display_name()
    )]
    ForeignChain { expected: ChainId, found: ChainId },
    #[error("This address is no longer available in this wallet.")]
    NotWatched { address_id: i64 },
    #[error("Choose an address to send from.")]
    NoSource,
    #[error("Choose a {} fee rate.", chain.display_name())]
    ForeignFeeSelection { chain: ChainId },
    #[error("Enter a fee rate in {unit}.")]
    FeeRate {
        unit: &'static str,
        #[source]
        source: DecimalError,
    },
    #[error("Enter a 64-digit hexadecimal transaction ID.")]
    NotATxid,
    #[error("those bytes do not decode as a transaction")]
    NotATransaction,
    #[error("Transaction {txid} does not spend from this wallet.")]
    NotOurs { txid: Txid },
    #[error(
        "Transaction {txid} also spends from an address outside this wallet, so Jelly cannot replace it."
    )]
    SharedFunding { txid: Txid },
    #[error("Transaction {txid} is already confirmed.")]
    AlreadyConfirmed { txid: Txid },
    #[error("{txid} pays a script this build cannot name an address for")]
    UnnameableRecipient { txid: Txid },
    #[error("the fee of {txid}, which a replacement would evict, is unknown")]
    UnpricedDescendant { txid: Txid },
}

impl UtxoError {
    pub(crate) const fn overflow(context: &'static str) -> Self {
        Self::Overflow { context }
    }

    pub(crate) const fn payload(context: &'static str) -> Self {
        Self::Payload { context }
    }

    pub(crate) const fn signing(context: &'static str) -> Self {
        Self::Signing { context }
    }

    /// A named function rather than a `From`, so every site that reclassifies is
    /// greppable.
    pub(crate) fn from_net(error: NetError) -> Self {
        match error.into_source_of::<Self>() {
            Ok(inner) => inner,
            Err(error) => match error.into_source_of::<ElectrumError>() {
                Ok(inner) => Self::Electrum(inner),
                Err(error) => Self::Net(error),
            },
        }
    }

    /// An Electrum failure stays as it is, so each endpoint failure has one
    /// representation.
    pub(crate) fn from_server(endpoint: &EndpointLabel, error: Self) -> Self {
        if let Self::Electrum(inner) = error {
            return Self::Electrum(inner);
        }
        Self::Server { endpoint: endpoint.clone(), source: Box::new(error) }
    }

    const fn label(&self) -> Option<&EndpointLabel> {
        match *self {
            Self::Electrum(ref inner) => inner.label(),
            Self::Net(ref inner) => inner.label(),
            Self::Server { ref endpoint, .. } | Self::HistoryRefused { ref endpoint } => {
                Some(endpoint)
            }
            Self::InsufficientFunds { .. }
            | Self::Overflow { .. }
            | Self::AboveMaxMoney { .. }
            | Self::Dust { .. }
            | Self::BelowRelayFloor { .. }
            | Self::FeeCeiling { .. }
            | Self::TooManyInputs { .. }
            | Self::Unconfirmed { .. }
            | Self::NoBumpMethod { .. }
            | Self::NotReplaceable { .. }
            | Self::RateNotIncreased { .. }
            | Self::RecipientNotFound
            | Self::NoChange { .. }
            | Self::ChangeSpent { .. }
            | Self::AncestorLimit { .. }
            | Self::OutpointClaimed { .. }
            | Self::UnspendableScript
            | Self::WrongKey
            | Self::MissingPrevout { .. }
            | Self::Payload { .. }
            | Self::OriginalOverspends { .. }
            | Self::StaleServer { .. }
            | Self::Signing { .. }
            | Self::InvalidTip { .. }
            | Self::Address(_)
            | Self::Key(_)
            | Self::Cursor(_)
            | Self::UnreadableState
            | Self::RefusedAddress { .. }
            | Self::ForeignAsset { .. }
            | Self::ForeignChain { .. }
            | Self::NotWatched { .. }
            | Self::NoSource
            | Self::ForeignFeeSelection { .. }
            | Self::FeeRate { .. }
            | Self::NotATxid
            | Self::NotATransaction
            | Self::NotOurs { .. }
            | Self::SharedFunding { .. }
            | Self::AlreadyConfirmed { .. }
            | Self::UnnameableRecipient { .. }
            | Self::UnpricedDescendant { .. } => None,
        }
    }

    const fn kind(&self) -> FailureKind {
        match *self {
            Self::Electrum(ref inner) => inner.kind(),
            Self::Net(ref inner) => inner.kind(),
            Self::Server { .. }
            | Self::OriginalOverspends { .. }
            | Self::StaleServer { .. }
            | Self::HistoryRefused { .. } => FailureKind::Protocol,
            Self::InsufficientFunds { .. }
            | Self::Overflow { .. }
            | Self::AboveMaxMoney { .. }
            | Self::Dust { .. }
            | Self::BelowRelayFloor { .. }
            | Self::FeeCeiling { .. }
            | Self::TooManyInputs { .. }
            | Self::Unconfirmed { .. }
            | Self::NoBumpMethod { .. }
            | Self::NotReplaceable { .. }
            | Self::RateNotIncreased { .. }
            | Self::RecipientNotFound
            | Self::NoChange { .. }
            | Self::ChangeSpent { .. }
            | Self::AncestorLimit { .. }
            | Self::OutpointClaimed { .. }
            | Self::UnspendableScript
            | Self::WrongKey
            | Self::MissingPrevout { .. }
            | Self::Payload { .. }
            | Self::Signing { .. }
            | Self::InvalidTip { .. }
            | Self::Address(_)
            | Self::Key(_)
            | Self::Cursor(_)
            | Self::UnreadableState
            | Self::RefusedAddress { .. }
            | Self::ForeignAsset { .. }
            | Self::ForeignChain { .. }
            | Self::NotWatched { .. }
            | Self::NoSource
            | Self::ForeignFeeSelection { .. }
            | Self::FeeRate { .. }
            | Self::NotATxid
            | Self::NotATransaction
            | Self::NotOurs { .. }
            | Self::SharedFunding { .. }
            | Self::AlreadyConfirmed { .. }
            | Self::UnnameableRecipient { .. }
            | Self::UnpricedDescendant { .. } => FailureKind::Client,
        }
    }

    const fn outcome(&self) -> Outcome {
        match *self {
            Self::Electrum(ref inner) => inner.outcome(),
            Self::Net(_)
            | Self::Server { .. }
            | Self::OriginalOverspends { .. }
            | Self::StaleServer { .. } => Outcome::Rotate,
            Self::HistoryRefused { .. } => Outcome::Skip,
            Self::InsufficientFunds { .. }
            | Self::Overflow { .. }
            | Self::AboveMaxMoney { .. }
            | Self::Dust { .. }
            | Self::BelowRelayFloor { .. }
            | Self::FeeCeiling { .. }
            | Self::TooManyInputs { .. }
            | Self::Unconfirmed { .. }
            | Self::NoBumpMethod { .. }
            | Self::NotReplaceable { .. }
            | Self::RateNotIncreased { .. }
            | Self::RecipientNotFound
            | Self::NoChange { .. }
            | Self::ChangeSpent { .. }
            | Self::AncestorLimit { .. }
            | Self::OutpointClaimed { .. }
            | Self::UnspendableScript
            | Self::WrongKey
            | Self::MissingPrevout { .. }
            | Self::Payload { .. }
            | Self::Signing { .. }
            | Self::InvalidTip { .. }
            | Self::Address(_)
            | Self::Key(_)
            | Self::Cursor(_)
            | Self::UnreadableState
            | Self::RefusedAddress { .. }
            | Self::ForeignAsset { .. }
            | Self::ForeignChain { .. }
            | Self::NotWatched { .. }
            | Self::NoSource
            | Self::ForeignFeeSelection { .. }
            | Self::FeeRate { .. }
            | Self::NotATxid
            | Self::NotATransaction
            | Self::NotOurs { .. }
            | Self::SharedFunding { .. }
            | Self::AlreadyConfirmed { .. }
            | Self::UnnameableRecipient { .. }
            | Self::UnpricedDescendant { .. } => Outcome::Fail,
        }
    }

    pub(crate) const fn rejection(&self) -> Option<&Rejection> {
        if let Self::Electrum(ref inner) = *self { inner.rejection() } else { None }
    }

    pub(crate) fn into_chain_error(self, chain: ChainId) -> ChainError {
        match self {
            Self::InsufficientFunds { needed, available } => {
                ChainError::InsufficientFunds { asset: AssetId::Native(chain), needed, available }
            }
            Self::Electrum(inner) => inner.into_chain_error(chain),
            Self::Net(inner) => inner.into(),
            Self::Cursor(source) => ChainError::internal("utxo cursor storage", source),
            error @ Self::UnreadableState => ChainError::internal("utxo stored state", error),
            Self::Address(inner) => ChainError::invalid_address(inner),
            Self::Key(inner) => ChainError::signing(inner),
            error @ (Self::WrongKey
            | Self::Signing { .. }
            | Self::Payload { .. }
            | Self::MissingPrevout { .. }
            | Self::NotATransaction) => ChainError::signing(error),
            error @ Self::Overflow { .. } => ChainError::internal("utxo arithmetic", error),
            error @ (Self::InvalidTip { .. }
            | Self::Server { .. }
            | Self::OriginalOverspends { .. }
            | Self::StaleServer { .. }
            | Self::HistoryRefused { .. }
            | Self::UnpricedDescendant { .. }) => ChainError::rpc(error),
            error @ (Self::NoBumpMethod { .. }
            | Self::ForeignAsset { .. }
            | Self::UnnameableRecipient { .. }) => ChainError::unsupported(error),
            error @ (Self::RefusedAddress { .. }
            | Self::AboveMaxMoney { .. }
            | Self::Dust { .. }
            | Self::BelowRelayFloor { .. }
            | Self::FeeCeiling { .. }
            | Self::TooManyInputs { .. }
            | Self::Unconfirmed { .. }
            | Self::NotReplaceable { .. }
            | Self::RateNotIncreased { .. }
            | Self::RecipientNotFound
            | Self::NoChange { .. }
            | Self::ChangeSpent { .. }
            | Self::AncestorLimit { .. }
            | Self::OutpointClaimed { .. }
            | Self::UnspendableScript
            | Self::ForeignChain { .. }
            | Self::NotWatched { .. }
            | Self::NoSource
            | Self::ForeignFeeSelection { .. }
            | Self::FeeRate { .. }
            | Self::NotATxid
            | Self::NotOurs { .. }
            | Self::SharedFunding { .. }
            | Self::AlreadyConfirmed { .. }) => ChainError::invalid_input(error),
        }
    }
}

impl From<UtxoError> for NetError {
    fn from(error: UtxoError) -> Self {
        if let UtxoError::Net(net) = error {
            return net;
        }
        let Some(endpoint) = error.label().cloned() else {
            return Self::config("a utxo failure with no endpoint", error);
        };
        let kind = error.kind();
        Self::endpoint(&endpoint, kind, error)
    }
}

pub(crate) fn classify(error: &NetError) -> Outcome {
    error
        .source_of::<UtxoError>()
        .map_or_else(|| jelly_electrum::classify(error), UtxoError::outcome)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::units;

    #[test]
    fn money_in_a_refusal_is_shown_in_the_chains_coin_rather_than_base_units() {
        let cases = [
            (
                UtxoError::Dust {
                    value: units(100),
                    threshold: units(294),
                    chain: ChainId::Bitcoin,
                },
                "The output of 0.000001 BTC is below the network minimum of 0.00000294 BTC.",
            ),
            (
                UtxoError::FeeCeiling {
                    fee: units(2_000_001),
                    ceiling: units(2_000_000),
                    chain: ChainId::Litecoin,
                },
                "The fee of 0.02000001 LTC exceeds Jelly's limit of 0.02 LTC. Choose a lower fee rate.",
            ),
            (
                UtxoError::AboveMaxMoney {
                    value: units(2_100_000_000_000_001),
                    maximum: units(2_100_000_000_000_000),
                    chain: ChainId::Bitcoin,
                },
                "The amount of 21000000.00000001 BTC exceeds the network's limit of 21000000 BTC in one transaction.",
            ),
        ];
        for (error, copy) in cases {
            assert_eq!(error.to_string(), copy);
            assert!(
                matches!(error.into_chain_error(ChainId::Bitcoin), ChainError::InvalidInput { .. }),
                "{copy}"
            );
        }
    }
}
