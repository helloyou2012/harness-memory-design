//! Scheduled retention / automatic forgetting (design 9.10).
//!
//! Without this sweep the store grows unbounded and compliance retention is
//! never enforced. Each category runs in its own short transaction so a sweep
//! can be interrupted and resumed; every step is idempotent.
//!
//! Rules (defaults):
//! * raw_event (L2): 90 days -> physical delete; a memory whose *only* evidence
//!   is expiring is downgraded to candidate (never silently kept as fact).
//! * candidate: 30 days unverified -> invalidated (removed from fact use).
//! * TTL memory: valid_to in the past -> invalidated.
//! * soft delete: recovery window elapsed -> convert to hard + queue cleanup.
//! * audit_log: 365 days -> delete (audit never stores content).

use rusqlite::{params, Connection};

use crate::db::{MemoryDb, Priority};
use crate::error::Result;

#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
#[serde(default)]
pub struct RetentionConfig {
    pub raw_event_days: i64,
    pub candidate_ttl_days: i64,
    pub soft_delete_recovery_days: i64,
    pub audit_days: i64,
}

impl Default for RetentionConfig {
    fn default() -> Self {
        Self {
            raw_event_days: 90,
            candidate_ttl_days: 30,
            soft_delete_recovery_days: 14,
            audit_days: 365,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RetentionReport {
    pub raw_events_deleted: usize,
    pub memories_downgraded: usize,
    pub candidates_expired: usize,
    pub ttl_invalidated: usize,
    pub soft_to_hard: usize,
    pub audit_deleted: usize,
}

impl RetentionReport {
    pub fn total(&self) -> usize {
        self.raw_events_deleted
            + self.memories_downgraded
            + self.candidates_expired
            + self.ttl_invalidated
            + self.soft_to_hard
            + self.audit_deleted
    }
}

const DAY_MS: i64 = 86_400_000;

/// Run one full retention sweep. Safe to call repeatedly; each step only
/// touches rows that are actually past their retention boundary.
pub fn run_sweep(db: &MemoryDb, cfg: &RetentionConfig, now_ms: i64) -> Result<RetentionReport> {
    let memories_downgraded = db.write_tx(Priority::Background, {
        let cutoff = now_ms - cfg.raw_event_days * DAY_MS;
        move |conn| downgrade_orphaned_memories(conn, cutoff, now_ms)
    })?;
    let raw_events_deleted = expire_raw_events(db, now_ms - cfg.raw_event_days * DAY_MS)?;
    let candidates_expired = db.write_tx(Priority::Background, {
        let cutoff = now_ms - cfg.candidate_ttl_days * DAY_MS;
        move |conn| expire_candidates(conn, cutoff, now_ms)
    })?;
    let ttl_invalidated =
        db.write_tx(Priority::Background, move |conn| expire_ttl(conn, now_ms))?;
    let soft_to_hard = db.write_tx(Priority::Background, move |conn| {
        expire_soft_deletes(conn, now_ms)
    })?;
    let audit_deleted = expire_audit(db, now_ms - cfg.audit_days * DAY_MS)?;

    Ok(RetentionReport {
        raw_events_deleted,
        memories_downgraded,
        candidates_expired,
        ttl_invalidated,
        soft_to_hard,
        audit_deleted,
    })
}

/// Downgrade active memories whose current-version evidence lies entirely
/// within the set of expiring raw events. Runs *before* the events are deleted
/// so the "only evidence" test is still answerable.
fn downgrade_orphaned_memories(conn: &Connection, cutoff: i64, now_ms: i64) -> Result<usize> {
    let ids: Vec<String> = conn
        .prepare(
            "SELECT r.id FROM memory_record r \
             JOIN memory_version v ON v.record_id = r.id AND v.tx_to IS NULL \
             WHERE r.status = 'active' \
               AND EXISTS (SELECT 1 FROM evidence_link e \
                           WHERE e.record_id = r.id AND e.version = v.version) \
               AND NOT EXISTS (SELECT 1 FROM evidence_link e \
                           WHERE e.record_id = r.id AND e.version = v.version \
                             AND e.raw_event_id NOT IN ( \
                               SELECT id FROM raw_event WHERE created_at < ?1 AND tombstoned = 0))",
        )?
        .query_map(params![cutoff], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    for id in &ids {
        conn.execute(
            "UPDATE memory_record SET status='candidate', row_version=row_version+1, \
             updated_at=?1 WHERE id=?2 AND status='active'",
            params![now_ms, id],
        )?;
        drop_index_rows(conn, id)?;
        audit(conn, "retention_downgrade", id, now_ms)?;
    }
    Ok(ids.len())
}

fn expire_raw_events(db: &MemoryDb, cutoff: i64) -> Result<usize> {
    // Evidence links pointing at expiring events go first (no FK cascade).
    db.write_tx(Priority::Background, move |conn| {
        conn.execute(
            "DELETE FROM evidence_link WHERE raw_event_id IN ( \
               SELECT id FROM raw_event WHERE created_at < ?1 AND tombstoned = 0)",
            params![cutoff],
        )?;
        Ok(())
    })?;
    // Each batch is its own transaction so the single writer is released
    // between batches and sync user writes are not starved.
    let mut total = 0;
    loop {
        let deleted = db.write_tx(Priority::Background, move |conn| {
            Ok(conn.execute(
                "DELETE FROM raw_event WHERE id IN ( \
                   SELECT id FROM raw_event WHERE created_at < ?1 AND tombstoned = 0 LIMIT 500)",
                params![cutoff],
            )?)
        })?;
        total += deleted;
        if deleted < 500 {
            break;
        }
    }
    Ok(total)
}

fn expire_candidates(conn: &Connection, cutoff: i64, now_ms: i64) -> Result<usize> {
    let ids: Vec<String> = conn
        .prepare("SELECT id FROM memory_record WHERE status='candidate' AND created_at < ?1")?
        .query_map(params![cutoff], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    for id in &ids {
        conn.execute(
            "UPDATE memory_record SET status='invalidated', row_version=row_version+1, \
             updated_at=?1 WHERE id=?2 AND status='candidate'",
            params![now_ms, id],
        )?;
        drop_index_rows(conn, id)?;
        audit(conn, "retention_candidate_expired", id, now_ms)?;
    }
    Ok(ids.len())
}

fn expire_ttl(conn: &Connection, now_ms: i64) -> Result<usize> {
    let ids: Vec<String> = conn
        .prepare(
            "SELECT r.id FROM memory_record r \
             JOIN memory_version v ON v.record_id = r.id AND v.tx_to IS NULL \
             WHERE r.status='active' AND v.valid_to IS NOT NULL AND v.valid_to < ?1",
        )?
        .query_map(params![now_ms], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    for id in &ids {
        conn.execute(
            "UPDATE memory_record SET status='invalidated', row_version=row_version+1, \
             updated_at=?1 WHERE id=?2 AND status='active'",
            params![now_ms, id],
        )?;
        drop_index_rows(conn, id)?;
        audit(conn, "retention_ttl_expired", id, now_ms)?;
    }
    Ok(ids.len())
}

fn expire_soft_deletes(conn: &Connection, now_ms: i64) -> Result<usize> {
    // A soft forget already ran an immediate cleanup pass (index/views removed,
    // content kept) and marked cleanup_state='done'. So match on mode+window,
    // NOT on cleanup_state, and skip only restored tombstones.
    let ids: Vec<String> = conn
        .prepare(
            "SELECT id FROM tombstone WHERE mode='soft' AND recover_until IS NOT NULL \
             AND recover_until < ?1 AND cleanup_state <> 'restored'",
        )?
        .query_map(params![now_ms], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    for id in &ids {
        conn.execute(
            "UPDATE tombstone SET mode='hard', cleanup_state='pending' \
             WHERE id=?1 AND mode='soft'",
            params![id],
        )?;
        // New dedupe key: the soft pass already used `tombstone:{id}` (now done),
        // so reusing it would be dropped by INSERT OR IGNORE and never scrub.
        conn.execute(
            "INSERT OR IGNORE INTO task_queue \
             (type, payload, dedupe_key, priority, state, attempts, max_attempts, \
              run_after, created_at) \
             VALUES ('tombstone_cleanup', ?1, ?2, 0, 'ready', 0, 8, ?3, ?3)",
            params![
                format!("{{\"tombstone_id\":\"{id}\"}}"),
                format!("tombstone:{id}:hard"),
                now_ms
            ],
        )?;
        audit(conn, "retention_soft_to_hard", id, now_ms)?;
    }
    Ok(ids.len())
}

fn expire_audit(db: &MemoryDb, cutoff: i64) -> Result<usize> {
    let mut total = 0;
    loop {
        let deleted = db.write_tx(Priority::Background, move |conn| {
            Ok(conn.execute(
                "DELETE FROM audit_log WHERE id IN ( \
                   SELECT id FROM audit_log WHERE ts < ?1 LIMIT 1000)",
                params![cutoff],
            )?)
        })?;
        total += deleted;
        if deleted < 1000 {
            break;
        }
    }
    Ok(total)
}

/// Remove derived index rows for a record that left fact use, so selfcheck and
/// retrieval stay consistent without waiting for a re-index.
fn drop_index_rows(conn: &Connection, record_id: &str) -> Result<()> {
    let fts = crate::index::fts_available(conn).unwrap_or(false);
    let rowids: Vec<i64> = conn
        .prepare("SELECT rowid FROM index_meta WHERE record_id = ?1")?
        .query_map(params![record_id], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for rowid in rowids {
        if fts {
            conn.execute("DELETE FROM memory_fts WHERE rowid = ?1", params![rowid])?;
        }
    }
    conn.execute(
        "DELETE FROM index_meta WHERE record_id = ?1",
        params![record_id],
    )?;
    Ok(())
}

fn audit(conn: &Connection, reason: &str, resource_id: &str, now_ms: i64) -> Result<()> {
    crate::audit::append(
        conn,
        &crate::audit::AuditEntry {
            ts: now_ms,
            trace_id: None,
            actor: "retention".to_string(),
            action: "forget".to_string(),
            resource_type: "memory_record".to_string(),
            resource_id: resource_id.to_string(),
            decision: "allow".to_string(),
            reason: reason.to_string(),
            epoch: None,
            meta: "{}".to_string(),
        },
    )?;
    Ok(())
}
