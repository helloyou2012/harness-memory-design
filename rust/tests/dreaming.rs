//! Deterministic Dreaming tests: consolidation, reflection, promotion, demotion.

mod common;

use anyhow::Result;
use harness_memory::db::{MemoryDb, Priority};
use harness_memory::dreaming::{
    consolidate_scope, demote_scan, promote_scan, reflect_record, ReflectionOutcome,
};
use harness_memory::model::{Layer, Scope};
use harness_memory::policy::LocalOwnerPolicy;
use harness_memory::write::write_memory;
use rusqlite::params;

fn count(db: &MemoryDb, sql: &str) -> Result<i64> {
    Ok(db.read(|conn| Ok(conn.query_row(sql, [], |row| row.get(0))?))?)
}

#[test]
fn test_consolidate_exact_duplicates() -> Result<()> {
    let (db, path) = common::setup_db("dream-consolidate")?;
    common::add_event(&db, "E-1", "user", "user", "I prefer Chinese replies", "s1")?;
    common::add_event(&db, "E-2", "user", "user", "I prefer Chinese replies", "s2")?;

    write_memory(
        &db,
        common::user_intent(
            "E-1",
            "I prefer Chinese replies",
            "reply in Chinese",
            "language",
            "reply",
            "idem-cons-a",
        ),
        &LocalOwnerPolicy,
    )?;
    write_memory(
        &db,
        common::user_intent(
            "E-2",
            "I prefer Chinese replies",
            "reply in Chinese",
            "language_alias",
            "reply_alias",
            "idem-cons-b",
        ),
        &LocalOwnerPolicy,
    )?;

    let merged = consolidate_scope(&db, &Scope::user("u1"), common::NOW)?;
    assert_eq!(merged, 1);
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM memory_record WHERE status='active'"
        )?,
        1
    );
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM memory_record WHERE status='superseded'"
        )?,
        1
    );
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM memory_edge WHERE rel='merged_into'"
        )?,
        1
    );

    drop(db);
    common::cleanup(&path);
    Ok(())
}

#[test]
fn test_reflection_supported_no_evidence_and_tombstoned() -> Result<()> {
    let (db, path) = common::setup_db("dream-reflect")?;
    common::add_event(&db, "E-1", "user", "user", "I prefer Chinese replies", "s1")?;
    let record = write_memory(
        &db,
        common::user_intent(
            "E-1",
            "I prefer Chinese replies",
            "reply in Chinese",
            "language",
            "reply",
            "idem-reflect",
        ),
        &LocalOwnerPolicy,
    )?;

    assert_eq!(
        reflect_record(&db, &record.record_id, common::NOW)?,
        ReflectionOutcome::Supported
    );

    db.write_tx(Priority::Background, {
        let id = record.record_id.clone();
        move |conn| {
            conn.execute("DELETE FROM evidence_link WHERE record_id=?1", params![id])?;
            Ok(())
        }
    })?;
    assert_eq!(
        reflect_record(&db, &record.record_id, common::NOW)?,
        ReflectionOutcome::NoEvidence
    );
    assert_eq!(
        db.read(|conn| Ok(conn.query_row(
            "SELECT status FROM memory_record WHERE id=?1",
            params![record.record_id],
            |row| row.get::<_, String>(0),
        )?))?,
        "candidate"
    );

    // Restore evidence, then tombstone the source event.
    common::add_event(&db, "E-2", "user", "user", "I prefer Chinese replies", "s2")?;
    db.write_tx(Priority::Background, {
        let id = record.record_id.clone();
        move |conn| {
            conn.execute(
                "INSERT INTO evidence_link(record_id, version, raw_event_id, span_start, \
                 span_end, independence_group) VALUES (?1, 1, 'E-2', 0, 10, 's2')",
                params![id],
            )?;
            conn.execute("UPDATE raw_event SET tombstoned=1 WHERE id='E-2'", [])?;
            Ok(())
        }
    })?;
    assert_eq!(
        reflect_record(&db, &record.record_id, common::NOW)?,
        ReflectionOutcome::Invalidated
    );

    drop(db);
    common::cleanup(&path);
    Ok(())
}

#[test]
fn test_promote_and_demote_scan() -> Result<()> {
    let (db, path) = common::setup_db("dream-layers")?;
    common::add_event(&db, "E-1", "user", "user", "I prefer Chinese replies", "s1")?;

    let mut intent = common::user_intent(
        "E-1",
        "I prefer Chinese replies",
        "reply in Chinese",
        "language",
        "reply",
        "idem-promote",
    );
    intent.layer = Layer::L1;
    let record = write_memory(&db, intent, &LocalOwnerPolicy)?;

    assert_eq!(promote_scan(&db, &Scope::user("u1"), common::NOW)?, 1);
    assert_eq!(
        db.read(|conn| Ok(conn.query_row(
            "SELECT layer FROM memory_record WHERE id=?1",
            params![record.record_id],
            |row| row.get::<_, String>(0),
        )?))?,
        "L0"
    );
    assert_eq!(
        count(
            &db,
            "SELECT l0_version FROM policy_epoch WHERE scope_type='user' AND scope_id='u1'"
        )?,
        1
    );

    db.write_tx(Priority::Background, {
        let id = record.record_id.clone();
        move |conn| {
            conn.execute(
                "UPDATE memory_record SET updated_at=?1 WHERE id=?2",
                params![common::NOW - 10_000, id],
            )?;
            Ok(())
        }
    })?;
    assert_eq!(demote_scan(&db, &Scope::user("u1"), 1_000, common::NOW)?, 1);
    assert_eq!(
        db.read(|conn| Ok(conn.query_row(
            "SELECT layer FROM memory_record WHERE id=?1",
            params![record.record_id],
            |row| row.get::<_, String>(0),
        )?))?,
        "L1"
    );

    drop(db);
    common::cleanup(&path);
    Ok(())
}
