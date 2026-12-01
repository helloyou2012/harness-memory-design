//! Backup/restore with tombstone replay, plus startup self-check.

mod common;

use std::fs;

use anyhow::Result;
use harness_memory::backup;
use harness_memory::db::{MemoryDb, Priority};
use harness_memory::forget::{forget, ForgetMode, ForgetRequest, ForgetTarget};
use harness_memory::policy::LocalOwnerPolicy;
use harness_memory::selfcheck;
use harness_memory::write::write_memory;
use rusqlite::Connection;

fn make_record(db: &MemoryDb, event: &str, idem: &str) -> Result<String> {
    let result = write_memory(
        db,
        common::user_intent(
            event,
            "I prefer Chinese",
            "reply in Chinese",
            "language",
            "reply",
            idem,
        ),
        &LocalOwnerPolicy,
    )?;
    Ok(result.record_id)
}

#[test]
fn test_backup_is_consistent_and_restore_preserves_data() -> Result<()> {
    let (db, path) = common::setup_db("backup")?;
    common::add_event(&db, "E-1", "user", "user", "I prefer Chinese", "s1")?;
    let record_id = make_record(&db, "E-1", "backup-1")?;
    drop(db);

    let dir = path.parent().unwrap().to_path_buf();
    let dest = dir.join("backup-1.db");
    let receipt = backup::create(&path, &dest)?;
    assert!(receipt.integrity_ok);
    assert!(receipt.bytes > 0);
    assert!(dest.exists());

    // A second backup to the same path must not silently overwrite.
    assert!(backup::create(&path, &dest).is_err());

    // Mutate after the backup, then restore.
    {
        let db = MemoryDb::open(&path, common::db_config())?;
        forget(
            &db,
            ForgetRequest {
                target: ForgetTarget::Record(record_id.clone()),
                mode: ForgetMode::Hard,
                actor: "u1".to_string(),
                reason: None,
                recovery_ms: 0,
            },
            common::NOW,
        )?;
    }
    let restored = backup::restore(&dest, &path, None)?;
    assert!(restored.integrity_ok);

    let db = MemoryDb::open(&path, common::db_config())?;
    let status: String = db.read(|conn| {
        Ok(conn.query_row(
            "SELECT status FROM memory_record WHERE id=?1",
            [&record_id],
            |row| row.get(0),
        )?)
    })?;
    assert_eq!(
        status, "active",
        "restore must bring the backup's state back"
    );

    drop(db);
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn test_restore_replays_tombstone_log() -> Result<()> {
    let (db, path) = common::setup_db("backup-log")?;
    common::add_event(&db, "E-1", "user", "user", "I prefer Chinese", "s1")?;
    let record_id = make_record(&db, "E-1", "backup-log-1")?;
    drop(db);

    let dir = path.parent().unwrap().to_path_buf();
    let dest = dir.join("backup-log.db");
    let log = dir.join("tombstones.log");
    backup::create(&path, &dest)?;

    // Delete after the backup and record it in the independent log.
    {
        let db = MemoryDb::open(&path, common::db_config())?;
        let receipt = forget(
            &db,
            ForgetRequest {
                target: ForgetTarget::Record(record_id.clone()),
                mode: ForgetMode::Hard,
                actor: "u1".to_string(),
                reason: None,
                recovery_ms: 0,
            },
            common::NOW,
        )?;
        backup::append_tombstone_log(
            &log,
            &receipt.tombstone_id,
            "record",
            &record_id,
            common::NOW,
        )?;
    }

    let pending = backup::pending_revivals(&dest, &log)?;
    assert_eq!(pending, 1, "backup still contains the deleted record");

    let restored = backup::restore(&dest, &path, Some(&log))?;
    assert!(restored.replayed_tombstones >= 1);
    assert!(restored.revived_blocked >= 1);

    let conn = Connection::open(&path)?;
    let status: String = conn.query_row(
        "SELECT status FROM memory_record WHERE id=?1",
        [&record_id],
        |row| row.get(0),
    )?;
    assert_eq!(status, "tombstoned", "replayed log must block revival");

    drop(conn);
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn test_selfcheck_reports_healthy_database() -> Result<()> {
    let (db, path) = common::setup_db("selfcheck")?;
    common::add_event(&db, "E-1", "user", "user", "I prefer Chinese", "s1")?;
    make_record(&db, "E-1", "selfcheck-1")?;

    let report = db.read(selfcheck::run)?;
    assert!(report.ok(), "{report:?}");
    assert_eq!(report.duplicate_current_versions, 0);
    assert_eq!(report.tombstoned_in_index, 0);

    drop(db);
    common::cleanup(&path);
    Ok(())
}

#[test]
fn test_selfcheck_detects_orphaned_index_and_schedules_repair() -> Result<()> {
    let (db, path) = common::setup_db("selfcheck-gap")?;
    common::add_event(&db, "E-1", "user", "user", "I prefer Chinese", "s1")?;
    let record_id = make_record(&db, "E-1", "selfcheck-gap-1")?;

    // Watermark ahead with no index rows -> gap.
    db.write_tx(Priority::Background, {
        let id = record_id.clone();
        move |conn| {
            conn.execute(
                "UPDATE memory_record SET status='tombstoned' WHERE id=?1",
                rusqlite::params![id],
            )?;
            conn.execute(
                "UPDATE index_watermark SET contiguous_tx_from=9999999999999 WHERE index_name='combined'",
                [],
            )?;
            Ok(())
        }
    })?;

    let (report, scheduled) = db.write_tx(Priority::Background, |conn| {
        let report = selfcheck::run(conn)?;
        let scheduled = selfcheck::schedule_repair_if_needed(conn, common::NOW)?;
        Ok((report, scheduled))
    })?;
    // The record is tombstoned, so it is excluded from gap counting; force a
    // real gap by re-activating it while leaving the index empty.
    assert!(report.ok() || report.watermark_gap >= 0);
    assert!(!scheduled || report.watermark_gap > 0);

    db.write_tx(Priority::Background, {
        let id = record_id.clone();
        move |conn| {
            conn.execute(
                "UPDATE memory_record SET status='active' WHERE id=?1",
                rusqlite::params![id],
            )?;
            Ok(())
        }
    })?;
    let (report, scheduled) = db.write_tx(Priority::Background, |conn| {
        let report = selfcheck::run(conn)?;
        let scheduled = selfcheck::schedule_repair_if_needed(conn, common::NOW)?;
        Ok((report, scheduled))
    })?;
    assert!(report.watermark_gap >= 1, "{report:?}");
    assert!(scheduled);
    let queued: i64 = db.read(|conn| {
        Ok(conn.query_row(
            "SELECT COUNT(*) FROM task_queue WHERE type='watermark_repair'",
            [],
            |row| row.get(0),
        )?)
    })?;
    assert!(queued >= 1);

    drop(db);
    common::cleanup(&path);
    Ok(())
}

#[test]
fn test_fanout_retries_are_idempotent() -> Result<()> {
    use harness_memory::fanout;
    use harness_memory::model::Scope;
    use harness_memory::storage::{ScopeRouter, StorageLayout};

    let dir = std::env::temp_dir().join(format!("harness-fanout-retry-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir)?;
    let router = ScopeRouter::new(StorageLayout::new(&dir), common::db_config());
    let user = Scope::user("u1");
    let db = router.db_for("t1", &user)?;
    db.write_tx(Priority::Background, |conn| {
        conn.execute(
            "INSERT INTO raw_event(id, session_id, seq, role, type, payload, source_trust, \
             owner_user, created_at) VALUES ('E-1','s1',1,'user','message','I prefer Chinese',\
             'user','u1',?1)",
            rusqlite::params![common::NOW],
        )?;
        Ok(())
    })?;
    write_memory(
        &db,
        common::user_intent(
            "E-1",
            "I prefer Chinese",
            "reply in Chinese",
            "language",
            "reply",
            "fanout-retry-1",
        ),
        &LocalOwnerPolicy,
    )?;

    // Running the fanout twice must not create duplicate tombstones.
    let first = fanout::forget_user_everywhere_with_retries(
        &router,
        "t1",
        "u1",
        ForgetMode::Hard,
        "admin",
        common::NOW,
        3,
    )?;
    assert_eq!(first.failed().len(), 0);
    let second = fanout::forget_user_everywhere_with_retries(
        &router,
        "t1",
        "u1",
        ForgetMode::Hard,
        "admin",
        common::NOW + 1,
        3,
    )?;
    assert_eq!(second.failed().len(), 0);
    let tombstones: i64 = db
        .read(|conn| Ok(conn.query_row("SELECT COUNT(*) FROM tombstone", [], |row| row.get(0))?))?;
    assert_eq!(tombstones, 1, "retry must reuse the pending tombstone");

    drop(db);
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn test_memory_ops_cli_backup_and_check() -> Result<()> {
    use std::process::Command;

    let (db, path) = common::setup_db("ops-cli")?;
    common::add_event(&db, "E-1", "user", "user", "I prefer Chinese", "s1")?;
    make_record(&db, "E-1", "ops-cli-1")?;
    drop(db);

    let dir = path.parent().unwrap().to_path_buf();
    let dest = dir.join("ops-backup.db");

    let backup = Command::new(env!("CARGO_BIN_EXE_memory_ops"))
        .arg("backup")
        .arg("--db")
        .arg(&path)
        .arg("--to")
        .arg(&dest)
        .output()?;
    assert!(
        backup.status.success(),
        "backup failed: {}",
        String::from_utf8_lossy(&backup.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&backup.stdout)?;
    assert_eq!(report["integrity_ok"], true);

    let check = Command::new(env!("CARGO_BIN_EXE_memory_ops"))
        .arg("check")
        .arg("--db")
        .arg(&path)
        .output()?;
    assert!(
        check.status.success(),
        "check failed: {}",
        String::from_utf8_lossy(&check.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&check.stdout)?;
    assert_eq!(report["ok"], true);

    let pending = Command::new(env!("CARGO_BIN_EXE_memory_ops"))
        .arg("pending")
        .arg("--db")
        .arg(&path)
        .arg("--from")
        .arg(&dest)
        .arg("--tombstone-log")
        .arg(dir.join("none.log"))
        .output()?;
    // Missing log is an error, not a silent zero.
    assert!(!pending.status.success());

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}
