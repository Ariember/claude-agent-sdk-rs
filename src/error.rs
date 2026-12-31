use std::{io, path::PathBuf, sync::Arc, time::Duration};

/// SDK result. A completed Claude turn can itself have `is_error: true`.
pub type Result<T> = std::result::Result<T, Error>;

/// A CLI diagnostic which may contain private input. Formatting stays redacted.
#[derive(Clone, serde::Deserialize)]
#[serde(transparent)]
pub struct ControlError(pub(crate) String);

impl ControlError {
    pub fn message(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for ControlError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ControlError(<redacted>)")
    }
}

/// Connection errors are shared by the stream and any pending control requests.
/// Untrusted frame contents and stderr are deliberately absent from diagnostics.
#[derive(Clone, Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    #[error("Claude CLI not found: {0}")]
    CliNotFound(PathBuf),

    #[error("could not start {path}: {source}")]
    Spawn {
        path: PathBuf,
        #[source]
        source: Arc<io::Error>,
    },

    #[error("Claude exited unsuccessfully (exit code: {code:?})")]
    ProcessExited { code: Option<i32> },

    #[error("Claude I/O failed: {0}")]
    Io(#[source] Arc<io::Error>),

    #[error("invalid option: {0}")]
    InvalidOption(&'static str),

    #[error("protocol error: {0}")]
    Protocol(&'static str),

    /// Adapter errors are redacted because they may contain backend credentials.
    #[error("external session store failed during {operation}")]
    SessionStore { operation: &'static str },

    #[error("invalid JSON at line {line}, column {column} ({category:?})")]
    Json {
        line: usize,
        column: usize,
        category: serde_json::error::Category,
    },

    #[error("Claude rejected the {operation} request")]
    ControlRejected {
        operation: &'static str,
        detail: ControlError,
    },

    #[error("{operation} timed out after {duration:?}")]
    Timeout {
        operation: &'static str,
        duration: Duration,
    },

    #[error("Claude connection is closed")]
    Closed,

    #[error("Claude closed the stream before the turn result")]
    MissingResult,

    #[error("NDJSON message exceeds the configured limit of {limit} bytes")]
    MessageTooLarge { limit: usize },

    #[error(
        "message buffer is full ({capacity} frames), consume the stream or increase the capacity"
    )]
    BufferFull { capacity: usize },

    #[error("a background task failed")]
    TaskFailed,
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self::Io(Arc::new(error))
    }
}

impl From<serde_json::Error> for Error {
    fn from(error: serde_json::Error) -> Self {
        Self::Json {
            line: error.line(),
            column: error.column(),
            category: error.classify(),
        }
    }
}

pub(crate) async fn deadline<T>(
    operation: &'static str,
    duration: Duration,
    work: impl Future<Output = Result<T>>,
) -> Result<T> {
    tokio::time::timeout(duration, work)
        .await
        .map_err(|_| Error::Timeout {
            operation,
            duration,
        })?
}
