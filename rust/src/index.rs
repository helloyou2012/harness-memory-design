//! Index maintenance.
//!
//! Populates `index_meta`, `memory_fts` (when the FTS5 table exists), and the
//! native `memory_vec` table (when sqlite-vec is loaded and an embedding is
//! already stored in `memory_embedding` for this version).

use rusqlite::{params, Connection, OptionalExtension};

use crate::error::{MemoryError, Result};

pub fn fts_available(conn: &Connection) -> Result<bool> {
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='memory_fts'",
        [],
        |row| row.get(0),
    )?;
    Ok(count > 0)
}

pub fn upsert(conn: &Connection, record_id: &str, version: i64, now_ms: i64) -> Result<()> {
    let row: Option<(String, String, String, String, String)> = conn
        .query_row(
            "SELECT v.content, COALESCE(v.subject,''), COALESCE(v.attribute,''), \
                    r.scope_type, r.scope_id \
             FROM memory_version v \
             JOIN memory_record r ON r.id = v.record_id \
             WHERE v.record_id = ?1 AND v.version = ?2",
            params![record_id, version],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .optional()?;
    let (content, subject, attribute, scope_type, scope_id) = row.ok_or(MemoryError::NotFound)?;

    let fts = fts_available(conn)?;
    let old_rowids: Vec<i64> = {
        let mut stmt =
            conn.prepare("SELECT rowid FROM index_meta WHERE record_id = ?1 AND version <> ?2")?;
        let rows = stmt
            .query_map(params![record_id, version], |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows
    };
    for rowid in old_rowids {
        if fts {
            conn.execute("DELETE FROM memory_fts WHERE rowid = ?1", params![rowid])?;
        }
        delete_native_vector(conn, rowid)?;
        conn.execute("DELETE FROM index_meta WHERE rowid = ?1", params![rowid])?;
    }

    let existing: Option<i64> = conn
        .query_row(
            "SELECT rowid FROM index_meta WHERE record_id = ?1 AND version = ?2",
            params![record_id, version],
            |row| row.get(0),
        )
        .optional()?;

    let rowid = match existing {
        Some(rowid) => {
            conn.execute(
                "UPDATE index_meta SET scope_type=?1, scope_id=?2, indexed_at=?3 \
                 WHERE rowid=?4",
                params![scope_type, scope_id, now_ms, rowid],
            )?;
            rowid
        }
        None => {
            conn.execute(
                "INSERT INTO index_meta \
                 (record_id, version, scope_type, scope_id, indexed_at, embed_model, embed_version) \
                 VALUES (?1, ?2, ?3, ?4, ?5, NULL, NULL)",
                params![record_id, version, scope_type, scope_id, now_ms],
            )?;
            conn.last_insert_rowid()
        }
    };

    if fts {
        conn.execute("DELETE FROM memory_fts WHERE rowid = ?1", params![rowid])?;
        let sql = "INSERT INTO memory_fts(rowid, content, subject, attribute, tags) VALUES (?1, ?2, ?3, ?4, '')";
        let p = params![rowid, content, subject, attribute];
        let mut stmt = conn.prepare(sql)?;
        stmt.execute(p)?;
    }

    sync_native_vector(conn, rowid, record_id, version)?;

    Ok(())
}

/// Remove a row from the native vec0 table when it is available.
fn delete_native_vector(conn: &Connection, rowid: i64) -> Result<()> {
    use crate::vector::{SqliteVecIndex, VectorIndex};

    if SqliteVecIndex::available(conn, "memory_vec")? {
        let index = SqliteVecIndex::new("memory_vec", 0);
        let _ = index.delete(conn, rowid);
    }
    Ok(())
}

/// Mirror an existing portable embedding into the native vec0 table.
/// Missing vector table or missing embedding is a no-op, not an error.
fn sync_native_vector(conn: &Connection, rowid: i64, record_id: &str, version: i64) -> Result<()> {
    use crate::vector::{SqliteVecIndex, VectorIndex};

    let Some((dim, blob)) = load_embedding(conn, record_id, version)? else {
        return Ok(());
    };
    if !SqliteVecIndex::available(conn, "memory_vec")? {
        return Ok(());
    }
    let vector: Vec<f32> = blob
        .chunks_exact(4)
        .map(|chunk| f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]))
        .collect();
    if vector.len() as i64 != dim {
        return Ok(());
    }
    let index = SqliteVecIndex::new("memory_vec", vector.len());
    let _ = index.upsert(conn, rowid, &vector);
    Ok(())
}

fn load_embedding(
    conn: &Connection,
    record_id: &str,
    version: i64,
) -> Result<Option<(i64, Vec<u8>)>> {
    let exists: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='memory_embedding'",
        [],
        |row| row.get(0),
    )?;
    if exists == 0 {
        return Ok(None);
    }
    let row = conn
        .query_row(
            "SELECT dim, vector FROM memory_embedding \
             WHERE record_id = ?1 AND version = ?2 LIMIT 1",
            params![record_id, version],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    Ok(row)
}
