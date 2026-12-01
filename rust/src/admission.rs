//! Admission pipeline skeleton.
//!
//! Extractor is a trait so the real LLM/structured-output implementation can be
//! swapped in; this module owns event selection, candidate-to-intent conversion,
//! and per-candidate write delegation.

use rusqlite::{params, Connection};

use crate::db::MemoryDb;
use crate::error::{MemoryError, Result};
use crate::model::{
    EvidenceRef, Kind, Layer, Provenance, Scope, SourceTrust, WriteIntent, WriteOp,
};
use crate::policy::Policy;
use crate::write::write_memory;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawEvent {
    pub id: String,
    pub session_id: String,
    pub seq: i64,
    pub role: String,
    pub payload: String,
    pub source_trust: String,
    pub injected_region: i64,
    pub tombstoned: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractedCandidate {
    pub kind: Kind,
    pub subject: String,
    pub attribute: String,
    pub content: String,
    pub summary: Option<String>,
    pub provenance: Provenance,
    pub source_trust: SourceTrust,
    pub layer: Layer,
    pub sensitivity: String,
    pub evidence: Vec<EvidenceRef>,
    pub condition_json: Option<String>,
}

pub trait Extractor {
    fn extract(
        &self,
        events: &[RawEvent],
        existing_summaries: &[String],
    ) -> Result<Vec<ExtractedCandidate>>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdmissionOutcome {
    pub events: usize,
    pub candidates: usize,
    pub committed: Vec<crate::model::CommitResult>,
    pub skipped: usize,
}

pub fn admit_session(
    db: &MemoryDb,
    session_id: &str,
    actor: &str,
    scope: &Scope,
    extractor: &dyn Extractor,
    policy: &dyn Policy,
) -> Result<AdmissionOutcome> {
    let events = load_events(db, session_id)?;
    let existing = load_existing_summaries(db, scope)?;
    let drafts = extractor.extract(&events, &existing)?;

    let mut committed = Vec::new();
    let mut skipped = 0;
    for draft in drafts {
        let intent = WriteIntent {
            op: WriteOp::Create,
            kind: draft.kind,
            scope: scope.clone(),
            subject: draft.subject,
            attribute: draft.attribute,
            content: draft.content,
            summary: draft.summary,
            provenance: draft.provenance,
            source_trust: draft.source_trust,
            layer: draft.layer,
            pinned: false,
            sensitivity: draft.sensitivity,
            evidence: draft.evidence,
            condition_json: draft.condition_json,
            idem_key: None,
            expected_row_version: None,
            actor: actor.to_string(),
            origin: "async_worker".to_string(),
        };

        match write_memory(db, intent, policy) {
            Ok(result) => committed.push(result),
            Err(MemoryError::GroundingFailed)
            | Err(MemoryError::LowerRank)
            | Err(MemoryError::EvidenceMissing(_))
            | Err(MemoryError::Denied) => skipped += 1,
            Err(err) => return Err(err),
        }
    }

    Ok(AdmissionOutcome {
        events: events.len(),
        candidates: committed.len() + skipped,
        committed,
        skipped,
    })
}

fn load_events(db: &MemoryDb, session_id: &str) -> Result<Vec<RawEvent>> {
    db.read(|conn| load_events_conn(conn, session_id))
}

fn load_events_conn(conn: &Connection, session_id: &str) -> Result<Vec<RawEvent>> {
    let mut stmt = conn.prepare(
        "SELECT id, session_id, seq, role, payload, source_trust, injected_region, tombstoned \
         FROM raw_event \
         WHERE session_id = ?1 AND injected_region = 0 AND tombstoned = 0 \
         ORDER BY seq",
    )?;
    let rows = stmt
        .query_map(params![session_id], |row| {
            Ok(RawEvent {
                id: row.get(0)?,
                session_id: row.get(1)?,
                seq: row.get(2)?,
                role: row.get(3)?,
                payload: row.get(4)?,
                source_trust: row.get(5)?,
                injected_region: row.get(6)?,
                tombstoned: row.get(7)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

fn load_existing_summaries(db: &MemoryDb, scope: &Scope) -> Result<Vec<String>> {
    db.read(|conn| {
        let mut stmt = conn.prepare(
            "SELECT COALESCE(v.summary, substr(v.content, 1, 80)) \
             FROM memory_record r \
             JOIN memory_version v ON v.record_id = r.id AND v.tx_to IS NULL \
             WHERE r.scope_type = ?1 AND r.scope_id = ?2 \
               AND r.status IN ('active','candidate','disputed') \
             LIMIT 200",
        )?;
        let rows = stmt
            .query_map(params![scope.scope_type, scope.scope_id], |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    })
}
