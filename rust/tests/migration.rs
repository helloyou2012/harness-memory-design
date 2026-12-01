//! End-to-end tests for the M1.5 migration binary.
//!
//! These tests build a small v0.3 baseline DB, invoke the compiled binary,
//! and assert migration/backup/precheck behavior.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::Result;
use rusqlite::{params, Connection};

const BASELINE: &str = include_str!("../../migrations/0000_baseline.sql");
const NOW: i64 = 1_700_000_000_000;

fn temp_db(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("harness-m1_5-{}-{}", std::process::id(), tag));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir.join("memory.db")
}

fn seed(db: &Path) -> Result<()> {
    let conn = Connection::open(db)?;
    conn.execute_batch(BASELINE)?;
    conn.execute(
        "INSERT INTO policy_epoch(scope_type, scope_id, epoch) VALUES ('user','u1',1)",
        [],
    )?;
    conn.execute(
        "INSERT INTO memory_record \
         (id, kind, layer, scope_type, scope_id, status, current_version, \
          created_at, updated_at) \
         VALUES ('P-1','preference','L0','user','u1','active',1,?1,?1)",
        params![NOW],
    )?;
    conn.execute(
        "INSERT INTO memory_version \
         (record_id, version, content, provenance_class, source_trust, tx_from, \
          change_reason, content_hash) \
         VALUES ('P-1',1,'reply in Chinese','user_stated','user',100,'create','h')",
        [],
    )?;
    conn.execute(
        "INSERT INTO raw_event \
         (id, session_id, seq, role, type, payload, source_trust, owner_user, created_at) \
         VALUES ('E-1','s1',1,'user','message','{}','user','u1',?1)",
        params![NOW],
    )?;
    conn.execute(
        "INSERT INTO evidence_link \
         (record_id, version, raw_event_id, span_start, span_end, independence_group) \
         VALUES ('P-1',1,'E-1',0,10,'g1')",
        [],
    )?;
    conn.execute(
        "INSERT INTO index_meta \
         (rowid, record_id, version, scope_type, scope_id, indexed_at) \
         VALUES (1,'P-1',1,'user','u1',?1)",
        params![NOW],
    )?;
    Ok(())
}

fn cleanup(db: &Path) {
    if let Some(parent) = db.parent() {
        let _ = std::fs::remove_dir_all(parent);
    }
}

#[test]
fn test_m1_5_migration_end_to_end() -> Result<()> {
    let db = temp_db("e2e");
    seed(&db)?;

    let output = Command::new(env!("CARGO_BIN_EXE_m1_5_migrate"))
        .arg("--db")
        .arg(&db)
        .arg("--backup")
        .output()?;
    assert!(
        output.status.success(),
        "migration failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    {
        let conn = Connection::open(&db)?;
        assert_eq!(
            conn.query_row("SELECT MAX(version) FROM schema_version", [], |row| {
                row.get::<_, i64>(0)
            })?,
            2
        );
        assert_eq!(
            conn.query_row(
                "SELECT created_by FROM memory_record WHERE id='P-1'",
                [],
                |row| row.get::<_, String>(0)
            )?,
            "u1"
        );
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM index_watermark", [], |row| {
                row.get::<_, i64>(0)
            })?,
            1
        );
    }

    let again = Command::new(env!("CARGO_BIN_EXE_m1_5_migrate"))
        .arg("--db")
        .arg(&db)
        .output()?;
    assert!(again.status.success());
    assert!(String::from_utf8_lossy(&again.stdout).contains("nothing to do"));

    cleanup(&db);
    Ok(())
}

#[test]
fn test_precheck_duplicate_index_meta_aborts() -> Result<()> {
    let db = temp_db("dup");
    seed(&db)?;
    {
        let conn = Connection::open(&db)?;
        conn.execute(
            "INSERT INTO index_meta \
             (rowid, record_id, version, scope_type, scope_id, indexed_at) \
             VALUES (2,'P-1',1,'user','u1',?1)",
            params![NOW],
        )?;
    }

    let output = Command::new(env!("CARGO_BIN_EXE_m1_5_migrate"))
        .arg("--db")
        .arg(&db)
        .output()?;
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("Pre-migration checks failed"));

    let conn = Connection::open(&db)?;
    assert_eq!(
        conn.query_row("SELECT MAX(version) FROM schema_version", [], |row| {
            row.get::<_, i64>(0)
        })?,
        1
    );
    assert_eq!(
        conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='memory_usage'",
            [],
            |row| row.get::<_, i64>(0)
        )?,
        0
    );

    cleanup(&db);
    Ok(())
}

#[test]
fn test_dry_run_leaves_db_unchanged() -> Result<()> {
    let db = temp_db("dry");
    seed(&db)?;

    let output = Command::new(env!("CARGO_BIN_EXE_m1_5_migrate"))
        .arg("--db")
        .arg(&db)
        .arg("--dry-run")
        .output()?;
    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains("BEGIN IMMEDIATE;"));

    let conn = Connection::open(&db)?;
    assert_eq!(
        conn.query_row("SELECT MAX(version) FROM schema_version", [], |row| {
            row.get::<_, i64>(0)
        })?,
        1
    );
    assert_eq!(
        conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='memory_usage'",
            [],
            |row| row.get::<_, i64>(0)
        )?,
        0
    );

    cleanup(&db);
    Ok(())
}
