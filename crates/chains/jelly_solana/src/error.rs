use jelly_core::{
    AddressError, Amount, AssetId, ChainError, ChainId, CoreError, EndpointLabel, FailureKind,
    KeyError, KeyKind, Rejection, Token,
};
use jelly_net::{NetError, Outcome};

use crate::fee::MAX_CHOSEN_PRIORITY_FEE_LAMPORTS;
use crate::method::Method;
use crate::preview::sol_text;

pub(crate) const PARSE_ERROR: i64 = -32700;
pub(crate) const INVALID_REQUEST: i64 = -32600;
pub(crate) const INVALID_PARAMS: i64 = -32602;
pub(crate) const PREFLIGHT_FAILED: i64 = -32002;
pub(crate) const SIGNATURE_VERIFY_FAILED: i64 = -32003;
const SIGNATURE_LENGTH_MISMATCH: i64 = -32013;
const UNSUPPORTED_TRANSACTION_VERSION: i64 = -32015;
pub(crate) const NODE_UNHEALTHY: i64 = -32005;
pub(crate) const MIN_CONTEXT_SLOT_NOT_REACHED: i64 = -32016;
/// Agave's `FilterTransactionNotFound`.
pub(crate) const ANCHOR_NOT_FOUND: i64 = -32020;

/// No variant may carry key material, a URL, or a query string, so `Debug` output is safe
/// to log.
#[derive(Debug, thiserror::Error)]
pub enum SolanaError {
    #[error(transparent)]
    Net(NetError),
    #[error("{0}")]
    Rejected(Rejection),
    #[error("{endpoint}: {method} failed with rpc error {code}: {message}")]
    Rpc { endpoint: EndpointLabel, method: Method, code: i64, message: String },
    /// Reported by position, because serde's message quotes the answer back.
    #[error("{endpoint}: the {method} answer is unreadable at line {line} column {column}")]
    Answer { endpoint: EndpointLabel, method: Method, line: usize, column: usize },
    #[error("{endpoint}: the {method} answer carries neither a result nor an error")]
    EmptyAnswer { endpoint: EndpointLabel, method: Method },
    #[error("{endpoint}: a batch of {asked} {method} calls answered with {answered}")]
    BatchLength { endpoint: EndpointLabel, method: Method, asked: usize, answered: usize },
    /// No `#[from]`, so no other [`CoreError`] passes as a storage failure.
    #[error("the cursor store failed")]
    Cursor(#[source] CoreError),

    #[error("{} is not a chain this build serves", chain.display_name())]
    ForeignChain { chain: ChainId },
    #[error("{} does not belong to solana", asset.key())]
    ForeignAsset { asset: AssetId },
    #[error("that fee selection does not belong to solana")]
    ForeignFeeSelection,
    #[error("This address is no longer available in this wallet.")]
    NotWatched { address_id: i64 },
    #[error("Choose one address to send from.")]
    NotOneSource,
    #[error("The sending address is no longer available in this wallet.")]
    PayerNotWatched,
    #[error("This address now belongs to a program, so it cannot send or pay a network fee.")]
    PayerNotAWallet,
    /// Safe to show, since the codec's messages never quote their input.
    #[error("Enter a valid Solana address for {field}. {reason}")]
    InvalidAddress { field: &'static str, reason: AddressError },

    #[error("Enter an amount above zero.")]
    AmountZero,
    #[error("The amount exceeds Solana's limit.")]
    AmountTooLarge,
    #[error("insufficient funds")]
    InsufficientFunds { asset: AssetId, needed: Amount, available: Amount },
    #[error(
        "This leaves {}, below the {} rent minimum. The network will reject this transfer.",
        sol_text(*lamports),
        sol_text(*minimum)
    )]
    LeftoverBelowRent { lamports: u64, minimum: u64 },
    #[error(
        "The recipient needs a new account. The network will reject {} because it is below the {} rent minimum.",
        sol_text(*lamports),
        sol_text(*minimum)
    )]
    NewAccountBelowRent { lamports: u64, minimum: u64 },
    #[error("This token has transfer settings that Jelly does not support.")]
    TokenConfiguration,
    #[error("The issuer has paused transfers of this token. Try again later.")]
    TokenPaused,
    #[error("the account at an associated address of {} is not its token account", token.contract())]
    UnreadableTokenAccount { token: Token },
    #[error(
        "Your {}token account is frozen, so it cannot send. Only the token's issuer can unfreeze it.",
        ticker(*token)
    )]
    FrozenSource { token: Token },
    #[error(
        "The recipient's {}token account is frozen, so it cannot receive tokens.",
        ticker(*token)
    )]
    FrozenDestination { token: Token },
    #[error(
        "The recipient's {}token account only accepts transfers with a comment. Add a comment and try again.",
        ticker(*token)
    )]
    MemoRequired { token: Token },
    #[error("The payment request already includes a comment. Clear this field to use it.")]
    TwoMemos,
    #[error("This address is a token account for a different token.")]
    ForeignMint,
    #[error(
        "This address belongs to a program, not a wallet. Paste the recipient's {}token account address instead.",
        ticker(*token)
    )]
    OffCurveRecipient { token: Token },
    #[error(
        "This address has no private key and holds nothing yet. If it is a multisig vault, send it some SOL first. Otherwise, paste the recipient's wallet address."
    )]
    MissingVault,
    #[error(
        "This address belongs to a program, and tokens sent to it would be lost. Paste the recipient's wallet or {}token account address instead.",
        ticker(*token)
    )]
    ProgramRecipient { token: Token },
    #[error("This address is a token record such as a mint, not a wallet or a token account.")]
    NotARecipient,
    #[error(
        "The recipient's {}token account belongs to another address. Tokens sent to it would not reach the recipient.",
        ticker(*token)
    )]
    ForeignTokenAccount { token: Token },

    #[error("Enter a whole number for {field}.")]
    NotAnInteger { field: &'static str },
    #[error("The value for {what} exceeds Solana's limit.")]
    Overflow { what: &'static str },
    #[error("The priority fee can be at most {}.", sol_text(MAX_CHOSEN_PRIORITY_FEE_LAMPORTS))]
    PriorityFeeAboveMaximum,
    /// Only a comment can take a transfer this far.
    #[error(
        "The signed transaction is {bytes} bytes. The maximum is {maximum_bytes} bytes. Shorten the comment."
    )]
    TransactionTooLarge { bytes: usize, maximum_bytes: usize },

    #[error("the unsigned transaction payload is not a solana transaction: {detail}")]
    Payload { detail: &'static str },

    #[error("solana signing needs an ed25519 seed, not {}", got.as_str())]
    WrongKeyKind { got: KeyKind },
    #[error("the signature could not be produced")]
    Signing(#[source] KeyError),
    #[error("the signing key does not own the account this transaction pays from")]
    KeyNotOwner,
    #[error("this build signs exactly one signature and this message requires {required}")]
    SignerCount { required: u8 },
    #[error("the signed transaction has no reservation")]
    Untracked,
    #[error("{endpoint}: the node echoed a signature that is not the one it was sent")]
    SignatureEcho { endpoint: EndpointLabel },
}

/// Empty for a token the user added, whose ticker is only a claim.
fn ticker(token: Token) -> String {
    match token {
        Token::Listed(id) => format!("{} ", id.coin().symbol()),
        Token::Custom(_) => String::new(),
    }
}

impl SolanaError {
    /// No endpoint can have acted on the request.
    pub(crate) const fn is_unsent(&self) -> bool {
        matches!(self, Self::Net(inner) if inner.is_unsent())
    }

    pub(crate) fn unreadable(
        endpoint: &EndpointLabel,
        method: Method,
        source: &serde_json::Error,
    ) -> Self {
        Self::Answer {
            endpoint: endpoint.clone(),
            method,
            line: source.line(),
            column: source.column(),
        }
    }

    /// Public for a scripted [`crate::SolanaNode`], so it classifies failures like the shipped
    /// one.
    pub fn from_net(method: Method, error: NetError) -> Self {
        match error {
            NetError::Rpc { endpoint, code, message } => {
                Self::Rpc { endpoint, method, code, message }
            }
            other @ (NetError::Endpoint { .. }
            | NetError::Timeout { .. }
            | NetError::Protocol { .. }
            | NetError::TooLarge { .. }
            | NetError::Status { .. }
            | NetError::RateLimited { .. }
            | NetError::PassedOver { .. }
            | NetError::WrongNetwork { .. }
            | NetError::NoEndpoints { .. }
            | NetError::NoneReady { .. }
            | NetError::AllFailed { .. }
            | NetError::InvalidUrl { .. }
            | NetError::Config { .. }) => match other.into_source_of::<Self>() {
                Ok(inner) => inner,
                Err(other) => Self::Net(other),
            },
        }
    }

    const fn label(&self) -> Option<&EndpointLabel> {
        match *self {
            Self::Net(ref inner) => inner.label(),
            Self::Rpc { ref endpoint, .. }
            | Self::Answer { ref endpoint, .. }
            | Self::EmptyAnswer { ref endpoint, .. }
            | Self::BatchLength { ref endpoint, .. }
            | Self::SignatureEcho { ref endpoint } => Some(endpoint),
            Self::Rejected(_)
            | Self::Cursor(_)
            | Self::ForeignChain { .. }
            | Self::ForeignAsset { .. }
            | Self::ForeignFeeSelection
            | Self::NotWatched { .. }
            | Self::NotOneSource
            | Self::PayerNotWatched
            | Self::PayerNotAWallet
            | Self::InvalidAddress { .. }
            | Self::AmountZero
            | Self::AmountTooLarge
            | Self::InsufficientFunds { .. }
            | Self::LeftoverBelowRent { .. }
            | Self::NewAccountBelowRent { .. }
            | Self::NotAnInteger { .. }
            | Self::Overflow { .. }
            | Self::PriorityFeeAboveMaximum
            | Self::TransactionTooLarge { .. }
            | Self::Payload { .. }
            | Self::WrongKeyKind { .. }
            | Self::Signing(_)
            | Self::KeyNotOwner
            | Self::SignerCount { .. }
            | Self::Untracked
            | Self::TokenConfiguration
            | Self::TokenPaused
            | Self::UnreadableTokenAccount { .. }
            | Self::FrozenSource { .. }
            | Self::FrozenDestination { .. }
            | Self::MemoRequired { .. }
            | Self::TwoMemos
            | Self::ForeignMint
            | Self::OffCurveRecipient { .. }
            | Self::MissingVault
            | Self::ProgramRecipient { .. }
            | Self::NotARecipient
            | Self::ForeignTokenAccount { .. } => None,
        }
    }

    pub(crate) const fn outcome(&self) -> Outcome {
        match *self {
            Self::Net(_)
            | Self::Answer { .. }
            | Self::EmptyAnswer { .. }
            | Self::BatchLength { .. } => Outcome::Rotate,
            Self::Rpc { code, .. } => code_outcome(code),
            Self::Rejected(_)
            | Self::Cursor(_)
            | Self::ForeignChain { .. }
            | Self::ForeignAsset { .. }
            | Self::ForeignFeeSelection
            | Self::NotWatched { .. }
            | Self::NotOneSource
            | Self::PayerNotWatched
            | Self::PayerNotAWallet
            | Self::InvalidAddress { .. }
            | Self::AmountZero
            | Self::AmountTooLarge
            | Self::InsufficientFunds { .. }
            | Self::LeftoverBelowRent { .. }
            | Self::NewAccountBelowRent { .. }
            | Self::NotAnInteger { .. }
            | Self::Overflow { .. }
            | Self::PriorityFeeAboveMaximum
            | Self::TransactionTooLarge { .. }
            | Self::Payload { .. }
            | Self::WrongKeyKind { .. }
            | Self::Signing(_)
            | Self::KeyNotOwner
            | Self::SignerCount { .. }
            | Self::Untracked
            | Self::SignatureEcho { .. }
            | Self::TokenConfiguration
            | Self::TokenPaused
            | Self::UnreadableTokenAccount { .. }
            | Self::FrozenSource { .. }
            | Self::FrozenDestination { .. }
            | Self::MemoRequired { .. }
            | Self::TwoMemos
            | Self::ForeignMint
            | Self::OffCurveRecipient { .. }
            | Self::MissingVault
            | Self::ProgramRecipient { .. }
            | Self::NotARecipient
            | Self::ForeignTokenAccount { .. } => Outcome::Fail,
        }
    }
}

/// The documents are known to be valid, so a host that calls one invalid is speaking of itself, such
/// as of a key it misses.
const fn code_outcome(code: i64) -> Outcome {
    match code {
        SIGNATURE_VERIFY_FAILED | SIGNATURE_LENGTH_MISMATCH | UNSUPPORTED_TRANSACTION_VERSION => {
            Outcome::Fail
        }
        // Agave answers its own storage errors with it.
        INVALID_PARAMS => Outcome::Skip,
        _ => Outcome::Rotate,
    }
}

/// A broadcast refusal never reaches this, since [`crate::BroadcastReply::read`] returns
/// it as a value.
pub(crate) fn classify(error: &NetError) -> Outcome {
    match *error {
        NetError::Rpc { code, .. } => code_outcome(code),
        NetError::Endpoint { .. }
        | NetError::Timeout { .. }
        | NetError::Protocol { .. }
        | NetError::TooLarge { .. }
        | NetError::Status { .. }
        | NetError::RateLimited { .. }
        | NetError::PassedOver { .. }
        | NetError::WrongNetwork { .. }
        | NetError::NoEndpoints { .. }
        | NetError::NoneReady { .. }
        | NetError::AllFailed { .. }
        | NetError::InvalidUrl { .. }
        | NetError::Config { .. } => {
            error.source_of::<SolanaError>().map_or(Outcome::Rotate, SolanaError::outcome)
        }
    }
}

impl From<SolanaError> for ChainError {
    fn from(error: SolanaError) -> Self {
        match error {
            SolanaError::Net(inner) => inner.into(),
            SolanaError::Rejected(rejection) => Self::Rejected(rejection),
            SolanaError::Cursor(source) => source.into(),
            SolanaError::InsufficientFunds { asset, needed, available } => {
                Self::InsufficientFunds { asset, needed, available }
            }

            error @ (SolanaError::Rpc { .. }
            | SolanaError::Answer { .. }
            | SolanaError::EmptyAnswer { .. }
            | SolanaError::BatchLength { .. }
            | SolanaError::SignatureEcho { .. }
            | SolanaError::UnreadableTokenAccount { .. }) => Self::rpc(error),

            error @ (SolanaError::ForeignChain { .. }
            | SolanaError::ForeignAsset { .. }
            | SolanaError::ForeignFeeSelection) => Self::unsupported(error),

            error @ SolanaError::InvalidAddress { .. } => Self::invalid_address(error),

            error @ (SolanaError::NotWatched { .. }
            | SolanaError::NotOneSource
            | SolanaError::PayerNotWatched
            | SolanaError::PayerNotAWallet
            | SolanaError::AmountZero
            | SolanaError::AmountTooLarge
            | SolanaError::LeftoverBelowRent { .. }
            | SolanaError::NewAccountBelowRent { .. }
            | SolanaError::NotAnInteger { .. }
            | SolanaError::Overflow { .. }
            | SolanaError::PriorityFeeAboveMaximum
            | SolanaError::TransactionTooLarge { .. }
            | SolanaError::TokenConfiguration
            | SolanaError::TokenPaused
            | SolanaError::FrozenSource { .. }
            | SolanaError::FrozenDestination { .. }
            | SolanaError::MemoRequired { .. }
            | SolanaError::TwoMemos
            | SolanaError::ForeignMint
            | SolanaError::OffCurveRecipient { .. }
            | SolanaError::MissingVault
            | SolanaError::ProgramRecipient { .. }
            | SolanaError::NotARecipient
            | SolanaError::ForeignTokenAccount { .. }) => Self::invalid_input(error),

            error @ (SolanaError::Payload { .. }
            | SolanaError::WrongKeyKind { .. }
            | SolanaError::Signing(_)
            | SolanaError::KeyNotOwner
            | SolanaError::SignerCount { .. }) => Self::signing(error),

            error @ SolanaError::Untracked => Self::internal("solana adapter", error),
        }
    }
}

impl From<SolanaError> for NetError {
    fn from(error: SolanaError) -> Self {
        if let SolanaError::Net(net) = error {
            return net;
        }
        let Some(endpoint) = error.label().cloned() else {
            return Self::config("a solana failure with no endpoint", error);
        };
        Self::endpoint(&endpoint, FailureKind::Protocol, error)
    }
}

#[cfg(test)]
mod tests {
    use jelly_core::test_util::endpoint;

    use super::*;

    fn rpc(code: i64, message: &str) -> NetError {
        NetError::Rpc { endpoint: endpoint(), code, message: message.to_owned() }
    }

    fn unreadable(method: Method, line: usize, column: usize) -> SolanaError {
        SolanaError::Answer { endpoint: endpoint(), method, line, column }
    }

    #[test]
    fn an_availability_code_rotates_and_a_transaction_no_node_takes_stops_the_walk() {
        for code in [-32003, -32013, -32015] {
            assert_eq!(classify(&rpc(code, "whatever")), Outcome::Fail, "{code}");
        }
        assert_eq!(classify(&rpc(-32602, "BlockCleanedUp")), Outcome::Skip);
        for code in [-32700, -32600, -32601, -32005, -32004, -32010, -32011, -32603, 429] {
            assert_eq!(classify(&rpc(code, "whatever")), Outcome::Rotate, "{code}");
        }
        assert_eq!(classify(&NetError::NoEndpoints { chain: ChainId::Solana }), Outcome::Rotate);
    }

    #[test]
    fn a_failure_reaches_the_engine_in_the_class_that_describes_it() {
        assert!(matches!(
            ChainError::from(SolanaError::PayerNotWatched),
            ChainError::InvalidInput { .. }
        ));
        assert!(matches!(
            ChainError::from(unreadable(Method::GetBlockHeight, 1, 1)),
            ChainError::Rpc(_)
        ));
        assert!(matches!(
            ChainError::from(SolanaError::ForeignFeeSelection),
            ChainError::Unsupported(_)
        ));
        assert!(matches!(ChainError::from(SolanaError::KeyNotOwner), ChainError::Signing(_)));
        assert!(matches!(
            ChainError::from(SolanaError::SignerCount { required: 2 }),
            ChainError::Signing(_)
        ));
        assert!(matches!(
            ChainError::from(SolanaError::InvalidAddress {
                field: "recipient",
                reason: AddressError::WrongLength { chain: ChainId::Solana },
            }),
            ChainError::InvalidAddress(_)
        ));
        assert!(matches!(
            ChainError::from(SolanaError::Untracked),
            ChainError::Internal { context: "solana adapter", .. }
        ));
        let net = SolanaError::Net(NetError::NoEndpoints { chain: ChainId::Solana });
        assert!(matches!(ChainError::from(net), ChainError::EndpointsDown { .. }));
    }

    #[test]
    fn a_typed_failure_survives_a_round_trip_through_the_pool() {
        let net = NetError::from(unreadable(Method::GetBalance, 1, 9));
        let recovered = SolanaError::from_net(Method::GetBalance, net);
        assert!(
            matches!(
                recovered,
                SolanaError::Answer { method: Method::GetBalance, line: 1, column: 9, .. }
            ),
            "{recovered:?}"
        );
    }

    #[test]
    fn a_failure_with_no_endpoint_still_survives_the_round_trip() {
        let net = NetError::from(SolanaError::AmountZero);
        assert!(matches!(net, NetError::Config { .. }));
        assert!(matches!(
            SolanaError::from_net(Method::GetBlockHeight, net),
            SolanaError::AmountZero
        ));
    }

    #[test]
    fn an_unreadable_answer_rotates_and_a_request_this_build_will_not_make_does_not() {
        assert_eq!(unreadable(Method::GetBlockHeight, 1, 1).outcome(), Outcome::Rotate);
        assert_eq!(SolanaError::AmountZero.outcome(), Outcome::Fail);
    }
}
