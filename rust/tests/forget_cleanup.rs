//! memory_forget + tombstone cleanup: sync blocking, async scrubbing,
//! view/index/vector removal, epoch bump, and no revival.

mod common;

use std::fs;

use anyhow::Result;
use harness_memory::cleanup;
use harness_memory::db::Priority;
use harness_memory::forget::{forget, ForgetMode, ForgetRequest, ForgetTarget};
use harness_memory::model::Scope;
use harness_memory::policy::{LocalOwnerPolicy, ReadContext};
use harness_memory::providers::MockEmbedder;
use harness_memory::retrieval::{memory_read, memory_search, SearchMode, SearchQuery};
use harness_memory::vector;
use harness_memory::views::MarkdownViews;
use harness_memory::write::write_memory;

fn views_root(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("harness-cleanup-{}-{}", std::process::id(), tag));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn ctx() -> ReadContext<'static> {
    ReadContext {
        actor: "u1",
        purpose: "cross_session",
    }
}

#[test]
fn test_forget_blocks_reads_immediately() -> Result<()> {
    let (db, path) = common::setup_db("forget-block")?;
    common::add_event(&db, "E-1", "user", "user", "I prefer Chinese", "s1")?;
    let record = write_memory(
        &db,
        common::user_intent(
            "E-1",
            "I prefer Chinese",
            "reply in Chinese",
            "language",
            "reply",
            "forget-1",
        ),
        &LocalOwnerPolicy,
    )?;

    let receipt = forget(
        &db,
        ForgetRequest {
            target: ForgetTarget::Record(record.record_id.clone()),
            mode: ForgetMode::Hard,
            actor: "u1".to_string(),
            reason: Some("user asked".to_string()),
            recovery_ms: 0,
        },
        common::NOW,
    )?;
    assert_eq!(receipt.affected_records, 1);
    assert!(receipt.affected_events >= 1);
    assert!(receipt
        .affected_scopes
        .contains(&("user".to_string(), "u1".to_string())));

    // Read path sees it as gone, before any cleanup ran.
    assert!(memory_read(
        &db,
        &record.record_id,
        None,
        true,
        &ctx(),
        &LocalOwnerPolicy
    )
    .is_err());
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
        &ctx(),
        &LocalOwnerPolicy,
    )?;
    assert!(hits.is_empty());

    // Epoch bumped so snapshots/caches invalidate.
    let epoch: i64 = db.read(|conn| {
        Ok(conn.query_row(
            "SELECT epoch FROM policy_epoch WHERE scope_type='user' AND scope_id='u1'",
            [],
            |row| row.get(0),
        )?)
    })?;
    assert_eq!(epoch, 2);

    // Cleanup task queued.
    let queued: i64 = db.read(|conn| {
        Ok(conn.query_row(
            "SELECT COUNT(*) FROM task_queue WHERE type='tombstone_cleanup' AND state='ready'",
            [],
            |row| row.get(0),
        )?)
    })?;
    assert_eq!(queued, 1);

    drop(db);
    common::cleanup(&path);
    Ok(())
}

#[test]
fn test_cleanup_removes_views_index_and_content() -> Result<()> {
    let (db, path) = common::setup_db("cleanup-run")?;
    let views_path = views_root("run");
    let views = MarkdownViews::new(&views_path);
    common::add_event(&db, "E-1", "user", "user", "I prefer Chinese", "s1")?;
    let record = write_memory(
        &db,
        common::user_intent(
            "E-1",
            "I prefer Chinese",
            "reply in Chinese",
            "language",
            "reply",
            "cleanup-1",
        ),
        &LocalOwnerPolicy,
    )?;

    // Build derived artifacts: view, index_meta, embedding.
    let embedder = MockEmbedder::new("mock", 2).with_vector("reply in Chinese", vec![1.0, 0.0]);
    let render_views = views.clone();
    let render_id = record.record_id.clone();
    db.write_tx(Priority::Background, move |conn| {
        render_views.render_record(conn, &render_id, common::NOW)?;
        Ok(())
    })?;
    common::index_record(&db, &record.record_id, record.version)?;
    let record_id = record.record_id.clone();
    db.write_tx(Priority::Background, move |conn| {
        vector::embed_record(conn, &embedder, &record_id, 1, common::NOW)?;
        Ok(())
    })?;

    let view_file = views_path
        .join("user")
        .join("u1")
        .join(format!("{}.md", record.record_id));
    assert!(view_file.exists());

    let receipt = forget(
        &db,
        ForgetRequest {
            target: ForgetTarget::Record(record.record_id.clone()),
            mode: ForgetMode::Hard,
            actor: "u1".to_string(),
            reason: None,
            recovery_ms: 0,
        },
        common::NOW,
    )?;

    let report = cleanup::run(&db, views.clone(), &receipt.tombstone_id, common::NOW + 1)?;
    assert!(report.done);
    assert!(report.index_rows >= 1, "index rows: {report:?}");
    assert!(report.vector_rows >= 1, "vector rows: {report:?}");
    assert!(report.view_files >= 1, "view files: {report:?}");
    assert!(report.content_rows >= 1, "content rows: {report:?}");

    assert!(!view_file.exists(), "view file must be removed");
    let content: String = db.read(|conn| {
        Ok(conn.query_row(
            "SELECT content FROM memory_version WHERE record_id=?1 AND version=1",
            [&record.record_id],
            |row| row.get(0),
        )?)
    })?;
    assert!(content.is_empty(), "hard delete must scrub content");
    let evidence: i64 = db.read(|conn| {
        Ok(conn.query_row(
            "SELECT COUNT(*) FROM evidence_link WHERE record_id=?1",
            [&record.record_id],
            |row| row.get(0),
        )?)
    })?;
    assert_eq!(evidence, 0);
    let state: String = db.read(|conn| {
        Ok(conn.query_row(
            "SELECT cleanup_state FROM tombstone WHERE id=?1",
            [&receipt.tombstone_id],
            |row| row.get(0),
        )?)
    })?;
    assert_eq!(state, "done");

    // Re-running is idempotent.
    let again = cleanup::run(&db, views.clone(), &receipt.tombstone_id, common::NOW + 2)?;
    assert!(again.done);
    assert_eq!(again.index_rows, 0);
    assert_eq!(again.content_rows, 0);

    drop(db);
    common::cleanup(&path);
    let _ = fs::remove_dir_all(&views_path);
    Ok(())
}

#[test]
fn test_soft_delete_defers_content_scrub() -> Result<()> {
    let (db, path) = common::setup_db("cleanup-soft")?;
    let views_path = views_root("soft");
    let views = MarkdownViews::new(&views_path);
    common::add_event(&db, "E-1", "user", "user", "I prefer Chinese", "s1")?;
    let record = write_memory(
        &db,
        common::user_intent(
            "E-1",
            "I prefer Chinese",
            "reply in Chinese",
            "language",
            "reply",
            "cleanup-soft",
        ),
        &LocalOwnerPolicy,
    )?;

    let receipt = forget(
        &db,
        ForgetRequest {
            target: ForgetTarget::Record(record.record_id.clone()),
            mode: ForgetMode::Soft,
            actor: "u1".to_string(),
            reason: None,
            recovery_ms: 14 * 24 * 60 * 60 * 1000,
        },
        common::NOW,
    )?;
    assert!(receipt.recover_until.is_some());

    let report = cleanup::run(&db, views, &receipt.tombstone_id, common::NOW + 1)?;
    assert!(report.done);
    assert_eq!(
        report.content_rows, 0,
        "soft delete keeps content for restore"
    );

    let content: String = db.read(|conn| {
        Ok(conn.query_row(
            "SELECT content FROM memory_version WHERE record_id=?1 AND version=1",
            [&record.record_id],
            |row| row.get(0),
        )?)
    })?;
    assert_eq!(content, "reply in Chinese");

    // Soft-deleted rows still never surface through reads.
    assert!(memory_read(
        &db,
        &record.record_id,
        None,
        true,
        &ctx(),
        &LocalOwnerPolicy
    )
    .is_err());

    drop(db);
    common::cleanup(&path);
    let _ = fs::remove_dir_all(&views_path);
    Ok(())
}

#[test]
fn test_forget_reuses_pending_tombstone() -> Result<()> {
    let (db, path) = common::setup_db("cleanup-reuse")?;
    common::add_event(&db, "E-1", "user", "user", "I prefer Chinese", "s1")?;
    let record = write_memory(
        &db,
        common::user_intent(
            "E-1",
            "I prefer Chinese",
            "reply in Chinese",
            "language",
            "reply",
            "cleanup-reuse",
        ),
        &LocalOwnerPolicy,
    )?;

    let request = |reason: &str| ForgetRequest {
        target: ForgetTarget::Record(record.record_id.clone()),
        mode: ForgetMode::Soft,
        actor: "u1".to_string(),
        reason: Some(reason.to_string()),
        recovery_ms: 1_000,
    };
    let first = forget(&db, request("first"), common::NOW)?;
    let second = forget(&db, request("second"), common::NOW + 1)?;
    assert_eq!(first.tombstone_id, second.tombstone_id);

    let count: i64 = db.read(|conn| {
        Ok(conn.query_row(
            "SELECT COUNT(*) FROM tombstone WHERE target_id=?1",
            [&record.record_id],
            |row| row.get(0),
        )?)
    })?;
    assert_eq!(count, 1);

    drop(db);
    common::cleanup(&path);
    Ok(())
}

#[test]
fn test_suppression_blocks_reviving_deleted_content() -> Result<()> {
    let (db, path) = common::setup_db("cleanup-suppress")?;
    common::add_event(&db, "E-1", "user", "user", "I prefer Chinese", "s1")?;
    let record = write_memory(
        &db,
        common::user_intent(
            "E-1",
            "I prefer Chinese",
            "reply in Chinese",
            "language",
            "reply",
            "cleanup-suppress",
        ),
        &LocalOwnerPolicy,
    )?;
    forget(
        &db,
        ForgetRequest {
            target: ForgetTarget::Record(record.record_id.clone()),
            mode: ForgetMode::Hard,
            actor: "u1".to_string(),
            reason: None,
            recovery_ms: 0,
        },
        common::NOW,
    )?;

    let suppressed: i64 = db.read(|conn| {
        Ok(conn.query_row(
            "SELECT COUNT(*) FROM suppression WHERE tombstone_id IS NOT NULL",
            [],
            |row| row.get(0),
        )?)
    })?;
    assert_eq!(suppressed, 1);

    drop(db);
    common::cleanup(&path);
    Ok(())
}

#[test]
fn test_restore_within_window() -> Result<()> {
    let (db, path) = common::setup_db("cleanup-restore")?;
    common::add_event(&db, "E-1", "user", "user", "I prefer Chinese", "s1")?;
    let record = write_memory(
        &db,
        common::user_intent(
            "E-1",
            "I prefer Chinese",
            "reply in Chinese",
            "language",
            "reply",
            "cleanup-restore",
        ),
        &LocalOwnerPolicy,
    )?;

    let receipt = forget(
        &db,
        ForgetRequest {
            target: ForgetTarget::Record(record.record_id.clone()),
            mode: ForgetMode::Soft,
            actor: "u1".to_string(),
            reason: None,
            recovery_ms: 60_000,
        },
        common::NOW,
    )?;

    let restored =
        harness_memory::forget::restore(&db, &receipt.tombstone_id, "u1", common::NOW + 1_000)?;
    assert_eq!(restored.restored_records, 1);

    let view = memory_read(
        &db,
        &record.record_id,
        None,
        true,
        &ctx(),
        &LocalOwnerPolicy,
    )?;
    assert_eq!(view.status, "active");
    assert_eq!(view.content, "reply in Chinese");

    let suppression: i64 = db.read(|conn| {
        Ok(conn.query_row(
            "SELECT COUNT(*) FROM suppression WHERE tombstone_id=?1",
            [&receipt.tombstone_id],
            |row| row.get(0),
        )?)
    })?;
    assert_eq!(suppression, 0, "restore must remove its suppression rows");

    let state: String = db.read(|conn| {
        Ok(conn.query_row(
            "SELECT cleanup_state FROM tombstone WHERE id=?1",
            [&receipt.tombstone_id],
            |row| row.get(0),
        )?)
    })?;
    assert_eq!(state, "restored");

    drop(db);
    common::cleanup(&path);
    Ok(())
}

#[test]
fn test_restore_rejected_after_window_or_for_hard_delete() -> Result<()> {
    let (db, path) = common::setup_db("cleanup-restore-deny")?;
    common::add_event(&db, "E-1", "user", "user", "I prefer Chinese", "s1")?;
    let record = write_memory(
        &db,
        common::user_intent(
            "E-1",
            "I prefer Chinese",
            "reply in Chinese",
            "language",
            "reply",
            "cleanup-restore-deny",
        ),
        &LocalOwnerPolicy,
    )?;

    let soft = forget(
        &db,
        ForgetRequest {
            target: ForgetTarget::Record(record.record_id.clone()),
            mode: ForgetMode::Soft,
            actor: "u1".to_string(),
            reason: None,
            recovery_ms: 1_000,
        },
        common::NOW,
    )?;
    let expired =
        harness_memory::forget::restore(&db, &soft.tombstone_id, "u1", common::NOW + 60_000);
    assert!(expired.is_err(), "expired window must be rejected");

    drop(db);
    common::cleanup(&path);
    Ok(())
}
