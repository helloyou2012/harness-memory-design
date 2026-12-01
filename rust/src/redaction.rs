//! Transcript redaction: record memory-derived spans, then rewrite them when a
//! record is deleted, revoked, or quarantined.
//!
//! `redact_record` processes spans in descending offset order within each
//! message so earlier offsets stay valid when the replacement length differs.

use rusqlite::{params, Connection};

use crate::error::{MemoryError, Result};

pub struct MemorySpan {
    pub session_id: String,
    pub message_id: String,
    pub span_start: usize,
    pub span_end: usize,
    pub record_id: String,
    pub version: i64,
    pub source: String,
    pub created_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpanRow {
    pub id: i64,
    pub session_id: String,
    pub message_id: String,
    pub span_start: usize,
    pub span_end: usize,
}

pub trait TranscriptStore {
    fn replace_span(
        &mut self,
        session_id: &str,
        message_id: &str,
        start: usize,
        end: usize,
        replacement: &str,
    ) -> Result<()>;
}

pub fn record_span(conn: &Connection, span: &MemorySpan) -> Result<i64> {
    if span.span_start > span.span_end {
        return Err(MemoryError::InvalidSpan);
    }
    conn.execute(
        "INSERT INTO session_memory_span \
         (session_id, message_id, span_start, span_end, record_id, version, source, created_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            span.session_id,
            span.message_id,
            span.span_start as i64,
            span.span_end as i64,
            span.record_id,
            span.version,
            span.source,
            span.created_at
        ],
    )?;
    Ok(conn.last_insert_rowid())
}

pub fn unredacted_spans(conn: &Connection, record_id: &str) -> Result<Vec<SpanRow>> {
    let mut stmt = conn.prepare(
        "SELECT id, session_id, message_id, span_start, span_end \
         FROM session_memory_span \
         WHERE record_id = ?1 AND redacted_at IS NULL \
         ORDER BY session_id, message_id, span_start DESC",
    )?;
    let rows = stmt
        .query_map(params![record_id], |row| {
            Ok(SpanRow {
                id: row.get(0)?,
                session_id: row.get(1)?,
                message_id: row.get(2)?,
                span_start: row.get::<_, i64>(3)? as usize,
                span_end: row.get::<_, i64>(4)? as usize,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// Rewrite every unredacted span for `record_id` and mark it redacted.
/// The caller should run this inside a writer transaction (`MemoryDb::write_tx`).
pub fn redact_record(
    conn: &Connection,
    transcript: &mut dyn TranscriptStore,
    record_id: &str,
    replacement: &str,
    now_ms: i64,
) -> Result<usize> {
    let spans = unredacted_spans(conn, record_id)?;
    let mut count = 0;

    for span in spans {
        transcript.replace_span(
            &span.session_id,
            &span.message_id,
            span.span_start,
            span.span_end,
            replacement,
        )?;
        conn.execute(
            "UPDATE session_memory_span SET redacted_at = ?1 WHERE id = ?2",
            params![now_ms, span.id],
        )?;
        count += 1;
    }
    Ok(count)
}
