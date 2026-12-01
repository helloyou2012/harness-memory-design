//! `memory_forget`: synchronous tombstone phase.
//!
//! Phase 1 blocks reads immediately and enqueues cleanup; content scrubbing is
//! asynchronous (`cleanup::run`). Every affected scope bumps `policy_epoch` so
//! cached snapshots and authorization decisions are invalidated.

use rusqlite::{params, Connection, OptionalExtension};
use serde_json::json;
use ulid::Ulid;

use crate::db::{MemoryDb, Priority};
use crate::error::{MemoryError, Result};
use crate::util::sha256_hex;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForgetMode {
    Soft,
    Hard,
}

impl ForgetMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            ForgetMode::Soft => "soft",
            ForgetMode::Hard => "hard",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForgetTarget {
    Record(String),
    Session(String),
    Scope(String, String),
    User(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForgetReceipt {
    pub tombstone_id: String,
    pub affected_records: usize,
    pub affected_events: usize,
    pub affected_scopes: Vec<(String, String)>,
    pub recover_until: Option<i64>,
}

pub struct ForgetRequest {
    pub target: ForgetTarget,
    pub mode: ForgetMode,
    pub actor: String,
    pub reason: Option<String>,
    /// Soft-delete recovery window; ignored for hard deletes.
    pub recovery_ms: i64,
}

pub fn forget(db: &MemoryDb, request: ForgetRequest, now_ms: i64) -> Result<ForgetReceipt> {
    db.write_tx_durable(Priority::Background, move |conn| {
        let (target_type, target_id) = match &request.target {
            ForgetTarget::Record(id) => ("record", id.clone()),
            ForgetTarget::Session(id) => ("session", id.clone()),
            ForgetTarget::Scope(scope_type, scope_id) => {
                ("scope", format!("{scope_type}:{scope_id}"))
            }
            ForgetTarget::User(id) => ("user", id.clone()),
        };

        let pending: Option<String> = conn
            .query_row(
                "SELECT id FROM tombstone \
                 WHERE target_type = ?1 AND target_id = ?2 AND cleanup_state IN ('pending','running')",
                params![target_type, target_id],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(existing) = pending {
            // Same target + mode reuse: never create a second active tombstone.
            let records = count_tombstoned(conn, target_type, &target_id)?;
            return Ok(ForgetReceipt {
                tombstone_id: existing,
                affected_records: records,
                affected_events: 0,
                affected_scopes: Vec::new(),
                recover_until: None,
            });
        }

        let records = matching_records(conn, target_type, &target_id)?;
        let events = matching_events(conn, target_type, &target_id)?;
        let scopes = scopes_of(conn, &records, target_type, &target_id)?;

        let tombstone_id = format!("T-{}", Ulid::new());
        let recover_until = if request.mode == ForgetMode::Soft {
            Some(now_ms + request.recovery_ms)
        } else {
            None
        };

        conn.execute(
            "INSERT INTO tombstone \
             (id, target_type, target_id, mode, reason, requested_by, created_at, \
              recover_until, cleanup_state) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'pending')",
            params![
                tombstone_id,
                target_type,
                target_id,
                request.mode.as_str(),
                request.reason,
                request.actor,
                now_ms,
                recover_until
            ],
        )?;

        for record_id in &records {
            let fingerprint = conn
                .query_row(
                    "SELECT v.content_hash FROM memory_record r \
                     JOIN memory_version v ON v.record_id = r.id AND v.tx_to IS NULL \
                     WHERE r.id = ?1",
                    params![record_id],
                    |row| row.get::<_, String>(0),
                )
                .optional()?;

            conn.execute(
                "UPDATE memory_record \
                 SET status = CASE WHEN status = 'tombstoned' THEN status ELSE 'tombstoned' END, \
                     status_before_tombstone = COALESCE(status_before_tombstone, status), \
                     deleted_at = ?1, updated_at = ?1, row_version = row_version + 1 \
                 WHERE id = ?2",
                params![now_ms, record_id],
            )?;

            if let Some(fingerprint) = fingerprint {
                let scope = scope_of(conn, record_id)?;
                if let Some((scope_type, scope_id)) = scope {
                    conn.execute(
                        "INSERT OR IGNORE INTO suppression \
                         (fingerprint, scope_type, scope_id, created_at, tombstone_id) \
                         VALUES (?1, ?2, ?3, ?4, ?5)",
                        params![
                            sha256_hex(fingerprint.as_bytes()),
                            scope_type,
                            scope_id,
                            now_ms,
                            tombstone_id
                        ],
                    )?;
                }
            }
        }

        for event_id in &events {
            conn.execute(
                "UPDATE raw_event SET tombstoned = 1 WHERE id = ?1",
                params![event_id],
            )?;
        }

        for (scope_type, scope_id) in &scopes {
            conn.execute(
                "INSERT INTO policy_epoch(scope_type, scope_id, epoch, l0_version, updated_at) \
                 VALUES (?1, ?2, 1, 1, ?3) \
                 ON CONFLICT(scope_type, scope_id) DO UPDATE SET \
                   epoch = policy_epoch.epoch + 1, \
                   l0_version = policy_epoch.l0_version + 1, \
                   updated_at = excluded.updated_at",
                params![scope_type, scope_id, now_ms],
            )?;
        }

        conn.execute(
            "INSERT OR IGNORE INTO task_queue \
             (type, payload, dedupe_key, priority, state, attempts, max_attempts, \
              run_after, created_at) \
             VALUES ('tombstone_cleanup', ?1, ?2, 0, 'ready', 0, 8, ?3, ?3)",
            params![
                json!({"tombstone_id": tombstone_id}).to_string(),
                format!("tombstone:{tombstone_id}"),
                now_ms
            ],
        )?;

        crate::audit::append(
            conn,
            &crate::audit::AuditEntry {
                ts: now_ms,
                trace_id: None,
                actor: request.actor.clone(),
                action: "forget".to_string(),
                resource_type: target_type.to_string(),
                resource_id: target_id.to_string(),
                decision: "allow".to_string(),
                reason: request
                    .reason
                    .clone()
                    .unwrap_or_else(|| request.mode.as_str().to_string()),
                epoch: None,
                meta: json!({
                    "records": records.len(),
                    "events": events.len(),
                    "mode": request.mode.as_str()
                })
                .to_string(),
            },
        )?;

        crate::metrics::bump(conn, "forget", 1, now_ms).ok();

        Ok(ForgetReceipt {
            tombstone_id,
            affected_records: records.len(),
            affected_events: events.len(),
            affected_scopes: scopes,
            recover_until,
        })
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreReceipt {
    pub tombstone_id: String,
    pub restored_records: usize,
}

/// Undo a soft delete inside its recovery window.
pub fn restore(
    db: &MemoryDb,
    tombstone_id: &str,
    actor: &str,
    now_ms: i64,
) -> Result<RestoreReceipt> {
    let tombstone_id = tombstone_id.to_string();
    let actor = actor.to_string();
    db.write_tx_durable(Priority::Background, move |conn| {
        let row: Option<(String, String, String, Option<i64>, String)> = conn
            .query_row(
                "SELECT target_type, target_id, mode, recover_until, cleanup_state \
                 FROM tombstone WHERE id = ?1",
                params![tombstone_id],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .optional()?;
        let Some((target_type, target_id, mode, recover_until, state)) = row else {
            return Err(MemoryError::NotFound);
        };
        if state == "restored" || state == "done" {
            return Err(MemoryError::InvalidIntent(
                "tombstone is already finalized".to_string(),
            ));
        }
        if mode != "soft" {
            return Err(MemoryError::InvalidIntent(
                "only soft deletes can be restored".to_string(),
            ));
        }
        if let Some(until) = recover_until {
            if now_ms > until {
                return Err(MemoryError::InvalidIntent(
                    "restore window expired".to_string(),
                ));
            }
        }

        let records = matching_records(conn, &target_type, &target_id)?;
        let mut restored = 0;
        for record_id in &records {
            let changed = conn.execute(
                "UPDATE memory_record \
                 SET status = COALESCE(status_before_tombstone, 'active'), \
                     status_before_tombstone = NULL, deleted_at = NULL, \
                     updated_at = ?1, row_version = row_version + 1 \
                 WHERE id = ?2 AND status = 'tombstoned'",
                params![now_ms, record_id],
            )?;
            restored += changed;
            conn.execute(
                "INSERT OR IGNORE INTO task_queue \
                 (type, payload, dedupe_key, priority, state, attempts, max_attempts, \
                  run_after, created_at) \
                 VALUES ('index_upsert', ?1, ?2, 1, 'ready', 0, 8, ?3, ?3)",
                params![
                    json!({"record_id": record_id, "version": current_version(conn, record_id)?})
                        .to_string(),
                    format!("index:{record_id}:restore"),
                    now_ms
                ],
            )?;
        }

        conn.execute(
            "DELETE FROM suppression WHERE tombstone_id = ?1",
            params![tombstone_id],
        )?;
        conn.execute(
            "UPDATE tombstone SET cleanup_state='restored' WHERE id = ?1",
            params![tombstone_id],
        )?;

        for (scope_type, scope_id) in scopes_of(conn, &records, &target_type, &target_id)? {
            conn.execute(
                "INSERT INTO policy_epoch(scope_type, scope_id, epoch, l0_version, updated_at) \
                 VALUES (?1, ?2, 1, 1, ?3) \
                 ON CONFLICT(scope_type, scope_id) DO UPDATE SET \
                   epoch = policy_epoch.epoch + 1, \
                   l0_version = policy_epoch.l0_version + 1, \
                   updated_at = excluded.updated_at",
                params![scope_type, scope_id, now_ms],
            )?;
            conn.execute(
                "INSERT OR IGNORE INTO task_queue \
                 (type, payload, dedupe_key, priority, state, attempts, max_attempts, \
                  run_after, created_at) \
                 VALUES ('snapshot_refresh', ?1, ?2, 1, 'ready', 0, 8, ?3, ?3)",
                params![
                    json!({"scope_type": scope_type, "scope_id": scope_id}).to_string(),
                    format!("snapshot:{scope_type}:{scope_id}:restore"),
                    now_ms
                ],
            )?;
        }

        crate::audit::append(
            conn,
            &crate::audit::AuditEntry {
                ts: now_ms,
                trace_id: None,
                actor: actor.clone(),
                action: "write".to_string(),
                resource_type: "tombstone".to_string(),
                resource_id: tombstone_id.clone(),
                decision: "allow".to_string(),
                reason: "restore".to_string(),
                epoch: None,
                meta: json!({"restored": restored}).to_string(),
            },
        )?;

        Ok(RestoreReceipt {
            tombstone_id,
            restored_records: restored,
        })
    })
}

fn current_version(conn: &Connection, record_id: &str) -> Result<i64> {
    Ok(conn.query_row(
        "SELECT current_version FROM memory_record WHERE id = ?1",
        params![record_id],
        |row| row.get(0),
    )?)
}

fn matching_records(conn: &Connection, target_type: &str, target_id: &str) -> Result<Vec<String>> {
    let rows = match target_type {
        "record" => conn
            .prepare("SELECT id FROM memory_record WHERE id = ?1")?
            .query_map(params![target_id], |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?,
        "session" => conn
            .prepare(
                "SELECT DISTINCT e.record_id FROM evidence_link e \
                 JOIN raw_event re ON re.id = e.raw_event_id WHERE re.session_id = ?1",
            )?
            .query_map(params![target_id], |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?,
        "scope" => {
            let (scope_type, scope_id) = split_scope(target_id)?;
            conn.prepare("SELECT id FROM memory_record WHERE scope_type = ?1 AND scope_id = ?2")?
                .query_map(params![scope_type, scope_id], |row| row.get(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        }
        "user" => conn
            .prepare("SELECT id FROM memory_record WHERE scope_type='user' AND scope_id = ?1")?
            .query_map(params![target_id], |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?,
        _ => Vec::new(),
    };
    Ok(rows)
}

fn matching_events(conn: &Connection, target_type: &str, target_id: &str) -> Result<Vec<String>> {
    let rows = match target_type {
        "session" => conn
            .prepare("SELECT id FROM raw_event WHERE session_id = ?1")?
            .query_map(params![target_id], |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?,
        "record" => conn
            .prepare("SELECT raw_event_id FROM evidence_link WHERE record_id = ?1")?
            .query_map(params![target_id], |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?,
        "scope" => {
            let (scope_type, scope_id) = split_scope(target_id)?;
            // Raw events carry owner_user/project_id, not a generic scope, so
            // only user/project scopes can be resolved directly.
            let sql = match scope_type {
                "user" => "SELECT id FROM raw_event WHERE owner_user = ?1",
                "project" => "SELECT id FROM raw_event WHERE project_id = ?1",
                _ => "SELECT id FROM raw_event WHERE 0",
            };
            conn.prepare(sql)?
                .query_map(params![scope_id], |row| row.get(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        }
        "user" => conn
            .prepare("SELECT id FROM raw_event WHERE owner_user = ?1")?
            .query_map(params![target_id], |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?,
        _ => Vec::new(),
    };
    Ok(rows)
}

fn scopes_of(
    conn: &Connection,
    records: &[String],
    target_type: &str,
    target_id: &str,
) -> Result<Vec<(String, String)>> {
    let mut out: Vec<(String, String)> = Vec::new();
    for record_id in records {
        if let Some(scope) = scope_of(conn, record_id)? {
            if !out.contains(&scope) {
                out.push(scope);
            }
        }
    }
    if target_type == "scope" {
        let scope = split_scope(target_id)?;
        let scope = (scope.0.to_string(), scope.1.to_string());
        if !out.contains(&scope) {
            out.push(scope);
        }
    }
    if target_type == "user" {
        let scope = ("user".to_string(), target_id.to_string());
        if !out.contains(&scope) {
            out.push(scope);
        }
    }
    Ok(out)
}

fn scope_of(conn: &Connection, record_id: &str) -> Result<Option<(String, String)>> {
    Ok(conn
        .query_row(
            "SELECT scope_type, scope_id FROM memory_record WHERE id = ?1",
            params![record_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?)
}

fn count_tombstoned(conn: &Connection, target_type: &str, target_id: &str) -> Result<usize> {
    Ok(matching_records(conn, target_type, target_id)?.len())
}

fn split_scope(value: &str) -> Result<(&str, &str)> {
    value
        .split_once(':')
        .ok_or_else(|| MemoryError::InvalidIntent("scope id must be type:id".to_string()))
}
