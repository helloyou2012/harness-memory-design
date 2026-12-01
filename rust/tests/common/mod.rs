//! Shared test setup for write-path, L0 render, and retrieval tests.

#![allow(dead_code)]

use std::path::{Path, PathBuf};

use anyhow::Result;
use harness_memory::db::{DbConfig, MemoryDb, Priority};
use harness_memory::model::{
    EvidenceRef, Kind, Layer, Provenance, Scope, SourceTrust, WriteIntent, WriteOp,
};
use rusqlite::{params, Connection};

pub const NOW: i64 = 1_700_000_000_000;

pub fn db_config() -> DbConfig {
    DbConfig {
        read_pool_size: 2,
        sync_queue: 64,
        background_queue: 128,
        busy_timeout_ms: 5_000,
        key: None,
    }
}

pub fn setup_db(tag: &str) -> Result<(MemoryDb, PathBuf)> {
    let dir = std::env::temp_dir().join(format!("harness-write-{}-{}", std::process::id(), tag));
    std::fs::create_dir_all(&dir)?;
    let path = dir.join("memory.db");
    {
        let conn = Connection::open(&path)?;
        conn.execute_batch(include_str!("../../../migrations/0000_baseline.sql"))?;
        conn.execute_batch(include_str!("../../../migrations/0001_m1_5_schema.sql"))?;
        conn.execute_batch(include_str!("../../../migrations/0001_m1_5_backfill.sql"))?;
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
    let db = MemoryDb::open(&path, db_config())?;
    Ok((db, path))
}

pub fn cleanup(path: &Path) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::remove_dir_all(parent);
    }
}

pub fn create_fts(db: &MemoryDb) -> Result<()> {
    db.write_tx(Priority::Background, |conn| {
        conn.execute_batch(
            "CREATE VIRTUAL TABLE IF NOT EXISTS memory_fts USING fts5(\
             content, subject, attribute, tags, \
             content='', contentless_delete=1, tokenize='unicode61');",
        )?;
        Ok(())
    })?;
    Ok(())
}

pub fn index_record(db: &MemoryDb, record_id: &str, version: i64) -> Result<()> {
    let record_id = record_id.to_string();
    db.write_tx(Priority::Background, move |conn| {
        harness_memory::index::upsert(conn, &record_id, version, NOW)?;
        Ok(())
    })?;
    Ok(())
}

pub fn add_event(
    db: &MemoryDb,
    event_id: &str,
    role: &str,
    trust: &str,
    payload: &str,
    session_id: &str,
) -> Result<()> {
    let event_id = event_id.to_string();
    let role = role.to_string();
    let trust = trust.to_string();
    let payload = payload.to_string();
    let session_id = session_id.to_string();
    db.write_tx(Priority::Background, move |conn| {
        conn.execute(
            "INSERT INTO raw_event \
             (id, session_id, seq, role, type, payload, source_trust, owner_user, created_at) \
             VALUES (?1, ?2, 1, ?3, 'message', ?4, ?5, 'u1', ?6)",
            params![event_id, session_id, role, payload, trust, NOW],
        )?;
        Ok(())
    })?;
    Ok(())
}

pub fn user_intent(
    event_id: &str,
    quote: &str,
    content: &str,
    subject: &str,
    attribute: &str,
    idem_key: &str,
) -> WriteIntent {
    WriteIntent {
        op: WriteOp::Create,
        kind: Kind::Preference,
        scope: Scope::user("u1"),
        subject: subject.to_string(),
        attribute: attribute.to_string(),
        content: content.to_string(),
        summary: None,
        provenance: Provenance::UserStated,
        source_trust: SourceTrust::User,
        layer: Layer::L0,
        pinned: false,
        sensitivity: "none".to_string(),
        evidence: vec![EvidenceRef {
            event_id: event_id.to_string(),
            quote: Some(quote.to_string()),
        }],
        condition_json: None,
        idem_key: Some(idem_key.to_string()),
        expected_row_version: None,
        actor: "u1".to_string(),
        origin: "sync_user".to_string(),
    }
}
