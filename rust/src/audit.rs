//! Tamper-evident audit log (P2). Each row stores a hash chained to the previous
//! row, so deleting or editing any earlier entry breaks the chain and is
//! detectable by `verify_chain`. This is tamper *evidence*, not prevention —
//! combine with append-only storage / off-host shipping for strong guarantees.

use rusqlite::{params, Connection, OptionalExtension};

use crate::error::Result;
use crate::util::sha256_hex;

#[derive(Debug, Clone)]
pub struct AuditEntry {
    pub ts: i64,
    pub trace_id: Option<String>,
    pub actor: String,
    pub action: String,
    pub resource_type: String,
    pub resource_id: String,
    pub decision: String,
    pub reason: String,
    pub epoch: Option<i64>,
    pub meta: String,
}

fn canonical(prev_hash: &str, e: &AuditEntry) -> String {
    // Unit-separator delimiters keep field boundaries unambiguous.
    format!(
        "{}\x1f{}\x1f{}\x1f{}\x1f{}\x1f{}\x1f{}\x1f{}\x1f{}\x1f{}\x1f{}",
        prev_hash,
        e.ts,
        e.trace_id.clone().unwrap_or_default(),
        e.actor,
        e.action,
        e.resource_type,
        e.resource_id,
        e.decision,
        e.reason,
        e.epoch.map(|v| v.to_string()).unwrap_or_default(),
        e.meta,
    )
}

/// Append an audit entry, chaining its hash to the previous row. Must run inside
/// the caller's write transaction so the chain stays consistent under concurrency.
pub fn append(conn: &Connection, e: &AuditEntry) -> Result<i64> {
    let prev_hash: String = conn
        .query_row(
            "SELECT hash FROM audit_log ORDER BY id DESC LIMIT 1",
            [],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten()
        .unwrap_or_default();
    let hash = sha256_hex(canonical(&prev_hash, e).as_bytes());
    conn.execute(
        "INSERT INTO audit_log \
         (ts, trace_id, actor, action, resource_type, resource_id, decision, reason, epoch, meta, prev_hash, hash) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
        params![
            e.ts, e.trace_id, e.actor, e.action, e.resource_type, e.resource_id,
            e.decision, e.reason, e.epoch, e.meta, prev_hash, hash
        ],
    )?;
    Ok(conn.last_insert_rowid())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyReport {
    pub rows: usize,
    pub broken_at: Option<i64>,
    pub ok: bool,
}

/// Recompute the chain and report the first row whose hash does not match.
pub fn verify_chain(conn: &Connection) -> Result<VerifyReport> {
    let mut stmt = conn.prepare(
        "SELECT id, ts, trace_id, actor, action, resource_type, resource_id, decision, reason, epoch, meta, prev_hash, hash \
         FROM audit_log ORDER BY id",
    )?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, String>(6)?,
                row.get::<_, String>(7)?,
                row.get::<_, String>(8)?,
                row.get::<_, Option<i64>>(9)?,
                row.get::<_, String>(10)?,
                row.get::<_, Option<String>>(11)?,
                row.get::<_, Option<String>>(12)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    let mut prev = String::new();
    let mut count = 0;
    for (
        id,
        ts,
        trace_id,
        actor,
        action,
        rt,
        rid,
        decision,
        reason,
        epoch,
        meta,
        stored_prev,
        stored_hash,
    ) in rows
    {
        count += 1;
        let e = AuditEntry {
            ts,
            trace_id,
            actor,
            action,
            resource_type: rt,
            resource_id: rid,
            decision,
            reason,
            epoch,
            meta,
        };
        let expected = sha256_hex(canonical(&prev, &e).as_bytes());
        let stored_prev = stored_prev.unwrap_or_default();
        let stored_hash = stored_hash.unwrap_or_default();
        if stored_prev != prev || stored_hash != expected {
            return Ok(VerifyReport {
                rows: count,
                broken_at: Some(id),
                ok: false,
            });
        }
        prev = expected;
    }
    Ok(VerifyReport {
        rows: count,
        broken_at: None,
        ok: true,
    })
}
