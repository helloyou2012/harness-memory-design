//! Portable vector fallback.
//!
//! Production can use sqlite-vec (`memory_vec`); this module keeps a plain
//! `memory_embedding` table so the vector route is testable and usable when the
//! extension is unavailable. Cosine similarity is computed in Rust over the
//! scoped candidate set.

use rusqlite::{params, params_from_iter, Connection};

use crate::error::Result;
use crate::model::Scope;
use crate::providers::embedding::Embedder;

pub fn ensure_table(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS memory_embedding (\
           record_id TEXT NOT NULL,\
           version INTEGER NOT NULL,\
           model TEXT NOT NULL,\
           dim INTEGER NOT NULL,\
           vector BLOB NOT NULL,\
           updated_at INTEGER NOT NULL,\
           PRIMARY KEY (record_id, version, model)\
         );\
         CREATE INDEX IF NOT EXISTS idx_embedding_record ON memory_embedding(record_id);",
    )?;
    Ok(())
}

pub fn put(
    conn: &Connection,
    record_id: &str,
    version: i64,
    model: &str,
    vector: &[f32],
    now_ms: i64,
) -> Result<()> {
    ensure_table(conn)?;
    let blob = encode(vector);
    conn.execute(
        "INSERT OR REPLACE INTO memory_embedding \
         (record_id, version, model, dim, vector, updated_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![record_id, version, model, vector.len() as i64, blob, now_ms],
    )?;
    Ok(())
}

/// Embed one current version and store it in the portable fallback table.
pub fn embed_record(
    conn: &Connection,
    embedder: &dyn Embedder,
    record_id: &str,
    version: i64,
    now_ms: i64,
) -> Result<()> {
    let content: String = conn.query_row(
        "SELECT content FROM memory_version WHERE record_id = ?1 AND version = ?2",
        params![record_id, version],
        |row| row.get(0),
    )?;
    let vectors = embedder.embed(&[content])?;
    let vector = vectors.into_iter().next().ok_or_else(|| {
        crate::error::MemoryError::Other("embedder returned no vector".to_string())
    })?;
    put(
        conn,
        record_id,
        version,
        embedder.model_id(),
        &vector,
        now_ms,
    )
}

pub fn search(
    conn: &Connection,
    query: &[f32],
    scopes: &[Scope],
    limit: usize,
) -> Result<Vec<(String, i64, f32)>> {
    if query.is_empty() || !table_exists(conn)? {
        return Ok(Vec::new());
    }

    let placeholders = scopes.iter().map(|_| "(?,?)").collect::<Vec<_>>().join(",");
    let sql = format!(
        "SELECT e.record_id, e.version, e.vector \
         FROM memory_embedding e \
         JOIN memory_record r ON r.id = e.record_id \
         JOIN memory_version v ON v.record_id = r.id AND v.version = r.current_version \
         WHERE e.version = r.current_version \
           AND r.status IN ('active','candidate','disputed') \
           AND (r.scope_type, r.scope_id) IN (VALUES {placeholders})"
    );
    let mut params_vec = Vec::with_capacity(scopes.len() * 2);
    for scope in scopes {
        params_vec.push(scope.scope_type.clone());
        params_vec.push(scope.scope_id.clone());
    }

    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt
        .query_map(params_from_iter(params_vec), |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, Vec<u8>>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    let mut scored: Vec<(String, i64, f32)> = rows
        .into_iter()
        .filter_map(|(record_id, version, blob)| {
            let vector = decode(&blob);
            if vector.len() != query.len() {
                return None;
            }
            Some((record_id, version, cosine(query, &vector)))
        })
        .collect();
    scored.sort_by(|left, right| {
        right
            .2
            .partial_cmp(&left.2)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    scored.truncate(limit);
    Ok(scored)
}

fn table_exists(conn: &Connection) -> Result<bool> {
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='memory_embedding'",
        [],
        |row| row.get(0),
    )?;
    Ok(count > 0)
}

pub fn cosine(left: &[f32], right: &[f32]) -> f32 {
    let mut dot = 0.0;
    let mut left_norm = 0.0;
    let mut right_norm = 0.0;
    for (l, r) in left.iter().zip(right.iter()) {
        dot += l * r;
        left_norm += l * l;
        right_norm += r * r;
    }
    if left_norm == 0.0 || right_norm == 0.0 {
        return 0.0;
    }
    dot / (left_norm.sqrt() * right_norm.sqrt())
}

fn encode(vector: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(vector.len() * 4);
    for value in vector {
        out.extend_from_slice(&value.to_le_bytes());
    }
    out
}

fn decode(blob: &[u8]) -> Vec<f32> {
    blob.chunks_exact(4)
        .map(|chunk| f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]))
        .collect()
}

/// A vector backend. `FallbackIndex` is always available; `SqliteVecIndex`
/// requires the sqlite-vec extension to be loaded on every connection that
/// uses it (the writer thread and each pooled reader).
pub trait VectorIndex {
    fn name(&self) -> &'static str;
    fn upsert(&self, conn: &Connection, rowid: i64, vector: &[f32]) -> Result<()>;
    fn delete(&self, conn: &Connection, rowid: i64) -> Result<()>;
    fn search(
        &self,
        conn: &Connection,
        query: &[f32],
        scopes: &[Scope],
        limit: usize,
    ) -> Result<Vec<(String, i64, f32)>>;
}

pub struct FallbackIndex;

impl VectorIndex for FallbackIndex {
    fn name(&self) -> &'static str {
        "fallback"
    }

    fn upsert(&self, conn: &Connection, rowid: i64, vector: &[f32]) -> Result<()> {
        // The fallback table is keyed by (record_id, version); the portable
        // path writes through `put` instead, so this is a no-op rowid mirror.
        let _ = (conn, rowid, vector);
        Ok(())
    }

    fn delete(&self, conn: &Connection, rowid: i64) -> Result<()> {
        let _ = (conn, rowid);
        Ok(())
    }

    fn search(
        &self,
        conn: &Connection,
        query: &[f32],
        scopes: &[Scope],
        limit: usize,
    ) -> Result<Vec<(String, i64, f32)>> {
        search(conn, query, scopes, limit)
    }
}

/// Native sqlite-vec (`vec0`) backend.
///
/// The vec0 table is keyed by the same `rowid` as `index_meta`, so scope
/// filtering stays a JOIN on `index_meta` and the vector search stays a KNN
/// query inside the extension.
pub struct SqliteVecIndex {
    table: String,
    dim: usize,
}

impl SqliteVecIndex {
    pub fn new(table: &str, dim: usize) -> Self {
        Self {
            table: table.to_string(),
            dim,
        }
    }

    pub fn create_table(&self, conn: &Connection) -> Result<()> {
        conn.execute_batch(&format!(
            "CREATE VIRTUAL TABLE IF NOT EXISTS {} USING vec0(embedding float[{}]);",
            self.table, self.dim
        ))?;
        Ok(())
    }

    pub fn available(conn: &Connection, table: &str) -> Result<bool> {
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1",
            params![table],
            |row| row.get(0),
        )?;
        Ok(count > 0)
    }

    fn encode(&self, vector: &[f32]) -> String {
        let items: Vec<String> = vector.iter().map(|v| format!("{v}")).collect();
        format!("[{}]", items.join(","))
    }
}

impl VectorIndex for SqliteVecIndex {
    fn name(&self) -> &'static str {
        "sqlite-vec"
    }

    fn upsert(&self, conn: &Connection, rowid: i64, vector: &[f32]) -> Result<()> {
        if vector.len() != self.dim {
            return Err(crate::error::MemoryError::Other(format!(
                "vector dim {} != {}",
                vector.len(),
                self.dim
            )));
        }
        conn.execute(
            &format!("DELETE FROM {} WHERE rowid = ?1", self.table),
            params![rowid],
        )?;
        conn.execute(
            &format!(
                "INSERT INTO {}(rowid, embedding) VALUES (?1, ?2)",
                self.table
            ),
            params![rowid, self.encode(vector)],
        )?;
        Ok(())
    }

    fn delete(&self, conn: &Connection, rowid: i64) -> Result<()> {
        conn.execute(
            &format!("DELETE FROM {} WHERE rowid = ?1", self.table),
            params![rowid],
        )?;
        Ok(())
    }

    fn search(
        &self,
        conn: &Connection,
        query: &[f32],
        scopes: &[Scope],
        limit: usize,
    ) -> Result<Vec<(String, i64, f32)>> {
        if query.len() != self.dim || scopes.is_empty() {
            return Ok(Vec::new());
        }
        let placeholders = scopes.iter().map(|_| "(?,?)").collect::<Vec<_>>().join(",");
        let sql = format!(
            "SELECT m.record_id, m.version, v.distance \
             FROM {} v \
             JOIN index_meta m ON m.rowid = v.rowid \
             WHERE v.embedding MATCH ?1 AND k = ?2 \
               AND (m.scope_type, m.scope_id) IN (VALUES {placeholders}) \
             ORDER BY v.distance",
            self.table
        );
        let mut params_vec = vec![
            rusqlite::types::Value::Text(self.encode(query)),
            rusqlite::types::Value::Integer(limit as i64),
        ];
        for scope in scopes {
            params_vec.push(rusqlite::types::Value::Text(scope.scope_type.clone()));
            params_vec.push(rusqlite::types::Value::Text(scope.scope_id.clone()));
        }
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt
            .query_map(params_from_iter(params_vec), |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, f32>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }
}
