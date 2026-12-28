use jelly_core::{
    AddressError, Amount, AssetId, ChainError, ChainId, CoreError, EndpointLabel, KeyError,
    Rejection, SendBookError, Token,
};
use jelly_net::{NetError, Outcome};

use crate::fee::MAX_CHOSEN_PRIORITY_FEE_LAMPORTS;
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
    Net(#[from] NetError),
    #[error("{0}")]
    Rejected(Rejection),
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

    #[error("the unsigned transaction is not one this build made")]
    Payload,

    #[error("the signature could not be produced")]
    Signing(#[source] KeyError),
    #[error("the signing key does not own the account this transaction pays from")]
    KeyNotOwner,
    #[error("this build signs exactly one signature and this message requires {required}")]
    SignerCount { required: u8 },
    #[error(transparent)]
    Sends(#[from] SendBookError),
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
pub(crate) const fn classify(error: &NetError) -> Outcome {
    if let NetError::Rpc { code, .. } = *error { code_outcome(code) } else { Outcome::Rotate }
}

impl From<SolanaError> for ChainError {
    fn from(error: SolanaError) -> Self {
        match error {
            SolanaError::Net(inner) => inner.into(),
            SolanaError::Rejected(rejection) => Self::Rejected(rejection),
            SolanaError::Cursor(source) => source.into(),
            SolanaError::Sends(source) => source.into(),
            SolanaError::InsufficientFunds { asset, needed, available } => {
                Self::InsufficientFunds { asset, needed, available }
            }

            error @ (SolanaError::SignatureEcho { .. }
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

            error @ (SolanaError::Payload
            | SolanaError::Signing(_)
            | SolanaError::KeyNotOwner
            | SolanaError::SignerCount { .. }) => Self::signing(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use jelly_core::test_util::endpoint;

    use super::*;

    fn rpc(code: i64, message: &str) -> NetError {
        NetError::Rpc { endpoint: endpoint(), code, message: message.to_owned() }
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
        let unreadable = SolanaError::Net(NetError::protocol(&endpoint(), "not json"));
        assert!(matches!(ChainError::from(unreadable), ChainError::Rpc(_)));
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
            ChainError::from(SolanaError::from(SendBookError::NotHeld)),
            ChainError::Expired
        ));
        let net = SolanaError::Net(NetError::NoEndpoints { chain: ChainId::Solana });
        assert!(matches!(ChainError::from(net), ChainError::EndpointsDown { .. }));
    }
}
