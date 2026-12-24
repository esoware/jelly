use jelly_core::CoreError;
use jelly_net::NetError;

#[derive(Debug, thiserror::Error)]
pub enum SearchError {
    #[error(transparent)]
    Net(#[from] NetError),
    /// Keeps only the position, because serde's message quotes the body.
    #[error("the token index answered in another shape at line {line} column {column}")]
    Malformed { line: usize, column: usize },
}

impl From<serde_json::Error> for SearchError {
    fn from(cause: serde_json::Error) -> Self {
        Self::Malformed { line: cause.line(), column: cause.column() }
    }
}

/// Shown to the user as written.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum LogoError {
    #[error("Enter a secure web link to an image.")]
    NotALink,
    #[error("The image could not be downloaded. Check the link or upload a file instead.")]
    NotDownloaded,
    #[error("Choose an image under 5 MB.")]
    TooLarge,
    #[error("This image could not be read. Use a PNG, JPEG, WebP, or GIF file.")]
    Unreadable,
}

impl From<LogoError> for CoreError {
    fn from(error: LogoError) -> Self {
        match error {
            LogoError::NotALink
            | LogoError::NotDownloaded
            | LogoError::TooLarge
            | LogoError::Unreadable => Self::invalid_input("logo", error.to_string()),
        }
    }
}
