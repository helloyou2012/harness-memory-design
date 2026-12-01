//! SQLCipher at-rest encryption (P0-3). Only meaningful with --features sqlcipher.
#![cfg(feature = "sqlcipher")]

use anyhow::Result;
use harness_memory::db::{DbConfig, MemoryDb, Priority};
use rusqlite::Connection;

const SECRET: &str = "TOPSECRET-credential-9f3a2b";

/// Strip full-line comments, then run each statement on its own so every cursor
/// is finalized before the next statement (SQLCipher locks DROP TABLE if a
/// prior INSERT...SELECT cursor is still live in the same batch).
fn apply_sql_file(conn: &Connection, sql: &str) -> Result<()> {
    let cleaned: String = sql
        .lines()
        .filter(|l| !l.trim_start().starts_with("--"))
        .collect::<Vec<_>>()
        .join("\n");
    for stmt in cleaned.split(';') {
        let s = stmt.trim();
        if !s.is_empty() {
            conn.execute_batch(s)
                .map_err(|e| anyhow::anyhow!("stmt failed: {e}\nSQL: {s}"))?;
        }
    }
    Ok(())
}

fn keyed_config(key: &str) -> DbConfig {
    DbConfig {
        read_pool_size: 1,
        sync_queue: 8,
        background_queue: 8,
        busy_timeout_ms: 5_000,
        key: Some(key.to_string()),
    }
}

#[test]
fn test_sqlcipher_encrypts_at_rest() -> Result<()> {
    let dir = std::env::temp_dir().join(format!("harness-enc-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;
    let path = dir.join("memory.db");
    let key = "correct-horse-battery-staple";

    // Create the schema on keyed connections. Baseline and the M1.5 delta run
    // on separate connections: the delta's DROP TABLE tombstone can otherwise
    // hit a SQLCipher "table is locked" when sharing one connection.
    {
        let conn = Connection::open(&path)?;
        conn.pragma_update(None, "key", key)?;
        apply_sql_file(&conn, include_str!("../../migrations/0000_baseline.sql"))?;
    }
    {
        let conn = Connection::open(&path)?;
        conn.pragma_update(None, "key", key)?;
        apply_sql_file(&conn, include_str!("../../migrations/0001_m1_5_schema.sql"))?;
    }

    // Write a distinctive secret through a keyed connection.
    {
        let conn = Connection::open(&path)?;
        conn.pragma_update(None, "key", key)?;
        conn.execute_batch("PRAGMA journal_mode=WAL;")?;
        conn.execute(
            "INSERT INTO raw_event(id,session_id,seq,role,type,payload,source_trust,owner_user,created_at) \
             VALUES('E-1','s1',1,'user','message',?1,'user','u1',1)",
            [SECRET],
        )?;
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
    }

    // The raw file must NOT contain the plaintext secret.
    let bytes = std::fs::read(&path)?;
    let plaintext = String::from_utf8_lossy(&bytes);
    assert!(
        !plaintext.contains(SECRET),
        "secret found in plaintext db file — encryption is not active"
    );

    // Reopening with the correct key reads it back.
    {
        let conn = Connection::open(&path)?;
        conn.pragma_update(None, "key", key)?;
        let payload: String =
            conn.query_row("SELECT payload FROM raw_event WHERE id='E-1'", [], |r| {
                r.get(0)
            })?;
        assert_eq!(payload, SECRET);
    }

    // Reopening with a wrong key must fail (not silently return garbage).
    {
        let conn = Connection::open(&path)?;
        conn.pragma_update(None, "key", "wrong-key")?;
        let read_result =
            conn.query_row("SELECT COUNT(*) FROM raw_event", [], |r| r.get::<_, i64>(0));
        assert!(read_result.is_err(), "wrong key must not open the database");
    }

    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn test_sqlcipher_memorydb_writer() -> Result<()> {
    let dir = std::env::temp_dir().join(format!("harness-enc-mdb-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;
    let path = dir.join("memory.db");
    let key = "another-secret-key";

    // Create the schema already in WAL mode so MemoryDb does not have to
    // transition journal modes on an encrypted file.
    {
        let conn = Connection::open(&path)?;
        conn.pragma_update(None, "key", key)?;
        conn.execute_batch("PRAGMA journal_mode=WAL;")?;
        apply_sql_file(&conn, include_str!("../../migrations/0000_baseline.sql"))?;
    }
    {
        let conn = Connection::open(&path)?;
        conn.pragma_update(None, "key", key)?;
        apply_sql_file(&conn, include_str!("../../migrations/0001_m1_5_schema.sql"))?;
    }

    let db = MemoryDb::open(&path, keyed_config(key))?;
    db.write_tx(Priority::Sync, |conn| {
        conn.execute(
            "INSERT INTO raw_event(id,session_id,seq,role,type,payload,source_trust,owner_user,created_at) \
             VALUES('E-1','s1',1,'user','message',?1,'user','u1',1)",
            [SECRET],
        )?;
        Ok(())
    })?;
    let payload: String = db.read(|conn| {
        Ok(
            conn.query_row("SELECT payload FROM raw_event WHERE id='E-1'", [], |r| {
                r.get(0)
            })?,
        )
    })?;
    assert_eq!(payload, SECRET);
    drop(db);

    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}
