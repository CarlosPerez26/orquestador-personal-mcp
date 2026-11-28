use thiserror::Error;

/// Core error type for workspace validation, scaffolding, fingerprinting, and event persistence.
#[derive(Debug, Error)]
pub enum OrchestratorError {
    #[error("invalid allowed root: {0}")]
    InvalidRoot(String),

    #[error("path is outside authorized workspace: {0}")]
    PathOutsideWorkspace(String),

    #[error("symlink is not permitted in workspace path: {0}")]
    SymlinkRejected(String),

    #[error("protected path cannot be modified: {0}")]
    ProtectedPath(String),

    #[error("file already exists: {0}")]
    FileAlreadyExists(String),

    #[error("invalid input: {0}")]
    InvalidInput(String),

    #[error("review rejected: {0}")]
    ReviewRejected(String),

    #[error("infrastructure error: {0}")]
    Infrastructure(String),

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    #[error("database error: {0}")]
    Db(#[from] rusqlite::Error),

    #[error("serialization error: {0}")]
    Json(#[from] serde_json::Error),
}
