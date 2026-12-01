//! Embedding provider + portable vector fallback test.

mod common;

use anyhow::Result;
use harness_memory::db::Priority;
use harness_memory::model::Scope;
use harness_memory::policy::LocalOwnerPolicy;
use harness_memory::providers::MockEmbedder;
use harness_memory::vector;
use harness_memory::write::write_memory;

#[test]
fn test_mock_embedder_updates_vector_fallback() -> Result<()> {
    let (db, path) = common::setup_db("embedding")?;
    common::add_event(&db, "E-1", "user", "user", "I prefer Chinese replies", "s1")?;
    let record = write_memory(
        &db,
        common::user_intent(
            "E-1",
            "I prefer Chinese replies",
            "reply in Chinese",
            "language",
            "reply",
            "idem-embedding",
        ),
        &LocalOwnerPolicy,
    )?;

    let embedder =
        MockEmbedder::new("mock-embed", 2).with_vector("reply in Chinese", vec![1.0, 0.0]);
    let record_id = record.record_id.clone();
    db.write_tx(Priority::Background, move |conn| {
        vector::embed_record(conn, &embedder, &record_id, 1, common::NOW)?;
        Ok(())
    })?;

    let hits = db.read(|conn| vector::search(conn, &[0.9, 0.1], &[Scope::user("u1")], 5))?;
    assert_eq!(
        hits.first().map(|hit| hit.0.as_str()),
        Some(record.record_id.as_str())
    );

    drop(db);
    common::cleanup(&path);
    Ok(())
}

#[test]
fn test_fallback_index_delegates_to_portable_search() -> Result<()> {
    let (db, path) = common::setup_db("vector-fallback")?;
    let hits = db.read(|conn| {
        use harness_memory::vector::{FallbackIndex, VectorIndex};
        assert_eq!(FallbackIndex.name(), "fallback");
        FallbackIndex.search(conn, &[1.0, 0.0], &[Scope::user("u1")], 5)
    })?;
    assert!(hits.is_empty());
    drop(db);
    common::cleanup(&path);
    Ok(())
}

#[test]
fn test_sqlite_vec_available_detects_absent_table() -> Result<()> {
    let (db, path) = common::setup_db("vector-native")?;
    let available =
        db.read(|conn| harness_memory::vector::SqliteVecIndex::available(conn, "memory_vec"))?;
    assert!(!available, "fixture must not contain memory_vec");
    drop(db);
    common::cleanup(&path);
    Ok(())
}

#[test]
fn test_sqlite_vec_rejects_wrong_dimension() -> Result<()> {
    let (db, path) = common::setup_db("vector-dim")?;
    let index = harness_memory::vector::SqliteVecIndex::new("memory_vec", 4);
    let result = db.write_tx(Priority::Background, move |conn| {
        use harness_memory::vector::VectorIndex;
        index.upsert(conn, 1, &[1.0, 0.0])
    });
    assert!(result.is_err(), "dimension mismatch must be rejected");
    drop(db);
    common::cleanup(&path);
    Ok(())
}

#[test]
fn test_sqlite_vec_search_without_extension_errors() -> Result<()> {
    let (db, path) = common::setup_db("vector-missing")?;
    let index = harness_memory::vector::SqliteVecIndex::new("memory_vec", 2);
    let result = db.read(|conn| {
        use harness_memory::vector::VectorIndex;
        index.search(conn, &[1.0, 0.0], &[Scope::user("u1")], 5)
    });
    assert!(result.is_err(), "absent vec0 table must surface an error");
    drop(db);
    common::cleanup(&path);
    Ok(())
}
