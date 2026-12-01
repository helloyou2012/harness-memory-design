//! Minimal retrieval: structured exact match, FTS5 (or LIKE fallback), recent
//! write supplemental recall, RRF fusion, and read-time finalization.

use std::collections::HashMap;

use rusqlite::types::Value;
use rusqlite::{params, params_from_iter, Connection, OptionalExtension};
use serde::Serialize;

use crate::db::MemoryDb;
use crate::error::{MemoryError, Result};
use crate::index;
use crate::model::{Kind, Scope};
use crate::policy::{Policy, ReadContext};
use crate::util::now_ms;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchMode {
    Current,
    History,
}

#[derive(Debug, Clone)]
pub struct SearchQuery {
    pub text: String,
    pub scopes: Vec<Scope>,
    pub subject: Option<String>,
    pub attribute: Option<String>,
    pub kinds: Vec<Kind>,
    pub as_of_valid: Option<i64>,
    pub as_of_tx: Option<i64>,
    pub vector: Option<Vec<f32>>,
    pub top_k: usize,
    pub mode: SearchMode,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SearchHit {
    pub record_id: String,
    pub version: i64,
    pub kind: String,
    pub summary: String,
    pub status: String,
    pub provenance: String,
    pub confidence: f64,
    pub score: f64,
    pub flags: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EvidenceRefView {
    pub event_id: String,
    pub span_start: i64,
    pub span_end: Option<i64>,
    pub quote_hash: Option<String>,
    pub independence_group: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EdgeView {
    pub dst: String,
    pub rel: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MemoryView {
    pub id: String,
    pub version: i64,
    pub kind: String,
    pub layer: String,
    pub scope_type: String,
    pub scope_id: String,
    pub content: String,
    pub summary: Option<String>,
    pub condition_json: Option<String>,
    pub status: String,
    pub provenance: String,
    pub source_trust: String,
    pub confidence: f64,
    pub valid_from: Option<i64>,
    pub valid_to: Option<i64>,
    pub supersedes: Option<String>,
    pub evidence_refs: Vec<EvidenceRefView>,
    pub edges: Vec<EdgeView>,
}

#[tracing::instrument(skip(db, query, ctx, policy), fields(scopes = query.scopes.len()))]
pub fn memory_search(
    db: &MemoryDb,
    query: &SearchQuery,
    ctx: &ReadContext<'_>,
    policy: &dyn Policy,
) -> Result<Vec<SearchHit>> {
    if query.text.trim().is_empty() {
        return Err(MemoryError::InvalidIntent("empty query".to_string()));
    }
    if query.scopes.is_empty() {
        return Err(MemoryError::InvalidIntent("empty scope set".to_string()));
    }

    let scopes: Vec<Scope> = query
        .scopes
        .iter()
        .filter(|scope| policy.allow_read(ctx, scope).is_ok())
        .cloned()
        .collect();
    if scopes.is_empty() {
        return Err(MemoryError::Denied);
    }

    let mut effective = query.clone();
    effective.scopes = scopes;
    let top_k = effective.top_k.clamp(1, 20);
    db.read(|conn| search_conn(conn, &effective, top_k))
}

pub fn memory_read(
    db: &MemoryDb,
    record_id: &str,
    version: Option<i64>,
    include_evidence: bool,
    ctx: &ReadContext<'_>,
    policy: &dyn Policy,
) -> Result<MemoryView> {
    db.read(|conn| read_conn(conn, record_id, version, include_evidence, ctx, policy))
}

fn search_conn(conn: &Connection, query: &SearchQuery, top_k: usize) -> Result<Vec<SearchHit>> {
    let mut routes: Vec<(f64, Vec<(String, i64)>)> = Vec::new();

    if query.subject.is_some() && query.attribute.is_some() {
        routes.push((1.2, structured_route(conn, query)?));
    }
    routes.push((1.0, text_route(conn, query)?));

    if let Some(vector) = &query.vector {
        let vector_hits = vector_route(conn, vector, &query.scopes)?;
        if !vector_hits.is_empty() {
            routes.push((
                1.0,
                vector_hits
                    .into_iter()
                    .map(|(record_id, version, _score)| (record_id, version))
                    .collect(),
            ));
        }
    }

    let supplemental = supplemental_route(conn, query)?;
    if !supplemental.is_empty() {
        routes.push((0.8, supplemental));
    }

    let fused = fuse(&routes);
    finalize(conn, query, fused, top_k)
}

/// Prefer the native sqlite-vec table when it exists and the extension is
/// loaded; otherwise fall back to the portable cosine scan. A native failure
/// degrades rather than failing the whole search.
fn vector_route(
    conn: &Connection,
    vector: &[f32],
    scopes: &[Scope],
) -> Result<Vec<(String, i64, f32)>> {
    use crate::vector::{SqliteVecIndex, VectorIndex};

    if SqliteVecIndex::available(conn, "memory_vec").unwrap_or(false) {
        let index = SqliteVecIndex::new("memory_vec", vector.len());
        if let Ok(hits) = index.search(conn, vector, scopes, 50) {
            return Ok(hits);
        }
    }
    crate::vector::search(conn, vector, scopes, 50)
}

fn structured_route(conn: &Connection, query: &SearchQuery) -> Result<Vec<(String, i64)>> {
    let placeholders = scope_placeholders(&query.scopes);
    let sql = format!(
        "SELECT r.id, r.current_version \
         FROM memory_record r \
         JOIN memory_version v ON v.record_id = r.id AND v.tx_to IS NULL \
         WHERE r.status IN ('active','candidate','disputed') \
           AND v.subject = ?1 AND v.attribute = ?2 \
           AND (r.scope_type, r.scope_id) IN (VALUES {placeholders}) \
         ORDER BY r.updated_at DESC LIMIT 50"
    );
    let mut params_vec = vec![
        query.subject.clone().unwrap_or_default(),
        query.attribute.clone().unwrap_or_default(),
    ];
    params_vec.extend(scope_params(&query.scopes));

    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt
        .query_map(params_from_iter(params_vec), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

fn text_route(conn: &Connection, query: &SearchQuery) -> Result<Vec<(String, i64)>> {
    if index::fts_available(conn)? {
        fts_route(conn, query)
    } else {
        like_route(conn, query)
    }
}

fn fts_route(conn: &Connection, query: &SearchQuery) -> Result<Vec<(String, i64)>> {
    let placeholders = scope_placeholders(&query.scopes);
    let sql = format!(
        "SELECT m.record_id, m.version \
         FROM memory_fts \
         JOIN index_meta m ON m.rowid = memory_fts.rowid \
         WHERE memory_fts MATCH ?1 \
           AND (m.scope_type, m.scope_id) IN (VALUES {placeholders}) \
         ORDER BY bm25(memory_fts) LIMIT 50"
    );
    let mut params_vec = vec![query.text.clone()];
    params_vec.extend(scope_params(&query.scopes));

    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt
        .query_map(params_from_iter(params_vec), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

fn like_route(conn: &Connection, query: &SearchQuery) -> Result<Vec<(String, i64)>> {
    let placeholders = scope_placeholders(&query.scopes);
    let pattern = format!("%{}%", escape_like(&query.text));
    let sql = format!(
        "SELECT r.id, r.current_version \
         FROM memory_record r \
         JOIN memory_version v ON v.record_id = r.id AND v.tx_to IS NULL \
         WHERE r.status IN ('active','candidate','disputed') \
           AND (v.content LIKE ?1 ESCAPE '\\' OR v.summary LIKE ?1 ESCAPE '\\' \
                OR v.subject LIKE ?1 ESCAPE '\\' OR v.attribute LIKE ?1 ESCAPE '\\') \
           AND (r.scope_type, r.scope_id) IN (VALUES {placeholders}) \
         ORDER BY r.updated_at DESC LIMIT 50"
    );
    let mut params_vec = vec![pattern];
    params_vec.extend(scope_params(&query.scopes));

    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt
        .query_map(params_from_iter(params_vec), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

fn supplemental_route(conn: &Connection, query: &SearchQuery) -> Result<Vec<(String, i64)>> {
    let watermark: i64 = conn
        .query_row(
            "SELECT contiguous_tx_from FROM index_watermark WHERE index_name='combined'",
            [],
            |row| row.get(0),
        )
        .optional()?
        .unwrap_or(0);
    let floor = now_ms() - 24 * 60 * 60 * 1000;
    let placeholders = scope_placeholders(&query.scopes);
    let pattern = format!("%{}%", escape_like(&query.text));
    let sql = format!(
        "SELECT r.id, r.current_version \
         FROM memory_record r \
         JOIN memory_version v ON v.record_id = r.id AND v.tx_to IS NULL \
         WHERE r.status IN ('active','candidate','disputed') \
           AND v.tx_from > ?1 AND v.tx_from > ?2 \
           AND (v.content LIKE ?3 ESCAPE '\\' OR v.summary LIKE ?3 ESCAPE '\\' \
                OR v.subject LIKE ?3 ESCAPE '\\' OR v.attribute LIKE ?3 ESCAPE '\\') \
           AND (r.scope_type, r.scope_id) IN (VALUES {placeholders}) \
         ORDER BY v.tx_from DESC LIMIT 20"
    );
    let mut params_vec: Vec<Value> = vec![
        Value::Integer(watermark),
        Value::Integer(floor),
        Value::Text(pattern),
    ];
    for scope in &query.scopes {
        params_vec.push(Value::Text(scope.scope_type.clone()));
        params_vec.push(Value::Text(scope.scope_id.clone()));
    }

    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt
        .query_map(params_from_iter(params_vec), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

fn fuse(routes: &[(f64, Vec<(String, i64)>)]) -> Vec<(String, f64)> {
    let mut scores: HashMap<String, f64> = HashMap::new();
    for (weight, list) in routes {
        for (rank, (record_id, _version)) in list.iter().enumerate() {
            *scores.entry(record_id.clone()).or_insert(0.0) += weight / (60.0 + rank as f64 + 1.0);
        }
    }
    let mut fused: Vec<(String, f64)> = scores.into_iter().collect();
    fused.sort_by(|left, right| {
        right
            .1
            .partial_cmp(&left.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| left.0.cmp(&right.0))
    });
    fused
}

struct FinalRow {
    status: String,
    version: i64,
    kind: String,
    scope_type: String,
    scope_id: String,
    summary: Option<String>,
    content: String,
    provenance: String,
    confidence: f64,
    valid_from: Option<i64>,
    valid_to: Option<i64>,
}

fn finalize(
    conn: &Connection,
    query: &SearchQuery,
    fused: Vec<(String, f64)>,
    top_k: usize,
) -> Result<Vec<SearchHit>> {
    let mut hits = Vec::new();

    for (record_id, score) in fused {
        let row: Option<FinalRow> = conn
            .query_row(
                "SELECT r.status, v.version, r.kind, r.scope_type, r.scope_id, \
                        v.summary, v.content, v.provenance_class, COALESCE(v.confidence, 0.0), \
                        v.valid_from, v.valid_to \
                 FROM memory_record r \
                 JOIN memory_version v ON v.record_id = r.id \
                 WHERE r.id = ?1 AND ( \
                   (?2 IS NULL AND v.version = r.current_version) \
                   OR (?2 IS NOT NULL AND v.tx_from <= ?2 \
                       AND (v.tx_to IS NULL OR v.tx_to > ?2)) \
                 ) \
                 ORDER BY v.version DESC LIMIT 1",
                params![record_id, query.as_of_tx],
                |row| {
                    Ok(FinalRow {
                        status: row.get(0)?,
                        version: row.get(1)?,
                        kind: row.get(2)?,
                        scope_type: row.get(3)?,
                        scope_id: row.get(4)?,
                        summary: row.get(5)?,
                        content: row.get(6)?,
                        provenance: row.get(7)?,
                        confidence: row.get(8)?,
                        valid_from: row.get(9)?,
                        valid_to: row.get(10)?,
                    })
                },
            )
            .optional()?;
        let Some(row) = row else { continue };

        if row.status == "tombstoned" || row.status == "quarantined" {
            continue;
        }
        if query.mode == SearchMode::Current
            && query.as_of_tx.is_none()
            && (row.status == "superseded" || row.status == "invalidated")
        {
            continue;
        }
        if !scope_allowed(&query.scopes, &row.scope_type, &row.scope_id) {
            continue;
        }
        if !query.kinds.is_empty() && !query.kinds.iter().any(|kind| kind.as_str() == row.kind) {
            continue;
        }
        if let Some(as_of) = query.as_of_valid {
            let after_start = row.valid_from.map_or(true, |start| start <= as_of);
            let before_end = row.valid_to.map_or(true, |end| as_of < end);
            if !(after_start && before_end) {
                continue;
            }
        }

        let mut flags = Vec::new();
        if row.status == "candidate" {
            flags.push("unverified".to_string());
        }
        if row.status == "disputed" {
            flags.push("disputed".to_string());
        }

        hits.push(SearchHit {
            record_id,
            version: row.version,
            kind: row.kind,
            summary: row
                .summary
                .unwrap_or_else(|| row.content.chars().take(80).collect()),
            status: row.status,
            provenance: row.provenance,
            confidence: row.confidence,
            score,
            flags,
        });
        if hits.len() >= top_k {
            break;
        }
    }

    Ok(hits)
}

/// (content, summary, condition_json, provenance, source_trust, confidence,
/// valid_from, valid_to, supersedes)
type VersionRow = (
    String,
    Option<String>,
    Option<String>,
    String,
    String,
    f64,
    Option<i64>,
    Option<i64>,
    Option<String>,
);

fn read_conn(
    conn: &Connection,
    record_id: &str,
    version: Option<i64>,
    include_evidence: bool,
    ctx: &ReadContext<'_>,
    policy: &dyn Policy,
) -> Result<MemoryView> {
    let record: Option<(String, i64, String, String, String, String)> = conn
        .query_row(
            "SELECT status, current_version, kind, layer, scope_type, scope_id \
             FROM memory_record WHERE id = ?1",
            params![record_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            },
        )
        .optional()?;
    let (status, current_version, kind, layer, scope_type, scope_id) =
        record.ok_or(MemoryError::NotFound)?;
    if status == "tombstoned" {
        return Err(MemoryError::NotFound);
    }
    let scope = Scope {
        scope_type: scope_type.clone(),
        scope_id: scope_id.clone(),
    };
    if status == "quarantined" {
        // Quarantined content is admin-only and needs break-glass; everyone
        // else gets a uniform NotFound (no existence side channel).
        if !policy.allow_quarantined(ctx) {
            return Err(MemoryError::NotFound);
        }
    } else if policy.allow_read(ctx, &scope).is_err() {
        return Err(MemoryError::NotFound);
    }
    // admin/auditor may read metadata but not bodies without break-glass.
    let body_allowed = policy.allow_body(ctx);

    let requested_version = version.unwrap_or(current_version);
    let version_row: Option<VersionRow> = conn
        .query_row(
            "SELECT content, summary, condition_json, provenance_class, source_trust, \
                    COALESCE(confidence, 0.0), valid_from, valid_to, supersedes \
             FROM memory_version WHERE record_id = ?1 AND version = ?2",
            params![record_id, requested_version],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                    row.get(7)?,
                    row.get(8)?,
                ))
            },
        )
        .optional()?;
    let (
        content,
        summary,
        condition_json,
        provenance,
        source_trust,
        confidence,
        valid_from,
        valid_to,
        supersedes,
    ) = version_row.ok_or(MemoryError::NotFound)?;

    let evidence_refs = if include_evidence {
        let mut stmt = conn.prepare(
            "SELECT raw_event_id, span_start, span_end, quote_hash, independence_group \
             FROM evidence_link WHERE record_id = ?1 AND version = ?2 \
             ORDER BY span_start",
        )?;
        let rows = stmt
            .query_map(params![record_id, requested_version], |row| {
                Ok(EvidenceRefView {
                    event_id: row.get(0)?,
                    span_start: row.get(1)?,
                    span_end: row.get(2)?,
                    quote_hash: row.get(3)?,
                    independence_group: row.get(4)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows
    } else {
        Vec::new()
    };

    let mut stmt = conn.prepare("SELECT dst, rel FROM memory_edge WHERE src = ?1")?;
    let edges = stmt
        .query_map(params![record_id], |row| {
            Ok(EdgeView {
                dst: row.get(0)?,
                rel: row.get(1)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    // Metadata-only callers keep identity/status/timeline but lose the body.
    let (content, summary, condition_json, evidence_refs) = if body_allowed {
        (content, summary, condition_json, evidence_refs)
    } else {
        (String::new(), None, None, Vec::new())
    };

    Ok(MemoryView {
        id: record_id.to_string(),
        version: requested_version,
        kind,
        layer,
        scope_type,
        scope_id,
        content,
        summary,
        condition_json,
        status,
        provenance,
        source_trust,
        confidence,
        valid_from,
        valid_to,
        supersedes,
        evidence_refs,
        edges,
    })
}

fn scope_placeholders(scopes: &[Scope]) -> String {
    scopes.iter().map(|_| "(?,?)").collect::<Vec<_>>().join(",")
}

fn scope_params(scopes: &[Scope]) -> Vec<String> {
    let mut params = Vec::with_capacity(scopes.len() * 2);
    for scope in scopes {
        params.push(scope.scope_type.clone());
        params.push(scope.scope_id.clone());
    }
    params
}

fn scope_allowed(scopes: &[Scope], scope_type: &str, scope_id: &str) -> bool {
    scopes
        .iter()
        .any(|scope| scope.scope_type == scope_type && scope.scope_id == scope_id)
}

fn escape_like(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}
