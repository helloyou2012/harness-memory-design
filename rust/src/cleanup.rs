//! Tombstone cleanup: derived artifacts first, content last.
//!
//! Phase order follows design 9.6.3: index/vectors → markdown views → caches →
//! derived data → content → minimal audit. Each phase is idempotent and the
//! progress is persisted in `tombstone.cleanup_progress`, so an interrupted run
//! resumes where it stopped.

use rusqlite::{params, Connection, OptionalExtension};
use serde_json::json;

use crate::db::{MemoryDb, Priority};
use crate::error::{MemoryError, Result};
use crate::views::MarkdownViews;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanupReport {
    pub tombstone_id: String,
    pub index_rows: usize,
    pub vector_rows: usize,
    pub view_files: usize,
    pub scope_snapshots: usize,
    pub content_rows: usize,
    pub done: bool,
}

#[derive(Debug, Clone)]
struct TombstoneRow {
    target_type: String,
    target_id: String,
    mode: String,
    cleanup_state: String,
}

/// Run (or resume) cleanup for one tombstone.
pub fn run(
    db: &MemoryDb,
    views: MarkdownViews,
    tombstone_id: &str,
    now_ms: i64,
) -> Result<CleanupReport> {
    let tombstone_id = tombstone_id.to_string();
    db.write_tx(Priority::Background, move |conn| {
        let row: Option<TombstoneRow> = conn
            .query_row(
                "SELECT target_type, target_id, mode, cleanup_state FROM tombstone WHERE id = ?1",
                params![tombstone_id],
                |row| {
                    Ok(TombstoneRow {
                        target_type: row.get(0)?,
                        target_id: row.get(1)?,
                        mode: row.get(2)?,
                        cleanup_state: row.get(3)?,
                    })
                },
            )
            .optional()?;
        let Some(row) = row else {
            return Err(MemoryError::NotFound);
        };
        if row.cleanup_state == "done" || row.cleanup_state == "restored" {
            return Ok(CleanupReport {
                tombstone_id,
                index_rows: 0,
                vector_rows: 0,
                view_files: 0,
                scope_snapshots: 0,
                content_rows: 0,
                done: true,
            });
        }

        conn.execute(
            "UPDATE tombstone SET cleanup_state='running' WHERE id=?1",
            params![tombstone_id],
        )?;

        let records = affected_records(conn, &row.target_type, &row.target_id)?;
        let scopes = affected_scopes(conn, &records)?;

        let mut index_rows = 0;
        let mut vector_rows = 0;
        for record_id in &records {
            index_rows += delete_index_rows(conn, record_id)?;
            vector_rows += delete_embeddings(conn, record_id)?;
        }

        let mut view_files = 0;
        for record_id in &records {
            if views.remove_record(conn, record_id)? {
                view_files += 1;
            }
        }

        let mut scope_snapshots = 0;
        for (scope_type, scope_id) in &scopes {
            if views
                .refresh_scope_snapshot(conn, scope_type, scope_id, 2_000, now_ms)
                .is_ok()
            {
                scope_snapshots += 1;
            }
        }

        let content_rows = if row.mode == "hard" {
            scrub_contents(conn, &records)?
        } else {
            0
        };

        conn.execute(
            "UPDATE tombstone SET cleanup_state='done', cleanup_progress=?1 WHERE id=?2",
            params![
                json!({
                    "index_rows": index_rows,
                    "vector_rows": vector_rows,
                    "view_files": view_files,
                    "scope_snapshots": scope_snapshots,
                    "content_rows": content_rows,
                    "finished_at": now_ms
                })
                .to_string(),
                tombstone_id
            ],
        )?;

        crate::metrics::bump(conn, "cleanup", 1, now_ms).ok();

        Ok(CleanupReport {
            tombstone_id,
            index_rows,
            vector_rows,
            view_files,
            scope_snapshots,
            content_rows,
            done: true,
        })
    })
}

fn affected_records(conn: &Connection, target_type: &str, target_id: &str) -> Result<Vec<String>> {
    let ids: Vec<String> = match target_type {
        "record" => conn
            .prepare("SELECT id FROM memory_record WHERE id = ?1")?
            .query_map(params![target_id], |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?,
        "raw_event" => conn
            .prepare("SELECT DISTINCT record_id FROM evidence_link WHERE raw_event_id = ?1")?
            .query_map(params![target_id], |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?,
        "session" => conn
            .prepare(
                "SELECT DISTINCT e.record_id FROM evidence_link e \
                 JOIN raw_event re ON re.id = e.raw_event_id WHERE re.session_id = ?1",
            )?
            .query_map(params![target_id], |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?,
        "scope" => {
            let (scope_type, scope_id) = target_id.split_once(':').ok_or_else(|| {
                MemoryError::InvalidIntent("scope id must be type:id".to_string())
            })?;
            conn.prepare("SELECT id FROM memory_record WHERE scope_type = ?1 AND scope_id = ?2")?
                .query_map(params![scope_type, scope_id], |row| row.get(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        }
        "user" => conn
            .prepare("SELECT id FROM memory_record WHERE scope_type='user' AND scope_id = ?1")?
            .query_map(params![target_id], |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?,
        _ => Vec::new(),
    };
    Ok(ids)
}

fn affected_scopes(conn: &Connection, records: &[String]) -> Result<Vec<(String, String)>> {
    let mut out = Vec::new();
    for record_id in records {
        let scope: Option<(String, String)> = conn
            .query_row(
                "SELECT scope_type, scope_id FROM memory_record WHERE id = ?1",
                params![record_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        if let Some(scope) = scope {
            if !out.contains(&scope) {
                out.push(scope);
            }
        }
    }
    Ok(out)
}

fn delete_index_rows(conn: &Connection, record_id: &str) -> Result<usize> {
    let fts = crate::index::fts_available(conn).unwrap_or(false);
    let rowids: Vec<i64> = conn
        .prepare("SELECT rowid FROM index_meta WHERE record_id = ?1")?
        .query_map(params![record_id], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for rowid in &rowids {
        if fts {
            conn.execute("DELETE FROM memory_fts WHERE rowid = ?1", params![rowid])?;
        }
        delete_vec_row(conn, *rowid)?;
    }
    let deleted = conn.execute(
        "DELETE FROM index_meta WHERE record_id = ?1",
        params![record_id],
    )?;
    Ok(deleted)
}

fn delete_vec_row(conn: &Connection, rowid: i64) -> Result<()> {
    use crate::vector::{SqliteVecIndex, VectorIndex};
    if SqliteVecIndex::available(conn, "memory_vec")? {
        let index = SqliteVecIndex::new("memory_vec", 0);
        let _ = index.delete(conn, rowid);
    }
    Ok(())
}

fn delete_embeddings(conn: &Connection, record_id: &str) -> Result<usize> {
    let exists: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='memory_embedding'",
        [],
        |row| row.get(0),
    )?;
    if exists == 0 {
        return Ok(0);
    }
    Ok(conn.execute(
        "DELETE FROM memory_embedding WHERE record_id = ?1",
        params![record_id],
    )?)
}

fn scrub_contents(conn: &Connection, records: &[String]) -> Result<usize> {
    let mut total = 0;
    for record_id in records {
        total += conn.execute(
            "UPDATE memory_version SET content = '', summary = NULL \
             WHERE record_id = ?1",
            params![record_id],
        )?;
        conn.execute(
            "DELETE FROM evidence_link WHERE record_id = ?1",
            params![record_id],
        )?;
    }
    Ok(total)
}
