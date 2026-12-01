//! Worker queue tests: index_upsert processing, watermark repair, and a search
//! that relies on the worker rather than manual index maintenance.

mod common;

use anyhow::Result;
use harness_memory::db::MemoryDb;
use harness_memory::model::Scope;
use harness_memory::policy::{LocalOwnerPolicy, ReadContext};
use harness_memory::retrieval::{memory_search, SearchMode, SearchQuery};
use harness_memory::util::now_ms;
use harness_memory::worker;
use harness_memory::write::write_memory;

fn count(db: &MemoryDb, sql: &str) -> Result<i64> {
    Ok(db.read(|conn| Ok(conn.query_row(sql, [], |row| row.get(0))?))?)
}

#[test]
fn test_worker_indexes_written_record() -> Result<()> {
    let (db, path) = common::setup_db("worker-index")?;
    common::create_fts(&db)?;
    common::add_event(&db, "E-1", "user", "user", "I prefer Chinese replies", "s1")?;

    let record = write_memory(
        &db,
        common::user_intent(
            "E-1",
            "I prefer Chinese replies",
            "reply in Chinese",
            "language",
            "reply",
            "idem-worker",
        ),
        &LocalOwnerPolicy,
    )?;

    assert_eq!(count(&db, "SELECT COUNT(*) FROM index_meta")?, 0);
    let now = now_ms();
    let processed = worker::process_all(&db, "worker-1", now, 60_000, 100)?;
    assert!(processed > 0);
    assert_eq!(count(&db, "SELECT COUNT(*) FROM index_meta")?, 1);
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM task_queue WHERE state IN ('ready','leased')"
        )?,
        0
    );
    assert!(
        count(
            &db,
            "SELECT contiguous_tx_from FROM index_watermark WHERE index_name='combined'"
        )? > 0
    );

    let ctx = ReadContext {
        actor: "u1",
        purpose: "cross_session",
    };
    let hits = memory_search(
        &db,
        &SearchQuery {
            text: "Chinese".to_string(),
            scopes: vec![Scope::user("u1")],
            subject: None,
            attribute: None,
            kinds: Vec::new(),
            as_of_valid: None,
            as_of_tx: None,
            vector: None,
            top_k: 5,
            mode: SearchMode::Current,
        },
        &ctx,
        &LocalOwnerPolicy,
    )?;
    assert_eq!(
        hits.first().map(|hit| hit.record_id.as_str()),
        Some(record.record_id.as_str())
    );

    drop(db);
    common::cleanup(&path);
    Ok(())
}

fn insert_task(
    db: &MemoryDb,
    kind: &str,
    payload: &str,
    dedupe_key: &str,
    priority: i64,
) -> Result<i64> {
    let kind = kind.to_string();
    let payload = payload.to_string();
    let dedupe_key = dedupe_key.to_string();
    let now = now_ms();
    Ok(
        db.write_tx(harness_memory::db::Priority::Background, move |conn| {
            conn.execute(
                "INSERT INTO task_queue \
                 (type, payload, dedupe_key, priority, state, attempts, max_attempts, \
                  run_after, created_at) \
                 VALUES (?1, ?2, ?3, ?4, 'ready', 0, 8, ?5, ?5)",
                rusqlite::params![kind, payload, dedupe_key, priority, now],
            )?;
            Ok(conn.last_insert_rowid())
        })?,
    )
}

fn task_state(db: &MemoryDb, task_id: i64) -> Result<(String, Option<String>)> {
    Ok(db.read(|conn| {
        Ok(conn.query_row(
            "SELECT state, last_error FROM task_queue WHERE id=?1",
            rusqlite::params![task_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?)
    })?)
}

#[test]
fn test_invalid_index_payload_fails_task() -> Result<()> {
    let (db, path) = common::setup_db("worker-bad-payload")?;
    let task_id = insert_task(&db, "index_upsert", "not-json", "bad:1", 1)?;

    let task = worker::process_one(&db, "worker-1", now_ms(), 60_000)?;
    assert!(task.is_some());
    let (state, last_error) = task_state(&db, task_id)?;
    assert_eq!(state, "ready");
    assert!(last_error
        .unwrap_or_default()
        .contains("invalid index payload"));

    drop(db);
    common::cleanup(&path);
    Ok(())
}

#[test]
fn test_unknown_task_type_fails_task() -> Result<()> {
    let (db, path) = common::setup_db("worker-unknown")?;
    let task_id = insert_task(&db, "mystery_task", "{}", "mystery:1", 0)?;

    let task = worker::process_one(&db, "worker-1", now_ms(), 60_000)?;
    assert!(task.is_some());
    let (state, last_error) = task_state(&db, task_id)?;
    assert_eq!(state, "ready");
    assert!(last_error
        .unwrap_or_default()
        .contains("unsupported task type"));

    drop(db);
    common::cleanup(&path);
    Ok(())
}

#[test]
fn test_index_task_for_deleted_record_completes() -> Result<()> {
    let (db, path) = common::setup_db("worker-missing-index")?;
    let task_id = insert_task(
        &db,
        "index_upsert",
        "{\"record_id\":\"P-missing\",\"version\":1}",
        "missing:1",
        1,
    )?;

    let task = worker::process_one(&db, "worker-1", now_ms(), 60_000)?;
    assert!(task.is_some());
    let (state, _) = task_state(&db, task_id)?;
    assert_eq!(state, "done");
    assert_eq!(count(&db, "SELECT COUNT(*) FROM index_meta")?, 0);

    drop(db);
    common::cleanup(&path);
    Ok(())
}
