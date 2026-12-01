//! Reference invariant tests for the Harness memory M1.5 schema.
//!
//! Run with:
//!   cargo test --manifest-path rust/Cargo.toml
//!
//! These tests are an executable specification: they exercise the migration
//! SQL and invariant queries, not the production service code.

use std::collections::HashMap;

use anyhow::{Context, Result};
use harness_memory::error::MemoryError;
use harness_memory::idempotency::{self, IdempotencyPut};
use harness_memory::l0::{select_l0, L0Item};
use rusqlite::{params, Connection};

const BASELINE: &str = include_str!("../../migrations/0000_baseline.sql");
const SCHEMA: &str = include_str!("../../migrations/0001_m1_5_schema.sql");
const BACKFILL: &str = include_str!("../../migrations/0001_m1_5_backfill.sql");
const INVARIANTS: &str = include_str!("../../tests/invariants/invariants.sql");
const NOW: i64 = 1_700_000_000_000;

fn setup() -> Result<Connection> {
    let conn = Connection::open_in_memory()?;
    conn.execute_batch(BASELINE)?;
    conn.execute_batch(SCHEMA)?;
    conn.execute_batch(BACKFILL)?;
    conn.execute(
        "INSERT INTO schema_version(version, applied_at) VALUES (2, ?1)",
        params![NOW],
    )?;
    conn.execute(
        "INSERT INTO policy_epoch(scope_type, scope_id, epoch, l0_version, updated_at) \
         VALUES ('user','u1',1,0,?1)",
        params![NOW],
    )?;
    Ok(conn)
}

fn load_queries() -> HashMap<String, String> {
    let mut queries = HashMap::new();
    let mut name: Option<String> = None;
    let mut buffer: Vec<&str> = Vec::new();

    for line in INVARIANTS.lines() {
        if let Some(rest) = line.strip_prefix("-- name:") {
            if let Some(previous) = name.take() {
                queries.insert(previous, buffer.join("\n"));
            }
            name = Some(rest.trim().to_string());
            buffer.clear();
        } else if name.is_some() {
            buffer.push(line);
        }
    }
    if let Some(previous) = name {
        queries.insert(previous, buffer.join("\n"));
    }
    queries
}

fn violations(
    conn: &Connection,
    queries: &HashMap<String, String>,
    name: &str,
) -> Result<Vec<String>> {
    let sql = queries
        .get(name)
        .with_context(|| format!("missing invariant query {name}"))?;
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

fn add_record(conn: &Connection, rid: &str, status: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO memory_record \
         (id, kind, layer, scope_type, scope_id, status, current_version, pinned, \
          sensitivity, created_at, updated_at) \
         VALUES (?1, 'preference', 'L0', 'user', 'u1', ?2, 1, 0, 'none', ?3, ?3)",
        params![rid, status, NOW],
    )?;
    Ok(())
}

fn add_version_full(
    conn: &Connection,
    rid: &str,
    version: i64,
    tx_from: i64,
    tx_to: Option<i64>,
    provenance: &str,
    change_reason: &str,
) -> Result<()> {
    conn.execute(
        "INSERT INTO memory_version \
         (record_id, version, subject, attribute, content, summary, provenance_class, \
          source_trust, confidence, valid_from, valid_to, tx_from, tx_to, change_reason, content_hash) \
         VALUES (?1, ?2, 'language', 'reply', 'reply in Chinese', 'reply language', \
                 ?3, 'user', 0.9, NULL, NULL, ?4, ?5, ?6, 'hash')",
        params![rid, version, provenance, tx_from, tx_to, change_reason],
    )?;
    Ok(())
}

fn add_version(conn: &Connection, rid: &str, version: i64, tx_from: i64) -> Result<()> {
    add_version_full(conn, rid, version, tx_from, None, "user_stated", "create")
}

fn add_event(conn: &Connection, eid: &str, role: &str, trust: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO raw_event \
         (id, session_id, seq, role, type, payload, source_trust, owner_user, created_at) \
         VALUES (?1, 's1', 1, ?2, 'message', '{}', ?3, 'u1', ?4)",
        params![eid, role, trust, NOW],
    )?;
    Ok(())
}

fn add_evidence(conn: &Connection, rid: &str, version: i64, eid: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO evidence_link \
         (record_id, version, raw_event_id, span_start, span_end, independence_group) \
         VALUES (?1, ?2, ?3, 0, 10, 'g1')",
        params![rid, version, eid],
    )?;
    Ok(())
}

fn add_index_meta(conn: &Connection, rowid: i64, rid: &str, version: i64) -> Result<()> {
    conn.execute(
        "INSERT INTO index_meta \
         (rowid, record_id, version, scope_type, scope_id, indexed_at, embed_model, embed_version) \
         VALUES (?1, ?2, ?3, 'user', 'u1', ?4, 'test', '1')",
        params![rowid, rid, version, NOW],
    )?;
    Ok(())
}

fn count(conn: &Connection, sql: &str) -> Result<i64> {
    Ok(conn.query_row(sql, [], |row| row.get(0))?)
}

fn query_string(conn: &Connection, sql: &str) -> Result<String> {
    Ok(conn.query_row(sql, [], |row| row.get(0))?)
}

fn epoch_token(rows: &[(&str, &str, i64)]) -> String {
    let mut parts: Vec<String> = rows
        .iter()
        .map(|(scope_type, scope_id, epoch)| format!("{scope_type}:{scope_id}:{epoch}"))
        .collect();
    parts.sort();
    parts.join("|")
}

#[test]
fn test_m1_5_schema_objects_exist() -> Result<()> {
    let conn = setup()?;
    let tables: Vec<String> = conn
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table'")?
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    for table in [
        "memory_tag",
        "memory_usage",
        "idempotency",
        "change_batch",
        "index_watermark",
        "session_scope",
        "session_memory_span",
        "dispute_group",
        "dispute_member",
    ] {
        assert!(
            tables.iter().any(|name| name == table),
            "missing table {table}"
        );
    }

    let record_cols: Vec<String> = conn
        .prepare("PRAGMA table_info(memory_record)")?
        .query_map([], |row| row.get(1))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for column in [
        "created_by",
        "status_before_quarantine",
        "status_before_tombstone",
        "deleted_at",
    ] {
        assert!(
            record_cols.iter().any(|name| name == column),
            "missing memory_record.{column}"
        );
    }

    let tombstone_cols: Vec<String> = conn
        .prepare("PRAGMA table_info(tombstone)")?
        .query_map([], |row| row.get(1))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    assert!(tombstone_cols.iter().any(|name| name == "recover_until"));
    Ok(())
}

#[test]
fn test_inv1_single_current_version() -> Result<()> {
    let conn = setup()?;
    add_record(&conn, "P-1", "active")?;
    add_version(&conn, "P-1", 1, 100)?;
    assert!(add_version(&conn, "P-1", 2, 200).is_err());
    Ok(())
}

#[test]
fn test_inv2_tombstoned_not_in_index() -> Result<()> {
    let queries = load_queries();
    let conn = setup()?;
    add_record(&conn, "P-1", "tombstoned")?;
    add_version(&conn, "P-1", 1, 100)?;
    add_index_meta(&conn, 1, "P-1", 1)?;

    assert!(!violations(&conn, &queries, "inv2_tombstoned_or_quarantined_in_index")?.is_empty());

    conn.execute(
        "UPDATE memory_record SET status = 'active' WHERE id = 'P-1'",
        [],
    )?;
    assert!(violations(&conn, &queries, "inv2_tombstoned_or_quarantined_in_index")?.is_empty());
    Ok(())
}

#[test]
fn test_inv9_soft_restore_removes_suppression() -> Result<()> {
    let queries = load_queries();
    let conn = setup()?;
    add_record(&conn, "P-1", "active")?;
    add_version(&conn, "P-1", 1, 100)?;
    add_event(&conn, "E-1", "user", "user")?;
    add_evidence(&conn, "P-1", 1, "E-1")?;

    conn.execute(
        "INSERT INTO tombstone \
         (id, target_type, target_id, mode, requested_by, created_at, recover_until, cleanup_state) \
         VALUES ('T-1','record','P-1','soft','u1',?1,?2,'pending')",
        params![NOW, NOW + 14 * 86_400_000],
    )?;
    conn.execute(
        "UPDATE memory_record SET status='tombstoned', status_before_tombstone='active', \
         deleted_at=?1 WHERE id='P-1'",
        params![NOW],
    )?;
    conn.execute(
        "INSERT INTO suppression(fingerprint, scope_type, scope_id, created_at, tombstone_id) \
         VALUES ('fp1','user','u1',?1,'T-1')",
        params![NOW],
    )?;
    assert_eq!(count(&conn, "SELECT COUNT(*) FROM suppression")?, 1);

    // Reference restore transaction (9.9.1).
    conn.execute(
        "UPDATE memory_record SET status=status_before_tombstone, \
         status_before_tombstone=NULL, deleted_at=NULL WHERE id='P-1'",
        [],
    )?;
    conn.execute("DELETE FROM suppression WHERE tombstone_id='T-1'", [])?;
    conn.execute(
        "UPDATE tombstone SET cleanup_state='restored' WHERE id='T-1'",
        [],
    )?;
    conn.execute(
        "UPDATE policy_epoch SET epoch=epoch+1, updated_at=?1 \
         WHERE scope_type='user' AND scope_id='u1'",
        params![NOW + 1],
    )?;

    assert_eq!(
        query_string(&conn, "SELECT status FROM memory_record WHERE id='P-1'")?,
        "active"
    );
    assert_eq!(count(&conn, "SELECT COUNT(*) FROM suppression")?, 0);
    assert_eq!(
        query_string(&conn, "SELECT cleanup_state FROM tombstone WHERE id='T-1'")?,
        "restored"
    );
    assert!(violations(&conn, &queries, "inv9_restored_with_suppression")?.is_empty());
    Ok(())
}

#[test]
fn test_inv10_current_version_requires_evidence() -> Result<()> {
    let queries = load_queries();
    let conn = setup()?;
    add_record(&conn, "P-1", "active")?;
    add_version(&conn, "P-1", 1, 100)?;
    assert!(!violations(&conn, &queries, "inv10_current_without_evidence")?.is_empty());

    add_event(&conn, "E-1", "user", "user")?;
    add_evidence(&conn, "P-1", 1, "E-1")?;
    assert!(violations(&conn, &queries, "inv10_current_without_evidence")?.is_empty());
    Ok(())
}

#[test]
fn test_inv11_watermark_gap_detected() -> Result<()> {
    let queries = load_queries();
    let conn = setup()?;
    add_record(&conn, "P-1", "active")?;
    add_version(&conn, "P-1", 1, 100)?;
    add_record(&conn, "P-2", "active")?;
    add_version(&conn, "P-2", 1, 200)?;
    add_index_meta(&conn, 1, "P-1", 1)?;
    add_index_meta(&conn, 2, "P-2", 1)?;
    conn.execute(
        "UPDATE index_watermark SET contiguous_tx_from=200 WHERE index_name='combined'",
        [],
    )?;
    assert!(violations(&conn, &queries, "inv11_watermark_gap")?.is_empty());

    conn.execute("DELETE FROM index_meta WHERE record_id='P-1'", [])?;
    let rows = violations(&conn, &queries, "inv11_watermark_gap")?;
    assert!(!rows.is_empty());
    assert_eq!(rows[0], "P-1");
    Ok(())
}

#[test]
fn test_inv13_user_stated_grounding() -> Result<()> {
    let queries = load_queries();
    let conn = setup()?;
    add_record(&conn, "P-1", "active")?;
    add_version(&conn, "P-1", 1, 100)?;
    add_event(&conn, "E-1", "assistant", "assistant")?;
    add_evidence(&conn, "P-1", 1, "E-1")?;
    assert!(!violations(&conn, &queries, "inv13_user_stated_not_user_role")?.is_empty());

    conn.execute("UPDATE raw_event SET role='user' WHERE id='E-1'", [])?;
    assert!(violations(&conn, &queries, "inv13_user_stated_not_user_role")?.is_empty());
    Ok(())
}

#[test]
fn test_tombstone_partial_unique() -> Result<()> {
    let conn = setup()?;
    conn.execute(
        "INSERT INTO tombstone \
         (id, target_type, target_id, mode, requested_by, created_at, cleanup_state) \
         VALUES ('T-1','record','P-1','soft','u1',?1,'pending')",
        params![NOW],
    )?;
    let duplicate = conn.execute(
        "INSERT INTO tombstone \
         (id, target_type, target_id, mode, requested_by, created_at, cleanup_state) \
         VALUES ('T-2','record','P-1','soft','u1',?1,'pending')",
        params![NOW],
    );
    assert!(duplicate.is_err());
    Ok(())
}

#[test]
fn test_index_meta_unique() -> Result<()> {
    let conn = setup()?;
    add_record(&conn, "P-1", "active")?;
    add_version(&conn, "P-1", 1, 100)?;
    add_index_meta(&conn, 1, "P-1", 1)?;
    assert!(add_index_meta(&conn, 2, "P-1", 1).is_err());
    Ok(())
}

#[test]
fn test_idempotency_mismatch() -> Result<()> {
    let conn = setup()?;
    let put = IdempotencyPut {
        key: "k1",
        actor: "agent",
        request_hash: "hash-a",
        result_json: "{\"ok\":true}",
        now_ms: NOW,
        ttl_ms: 86_400_000,
    };
    assert_eq!(idempotency::put(&conn, &put)?, "{\"ok\":true}");
    assert_eq!(idempotency::put(&conn, &put)?, "{\"ok\":true}");

    let mismatch = IdempotencyPut {
        key: "k1",
        actor: "agent",
        request_hash: "hash-b",
        result_json: "{\"ok\":false}",
        now_ms: NOW,
        ttl_ms: 86_400_000,
    };
    assert!(matches!(
        idempotency::put(&conn, &mismatch),
        Err(MemoryError::IdempotencyMismatch)
    ));
    Ok(())
}

#[test]
fn test_epoch_token_changes() {
    let base = epoch_token(&[("user", "u1", 1), ("project", "p1", 1)]);
    assert_ne!(
        base,
        epoch_token(&[("user", "u1", 2), ("project", "p1", 1)])
    );
    assert_ne!(
        base,
        epoch_token(&[("user", "u1", 1), ("project", "p1", 2)])
    );
    assert_eq!(
        base,
        epoch_token(&[("project", "p1", 1), ("user", "u1", 1)])
    );
}

#[test]
fn test_pinned_budget_not_silently_evicted() -> Result<()> {
    let items = vec![
        L0Item {
            id: "P-1".to_string(),
            pinned: true,
            priority: 0,
            cost: 2,
        },
        L0Item {
            id: "F-1".to_string(),
            pinned: false,
            priority: 100,
            cost: 2,
        },
    ];
    let selected = select_l0(&items, 3)?;
    assert_eq!(
        selected
            .iter()
            .map(|item| item.id.as_str())
            .collect::<Vec<_>>(),
        vec!["P-1"]
    );

    let pinned_over_budget = vec![L0Item {
        id: "P-2".to_string(),
        pinned: true,
        priority: 0,
        cost: 5,
    }];
    assert!(matches!(
        select_l0(&pinned_over_budget, 3),
        Err(MemoryError::BudgetExceeded)
    ));
    Ok(())
}
