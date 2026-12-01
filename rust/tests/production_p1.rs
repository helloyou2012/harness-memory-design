//! P1 production controls: rate limiting, per-scope quota, readiness, and
//! schema-version gating.

mod common;

use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

use anyhow::Result;
use harness_memory::client::{Endpoint, MemoryClient};
use serde_json::{json, Value};

fn start(
    db_path: &std::path::Path,
    config_body: &str,
) -> Result<(std::process::Child, MemoryClient)> {
    let dir = db_path.parent().unwrap();
    let config_path = dir.join("memory.toml");
    std::fs::write(&config_path, config_body)?;
    let socket = dir.join("memoryd.sock");
    let child = Command::new(env!("CARGO_BIN_EXE_memoryd"))
        .arg("--db")
        .arg(db_path)
        .arg("--socket")
        .arg(&socket)
        .arg("--config")
        .arg(&config_path)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let client = MemoryClient::new(Endpoint::unix(&socket));
    for _ in 0..150 {
        if client.health().is_ok() {
            return Ok((child, client));
        }
        thread::sleep(Duration::from_millis(20));
    }
    anyhow::bail!("memoryd did not become healthy");
}

fn write_intent(event: &str, subject: &str, idem: &str) -> Value {
    json!({
        "op":"create","kind":"preference",
        "scope":{"scope_type":"user","scope_id":"u1"},
        "subject":subject,"attribute":"reply","content":"reply in Chinese",
        "summary":null,"provenance":"user_stated","source_trust":"user",
        "layer":"L1","pinned":false,"sensitivity":"none",
        "evidence":[{"event_id":event,"quote":"I prefer Chinese replies"}],
        "condition_json":null,"idem_key":idem,"expected_row_version":null,
        "actor":"u1","origin":"sync_user"
    })
}

#[test]
fn test_rate_limit_rejects_burst() -> Result<()> {
    let (db, db_path) = common::setup_db("p1-rate")?;
    drop(db);
    let (mut child, client) = start(&db_path, "[security]\nrate_limit_per_minute = 5\n")?;
    let mut denied = 0;
    for _ in 0..12 {
        let r = client.call(json!({"op":"search","actor":"u1","policy":"local","text":"x"}));
        if let Err(e) = r {
            if e.to_string().contains("RATE_LIMITED") {
                denied += 1;
            }
        }
    }
    assert!(denied > 0, "expected some RATE_LIMITED responses");
    let _ = child.kill();
    let _ = child.wait();
    common::cleanup(&db_path);
    Ok(())
}

#[test]
fn test_scope_quota_blocks_second_record() -> Result<()> {
    let (db, db_path) = common::setup_db("p1-quota")?;
    common::add_event(&db, "E-1", "user", "user", "I prefer Chinese replies", "s1")?;
    common::add_event(&db, "E-2", "user", "user", "I prefer Chinese replies", "s1")?;
    drop(db);
    let (mut child, client) = start(&db_path, "[security]\nmax_records_per_scope = 1\n")?;
    let first = client.call(json!({"op":"write","actor":"u1","policy":"local","intent":write_intent("E-1","language","q1")}))?;
    assert!(first.get("record_id").is_some());
    let second = client.call(json!({"op":"write","actor":"u1","policy":"local","intent":write_intent("E-2","editor","q2")}));
    let err = second.unwrap_err().to_string();
    assert!(err.contains("QUOTA_EXCEEDED"), "{err}");
    let _ = child.kill();
    let _ = child.wait();
    common::cleanup(&db_path);
    Ok(())
}

#[test]
fn test_ready_op_reports_ready() -> Result<()> {
    let (db, db_path) = common::setup_db("p1-ready")?;
    drop(db);
    let (mut child, client) = start(&db_path, "")?;
    let ready = client.call(json!({"op":"ready"}))?;
    assert_eq!(ready["ready"], true);
    assert_eq!(ready["schema_ok"], true);
    assert_eq!(ready["writer_ok"], true);
    let _ = child.kill();
    let _ = child.wait();
    common::cleanup(&db_path);
    Ok(())
}

#[test]
fn test_schema_version_gating() -> Result<()> {
    let (db, db_path) = common::setup_db("p1-schema")?;
    let v = db.read(harness_memory::storage::schema_version)?;
    assert_eq!(v, harness_memory::storage::CURRENT_SCHEMA_VERSION);
    // Simulate a future schema version; startup must refuse it.
    db.write_tx(harness_memory::db::Priority::Background, |conn| {
        conn.execute(
            "INSERT INTO schema_version(version, applied_at) VALUES (99, 0)",
            [],
        )?;
        Ok(())
    })?;
    drop(db);
    let dir = db_path.parent().unwrap();
    let socket = dir.join("gate.sock");
    let out = Command::new(env!("CARGO_BIN_EXE_memoryd"))
        .arg("--db")
        .arg(&db_path)
        .arg("--socket")
        .arg(&socket)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()?;
    assert!(
        !out.status.success(),
        "memoryd must refuse a mismatched schema"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("schema version"), "{stderr}");
    common::cleanup(&db_path);
    Ok(())
}
