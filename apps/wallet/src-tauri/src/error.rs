use jelly_core::{
    Amount, AssetId, ChainError, ChainId, CoreError, EndpointAttempt, ErrorCode, Rejection,
    RejectionKind, SkipReason, TxId, wire_enum,
};
use jelly_engine::StartupError;
use serde::Serialize;
use specta::Type;
use tokio::task::JoinError;

const GENERIC_MESSAGE: &str = "Jelly could not complete the request.";

#[derive(Debug, thiserror::Error)]
pub enum AppError {
    #[error("the application data directory is unavailable")]
    DataDirectory {
        #[source]
        source: tauri::Error,
    },
    #[error("the wallet window is missing from the configuration")]
    WindowConfig,
    #[error(transparent)]
    Tauri(#[from] tauri::Error),
}

wire_enum! {
    #[derive(Type)]
    pub enum ShellErrorCode {
        /// No command ran, so retrying is safe.
        Starting => "starting",
        PricesUnavailable => "prices_unavailable",
        TokenSearchUnavailable => "token_search_unavailable",
        Panic => "panic",
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Type)]
#[serde(untagged)]
pub enum IpcErrorCode {
    Domain(ErrorCode),
    Shell(ShellErrorCode),
}

impl From<ErrorCode> for IpcErrorCode {
    fn from(code: ErrorCode) -> Self {
        Self::Domain(code)
    }
}

/// `NoAdapter` has no reason when the chain is off or the adapters aren't built yet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Type)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum IpcErrorDetail {
    InsufficientFunds {
        asset: AssetId,
        needed: Amount,
        available: Amount,
    },
    NoAdapter {
        chain: ChainId,
        reason: Option<SkipReason>,
    },
    EndpointsDown {
        chain: ChainId,
        attempts: Vec<EndpointAttempt>,
    },
    /// This attempt sent nothing. An earlier one can still go through.
    Rejected {
        rejection: RejectionKind,
    },
    /// The payment can have gone out.
    Unresolved {
        txid: TxId,
    },
    ProtocolTooNew {
        chain: ChainId,
        version: String,
    },
    SchemaTooNew {
        found: u32,
        supported: u32,
    },
}

/// The frontend branches on `code` and `detail`, never on the wording.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub struct IpcError {
    pub code: IpcErrorCode,
    pub message: String,
    pub detail: Option<Box<IpcErrorDetail>>,
}

impl IpcError {
    pub(crate) fn new(code: IpcErrorCode, message: &'static str) -> Self {
        Self { code, message: message.to_owned(), detail: None }
    }

    pub fn starting() -> Self {
        Self::new(IpcErrorCode::Shell(ShellErrorCode::Starting), "Jelly is still starting.")
    }

    pub fn prices_unavailable() -> Self {
        Self::new(IpcErrorCode::Shell(ShellErrorCode::PricesUnavailable), GENERIC_MESSAGE)
    }

    pub fn token_search_unavailable() -> Self {
        Self::new(IpcErrorCode::Shell(ShellErrorCode::TokenSearchUnavailable), GENERIC_MESSAGE)
    }

    pub(crate) fn invalid_input(message: &'static str) -> Self {
        Self::new(ErrorCode::InvalidInput.into(), message)
    }

    /// Log the details separately.
    pub(crate) fn internal(message: &'static str) -> Self {
        Self::new(ErrorCode::Internal.into(), message)
    }

    pub(crate) fn shutting_down() -> Self {
        Self::internal("Jelly is shutting down.")
    }
}

impl From<CoreError> for IpcError {
    fn from(error: CoreError) -> Self {
        let code = IpcErrorCode::from(error.code());
        let detail = match error {
            CoreError::Chain(ChainError::InvalidInput { detail: message, .. })
            | CoreError::InvalidInput { detail: message } => {
                return Self { code, message, detail: None };
            }
            CoreError::Chain(ChainError::EndpointsDown { chain, attempts, .. }) => {
                Some(IpcErrorDetail::EndpointsDown { chain, attempts })
            }
            CoreError::Chain(ChainError::Rejected(Rejection { kind, .. })) => {
                Some(IpcErrorDetail::Rejected { rejection: kind })
            }
            CoreError::Chain(ChainError::InsufficientFunds { asset, needed, available }) => {
                Some(IpcErrorDetail::InsufficientFunds { asset, needed, available })
            }
            CoreError::Chain(ChainError::ProtocolTooNew { chain, version }) => {
                Some(IpcErrorDetail::ProtocolTooNew { chain, version })
            }
            CoreError::NoAdapter { chain, reason } => {
                Some(IpcErrorDetail::NoAdapter { chain, reason })
            }
            CoreError::Unresolved { txid, .. } => Some(IpcErrorDetail::Unresolved { txid }),
            CoreError::Chain(
                ChainError::Unresolved(_)
                | ChainError::Expired
                | ChainError::Rpc(_)
                | ChainError::InvalidAddress(_)
                | ChainError::Signing(_)
                | ChainError::Unsupported(_)
                | ChainError::Storage { .. }
                | ChainError::Internal { .. },
            )
            | CoreError::ConfirmationRequired { .. }
            | CoreError::Locked
            | CoreError::WrongPassword
            | CoreError::WrongPassphrase
            | CoreError::PassphraseRequired
            | CoreError::NotFound { .. }
            | CoreError::AlreadyExists { .. }
            | CoreError::Unsupported(_)
            | CoreError::UnknownPendingTx(_)
            | CoreError::RebuildRequired
            | CoreError::AddressMismatch { .. }
            | CoreError::Storage { .. }
            | CoreError::Keychain { .. }
            | CoreError::VaultMissing(_)
            | CoreError::VaultUnreadable(_)
            | CoreError::VaultTooNew(_)
            | CoreError::MasterKeyMissing(_)
            | CoreError::Internal { .. } => None,
        };
        Self { code, message: String::from(GENERIC_MESSAGE), detail: detail.map(Box::new) }
    }
}

impl From<ChainError> for IpcError {
    fn from(error: ChainError) -> Self {
        Self::from(CoreError::Chain(error))
    }
}

impl From<StartupError> for IpcError {
    fn from(error: StartupError) -> Self {
        let message = error.to_string();
        let (code, detail) = match error {
            StartupError::SchemaTooNew { found, supported } => {
                (ErrorCode::Storage.into(), Some(IpcErrorDetail::SchemaTooNew { found, supported }))
            }
            StartupError::KeychainUnavailable => (ErrorCode::Keychain.into(), None),
            // The frontend shows the message only for `InvalidInput`, and its text for `Storage`
            // can't name what failed.
            StartupError::DatabaseLocked
            | StartupError::Corrupt
            | StartupError::SettingsInvalid { .. }
            | StartupError::NetworkSettings { .. }
            | StartupError::DataDirUnwritable { .. }
            | StartupError::Failed { .. } => (ErrorCode::InvalidInput.into(), None),
        };
        Self { code, message, detail: detail.map(Box::new) }
    }
}

impl From<JoinError> for IpcError {
    fn from(error: JoinError) -> Self {
        if error.is_panic() {
            return Self::new(IpcErrorCode::Shell(ShellErrorCode::Panic), GENERIC_MESSAGE);
        }
        Self::internal("The operation was canceled.")
    }
}
