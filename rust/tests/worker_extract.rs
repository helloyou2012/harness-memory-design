//! memory_worker integration: extract_session -> LlmExtractor (mock) -> write.

mod common;

use std::fs;
use std::path::PathBuf;
use std::process::Command;

use anyhow::Result;
use rusqlite::Connection;

fn config_path(tag: &str) -> Result<PathBuf> {
    let dir = std::env::temp_dir().join(format!("harness-worker-{}-{}", std::process::id(), tag));
    fs::create_dir_all(&dir)?;
    let path = dir.join("memory.toml");
    fs::write(&path, "[providers.llm]\nkind = \"mock\"\n")?;
    Ok(path)
}

#[test]
fn test_memory_worker_extracts_session() -> Result<()> {
    let (db, db_path) = common::setup_db("worker-extract")?;
    common::add_event(&db, "E-1", "user", "user", "I prefer Chinese replies", "s1")?;
    let now = harness_memory::util::now_ms();
    let payload = serde_json::json!({
        "session_id": "s1",
        "actor": "u1",
        "purpose": "cross_session",
        "scope": {"scope_type": "user", "scope_id": "u1"},
        "policy": "local"
    })
    .to_string();
    db.write_tx(harness_memory::db::Priority::Background, move |conn| {
        conn.execute(
            "INSERT INTO task_queue \
             (type, payload, dedupe_key, priority, state, attempts, max_attempts, \
              run_after, created_at) \
             VALUES ('extract_session', ?1, 'extract:s1:test', 0, 'ready', 0, 8, ?2, ?2)",
            rusqlite::params![payload, now],
        )?;
        Ok(())
    })?;
    drop(db);

    let config = config_path("extract")?;
    let response = "{\"candidates\":[{\"kind\":\"preference\",\"subject\":\"language\",\"attribute\":\"reply\",\"content\":\"reply in Chinese\",\"summary\":\"Chinese replies\",\"provenance\":\"user_stated\",\"layer\":\"L0\",\"sensitivity\":\"none\",\"evidence\":[{\"event_id\":\"E-1\",\"quote\":\"I prefer Chinese replies\"}]}]}";
    let output = Command::new(env!("CARGO_BIN_EXE_memory_worker"))
        .arg("--db")
        .arg(&db_path)
        .arg("--config")
        .arg(&config)
        .arg("--once")
        .env("HARNESS_LLM_MOCK_RESPONSE", response)
        .output()?;
    assert!(
        output.status.success(),
        "worker failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let conn = Connection::open(&db_path)?;
    let records: i64 = conn.query_row(
        "SELECT COUNT(*) FROM memory_record WHERE status='active'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(records, 1);
    let task_state: String = conn.query_row(
        "SELECT state FROM task_queue WHERE type='extract_session' AND dedupe_key='extract:s1:test'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(task_state, "done");
    drop(conn);

    let _ = fs::remove_dir_all(config.parent().unwrap());
    common::cleanup(&db_path);
    Ok(())
}
