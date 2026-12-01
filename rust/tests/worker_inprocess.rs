//! P0-1: in-process worker (`memoryd --with-worker`) keeps a single writer and
//! processes queued tasks; the cross-process lock prevents a second worker.

mod common;

use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

use anyhow::Result;
use harness_memory::client::{Endpoint, MemoryClient};
use harness_memory::db::Priority;
use harness_memory::worker::{WorkerCtx, WriterLock};
use serde_json::json;

#[test]
fn test_writer_lock_is_exclusive() -> Result<()> {
    let dir = std::env::temp_dir().join(format!("harness-lock-{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    let lock_path = dir.join("worker.lock");
    let _first = WriterLock::acquire(&lock_path)?;
    let second = WriterLock::acquire(&lock_path);
    assert!(second.is_err(), "second worker must be rejected");
    drop(_first);
    // After release the lock can be acquired again.
    let _third = WriterLock::acquire(&lock_path)?;
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn test_inprocess_worker_extracts_session() -> Result<()> {
    let (db, db_path) = common::setup_db("inproc-worker")?;
    common::add_event(&db, "E-1", "user", "user", "I prefer Chinese replies", "s1")?;
    drop(db);

    let dir = db_path.parent().unwrap().to_path_buf();
    let config_path = dir.join("memory.toml");
    // Large retention windows so the boot sweep does not expire the test event
    // (its created_at is common::NOW, which is far in the past vs the real clock).
    std::fs::write(
        &config_path,
        "[providers.llm]\nkind = \"mock\"\n[retention]\nraw_event_days = 36500\ncandidate_ttl_days = 36500\naudit_days = 36500\n",
    )?;
    let socket = dir.join("memoryd.sock");

    let mock_response = json!({"candidates":[{
        "kind":"preference","subject":"language","attribute":"reply",
        "content":"reply in Chinese","provenance":"user_stated","layer":"L1",
        "sensitivity":"none",
        "evidence":[{"event_id":"E-1","quote":"I prefer Chinese replies"}]
    }]})
    .to_string();

    let mut child = Command::new(env!("CARGO_BIN_EXE_memoryd"))
        .arg("--db")
        .arg(&db_path)
        .arg("--socket")
        .arg(&socket)
        .arg("--config")
        .arg(&config_path)
        .arg("--with-worker")
        .env("HARNESS_LLM_MOCK_RESPONSE", mock_response)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;

    let client = MemoryClient::new(Endpoint::unix(&socket));
    let mut healthy = false;
    for _ in 0..150 {
        if client.health().is_ok() {
            healthy = true;
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(healthy, "memoryd did not become healthy");

    // End the session -> enqueues extract_session, processed by the in-process
    // worker on the SAME writer (single-writer guarantee).
    let ended = client.call(json!({
        "op":"session.end","actor":"u1","policy":"local",
        "session_id":"s1","scopes":[{"scope_type":"user","scope_id":"u1"}]
    }))?;
    assert_eq!(ended["scheduled"], true);

    // Poll until the worker commits the extracted record.
    let mut records = 0;
    for _ in 0..150 {
        let health = client.call(json!({"op":"health"}))?;
        records = health["records"].as_i64().unwrap_or(0);
        if records > 0 {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(records > 0, "in-process worker did not extract the session");

    let _ = child.kill();
    let _ = child.wait();
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn test_dispatch_retention_sweep_via_queue() -> Result<()> {
    let (db, path) = common::setup_db("dispatch-retention")?;
    // Enqueue a retention_sweep task and run one dispatch iteration.
    db.write_tx(Priority::Background, |conn| {
        conn.execute(
            "INSERT INTO task_queue(type,payload,dedupe_key,priority,state,attempts,max_attempts,run_after,created_at) \
             VALUES ('retention_sweep','{}','retention:test',0,'ready',0,8,?1,?1)",
            rusqlite::params![common::NOW],
        )?;
        Ok(())
    })?;
    let ctx = WorkerCtx {
        views: harness_memory::views::MarkdownViews::new(path.parent().unwrap().join("views")),
        retention: harness_memory::retention::RetentionConfig::default(),
        backups_dir: path.parent().unwrap().join("backups"),
        backup_keep: 3,
        tombstone_log: path.parent().unwrap().join("tombstones.log"),
    };
    harness_memory::worker::run_worker_loop(
        &db,
        &ctx,
        None,
        "test-worker",
        10,
        60_000,
        true,
        None,
    )?;
    let state: String = db.read(|conn| {
        Ok(conn.query_row(
            "SELECT state FROM task_queue WHERE dedupe_key='retention:test'",
            [],
            |row| row.get(0),
        )?)
    })?;
    assert_eq!(state, "done");
    drop(db);
    common::cleanup(&path);
    Ok(())
}
