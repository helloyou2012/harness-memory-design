//! Idempotent write helper backed by the `idempotency` table.

use rusqlite::{params, Connection, OptionalExtension};

use crate::error::{MemoryError, Result};

pub struct IdempotencyPut<'a> {
    pub key: &'a str,
    pub actor: &'a str,
    pub request_hash: &'a str,
    pub result_json: &'a str,
    pub now_ms: i64,
    pub ttl_ms: i64,
}

/// Return the stored result for `key`, or insert and return `result_json`.
///
/// A key reused with a different `request_hash` returns
/// `MemoryError::IdempotencyMismatch`; it must not silently reuse the old result.
pub fn put(conn: &Connection, put: &IdempotencyPut<'_>) -> Result<String> {
    let existing: Option<(String, String)> = conn
        .query_row(
            "SELECT request_hash, result_json FROM idempotency WHERE key = ?1",
            params![put.key],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;

    if let Some((stored_hash, stored_result)) = existing {
        if stored_hash != put.request_hash {
            return Err(MemoryError::IdempotencyMismatch);
        }
        return Ok(stored_result);
    }

    conn.execute(
        "INSERT INTO idempotency \
         (key, actor, request_hash, result_json, created_at, expires_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            put.key,
            put.actor,
            put.request_hash,
            put.result_json,
            put.now_ms,
            put.now_ms + put.ttl_ms
        ],
    )?;
    Ok(put.result_json.to_string())
}
