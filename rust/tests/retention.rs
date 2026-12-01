//! Retention sweep (design 9.10): raw_event expiry + sole-evidence demotion,
//! candidate/TTL expiry, soft->hard conversion, audit expiry, idempotency.

mod common;

use anyhow::Result;
use harness_memory::db::Priority;
use harness_memory::forget::{forget, ForgetMode, ForgetRequest, ForgetTarget};
use harness_memory::policy::LocalOwnerPolicy;
use harness_memory::retention::{self, RetentionConfig};
use harness_memory::write::write_memory;
use rusqlite::params;

const DAY: i64 = 86_400_000;

fn status(db: &harness_memory::db::MemoryDb, id: &str) -> Result<String> {
    Ok(db.read(|conn| {
        Ok(conn.query_row(
            "SELECT status FROM memory_record WHERE id=?1",
            [id],
            |row| row.get(0),
        )?)
    })?)
}

fn count(db: &harness_memory::db::MemoryDb, sql: &str) -> Result<i64> {
    Ok(db.read(|conn| Ok(conn.query_row(sql, [], |row| row.get(0))?))?)
}

#[test]
fn test_raw_event_expiry_and_sole_evidence_demotion() -> Result<()> {
    let (db, path) = common::setup_db("ret-raw")?;
    common::add_event(&db, "E-old", "user", "user", "I prefer Chinese", "s1")?;
    common::add_event(&db, "E-new", "user", "user", "I use pnpm", "s1")?;

    // memA: only expiring evidence -> must be demoted.
    let mem_a = write_memory(
        &db,
        common::user_intent(
            "E-old",
            "I prefer Chinese",
            "reply in Chinese",
            "language",
            "reply",
            "a",
        ),
        &LocalOwnerPolicy,
    )?;
    // memC: only fresh evidence -> stays active.
    let mem_c = write_memory(
        &db,
        common::user_intent("E-new", "I use pnpm", "use pnpm", "pkg", "manager", "c"),
        &LocalOwnerPolicy,
    )?;
    // memB: fresh evidence + an extra link to the expiring event -> stays active.
    let mem_b = write_memory(
        &db,
        common::user_intent("E-new", "I use pnpm", "use bun", "pkg", "alt", "b"),
        &LocalOwnerPolicy,
    )?;
    db.write_tx(Priority::Background, {
        let id = mem_b.record_id.clone();
        move |conn| {
            conn.execute(
                "INSERT INTO evidence_link(record_id, version, raw_event_id, span_start, independence_group) \
                 VALUES (?1, 1, 'E-old', 0, 'g-old')",
                params![id],
            )?;
            Ok(())
        }
    })?;

    // Age E-old beyond the 90-day window; E-new stays fresh.
    db.write_tx(Priority::Background, |conn| {
        conn.execute(
            "UPDATE raw_event SET created_at=?1 WHERE id='E-old'",
            params![common::NOW - 100 * DAY],
        )?;
        Ok(())
    })?;

    let report = retention::run_sweep(&db, &RetentionConfig::default(), common::NOW)?;
    assert_eq!(report.raw_events_deleted, 1);
    assert_eq!(report.memories_downgraded, 1);
    assert_eq!(status(&db, &mem_a.record_id)?, "candidate");
    assert_eq!(status(&db, &mem_b.record_id)?, "active");
    assert_eq!(status(&db, &mem_c.record_id)?, "active");
    assert_eq!(
        count(&db, "SELECT COUNT(*) FROM raw_event WHERE id='E-old'")?,
        0
    );
    assert_eq!(
        count(&db, "SELECT COUNT(*) FROM raw_event WHERE id='E-new'")?,
        1
    );
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM evidence_link WHERE raw_event_id='E-old'"
        )?,
        0
    );

    drop(db);
    common::cleanup(&path);
    Ok(())
}

#[test]
fn test_candidate_expiry() -> Result<()> {
    let (db, path) = common::setup_db("ret-cand")?;
    common::add_event(&db, "E-1", "assistant", "assistant", "maybe Chinese", "s1")?;
    let mut intent = common::user_intent(
        "E-1",
        "maybe Chinese",
        "probably Chinese",
        "language",
        "guess",
        "cand",
    );
    intent.provenance = harness_memory::model::Provenance::ModelInferred;
    intent.source_trust = harness_memory::model::SourceTrust::Assistant;
    let rec = write_memory(&db, intent, &LocalOwnerPolicy)?;
    assert_eq!(status(&db, &rec.record_id)?, "candidate");

    db.write_tx(Priority::Background, {
        let id = rec.record_id.clone();
        move |conn| {
            conn.execute(
                "UPDATE memory_record SET created_at=?1 WHERE id=?2",
                params![common::NOW - 40 * DAY, id],
            )?;
            Ok(())
        }
    })?;

    let report = retention::run_sweep(&db, &RetentionConfig::default(), common::NOW)?;
    assert_eq!(report.candidates_expired, 1);
    assert_eq!(status(&db, &rec.record_id)?, "invalidated");

    drop(db);
    common::cleanup(&path);
    Ok(())
}

#[test]
fn test_ttl_expiry() -> Result<()> {
    let (db, path) = common::setup_db("ret-ttl")?;
    common::add_event(&db, "E-1", "user", "user", "I prefer Chinese", "s1")?;
    let rec = write_memory(
        &db,
        common::user_intent(
            "E-1",
            "I prefer Chinese",
            "reply in Chinese",
            "language",
            "reply",
            "ttl",
        ),
        &LocalOwnerPolicy,
    )?;
    db.write_tx(Priority::Background, {
        let id = rec.record_id.clone();
        move |conn| {
            conn.execute(
                "UPDATE memory_version SET valid_to=?1 WHERE record_id=?2 AND version=1",
                params![common::NOW - DAY, id],
            )?;
            Ok(())
        }
    })?;

    let report = retention::run_sweep(&db, &RetentionConfig::default(), common::NOW)?;
    assert_eq!(report.ttl_invalidated, 1);
    assert_eq!(status(&db, &rec.record_id)?, "invalidated");

    drop(db);
    common::cleanup(&path);
    Ok(())
}

#[test]
fn test_soft_delete_converts_to_hard_and_scrubs() -> Result<()> {
    let (db, path) = common::setup_db("ret-soft")?;
    common::add_event(&db, "E-1", "user", "user", "I prefer Chinese", "s1")?;
    let rec = write_memory(
        &db,
        common::user_intent(
            "E-1",
            "I prefer Chinese",
            "reply in Chinese",
            "language",
            "reply",
            "soft",
        ),
        &LocalOwnerPolicy,
    )?;

    // Soft forget with a short window, then move the window into the past.
    let receipt = forget(
        &db,
        ForgetRequest {
            target: ForgetTarget::Record(rec.record_id.clone()),
            mode: ForgetMode::Soft,
            actor: "u1".to_string(),
            reason: None,
            recovery_ms: DAY,
        },
        common::NOW,
    )?;
    // Simulate the immediate soft cleanup pass having already run (state=done).
    db.write_tx(Priority::Background, {
        let tid = receipt.tombstone_id.clone();
        move |conn| {
            conn.execute(
                "UPDATE tombstone SET cleanup_state='done', recover_until=?1 WHERE id=?2",
                params![common::NOW - DAY, tid],
            )?;
            Ok(())
        }
    })?;

    let report = retention::run_sweep(&db, &RetentionConfig::default(), common::NOW)?;
    assert_eq!(
        report.soft_to_hard, 1,
        "must flip even though cleanup_state=done"
    );

    let (mode, state): (String, String) = db.read(|conn| {
        Ok(conn.query_row(
            "SELECT mode, cleanup_state FROM tombstone WHERE id=?1",
            [&receipt.tombstone_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?)
    })?;
    assert_eq!(mode, "hard");
    assert_eq!(state, "pending");
    // The hard cleanup must be queued under a NEW dedupe key.
    assert_eq!(
        count(&db, "SELECT COUNT(*) FROM task_queue WHERE dedupe_key LIKE '%:hard' AND type='tombstone_cleanup'")?,
        1
    );

    // Running the cleanup now scrubs content (hard mode).
    let views = harness_memory::views::MarkdownViews::new(path.parent().unwrap().join("views"));
    harness_memory::cleanup::run(&db, views, &receipt.tombstone_id, common::NOW + 1)?;
    let content: String = db.read(|conn| {
        Ok(conn.query_row(
            "SELECT content FROM memory_version WHERE record_id=?1 AND version=1",
            [&rec.record_id],
            |row| row.get(0),
        )?)
    })?;
    assert!(content.is_empty(), "hard cleanup must scrub content");

    drop(db);
    common::cleanup(&path);
    Ok(())
}

#[test]
fn test_audit_expiry_and_idempotency() -> Result<()> {
    let (db, path) = common::setup_db("ret-audit")?;
    db.write_tx(Priority::Background, |conn| {
        conn.execute(
            "INSERT INTO audit_log(ts, actor, action, decision) VALUES (?1,'u1','read','allow')",
            params![common::NOW - 400 * DAY],
        )?;
        conn.execute(
            "INSERT INTO audit_log(ts, actor, action, decision) VALUES (?1,'u1','read','allow')",
            params![common::NOW],
        )?;
        Ok(())
    })?;

    let report = retention::run_sweep(&db, &RetentionConfig::default(), common::NOW)?;
    assert_eq!(report.audit_deleted, 1);
    assert_eq!(count(&db, "SELECT COUNT(*) FROM audit_log")?, 1);

    // Second sweep on the same state changes nothing.
    let again = retention::run_sweep(&db, &RetentionConfig::default(), common::NOW)?;
    assert_eq!(again.total(), 0);

    drop(db);
    common::cleanup(&path);
    Ok(())
}
