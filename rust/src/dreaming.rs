//! Deterministic Dreaming operations: exact-duplicate consolidation, evidence
//! reflection, L1→L0 promotion, and L0→L1 demotion.
//!
//! LLM-driven merge/rewrite is intentionally outside this reference module.

use std::collections::HashMap;

use rusqlite::{params, Connection, OptionalExtension};

use crate::db::{MemoryDb, Priority};
use crate::error::{MemoryError, Result};
use crate::model::Scope;
use crate::write::{bump_l0_version, enqueue};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReflectionOutcome {
    Supported,
    NoEvidence,
    Invalidated,
}

pub fn consolidate_scope(db: &MemoryDb, scope: &Scope, now_ms: i64) -> Result<usize> {
    let scope = scope.clone();
    db.write_tx(Priority::Background, move |conn| {
        let mut stmt = conn.prepare(
            "SELECT r.id, COALESCE(v.content_hash, ''), r.layer \
             FROM memory_record r \
             JOIN memory_version v ON v.record_id = r.id AND v.tx_to IS NULL \
             WHERE r.scope_type = ?1 AND r.scope_id = ?2 AND r.status = 'active' \
             ORDER BY r.id",
        )?;
        let rows = stmt
            .query_map(params![scope.scope_type, scope.scope_id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        let mut groups: HashMap<String, Vec<(String, String)>> = HashMap::new();
        for (id, hash, layer) in rows {
            if !hash.is_empty() {
                groups.entry(hash).or_default().push((id, layer));
            }
        }

        let mut merged = 0;
        for mut members in groups.into_values() {
            if members.len() < 2 {
                continue;
            }
            let (keep_id, keep_layer) = members.remove(0);
            let had_l0 = keep_layer == "L0" || members.iter().any(|(_, layer)| layer == "L0");
            for (old_id, _) in members {
                conn.execute(
                    "UPDATE memory_record \
                     SET status='superseded', row_version=row_version+1, updated_at=?1 \
                     WHERE id=?2",
                    params![now_ms, old_id],
                )?;
                conn.execute(
                    "INSERT OR IGNORE INTO memory_edge(src, dst, rel, created_at) \
                     VALUES (?1, ?2, 'merged_into', ?3)",
                    params![old_id, keep_id, now_ms],
                )?;
                audit(conn, "consolidate", &old_id, now_ms, "merged_into")?;
                merged += 1;
            }
            if had_l0 {
                bump_l0_version(conn, &scope, now_ms)?;
                enqueue(
                    conn,
                    "snapshot_refresh",
                    format!(
                        "{{\"scope_type\":\"{}\",\"scope_id\":\"{}\"}}",
                        scope.scope_type, scope.scope_id
                    ),
                    &format!("snapshot:{}:{}", scope.scope_type, scope.scope_id),
                    1,
                    now_ms,
                )?;
            }
        }
        Ok(merged)
    })
}

pub fn reflect_record(db: &MemoryDb, record_id: &str, now_ms: i64) -> Result<ReflectionOutcome> {
    let record_id = record_id.to_string();
    db.write_tx(Priority::Background, move |conn| {
        let row: Option<(String, i64, String)> = conn
            .query_row(
                "SELECT status, current_version, layer FROM memory_record WHERE id = ?1",
                params![record_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let (status, version, layer) = row.ok_or(MemoryError::NotFound)?;
        if status == "tombstoned" || status == "quarantined" {
            return Err(MemoryError::NotFound);
        }

        let evidence_total: i64 = conn.query_row(
            "SELECT COUNT(*) FROM evidence_link WHERE record_id=?1 AND version=?2",
            params![record_id, version],
            |row| row.get(0),
        )?;
        if evidence_total == 0 {
            set_status(conn, &record_id, "candidate", now_ms)?;
            audit(conn, "reflect", &record_id, now_ms, "no_evidence")?;
            if layer == "L0" {
                bump_l0_after_reflection(conn, &record_id, now_ms)?;
            }
            return Ok(ReflectionOutcome::NoEvidence);
        }

        let live_evidence: i64 = conn.query_row(
            "SELECT COUNT(*) FROM evidence_link e \
             JOIN raw_event re ON re.id = e.raw_event_id \
             WHERE e.record_id=?1 AND e.version=?2 AND re.tombstoned=0",
            params![record_id, version],
            |row| row.get(0),
        )?;
        if live_evidence == 0 {
            set_status(conn, &record_id, "invalidated", now_ms)?;
            audit(conn, "reflect", &record_id, now_ms, "evidence_tombstoned")?;
            if layer == "L0" {
                bump_l0_after_reflection(conn, &record_id, now_ms)?;
            }
            return Ok(ReflectionOutcome::Invalidated);
        }

        Ok(ReflectionOutcome::Supported)
    })
}

pub fn promote_scan(db: &MemoryDb, scope: &Scope, now_ms: i64) -> Result<usize> {
    let scope = scope.clone();
    db.write_tx(Priority::Background, move |conn| {
        let ids: Vec<String> = {
            let mut stmt = conn.prepare(
                "SELECT r.id FROM memory_record r \
                 JOIN memory_version v ON v.record_id = r.id AND v.tx_to IS NULL \
                 WHERE r.scope_type=?1 AND r.scope_id=?2 AND r.status='active' \
                   AND r.layer='L1' AND v.provenance_class='user_stated' \
                   AND r.last_confirmed_at IS NOT NULL \
                   AND EXISTS (SELECT 1 FROM evidence_link e \
                               WHERE e.record_id=r.id AND e.version=v.version) \
                 ORDER BY r.id",
            )?;
            let rows = stmt
                .query_map(params![scope.scope_type, scope.scope_id], |row| row.get(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            rows
        };

        for id in &ids {
            conn.execute(
                "UPDATE memory_record SET layer='L0', row_version=row_version+1, \
                 updated_at=?1 WHERE id=?2",
                params![now_ms, id],
            )?;
            audit(conn, "promote", id, now_ms, "l1_to_l0")?;
        }
        if !ids.is_empty() {
            bump_l0_version(conn, &scope, now_ms)?;
            enqueue(
                conn,
                "snapshot_refresh",
                format!(
                    "{{\"scope_type\":\"{}\",\"scope_id\":\"{}\"}}",
                    scope.scope_type, scope.scope_id
                ),
                &format!("snapshot:{}:{}", scope.scope_type, scope.scope_id),
                1,
                now_ms,
            )?;
        }
        Ok(ids.len())
    })
}

pub fn demote_scan(db: &MemoryDb, scope: &Scope, idle_ms: i64, now_ms: i64) -> Result<usize> {
    let scope = scope.clone();
    let threshold = now_ms - idle_ms;
    db.write_tx(Priority::Background, move |conn| {
        let ids: Vec<String> = {
            let mut stmt = conn.prepare(
                "SELECT id FROM memory_record \
                 WHERE scope_type=?1 AND scope_id=?2 AND status='active' \
                   AND layer='L0' AND pinned=0 AND updated_at < ?3 \
                 ORDER BY id",
            )?;
            let rows = stmt
                .query_map(
                    params![scope.scope_type, scope.scope_id, threshold],
                    |row| row.get(0),
                )?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            rows
        };

        for id in &ids {
            conn.execute(
                "UPDATE memory_record SET layer='L1', row_version=row_version+1, \
                 updated_at=?1, demoted_at=?1 WHERE id=?2",
                params![now_ms, id],
            )?;
            audit(conn, "demote", id, now_ms, "l0_to_l1")?;
        }
        if !ids.is_empty() {
            bump_l0_version(conn, &scope, now_ms)?;
            enqueue(
                conn,
                "snapshot_refresh",
                format!(
                    "{{\"scope_type\":\"{}\",\"scope_id\":\"{}\"}}",
                    scope.scope_type, scope.scope_id
                ),
                &format!("snapshot:{}:{}", scope.scope_type, scope.scope_id),
                1,
                now_ms,
            )?;
        }
        Ok(ids.len())
    })
}

fn set_status(conn: &Connection, record_id: &str, status: &str, now_ms: i64) -> Result<()> {
    conn.execute(
        "UPDATE memory_record SET status=?1, row_version=row_version+1, updated_at=?2 \
         WHERE id=?3",
        params![status, now_ms, record_id],
    )?;
    Ok(())
}

fn bump_l0_after_reflection(conn: &Connection, record_id: &str, now_ms: i64) -> Result<()> {
    let scope: Option<(String, String)> = conn
        .query_row(
            "SELECT scope_type, scope_id FROM memory_record WHERE id=?1",
            params![record_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    if let Some((scope_type, scope_id)) = scope {
        let scope = Scope {
            scope_type,
            scope_id,
        };
        bump_l0_version(conn, &scope, now_ms)?;
        enqueue(
            conn,
            "snapshot_refresh",
            format!(
                "{{\"scope_type\":\"{}\",\"scope_id\":\"{}\"}}",
                scope.scope_type, scope.scope_id
            ),
            &format!("snapshot:{}:{}", scope.scope_type, scope.scope_id),
            1,
            now_ms,
        )?;
    }
    Ok(())
}

fn audit(conn: &Connection, reason: &str, record_id: &str, now_ms: i64, meta: &str) -> Result<()> {
    crate::audit::append(
        conn,
        &crate::audit::AuditEntry {
            ts: now_ms,
            trace_id: None,
            actor: "dreaming".to_string(),
            action: "write".to_string(),
            resource_type: "memory_record".to_string(),
            resource_id: record_id.to_string(),
            decision: "allow".to_string(),
            reason: reason.to_string(),
            epoch: None,
            meta: meta.to_string(),
        },
    )?;
    Ok(())
}
