//! Task queue lease/complete/fail helpers and a tokio bridge.
//!
//! SQLite work stays on the writer thread; the async wrapper uses
//! `tokio::task::spawn_blocking` so Worker coroutines never hold a connection.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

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

// ---------------------------------------------------------------------------
// Unified dispatcher (P0-1). Shared by the standalone `memory_worker` and the
// in-process worker in `memoryd --with-worker`, so the default deployment is a
// single process / single writer and the sync>background priority holds.
//
// IMPORTANT: the task is leased in one transaction, the work runs OUTSIDE any
// writer transaction (several kinds open their own), and complete/fail runs in
// a final transaction. Never call `write_tx` from inside another `write_tx`
// closure — the single writer thread would deadlock.
// ---------------------------------------------------------------------------

/// Everything a dispatched task may need besides the DB handle.
#[derive(Clone)]
pub struct WorkerCtx {
    pub views: MarkdownViews,
    pub retention: crate::retention::RetentionConfig,
    pub backups_dir: PathBuf,
    pub backup_keep: usize,
    pub tombstone_log: PathBuf,
}

/// Execute one already-leased task, then mark it done/failed. Work errors are
/// recorded via `fail_task` (with backoff) rather than propagated; only an
/// infrastructure failure to record the outcome is returned as `Err`.
pub fn dispatch_task(
    db: &MemoryDb,
    task: &Task,
    ctx: &WorkerCtx,
    extractor: Option<&(dyn Extractor + Send)>,
    now_ms: i64,
) -> Result<()> {
    let outcome: Result<()> = match task.kind.as_str() {
        "extract_session" => match extractor {
            Some(ex) => process_extract_task(db, &task.payload, ex).map(|_| ()),
            None => Err(MemoryError::Other("llm extractor is disabled".to_string())),
        },
        "index_upsert" => {
            let (record, version) = parse_index_payload(&task.payload)?;
            db.write_tx(Priority::Background, move |conn| {
                match index::upsert(conn, &record, version, now_ms) {
                    Ok(()) | Err(MemoryError::NotFound) => Ok(()),
                    Err(err) => Err(err),
                }
            })
        }
        "watermark_repair" => db.write_tx(Priority::Background, move |conn| {
            repair_watermark(conn, now_ms)
        }),
        "markdown_render" => {
            let id = record_id_from_payload(&task.payload)?;
            let views = ctx.views.clone();
            match db.read(|conn| views.render_record(conn, &id, now_ms)) {
                Ok(_) | Err(MemoryError::NotFound) => Ok(()),
                Err(err) => Err(err),
            }
        }
        "snapshot_refresh" => {
            let scope = snapshot_scope(&task.payload)?;
            let views = ctx.views.clone();
            db.read(|conn| views.render_scope_snapshot(conn, &scope, 2_000, now_ms))
                .map(|_| ())
        }
        "tombstone_cleanup" => {
            let tid = tombstone_id_from_payload(&task.payload)?;
            match crate::cleanup::run(db, ctx.views.clone(), &tid, now_ms) {
                Ok(_) | Err(MemoryError::NotFound) => Ok(()),
                Err(err) => Err(err),
            }
        }
        "retention_sweep" => crate::retention::run_sweep(db, &ctx.retention, now_ms).map(|_| ()),
        "soft_delete_expire" => crate::retention::run_sweep(db, &ctx.retention, now_ms).map(|_| ()),
        "backup_create" => {
            let _ = std::fs::create_dir_all(&ctx.backups_dir);
            let dest = ctx.backups_dir.join(format!("memory-{}.db", now_ms / 1000));
            match crate::backup::create(db.path(), &dest) {
                Ok(receipt) if receipt.integrity_ok => {
                    prune_backups(&ctx.backups_dir, ctx.backup_keep);
                    Ok(())
                }
                Ok(_) => Err(MemoryError::Other(
                    "backup failed integrity check".to_string(),
                )),
                Err(err) => Err(err),
            }
        }
        "tag_normalize" => Ok(()),
        other => Err(MemoryError::Other(format!(
            "unsupported task type: {other}"
        ))),
    };

    let id = task.id;
    let token = task.lease_token.clone();
    match outcome {
        Ok(()) => {
            db.write_tx(Priority::Background, move |conn| {
                complete_task(conn, id, &token, now_ms)?;
                Ok(())
            })?;
        }
        Err(err) => {
            let message = err.to_string();
            db.write_tx(Priority::Background, move |conn| {
                fail_task(conn, id, &token, &message, now_ms + 60_000, now_ms)?;
                Ok(())
            })?;
        }
    }
    Ok(())
}

/// Lease→dispatch loop. `stop` lets an in-process worker shut down gracefully.
#[allow(clippy::too_many_arguments)]
pub fn run_worker_loop(
    db: &MemoryDb,
    ctx: &WorkerCtx,
    extractor: Option<&(dyn Extractor + Send)>,
    worker_id: &str,
    interval_ms: u64,
    lease_ms: i64,
    once: bool,
    stop: Option<&AtomicBool>,
) -> Result<()> {
    loop {
        if stop.map(|s| s.load(Ordering::Relaxed)).unwrap_or(false) {
            return Ok(());
        }
        let now = crate::util::now_ms();
        let token = format!("{worker_id}:{}", Ulid::new());
        let task = db.write_tx(Priority::Background, move |conn| {
            lease_task(conn, now, lease_ms, &token)
        })?;
        let Some(task) = task else {
            if once {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(interval_ms));
            continue;
        };
        dispatch_task(db, &task, ctx, extractor, now)?;
        if once {
            return Ok(());
        }
    }
}

/// Queue the daily maintenance tasks (idempotent, deduped by UTC day).
pub fn enqueue_daily_maintenance(db: &MemoryDb, now_ms: i64, backup_enabled: bool) -> Result<()> {
    let day = crate::metrics::day_of(now_ms);
    db.write_tx(Priority::Background, move |conn| {
        conn.execute(
            "INSERT OR IGNORE INTO task_queue \
             (type, payload, dedupe_key, priority, state, attempts, max_attempts, run_after, created_at) \
             VALUES ('retention_sweep','{}',?1,3,'ready',0,8,?2,?2)",
            params![format!("retention:{day}"), now_ms],
        )?;
        if backup_enabled {
            conn.execute(
                "INSERT OR IGNORE INTO task_queue \
                 (type, payload, dedupe_key, priority, state, attempts, max_attempts, run_after, created_at) \
                 VALUES ('backup_create','{}',?1,3,'ready',0,8,?2,?2)",
                params![format!("backup:{day}"), now_ms],
            )?;
        }
        Ok(())
    })
}

fn prune_backups(dir: &std::path::Path, keep: usize) {
    if keep == 0 {
        return;
    }
    let mut files: Vec<_> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().and_then(|e| e.to_str()) == Some("db"))
        .collect();
    files.sort();
    let excess = files.len().saturating_sub(keep);
    for path in files.into_iter().take(excess) {
        let _ = std::fs::remove_file(path);
    }
}

fn parse_index_payload(payload: &str) -> Result<(String, i64)> {
    let value: serde_json::Value = serde_json::from_str(payload)?;
    let record_id = value
        .get("record_id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| MemoryError::InvalidIntent("index payload missing record_id".to_string()))?
        .to_string();
    let version = value
        .get("version")
        .and_then(|v| v.as_i64())
        .ok_or_else(|| MemoryError::InvalidIntent("index payload missing version".to_string()))?;
    Ok((record_id, version))
}

fn record_id_from_payload(payload: &str) -> Result<String> {
    let value: serde_json::Value = serde_json::from_str(payload)?;
    Ok(value
        .get("record_id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| MemoryError::InvalidIntent("payload missing record_id".to_string()))?
        .to_string())
}

fn tombstone_id_from_payload(payload: &str) -> Result<String> {
    let value: serde_json::Value = serde_json::from_str(payload)?;
    Ok(value
        .get("tombstone_id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| MemoryError::InvalidIntent("payload missing tombstone_id".to_string()))?
        .to_string())
}

fn snapshot_scope(payload: &str) -> Result<Scope> {
    let value: serde_json::Value = serde_json::from_str(payload)?;
    Ok(Scope {
        scope_type: value
            .get("scope_type")
            .and_then(|v| v.as_str())
            .ok_or_else(|| MemoryError::InvalidIntent("snapshot missing scope_type".to_string()))?
            .to_string(),
        scope_id: value
            .get("scope_id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| MemoryError::InvalidIntent("snapshot missing scope_id".to_string()))?
            .to_string(),
    })
}

/// Build the configured LLM extractor (mock or HTTP). Shared by the standalone
/// worker and `memoryd --with-worker`.
pub fn build_extractor(
    config: &crate::config::MemoryConfig,
) -> Result<Option<Box<dyn Extractor + Send>>> {
    let llm = &config.providers.llm;
    match llm.kind.as_str() {
        "disabled" => Ok(None),
        "mock" => {
            let response = std::env::var("HARNESS_LLM_MOCK_RESPONSE")
                .unwrap_or_else(|_| "{\"candidates\":[]}".to_string());
            let model = crate::providers::MockChatModel::new([response]);
            let extractor = crate::providers::LlmExtractor::new(model, "mock")
                .with_limits(llm.max_tokens, llm.max_candidates)
                .with_retry(llm.max_retries, 0)
                .with_rate_limit(llm.max_requests_per_minute)
                .with_budget(llm.daily_token_budget);
            Ok(Some(Box::new(extractor)))
        }
        "openai-chat" | "openai-compatible" | "openai-responses" | "anthropic" => {
            #[cfg(feature = "http-llm")]
            {
                let api_key = std::env::var(&llm.api_key_env).unwrap_or_default();
                let timeout = Duration::from_millis(llm.timeout_ms);
                let model_box: Box<dyn crate::providers::ChatModel + Send> = match llm.kind.as_str()
                {
                    "openai-chat" | "openai-compatible" => {
                        Box::new(crate::providers::OpenAiCompatibleChatModel::new(
                            &llm.base_url,
                            api_key,
                            timeout,
                        )?)
                    }
                    "openai-responses" => Box::new(crate::providers::OpenAiResponsesModel::new(
                        &llm.base_url,
                        api_key,
                        timeout,
                    )?),
                    "anthropic" => Box::new(crate::providers::AnthropicMessagesModel::new(
                        &llm.base_url,
                        api_key,
                        timeout,
                    )?),
                    _ => unreachable!(),
                };
                let extractor = crate::providers::LlmExtractor::new(model_box, llm.model.clone())
                    .with_limits(llm.max_tokens, llm.max_candidates)
                    .with_retry(llm.max_retries, 0)
                    .with_rate_limit(llm.max_requests_per_minute)
                    .with_budget(llm.daily_token_budget);
                Ok(Some(Box::new(extractor)))
            }
            #[cfg(not(feature = "http-llm"))]
            {
                Err(MemoryError::Other(
                    "HTTP llm providers require --features http-llm".to_string(),
                ))
            }
        }
        other => Err(MemoryError::Other(format!(
            "unsupported providers.llm.kind: {other}"
        ))),
    }
}

/// Cross-process advisory lock so two standalone workers (or a standalone
/// worker plus `memoryd --with-worker`) cannot both drive the queue. Uses an
/// OS file lock that is released automatically if the holder exits/crashes.
pub struct WriterLock {
    _file: std::fs::File,
}

impl WriterLock {
    pub fn acquire(path: &std::path::Path) -> Result<Self> {
        use fs2::FileExt;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(path)?;
        file.try_lock_exclusive().map_err(|_| {
            MemoryError::Other(format!(
                "another writer holds {}; only one worker may run per database",
                path.display()
            ))
        })?;
        Ok(Self { _file: file })
    }
}
