#[derive(Debug, thiserror::Error)]
pub enum GafferError {
    #[error("Database error: {0}")]
    Database(#[from] rusqlite::Error),
    #[error("Parse error: {0}")]
    Parse(String),
    #[error("{0}")]
    NotFound(String),
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
}

impl GafferError {
    /// The store itself failed (locked, full, damaged), so the next write would fail too. False
    /// for one value or row that SQLite rejects.
    pub fn is_store_failure(&self) -> bool {
        matches!(self, GafferError::Database(rusqlite::Error::SqliteFailure(e, _)) if e.code != rusqlite::ErrorCode::ConstraintViolation)
    }
}
