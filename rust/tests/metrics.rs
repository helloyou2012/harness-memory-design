//! Daily metrics: write/search/read/forget counters and snapshot shape.

mod common;

use anyhow::Result;
use harness_memory::db::Priority;
use harness_memory::forget::{forget, ForgetMode, ForgetRequest, ForgetTarget};
use harness_memory::metrics;
use harness_memory::policy::LocalOwnerPolicy;
use harness_memory::write::write_memory;

fn value(db: &harness_memory::db::MemoryDb, metric: &str) -> Result<i64> {
    Ok(db.read(|conn| {
        Ok(conn
            .query_row(
                "SELECT COALESCE(SUM(value), 0) FROM metrics_daily WHERE metric = ?1",
                [metric],
                |row| row.get(0),
            )
            .unwrap_or(0))
    })?)
}

#[test]
fn test_write_and_forget_counters() -> Result<()> {
    let (db, path) = common::setup_db("metrics")?;
    common::add_event(&db, "E-1", "user", "user", "I prefer Chinese", "s1")?;
    let record = write_memory(
        &db,
        common::user_intent(
            "E-1",
            "I prefer Chinese",
            "reply in Chinese",
            "language",
            "reply",
            "metrics-1",
        ),
        &LocalOwnerPolicy,
    )?;
    assert_eq!(value(&db, "write_ok")?, 1, "active write counted");

    // Inferred writes land as candidates under their own counter.
    common::add_event(&db, "E-2", "assistant", "assistant", "maybe Chinese", "s1")?;
    let mut inferred = common::user_intent(
        "E-2",
        "maybe Chinese",
        "probably Chinese",
        "language",
        "guess",
        "metrics-2",
    );
    inferred.provenance = harness_memory::model::Provenance::ModelInferred;
    inferred.source_trust = harness_memory::model::SourceTrust::Assistant;
    write_memory(&db, inferred, &LocalOwnerPolicy)?;
    assert_eq!(value(&db, "write_candidate")?, 1);

    forget(
        &db,
        ForgetRequest {
            target: ForgetTarget::Record(record.record_id.clone()),
            mode: ForgetMode::Hard,
            actor: "u1".to_string(),
            reason: None,
            recovery_ms: 0,
        },
        harness_memory::util::now_ms(),
    )?;
    assert_eq!(value(&db, "forget")?, 1);

    let snapshot = db.read(|conn| metrics::snapshot(conn, 7, harness_memory::util::now_ms()))?;
    assert_eq!(snapshot.len(), 1, "all counters share one UTC day");
    assert_eq!(snapshot[0].values.get("write_ok"), Some(&1));
    assert_eq!(snapshot[0].values.get("forget"), Some(&1));

    drop(db);
    common::cleanup(&path);
    Ok(())
}

#[test]
fn test_counter_increments_are_additive_and_day_scoped() -> Result<()> {
    let (db, path) = common::setup_db("metrics-add")?;
    db.write_tx(Priority::Background, |conn| {
        metrics::bump(conn, "search", 2, common::NOW)?;
        metrics::bump(conn, "search", 3, common::NOW)?;
        metrics::bump(conn, "search", 5, common::NOW + 86_400_000)?;
        Ok(())
    })?;
    assert_eq!(value(&db, "search")?, 10);

    let snapshot = db.read(|conn| metrics::snapshot(conn, 7, common::NOW + 86_400_000))?;
    assert_eq!(snapshot.len(), 2);
    assert_eq!(snapshot[0].values.get("search"), Some(&5));
    assert_eq!(snapshot[1].values.get("search"), Some(&5));

    drop(db);
    common::cleanup(&path);
    Ok(())
}
