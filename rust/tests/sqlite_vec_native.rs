//! Opt-in native sqlite-vec test.
//!
//! Runs only when `HARNESS_SQLITE_VEC_PATH` points at the loadable extension
//! (e.g. `vec0.dylib` / `vec0.so`). Without it the test is a no-op so the
//! default suite stays dependency-free.

use std::env;

use anyhow::Result;
use harness_memory::db::Priority;
use harness_memory::model::Scope;
use harness_memory::policy::LocalOwnerPolicy;
use harness_memory::vector::{SqliteVecIndex, VectorIndex};
use harness_memory::write::write_memory;
use rusqlite::Connection;

mod common;

#[test]
fn test_native_vec0_knn_when_extension_available() -> Result<()> {
    let Some(path) = env::var_os("HARNESS_SQLITE_VEC_PATH") else {
        eprintln!("skipped: HARNESS_SQLITE_VEC_PATH not set");
        return Ok(());
    };
    let extension = std::path::PathBuf::from(path);

    let (db, db_path) = common::setup_db("native-vec")?;
    common::add_event(&db, "E-1", "user", "user", "I prefer Chinese replies", "s1")?;
    let record = write_memory(
        &db,
        common::user_intent(
            "E-1",
            "I prefer Chinese replies",
            "reply in Chinese",
            "language",
            "reply",
            "native-vec-1",
        ),
        &LocalOwnerPolicy,
    )?;

    // Load vec0 on a dedicated connection and build the vec table.
    let conn = Connection::open(db.path())?;
    unsafe {
        conn.load_extension_enable()?;
        conn.load_extension(&extension, None)?;
    }
    let index = SqliteVecIndex::new("memory_vec", 4);
    index.create_table(&conn)?;
    assert!(SqliteVecIndex::available(&conn, "memory_vec")?);

    // Register an index_meta row for this record so the JOIN resolves.
    let record_id = record.record_id.clone();
    db.write_tx(Priority::Background, move |conn| {
        conn.execute(
            "INSERT INTO index_meta(rowid, record_id, version, scope_type, scope_id, indexed_at) \
             VALUES (1, ?1, 1, 'user', 'u1', ?2)",
            rusqlite::params![record_id, common::NOW],
        )?;
        Ok(())
    })?;

    index.upsert(&conn, 1, &[1.0, 0.0, 0.0, 0.0])?;
    let hits = index.search(&conn, &[1.0, 0.0, 0.0, 0.0], &[Scope::user("u1")], 5)?;
    assert_eq!(
        hits.first().map(|hit| hit.0.as_str()),
        Some(record.record_id.as_str()),
        "native KNN must find the indexed record"
    );

    // Deletion through the index removes the row.
    index.delete(&conn, 1)?;
    let after = index.search(&conn, &[1.0, 0.0, 0.0, 0.0], &[Scope::user("u1")], 5)?;
    assert!(after.is_empty());

    drop(conn);
    drop(db);
    common::cleanup(&db_path);
    Ok(())
}
