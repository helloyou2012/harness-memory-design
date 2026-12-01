//! Startup / on-demand integrity checks.
//!
//! These are the runtime counterparts of `tests/invariants/invariants.sql`:
//! they are cheap enough to run at boot and after a restore, and they return
//! counts instead of rows so the caller can log an aggregate without dumping
//! memory content.

use rusqlite::{Connection, OptionalExtension};

use crate::error::Result;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CheckReport {
    pub integrity: String,
    pub foreign_key_violations: i64,
    pub duplicate_current_versions: i64,
    pub tombstoned_in_index: i64,
    pub current_without_evidence: i64,
    pub watermark_gap: i64,
    pub active_tombstones: i64,
    pub pending_cleanups: i64,
    pub quarantined: i64,
}

impl CheckReport {
    pub fn ok(&self) -> bool {
        self.integrity == "ok"
            && self.foreign_key_violations == 0
            && self.duplicate_current_versions == 0
            && self.tombstoned_in_index == 0
            && self.watermark_gap == 0
    }

    /// Non-fatal findings that operators should look at.
    pub fn warnings(&self) -> Vec<String> {
        let mut out = Vec::new();
        if self.current_without_evidence > 0 {
            out.push(format!(
                "{} active current version(s) without evidence",
                self.current_without_evidence
            ));
        }
        if self.active_tombstones > 0 {
            out.push(format!(
                "{} tombstone(s) still active",
                self.active_tombstones
            ));
        }
        if self.pending_cleanups > 0 {
            out.push(format!(
                "{} tombstone(s) pending cleanup",
                self.pending_cleanups
            ));
        }
        if self.quarantined > 0 {
            out.push(format!("{} quarantined record(s)", self.quarantined));
        }
        out
    }
}

pub fn run(conn: &Connection) -> Result<CheckReport> {
    let integrity: String = conn.query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
    let foreign_key_violations: i64 = conn
        .prepare("PRAGMA foreign_key_check")?
        .query_map([], |_row| Ok(()))?
        .count() as i64;

    let duplicate_current_versions = count(
        conn,
        "SELECT COUNT(*) FROM (SELECT record_id FROM memory_version \
         WHERE tx_to IS NULL GROUP BY record_id HAVING COUNT(*) > 1)",
    )?;
    let tombstoned_in_index = count(
        conn,
        "SELECT COUNT(*) FROM index_meta m JOIN memory_record r ON r.id = m.record_id \
         WHERE r.status IN ('tombstoned','quarantined')",
    )?;
    let current_without_evidence = count(
        conn,
        "SELECT COUNT(*) FROM memory_record r \
         JOIN memory_version v ON v.record_id = r.id AND v.tx_to IS NULL \
         WHERE r.status NOT IN ('tombstoned') AND v.change_reason <> 'user_confirm' \
           AND NOT EXISTS (SELECT 1 FROM evidence_link e \
                           WHERE e.record_id = v.record_id AND e.version = v.version)",
    )?;
    let watermark_gap = count(
        conn,
        "SELECT COUNT(*) FROM memory_version v \
         JOIN memory_record r ON r.id = v.record_id \
         JOIN index_watermark w ON w.index_name = 'combined' \
         LEFT JOIN index_meta m ON m.record_id = v.record_id AND m.version = v.version \
         WHERE v.tx_to IS NULL AND v.tx_from <= w.contiguous_tx_from \
           AND m.rowid IS NULL AND r.status NOT IN ('tombstoned')",
    )?;
    let active_tombstones = count(
        conn,
        "SELECT COUNT(*) FROM tombstone WHERE cleanup_state IN ('pending','running')",
    )?;
    let pending_cleanups = active_tombstones;
    let quarantined = count(
        conn,
        "SELECT COUNT(*) FROM memory_record WHERE status = 'quarantined'",
    )?;

    Ok(CheckReport {
        integrity,
        foreign_key_violations,
        duplicate_current_versions,
        tombstoned_in_index,
        current_without_evidence,
        watermark_gap,
        active_tombstones,
        pending_cleanups,
        quarantined,
    })
}

fn count(conn: &Connection, sql: &str) -> Result<i64> {
    Ok(conn
        .query_row(sql, [], |row| row.get(0))
        .optional()?
        .unwrap_or(0))
}

/// Schedule `watermark_repair` when the index is behind. Safe to call at boot.
pub fn schedule_repair_if_needed(conn: &Connection, now_ms: i64) -> Result<bool> {
    let report = run(conn)?;
    if report.watermark_gap == 0 {
        return Ok(false);
    }
    conn.execute(
        "INSERT OR IGNORE INTO task_queue \
         (type, payload, dedupe_key, priority, state, attempts, max_attempts, run_after, created_at) \
         VALUES ('watermark_repair','{}','watermark_repair:boot',2,'ready',0,8,?1,?1)",
        rusqlite::params![now_ms],
    )?;
    Ok(true)
}
