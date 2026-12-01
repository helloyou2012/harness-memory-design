//! Typed errors for the Memory Core skeleton.

use thiserror::Error;

#[derive(Debug, Error)]
pub enum MemoryError {
    #[error("sqlite: {0}")]
    Sqlite(#[from] rusqlite::Error),

    #[error("io: {0}")]
    Io(#[from] std::io::Error),

    #[error("writer queue full")]
    QueueFull,

    #[error("writer stopped")]
    WriterStopped,

    #[error("L0 budget exceeded")]
    BudgetExceeded,

    #[error("idempotency key reused with a different request")]
    IdempotencyMismatch,

    #[error("invalid memory span")]
    InvalidSpan,

    #[error("denied by policy")]
    Denied,

    #[error("rate limit exceeded")]
    RateLimited,

    #[error("scope storage quota exceeded")]
    QuotaExceeded,

    #[error("not found or not visible")]
    NotFound,

    #[error("skill content digest mismatch")]
    DigestMismatch,

    #[error("invalid write intent: {0}")]
    InvalidIntent(String),

    #[error("incoming source is lower-ranked than the current record")]
    LowerRank,

    #[error("optimistic lock conflict")]
    Conflict,

    #[error("user_stated grounding failed")]
    GroundingFailed,

    #[error("evidence missing or tombstoned: {0}")]
    EvidenceMissing(String),

    #[error("json: {0}")]
    Json(#[from] serde_json::Error),

    #[error("{0}")]
    Other(String),
}

pub type Result<T> = std::result::Result<T, MemoryError>;
