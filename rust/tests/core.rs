//! Memory Core skeleton tests: writer thread, read pool, redaction, idempotency,
//! and worker lease/complete.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Barrier};
use std::thread;

use anyhow::Result;
use harness_memory::db::{DbConfig, MemoryDb, Priority};
use harness_memory::error::{MemoryError, Result as MemResult};
use harness_memory::idempotency::{self, IdempotencyPut};
use harness_memory::redaction::{self, MemorySpan, TranscriptStore};
use harness_memory::worker;
use rusqlite::{params, Connection};

const NOW: i64 = 1_700_000_000_000;

fn temp_db(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("harness-core-{}-{}", std::process::id(), tag));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir.join("memory.db")
}

fn setup_db(tag: &str) -> Result<(MemoryDb, PathBuf)> {
    let path = temp_db(tag);
    {
        let conn = Connection::open(&path)?;
        conn.execute_batch(include_str!("../../migrations/0000_baseline.sql"))?;
        conn.execute_batch(include_str!("../../migrations/0001_m1_5_schema.sql"))?;
        conn.execute_batch(include_str!("../../migrations/0001_m1_5_backfill.sql"))?;
        conn.execute(
            "INSERT INTO schema_version(version, applied_at) VALUES (2, ?1)",
            params![NOW],
        )?;
        conn.execute(
            "INSERT INTO policy_epoch(scope_type, scope_id, epoch, l0_version, updated_at) \
             VALUES ('user','u1',1,0,?1)",
            params![NOW],
        )?;
    }
    let db = MemoryDb::open(
        &path,
        DbConfig {
            read_pool_size: 2,
            sync_queue: 16,
            background_queue: 32,
            busy_timeout_ms: 5_000,
            key: None,
        },
    )?;
    Ok((db, path))
}

fn cleanup(path: &Path) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::remove_dir_all(parent);
    }
}

#[test]
fn test_writer_and_read_pool_see_committed_write() -> Result<()> {
    let (db, path) = setup_db("writer")?;

    db.write_tx(Priority::Sync, |conn| {
        conn.execute(
            "UPDATE policy_epoch SET epoch = epoch + 1 \
             WHERE scope_type='user' AND scope_id='u1'",
            [],
        )?;
        Ok(())
    })?;

    let epoch: i64 = db.read(|conn| {
        Ok(conn.query_row(
            "SELECT epoch FROM policy_epoch WHERE scope_type='user' AND scope_id='u1'",
            [],
            |row| row.get(0),
        )?)
    })?;
    assert_eq!(epoch, 2);

    drop(db);
    cleanup(&path);
    Ok(())
}

#[test]
fn test_writer_serializes_concurrent_writes() -> Result<()> {
    let (db, path) = setup_db("serial")?;
    let db = Arc::new(db);
    let barrier = Arc::new(Barrier::new(5));
    let mut handles = Vec::new();

    for _ in 0..4 {
        let db = Arc::clone(&db);
        let barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || -> Result<()> {
            barrier.wait();
            for _ in 0..25 {
                db.write_tx(Priority::Sync, |conn| {
                    conn.execute(
                        "UPDATE policy_epoch SET epoch = epoch + 1 \
                         WHERE scope_type='user' AND scope_id='u1'",
                        [],
                    )?;
                    Ok(())
                })?;
            }
            Ok(())
        }));
    }

    barrier.wait();
    for handle in handles {
        handle.join().expect("writer thread panicked")?;
    }

    let epoch: i64 = db.read(|conn| {
        Ok(conn.query_row(
            "SELECT epoch FROM policy_epoch WHERE scope_type='user' AND scope_id='u1'",
            [],
            |row| row.get(0),
        )?)
    })?;
    assert_eq!(epoch, 1 + 4 * 25);

    drop(db);
    cleanup(&path);
    Ok(())
}

struct MockTranscript {
    messages: HashMap<(String, String), String>,
    calls: Vec<(usize, usize)>,
}

impl TranscriptStore for MockTranscript {
    fn replace_span(
        &mut self,
        session_id: &str,
        message_id: &str,
        start: usize,
        end: usize,
        replacement: &str,
    ) -> MemResult<()> {
        let key = (session_id.to_string(), message_id.to_string());
        let text = self
            .messages
            .get_mut(&key)
            .ok_or_else(|| MemoryError::Other("missing message".to_string()))?;
        if end > text.len() {
            return Err(MemoryError::InvalidSpan);
        }
        text.replace_range(start..end, replacement);
        self.calls.push((start, end));
        Ok(())
    }
}

#[test]
fn test_writer_recovers_from_panicking_job() -> Result<()> {
    let (db, path) = setup_db("panic")?;

    let panic_result = db.write_tx(Priority::Sync, |_conn| -> harness_memory::Result<()> {
        panic!("intentional test panic")
    });
    assert!(matches!(panic_result, Err(MemoryError::Other(_))));

    // The writer must have rolled back; a later job can start a new transaction.
    db.write_tx(Priority::Sync, |conn| {
        conn.execute(
            "UPDATE policy_epoch SET epoch = epoch + 1 \
             WHERE scope_type='user' AND scope_id='u1'",
            [],
        )?;
        Ok(())
    })?;
    let epoch: i64 = db.read(|conn| {
        Ok(conn.query_row(
            "SELECT epoch FROM policy_epoch WHERE scope_type='user' AND scope_id='u1'",
            [],
            |row| row.get(0),
        )?)
    })?;
    assert_eq!(epoch, 2);

    drop(db);
    cleanup(&path);
    Ok(())
}

#[test]
fn test_redaction_handles_descending_offsets() -> Result<()> {
    let (db, path) = setup_db("redact")?;

    for span in [
        MemorySpan {
            session_id: "s1".into(),
            message_id: "m1".into(),
            span_start: 6,
            span_end: 11,
            record_id: "P-1".into(),
            version: 1,
            source: "memory_read".into(),
            created_at: NOW,
        },
        MemorySpan {
            session_id: "s1".into(),
            message_id: "m1".into(),
            span_start: 16,
            span_end: 19,
            record_id: "P-1".into(),
            version: 1,
            source: "memory_read".into(),
            created_at: NOW,
        },
    ] {
        db.write_tx(Priority::Sync, move |conn| {
            redaction::record_span(conn, &span)?;
            Ok(())
        })?;
    }

    let mut messages = HashMap::new();
    messages.insert(
        ("s1".to_string(), "m1".to_string()),
        "hello ALICE and BOB".to_string(),
    );
    let mut transcript = MockTranscript {
        messages,
        calls: Vec::new(),
    };

    let (count, transcript) = db.write_tx(Priority::Sync, move |conn| {
        let count = redaction::redact_record(conn, &mut transcript, "P-1", "[X]", NOW + 1)?;
        Ok((count, transcript))
    })?;

    assert_eq!(count, 2);
    assert_eq!(
        transcript
            .messages
            .get(&("s1".to_string(), "m1".to_string())),
        Some(&"hello [X] and [X]".to_string())
    );
    // Later span is replaced first, so earlier offsets remain valid.
    assert_eq!(transcript.calls, vec![(16, 19), (6, 11)]);

    let unredacted: i64 = db.read(|conn| {
        Ok(conn.query_row(
            "SELECT COUNT(*) FROM session_memory_span WHERE redacted_at IS NULL",
            [],
            |row| row.get(0),
        )?)
    })?;
    assert_eq!(unredacted, 0);

    drop(db);
    cleanup(&path);
    Ok(())
}

#[test]
fn test_idempotency_helper() -> Result<()> {
    let (db, path) = setup_db("idem")?;

    let first: String = db.write_tx(Priority::Sync, |conn| {
        idempotency::put(
            conn,
            &IdempotencyPut {
                key: "k1",
                actor: "agent",
                request_hash: "hash-a",
                result_json: "{\"ok\":true}",
                now_ms: NOW,
                ttl_ms: 86_400_000,
            },
        )
    })?;
    assert_eq!(first, "{\"ok\":true}");

    let second: String = db.write_tx(Priority::Sync, |conn| {
        idempotency::put(
            conn,
            &IdempotencyPut {
                key: "k1",
                actor: "agent",
                request_hash: "hash-a",
                result_json: "{\"ok\":true}",
                now_ms: NOW,
                ttl_ms: 86_400_000,
            },
        )
    })?;
    assert_eq!(second, "{\"ok\":true}");

    let mismatch = db.write_tx(Priority::Sync, |conn| {
        idempotency::put(
            conn,
            &IdempotencyPut {
                key: "k1",
                actor: "agent",
                request_hash: "hash-b",
                result_json: "{\"ok\":false}",
                now_ms: NOW,
                ttl_ms: 86_400_000,
            },
        )
    });
    assert!(matches!(mismatch, Err(MemoryError::IdempotencyMismatch)));

    drop(db);
    cleanup(&path);
    Ok(())
}

#[test]
fn test_worker_lease_and_complete() -> Result<()> {
    let (db, path) = setup_db("worker")?;

    db.write_tx(Priority::Background, |conn| {
        conn.execute(
            "INSERT INTO task_queue \
             (type, payload, dedupe_key, priority, state, attempts, max_attempts, run_after, created_at) \
             VALUES ('unit_task','{\"x\":1}','unit:1',2,'ready',0,8,?1,?1)",
            params![NOW],
        )?;
        Ok(())
    })?;

    let task = db.write_tx(Priority::Background, |conn| {
        worker::lease_task(conn, NOW, 60_000, "tok-1")
    })?;
    let task = task.expect("ready task");
    assert_eq!(task.kind, "unit_task");

    let task_id = task.id;
    let token = task.lease_token.clone();
    let done = db.write_tx(Priority::Background, move |conn| {
        worker::complete_task(conn, task_id, &token, NOW + 1)
    })?;
    assert!(done);

    let state: String = db.read(|conn| {
        Ok(conn.query_row(
            "SELECT state FROM task_queue WHERE id=?1",
            [task.id],
            |row| row.get(0),
        )?)
    })?;
    assert_eq!(state, "done");

    drop(db);
    cleanup(&path);
    Ok(())
}

#[tokio::test]
async fn test_worker_lease_async_bridge() -> Result<()> {
    let (db, path) = setup_db("worker-async")?;

    db.write_tx(Priority::Background, |conn| {
        conn.execute(
            "INSERT INTO task_queue \
             (type, payload, dedupe_key, priority, state, attempts, max_attempts, run_after, created_at) \
             VALUES ('async_task','{}','async:1',3,'ready',0,8,?1,?1)",
            params![NOW],
        )?;
        Ok(())
    })?;

    let db = Arc::new(db);
    let task = worker::lease_task_async(Arc::clone(&db), NOW, 60_000, "tok-async".into()).await?;
    assert!(task.is_some());

    drop(db);
    cleanup(&path);
    Ok(())
}

#[test]
fn test_redaction_missing_message_rolls_back() -> Result<()> {
    let (db, path) = setup_db("redact-missing")?;
    db.write_tx(Priority::Sync, |conn| {
        redaction::record_span(
            conn,
            &MemorySpan {
                session_id: "s1".into(),
                message_id: "missing".into(),
                span_start: 0,
                span_end: 3,
                record_id: "P-1".into(),
                version: 1,
                source: "memory_read".into(),
                created_at: NOW,
            },
        )?;
        Ok(())
    })?;

    let mut transcript = MockTranscript {
        messages: HashMap::new(),
        calls: Vec::new(),
    };
    let result = db.write_tx(Priority::Sync, move |conn| {
        redaction::redact_record(conn, &mut transcript, "P-1", "[X]", NOW + 1)
    });
    assert!(result.is_err());

    let unredacted: i64 = db.read(|conn| {
        Ok(conn.query_row(
            "SELECT COUNT(*) FROM session_memory_span WHERE redacted_at IS NULL",
            [],
            |row| row.get(0),
        )?)
    })?;
    assert_eq!(unredacted, 1);

    drop(db);
    cleanup(&path);
    Ok(())
}

#[test]
fn test_read_audit_is_queued() -> Result<()> {
    let (db, path) = setup_db("audit-read")?;
    db.audit_read("u1", "read", "memory_read", "allow", "served")?;
    let count: i64 = db.read(|conn| {
        Ok(conn.query_row(
            "SELECT COUNT(*) FROM audit_log WHERE action='read' AND actor='u1'",
            [],
            |row| row.get(0),
        )?)
    })?;
    assert_eq!(count, 1);
    drop(db);
    cleanup(&path);
    Ok(())
}
