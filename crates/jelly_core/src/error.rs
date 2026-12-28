use std::error::Error as StdError;
use std::fmt;

use crate::address::AddressError;
use crate::amount::Amount;
use crate::asset::AssetId;
use crate::build::SkipReason;
use crate::chain::ChainId;
use crate::endpoint::EndpointAttempt;
use crate::random::EntropyError;
use crate::script::ScriptKind;
use crate::secret::KeyKind;
use crate::txid::{PendingTxId, TxId};
use crate::wire_enum;

pub type BoxedSource = Box<dyn StdError + Send + Sync>;

/// Logged, so it never holds a secret, a raw URL, or an unredacted response body.
#[derive(Debug, thiserror::Error)]
pub enum ChainError {
    #[error("no {} endpoint answered for {operation}", chain.display_name())]
    EndpointsDown { chain: ChainId, operation: &'static str, attempts: Vec<EndpointAttempt> },
    #[error("{0}")]
    Rejected(Rejection),
    /// The transaction may have landed or may still land, so paying again could pay twice.
    #[error("unresolved broadcast: {0}")]
    Unresolved(#[source] Box<Self>),
    /// The network stopped taking the transaction before any endpoint was offered it, so building
    /// it again can't pay twice.
    #[error("the transaction expired before it was sent")]
    Expired,
    #[error("rpc: {0}")]
    Rpc(#[source] BoxedSource),
    #[error("invalid address: {0}")]
    InvalidAddress(#[source] BoxedSource),
    #[error("insufficient funds: need {needed}, have {available}")]
    InsufficientFunds { asset: AssetId, needed: Amount, available: Amount },
    #[error("signing: {0}")]
    Signing(#[source] BoxedSource),
    #[error("unsupported: {0}")]
    Unsupported(#[source] BoxedSource),
    /// The shell shows `detail` verbatim, so it's copy.
    #[error("{detail}")]
    InvalidInput {
        detail: String,
        #[source]
        source: BoxedSource,
    },
    #[error("{} speaks protocol v{version}, which is newer than this build", chain.display_name())]
    ProtocolTooNew { chain: ChainId, version: String },
    #[error("storage: {context}")]
    Storage {
        context: &'static str,
        #[source]
        source: BoxedSource,
    },
    #[error("internal: {context}")]
    Internal {
        context: &'static str,
        #[source]
        source: Option<BoxedSource>,
    },
}

impl ChainError {
    pub fn unresolved(source: impl Into<Self>) -> Self {
        Self::Unresolved(Box::new(source.into()))
    }

    pub fn rpc(source: impl Into<BoxedSource>) -> Self {
        Self::Rpc(source.into())
    }

    pub fn invalid_address(source: impl Into<BoxedSource>) -> Self {
        Self::InvalidAddress(source.into())
    }

    pub fn signing(source: impl Into<BoxedSource>) -> Self {
        Self::Signing(source.into())
    }

    pub fn unsupported(source: impl Into<BoxedSource>) -> Self {
        Self::Unsupported(source.into())
    }

    pub fn invalid_input(source: impl Into<BoxedSource>) -> Self {
        let source = source.into();
        Self::InvalidInput { detail: source.to_string(), source }
    }

    pub fn protocol_too_new(chain: ChainId, version: impl Into<String>) -> Self {
        Self::ProtocolTooNew { chain, version: version.into() }
    }

    pub const fn endpoints_down(
        chain: ChainId,
        operation: &'static str,
        attempts: Vec<EndpointAttempt>,
    ) -> Self {
        Self::EndpointsDown { chain, operation, attempts }
    }

    pub const fn internal_without_source(context: &'static str) -> Self {
        Self::Internal { context, source: None }
    }

    pub fn internal<E: StdError + Send + Sync + 'static>(context: &'static str, source: E) -> Self {
        Self::Internal { context, source: Some(Box::new(source)) }
    }

    pub const fn code(&self) -> ErrorCode {
        match self {
            Self::EndpointsDown { .. } => ErrorCode::EndpointsDown,
            Self::Rejected(_) => ErrorCode::Rejected,
            Self::Unresolved(_) => ErrorCode::Unresolved,
            Self::Expired => ErrorCode::RebuildRequired,
            Self::Rpc(_) => ErrorCode::Rpc,
            Self::InvalidAddress(_) => ErrorCode::InvalidAddress,
            Self::InsufficientFunds { .. } => ErrorCode::InsufficientFunds,
            Self::Signing(_) => ErrorCode::Signing,
            Self::Unsupported(_) => ErrorCode::Unsupported,
            Self::InvalidInput { .. } => ErrorCode::InvalidInput,
            Self::ProtocolTooNew { .. } => ErrorCode::ProtocolTooNew,
            Self::Storage { .. } => ErrorCode::Storage,
            Self::Internal { .. } => ErrorCode::Internal,
        }
    }
}

/// What the [`crate::CursorStore`] answered an adapter.
impl From<CoreError> for ChainError {
    fn from(error: CoreError) -> Self {
        match error {
            CoreError::Chain(error) => error,
            CoreError::Unresolved { source, .. } => Self::Unresolved(source),
            CoreError::Storage { context, source } => Self::Storage { context, source },
            CoreError::Internal { context, source } => Self::Internal { context, source },
            error @ (CoreError::Locked
            | CoreError::WrongPassword
            | CoreError::WrongPassphrase
            | CoreError::PassphraseRequired
            | CoreError::NotFound { .. }
            | CoreError::AlreadyExists { .. }
            | CoreError::InvalidInput { .. }
            | CoreError::NoAdapter { .. }
            | CoreError::Unsupported(_)
            | CoreError::ConfirmationRequired { .. }
            | CoreError::UnknownPendingTx(_)
            | CoreError::RebuildRequired
            | CoreError::AddressMismatch { .. }
            | CoreError::Keychain { .. }
            | CoreError::VaultMissing(_)
            | CoreError::VaultUnreadable(_)
            | CoreError::VaultTooNew(_)
            | CoreError::MasterKeyMissing(_)) => Self::internal("an adapter's stored state", error),
        }
    }
}

/// Other crates must not reparse the node's message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rejection {
    pub kind: RejectionKind,
    pub retry: RetryPolicy,
    /// Redacted and never empty.
    pub detail: String,
}

impl Rejection {
    pub fn new(kind: RejectionKind, retry: RetryPolicy, detail: impl Into<String>) -> Self {
        Self { kind, retry, detail: detail.into() }
    }
}

impl fmt::Display for Rejection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "rejected ({}): {}", self.kind.as_str(), self.detail)
    }
}

wire_enum! {
    #[cfg_attr(feature = "ipc", derive(specta::Type))]
    pub enum RejectionKind {
        AlreadyKnown => "already_known",
        BelowRelayFee => "below_relay_fee",
        BelowIncrementalRelayFee => "below_incremental_relay_fee",
        MissingOrSpent => "missing_or_spent",
        InsufficientFunds => "insufficient_funds",
        DoubleSpend => "double_spend",
        Dust => "dust",
        TooLongMempoolChain => "too_long_mempool_chain",
        NonceTooLow => "nonce_too_low",
        NonceTooHigh => "nonce_too_high",
        ReplacementUnderpriced => "replacement_underpriced",
        GasTooLow => "gas_too_low",
        StaleReference => "stale_reference",
        /// It names a block the node hasn't seen yet.
        NotYetFinal => "not_yet_final",
        Reverted => "reverted",
        Unclassified => "unclassified",
    }
}

wire_enum! {
    pub enum RetryPolicy {
        /// In no mempool. Rebuild and resend.
        DidNotLand => "did_not_land",
        FinalEverywhere => "final_everywhere",
        TryAnotherEndpoint => "try_another_endpoint",
        AlreadyLanded => "already_landed",
    }
}

impl RetryPolicy {
    /// Absent from every mempool.
    pub const fn proves_absent(self) -> bool {
        match self {
            Self::DidNotLand | Self::FinalEverywhere => true,
            Self::TryAnotherEndpoint | Self::AlreadyLanded => false,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum CoreError {
    #[error("wallet is locked")]
    Locked,
    #[error("wrong password")]
    WrongPassword,
    #[error("wrong passphrase")]
    WrongPassphrase,
    #[error("this wallet needs its passphrase at every unlock")]
    PassphraseRequired,
    #[error("{entity} {id} does not exist")]
    NotFound { entity: &'static str, id: String },
    #[error("{entity} already exists")]
    AlreadyExists { entity: &'static str },
    /// The shell shows `detail` verbatim, so it's copy.
    #[error("{detail}")]
    InvalidInput { detail: String },
    /// `reason` is `None` when the chain is off or the adapters aren't built yet.
    #[error("no adapter for {}", chain.display_name())]
    NoAdapter { chain: ChainId, reason: Option<SkipReason> },
    #[error("unsupported: {0}")]
    Unsupported(&'static str),
    #[error("this action needs the typed confirmation \"{expected}\"")]
    ConfirmationRequired { expected: String },
    #[error("no pending transaction {0}")]
    UnknownPendingTx(PendingTxId),
    #[error("the transaction is stale and must be rebuilt before it can be signed")]
    RebuildRequired,
    /// The payment may have landed or may still land, so paying again could pay twice.
    #[error("unresolved broadcast of {}: {source}", txid.value())]
    Unresolved { txid: TxId, source: Box<ChainError> },
    #[error("address {address_id} does not match the key it was derived from")]
    AddressMismatch { address_id: i64 },
    #[error(transparent)]
    Chain(#[from] ChainError),
    #[error("storage: {context}")]
    Storage {
        context: &'static str,
        #[source]
        source: BoxedSource,
    },
    #[error("keychain: {context}")]
    Keychain {
        context: &'static str,
        #[source]
        source: BoxedSource,
    },
    #[error("the vault file is missing")]
    VaultMissing(#[source] BoxedSource),
    #[error("the vault file is unreadable")]
    VaultUnreadable(#[source] BoxedSource),
    #[error("the vault file is from a newer build")]
    VaultTooNew(#[source] BoxedSource),
    /// The keychain answered, so this isn't [`CoreError::Keychain`]. No password opens the vault
    /// without the key.
    #[error("the keychain holds no master key for the vault")]
    MasterKeyMissing(#[source] BoxedSource),
    #[error("internal: {context}")]
    Internal {
        context: &'static str,
        #[source]
        source: Option<BoxedSource>,
    },
}

impl CoreError {
    pub fn not_found(entity: &'static str, id: impl Into<String>) -> Self {
        Self::NotFound { entity, id: id.into() }
    }

    pub fn invalid_input(detail: impl Into<String>) -> Self {
        Self::InvalidInput { detail: detail.into() }
    }

    pub fn storage<E: StdError + Send + Sync + 'static>(context: &'static str, source: E) -> Self {
        Self::Storage { context, source: Box::new(source) }
    }

    pub fn keychain<E: StdError + Send + Sync + 'static>(context: &'static str, source: E) -> Self {
        Self::Keychain { context, source: Box::new(source) }
    }

    pub const fn internal_without_source(context: &'static str) -> Self {
        Self::Internal { context, source: None }
    }

    pub fn internal<E: StdError + Send + Sync + 'static>(context: &'static str, source: E) -> Self {
        Self::Internal { context, source: Some(Box::new(source)) }
    }

    pub const fn code(&self) -> ErrorCode {
        match self {
            Self::Locked => ErrorCode::Locked,
            Self::WrongPassword => ErrorCode::WrongPassword,
            Self::WrongPassphrase => ErrorCode::WrongPassphrase,
            Self::PassphraseRequired => ErrorCode::PassphraseRequired,
            Self::NotFound { .. } => ErrorCode::NotFound,
            Self::AlreadyExists { .. } => ErrorCode::AlreadyExists,
            Self::InvalidInput { .. } => ErrorCode::InvalidInput,
            Self::NoAdapter { .. } => ErrorCode::NoAdapter,
            Self::Unsupported(_) => ErrorCode::Unsupported,
            Self::ConfirmationRequired { .. } => ErrorCode::ConfirmationRequired,
            Self::UnknownPendingTx(_) => ErrorCode::UnknownPendingTx,
            Self::RebuildRequired => ErrorCode::RebuildRequired,
            Self::Unresolved { .. } => ErrorCode::Unresolved,
            Self::AddressMismatch { .. } => ErrorCode::AddressMismatch,
            Self::Chain(error) => error.code(),
            Self::Storage { .. } => ErrorCode::Storage,
            Self::Keychain { .. } => ErrorCode::Keychain,
            Self::VaultMissing(_) => ErrorCode::VaultMissing,
            Self::VaultUnreadable(_) => ErrorCode::VaultUnreadable,
            Self::VaultTooNew(_) => ErrorCode::VaultTooNew,
            Self::MasterKeyMissing(_) => ErrorCode::MasterKeyMissing,
            Self::Internal { .. } => ErrorCode::Internal,
        }
    }
}

/// No message quotes any fragment of the input, nested messages included.
#[derive(Debug, thiserror::Error)]
pub enum KeyError {
    #[error("The system could not generate secure random bytes.")]
    Entropy(#[from] EntropyError),

    #[error("Enter 12, 15, 18, 21 or 24 words. You entered {got}.")]
    InvalidWordCount { got: usize },
    #[error("Enter 24 TON seed words. You entered {got}.")]
    TonSeedWordCount { got: usize },
    #[error("Enter 25 words, or 16 for a Polyseed. You entered {got}.")]
    MoneroSeedWordCount { got: usize },
    #[error("These words fit more than one language. Enter every word in full.")]
    AmbiguousSeedWords,
    #[error("This seed is encrypted. Enter its passphrase.")]
    SeedPassphraseRequired,
    #[error("This Polyseed uses features that Jelly does not support.")]
    UnsupportedPolyseed,
    #[error("Word {} is not in the word list.", index + 1)]
    UnknownWord { index: usize },
    #[error("The seed phrase checksum is incorrect. Check the words and their order.")]
    PhraseChecksum,
    /// One mistyped phrase in 128 matches too, so the words can still be wrong.
    #[error(
        "These words are not a wallet's seed phrase, but they match a {0} one. Check them, or \
         create a wallet and import them as a key on {0}.",
        chain.display_name()
    )]
    ChainSeedPhrase { chain: ChainId },
    #[error(
        "These words restore only a {0} account. Create a wallet and enter them as its {0} seed.",
        chain.display_name()
    )]
    AccountSeedPhrase { chain: ChainId },
    /// One mistyped phrase in 215 matches too.
    #[error(
        "This looks like an Electrum seed, which Jelly cannot restore. Send its coins from \
         Electrum to an address in Jelly."
    )]
    ElectrumSeed,
    #[error("Entropy must be 16, 20, 24, 28 or 32 bytes. This has {got}.")]
    InvalidEntropyLength { got: usize },

    /// `component` counts from zero and leaves out the leading `m`.
    #[error("Derivation path component {} is invalid.", component + 1)]
    InvalidPath { component: usize },
    #[error("The path has {got} components. Use at most {max}.")]
    PathTooDeep { got: usize, max: usize },
    /// `component` counts as in [`KeyError::InvalidPath`].
    #[error("Add an apostrophe to harden path component {}.", component + 1)]
    PathNotHardened { component: usize },
    #[error("Child index {index} exceeds the BIP-32 limit.")]
    ChildIndexOutOfRange { index: u32 },
    #[error("BIP-32 key derivation failed.")]
    Derivation,

    #[error("A private key must be 32 bytes. This has {got}.")]
    InvalidKeyLength { got: usize },
    #[error("The private key is invalid for this curve.")]
    InvalidSecretKey,
    #[error("The public key is invalid for this curve.")]
    InvalidPublicKey,
    #[error("This key is for another chain.")]
    WrongKeyKind { got: KeyKind },

    #[error(transparent)]
    Address(#[from] AddressError),
    #[error("{} does not support this address type.", chain.display_name())]
    ScriptUnsupported { chain: ChainId, script: ScriptKind },
    #[error("{} addresses do not have a script type.", chain.display_name())]
    ScriptNotApplicable { chain: ChainId },
    #[error("{} addresses are not subaddresses.", chain.display_name())]
    NoSubaddresses { chain: ChainId },
    #[error("{} has no seed words of its own.", chain.display_name())]
    NoSeedWords { chain: ChainId },
    #[error("{} has no view key.", chain.display_name())]
    NoViewKey { chain: ChainId },
    #[error("Jelly cannot sign messages with {} addresses.", chain.display_name())]
    NoMessages { chain: ChainId },
    #[error("Jelly cannot sign messages with taproot addresses. Use an address of another type.")]
    TaprootMessage,

    #[error("Jelly does not recognize this key format.")]
    UnknownFormat,
    #[error("This looks like an address, not a private key.")]
    LooksLikeAddress,
    #[error("This is a seed phrase, not a private key. Restore it as a wallet instead.")]
    SeedPhrase,
    #[error(
        "Jelly does not support uncompressed private keys. Use a wallet that does to send the \
         funds to an address in Jelly."
    )]
    UncompressedKey,
    #[error("The secret's checksum is incorrect. Check its characters and their order.")]
    SecretChecksum,
    #[error("This secret opens an Ed25519 account, which Jelly does not support on {}.", chain.display_name())]
    Ed25519Unsupported { chain: ChainId },
    #[error(
        "This key is encrypted with BIP-38, which Jelly does not support. Use a wallet that does \
         to send the funds to an address in Jelly."
    )]
    Bip38Key,
    #[error("Enter the password for this encrypted key.")]
    PasswordRequired,
    #[error("The password is incorrect.")]
    WrongPassword,
    #[error("This {format} cannot be used on {}.", chain.display_name())]
    WrongChain { format: &'static str, chain: ChainId },

    #[error("The key file is not valid keystore JSON.")]
    KeystoreMalformed,
    #[error("Keystore version {version} is not supported.")]
    KeystoreVersion { version: u32 },
    #[error("Jelly does not support this key file's encryption method.")]
    KeystoreUnsupported,
    #[error("The key file's encryption settings are out of range.")]
    KeystoreParams,
    #[error("The address in the key file does not match its private key.")]
    KeystoreAddressMismatch,

    #[error("internal: {context}")]
    Internal { context: &'static str },
}

impl KeyError {
    pub const fn internal(context: &'static str) -> Self {
        Self::Internal { context }
    }
}

impl From<EntropyError> for CoreError {
    fn from(error: EntropyError) -> Self {
        Self::internal("entropy", error)
    }
}

impl From<KeyError> for CoreError {
    fn from(error: KeyError) -> Self {
        match error {
            KeyError::WrongPassword => Self::WrongPassword,
            error @ (KeyError::Entropy(_) | KeyError::Internal { .. }) => {
                Self::internal("key handling", error)
            }
            error @ (KeyError::Address(_)
            | KeyError::InvalidPath { .. }
            | KeyError::PathTooDeep { .. }
            | KeyError::PathNotHardened { .. }
            | KeyError::ChildIndexOutOfRange { .. }
            | KeyError::InvalidWordCount { .. }
            | KeyError::TonSeedWordCount { .. }
            | KeyError::MoneroSeedWordCount { .. }
            | KeyError::AmbiguousSeedWords
            | KeyError::SeedPassphraseRequired
            | KeyError::UnsupportedPolyseed
            | KeyError::UnknownWord { .. }
            | KeyError::PhraseChecksum
            | KeyError::ChainSeedPhrase { .. }
            | KeyError::AccountSeedPhrase { .. }
            | KeyError::ElectrumSeed
            | KeyError::InvalidEntropyLength { .. }
            | KeyError::Derivation
            | KeyError::InvalidKeyLength { .. }
            | KeyError::InvalidSecretKey
            | KeyError::InvalidPublicKey
            | KeyError::WrongKeyKind { .. }
            | KeyError::ScriptUnsupported { .. }
            | KeyError::ScriptNotApplicable { .. }
            | KeyError::NoSubaddresses { .. }
            | KeyError::NoSeedWords { .. }
            | KeyError::NoViewKey { .. }
            | KeyError::NoMessages { .. }
            | KeyError::TaprootMessage
            | KeyError::UnknownFormat
            | KeyError::LooksLikeAddress
            | KeyError::SeedPhrase
            | KeyError::UncompressedKey
            | KeyError::SecretChecksum
            | KeyError::Ed25519Unsupported { .. }
            | KeyError::Bip38Key
            | KeyError::PasswordRequired
            | KeyError::WrongChain { .. }
            | KeyError::KeystoreMalformed
            | KeyError::KeystoreVersion { .. }
            | KeyError::KeystoreUnsupported
            | KeyError::KeystoreParams
            | KeyError::KeystoreAddressMismatch) => Self::invalid_input(error.to_string()),
        }
    }
}

wire_enum! {
    #[cfg_attr(feature = "ipc", derive(specta::Type))]
    pub enum ErrorCode {
        Locked => "locked",
        WrongPassword => "wrong_password",
        WrongPassphrase => "wrong_passphrase",
        PassphraseRequired => "passphrase_required",
        NotFound => "not_found",
        AlreadyExists => "already_exists",
        InvalidInput => "invalid_input",
        InvalidAddress => "invalid_address",
        InsufficientFunds => "insufficient_funds",
        EndpointsDown => "endpoints_down",
        Rpc => "rpc",
        NoAdapter => "no_adapter",
        Unsupported => "unsupported",
        ConfirmationRequired => "confirmation_required",
        UnknownPendingTx => "unknown_pending_tx",
        RebuildRequired => "rebuild_required",
        Rejected => "rejected",
        Unresolved => "unresolved",
        Signing => "signing",
        ProtocolTooNew => "protocol_too_new",
        AddressMismatch => "address_mismatch",
        Storage => "storage",
        Keychain => "keychain",
        VaultMissing => "vault_missing",
        VaultUnreadable => "vault_unreadable",
        VaultTooNew => "vault_too_new",
        MasterKeyMissing => "master_key_missing",
        Internal => "internal",
    }
}
