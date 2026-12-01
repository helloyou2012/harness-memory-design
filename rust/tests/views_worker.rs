//! Markdown/snapshot worker tests.

mod common;

use std::fs;
use std::path::PathBuf;

use anyhow::Result;
use harness_memory::db::MemoryDb;
use harness_memory::policy::LocalOwnerPolicy;
use harness_memory::util::now_ms;
use harness_memory::views::MarkdownViews;
use harness_memory::worker;
use harness_memory::write::write_memory;

fn count(db: &MemoryDb, sql: &str) -> Result<i64> {
    Ok(db.read(|conn| Ok(conn.query_row(sql, [], |row| row.get(0))?))?)
}

fn views_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("harness-views-{}-{}", std::process::id(), tag));
    fs::create_dir_all(&dir).expect("create views dir");
    dir
}

#[test]
fn test_worker_renders_record_and_snapshot() -> Result<()> {
    let (db, path) = common::setup_db("views")?;
    let views_root = views_dir("render");
    common::add_event(&db, "E-1", "user", "user", "I prefer Chinese replies", "s1")?;

    let record = write_memory(
        &db,
        common::user_intent(
            "E-1",
            "I prefer Chinese replies",
            "reply in Chinese",
            "language",
            "reply",
            "idem-views",
        ),
        &LocalOwnerPolicy,
    )?;

    let views = MarkdownViews::new(&views_root);
    let processed = worker::process_all_with_views(
        &db,
        "worker-views",
        now_ms(),
        60_000,
        100,
        Some(views.clone()),
    )?;
    assert!(processed > 0);
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM task_queue WHERE state IN ('ready','leased')"
        )?,
        0
    );

    let record_file = views_root
        .join("user")
        .join("u1")
        .join(format!("{}.md", record.record_id));
    assert!(record_file.exists(), "missing {}", record_file.display());
    let record_text = fs::read_to_string(&record_file)?;
    assert!(record_text.contains(&record.record_id));
    assert!(record_text.contains("reply in Chinese"));
    assert!(record_text.contains("generated_by: harness-memory"));

    let snapshot_file = views_root.join("user").join("u1").join("core.md");
    assert!(
        snapshot_file.exists(),
        "missing {}",
        snapshot_file.display()
    );
    let snapshot_text = fs::read_to_string(&snapshot_file)?;
    assert!(snapshot_text.contains("<memory_core"));
    assert!(snapshot_text.contains(&record.record_id));

    drop(db);
    common::cleanup(&path);
    let _ = fs::remove_dir_all(&views_root);
    Ok(())
}
