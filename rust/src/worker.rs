//! Task queue lease/complete/fail helpers and a tokio bridge.
//!
//! SQLite work stays on the writer thread; the async wrapper uses
//! `tokio::task::spawn_blocking` so Worker coroutines never hold a connection.

use std::sync::Arc;

use rusqlite::{params, Connection, OptionalExtension};
use serde::Deserialize;
use ulid::Ulid;

use crate::admission::{admit_session, Extractor};
use crate::db::{MemoryDb, Priority};
use crate::error::{MemoryError, Result};
use crate::index;
use crate::model::Scope;
use crate::policy::{GrantPolicy, LocalOwnerPolicy, Policy};
use crate::views::MarkdownViews;

#[derive(Debug, Deserialize)]
struct IndexPayload {
    record_id: String,
    version: i64,
}

#[derive(Debug, Deserialize)]
struct MarkdownPayload {
    record_id: String,
}

#[derive(Debug, Deserialize)]
struct SnapshotPayload {
    scope_type: String,
    scope_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Task {
    pub id: i64,
    pub kind: String,
    pub payload: String,
    pub attempts: i64,
    pub lease_token: String,
}

/// Atomically lease the highest-priority ready task.
pub fn lease_task(
    conn: &Connection,
    now_ms: i64,
    lease_ms: i64,
    lease_token: &str,
) -> Result<Option<Task>> {
    let task = conn
        .query_row(
            "UPDATE task_queue \
             SET state='leased', lease_until=?1, attempts=attempts+1, lease_token=?2 \
             WHERE id = ( \
               SELECT id FROM task_queue \
               WHERE state='ready' AND run_after <= ?3 \
               ORDER BY priority, id LIMIT 1 \
             ) \
             RETURNING id, type, payload, attempts",
            params![now_ms + lease_ms, lease_token, now_ms],
            |row| {
                Ok(Task {
                    id: row.get(0)?,
                    kind: row.get(1)?,
                    payload: row.get(2)?,
                    attempts: row.get(3)?,
                    lease_token: lease_token.to_string(),
                })
            },
        )
        .optional()?;
    Ok(task)
}

pub fn complete_task(
    conn: &Connection,
    task_id: i64,
    lease_token: &str,
    now_ms: i64,
) -> Result<bool> {
    let updated = conn.execute(
        "UPDATE task_queue \
         SET state='done', finished_at=?1, lease_until=NULL, lease_token=NULL \
         WHERE id=?2 AND lease_token=?3 AND state='leased'",
        params![now_ms, task_id, lease_token],
    )?;
    Ok(updated == 1)
}

pub fn fail_task(
    conn: &Connection,
    task_id: i64,
    lease_token: &str,
    error: &str,
    retry_at: i64,
    now_ms: i64,
) -> Result<bool> {
    let updated = conn.execute(
        "UPDATE task_queue \
         SET state = CASE WHEN attempts >= max_attempts THEN 'dead' ELSE 'ready' END, \
             run_after = ?1, lease_until = NULL, lease_token = NULL, last_error = ?2, \
             finished_at = CASE WHEN attempts >= max_attempts THEN ?3 ELSE NULL END \
         WHERE id = ?4 AND lease_token = ?5 AND state = 'leased'",
        params![retry_at, error, now_ms, task_id, lease_token],
    )?;
    Ok(updated == 1)
}

/// Process one ready task. Index tasks are executed inline, then marked done;
/// unknown tasks are failed with backoff. The lease + work + complete/fail run
/// in the same writer transaction.
#[tracing::instrument(skip(db), fields(worker_id = %worker_id))]
pub fn process_one(
    db: &MemoryDb,
    worker_id: &str,
    now_ms: i64,
    lease_ms: i64,
) -> Result<Option<Task>> {
    process_one_with_views(db, worker_id, now_ms, lease_ms, None)
}

pub fn process_one_with_views(
    db: &MemoryDb,
    worker_id: &str,
    now_ms: i64,
    lease_ms: i64,
    views: Option<MarkdownViews>,
) -> Result<Option<Task>> {
    let worker_id = worker_id.to_string();
    db.write_tx(Priority::Background, move |conn| {
        let token = format!("{worker_id}:{}", Ulid::new());
        let Some(task) = lease_task(conn, now_ms, lease_ms, &token)? else {
            return Ok(None);
        };

        match task.kind.as_str() {
            "index_upsert" => match serde_json::from_str::<IndexPayload>(&task.payload) {
                Ok(payload) => {
                    match index::upsert(conn, &payload.record_id, payload.version, now_ms) {
                        Ok(()) => {
                            complete_task(conn, task.id, &task.lease_token, now_ms)?;
                        }
                        Err(MemoryError::NotFound) => {
                            // The record/version may have been deleted after the
                            // task was queued; an absent target is a successful
                            // no-op for index maintenance.
                            complete_task(conn, task.id, &task.lease_token, now_ms)?;
                        }
                        Err(err) => {
                            fail_task(
                                conn,
                                task.id,
                                &task.lease_token,
                                &err.to_string(),
                                now_ms + 60_000,
                                now_ms,
                            )?;
                        }
                    }
                }
                Err(err) => {
                    fail_task(
                        conn,
                        task.id,
                        &task.lease_token,
                        &format!("invalid index payload: {err}"),
                        now_ms + 60_000,
                        now_ms,
                    )?;
                }
            },
            "markdown_render" => {
                let outcome = match (
                    views.as_ref(),
                    serde_json::from_str::<MarkdownPayload>(&task.payload),
                ) {
                    (Some(views), Ok(payload)) => {
                        views.render_record(conn, &payload.record_id, now_ms)
                    }
                    (None, _) => Ok(std::path::PathBuf::new()),
                    (_, Err(err)) => Err(MemoryError::Other(format!(
                        "invalid markdown payload: {err}"
                    ))),
                };
                match outcome {
                    Ok(_) | Err(MemoryError::NotFound) => {
                        complete_task(conn, task.id, &task.lease_token, now_ms)?;
                    }
                    Err(err) => {
                        fail_task(
                            conn,
                            task.id,
                            &task.lease_token,
                            &err.to_string(),
                            now_ms + 60_000,
                            now_ms,
                        )?;
                    }
                }
            }
            "snapshot_refresh" => {
                let outcome = match (
                    views.as_ref(),
                    serde_json::from_str::<SnapshotPayload>(&task.payload),
                ) {
                    (Some(views), Ok(payload)) => {
                        let scope = Scope {
                            scope_type: payload.scope_type,
                            scope_id: payload.scope_id,
                        };
                        views.render_scope_snapshot(conn, &scope, 2_000, now_ms)
                    }
                    (None, _) => Ok(std::path::PathBuf::new()),
                    (_, Err(err)) => Err(MemoryError::Other(format!(
                        "invalid snapshot payload: {err}"
                    ))),
                };
                match outcome {
                    Ok(_) => {
                        complete_task(conn, task.id, &task.lease_token, now_ms)?;
                    }
                    Err(err) => {
                        fail_task(
                            conn,
                            task.id,
                            &task.lease_token,
                            &err.to_string(),
                            now_ms + 60_000,
                            now_ms,
                        )?;
                    }
                }
            }
            "watermark_repair" => {
                repair_watermark(conn, now_ms)?;
                complete_task(conn, task.id, &task.lease_token, now_ms)?;
            }
            "tag_normalize" => {
                complete_task(conn, task.id, &task.lease_token, now_ms)?;
            }
            _ => {
                fail_task(
                    conn,
                    task.id,
                    &task.lease_token,
                    "unsupported task type",
                    now_ms + 60_000,
                    now_ms,
                )?;
            }
        }

        Ok(Some(task))
    })
}

pub fn process_all(
    db: &MemoryDb,
    worker_id: &str,
    now_ms: i64,
    lease_ms: i64,
    limit: usize,
) -> Result<usize> {
    process_all_with_views(db, worker_id, now_ms, lease_ms, limit, None)
}

pub fn process_all_with_views(
    db: &MemoryDb,
    worker_id: &str,
    now_ms: i64,
    lease_ms: i64,
    limit: usize,
    views: Option<MarkdownViews>,
) -> Result<usize> {
    let mut processed = 0;
    for _ in 0..limit {
        if process_one_with_views(db, worker_id, now_ms, lease_ms, views.clone())?.is_none() {
            break;
        }
        processed += 1;
    }
    Ok(processed)
}

pub fn repair_watermark(conn: &Connection, now_ms: i64) -> Result<()> {
    let min_unindexed: Option<i64> = conn.query_row(
        "SELECT MIN(v.tx_from) FROM memory_version v \
         JOIN memory_record r ON r.id = v.record_id \
         LEFT JOIN index_meta m ON m.record_id = v.record_id AND m.version = v.version \
         WHERE v.tx_to IS NULL AND r.status NOT IN ('tombstoned') AND m.rowid IS NULL",
        [],
        |row| row.get(0),
    )?;
    let max_current: i64 = conn.query_row(
        "SELECT COALESCE(MAX(v.tx_from), 0) FROM memory_version v WHERE v.tx_to IS NULL",
        [],
        |row| row.get(0),
    )?;
    let watermark = match min_unindexed {
        Some(tx) => (tx - 1).max(0),
        None => max_current,
    };
    conn.execute(
        "INSERT INTO index_watermark(index_name, contiguous_tx_from, updated_at) \
         VALUES ('combined', ?1, ?2) \
         ON CONFLICT(index_name) DO UPDATE SET \
           contiguous_tx_from = excluded.contiguous_tx_from, updated_at = excluded.updated_at",
        params![watermark, now_ms],
    )?;
    Ok(())
}

#[derive(Debug, Deserialize)]
pub struct ExtractTaskPayload {
    pub session_id: String,
    pub actor: String,
    #[serde(default)]
    pub purpose: String,
    pub scope: Scope,
    #[serde(default = "default_extract_policy")]
    pub policy: String,
}

fn default_extract_policy() -> String {
    "grant".to_string()
}

/// Run one `extract_session` payload. This must be called outside a write
/// transaction because `admit_session` opens its own transactions.
pub fn process_extract_task(
    db: &MemoryDb,
    payload: &str,
    extractor: &dyn Extractor,
) -> Result<usize> {
    let payload: ExtractTaskPayload = serde_json::from_str(payload)?;
    let policy: Box<dyn Policy> = if payload.policy == "local" {
        Box::new(LocalOwnerPolicy)
    } else {
        Box::new(GrantPolicy::load(db, &payload.actor)?)
    };
    let outcome = admit_session(
        db,
        &payload.session_id,
        &payload.actor,
        &payload.scope,
        extractor,
        policy.as_ref(),
    )?;
    Ok(outcome.committed.len())
}

/// Async bridge for Worker code: lease a task via `spawn_blocking`.
pub async fn lease_task_async(
    db: Arc<MemoryDb>,
    now_ms: i64,
    lease_ms: i64,
    lease_token: String,
) -> Result<Option<Task>> {
    tokio::task::spawn_blocking(move || {
        db.write_tx(Priority::Background, move |conn| {
            lease_task(conn, now_ms, lease_ms, &lease_token)
        })
    })
    .await
    .map_err(|err| MemoryError::Other(format!("worker join error: {err}")))?
}
