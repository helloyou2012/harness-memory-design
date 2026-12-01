//! Synchronous write path: validate → policy → evidence grounding → conflict
//! arbitration → transaction → index/audit/queue.
//!
//! This is a deliberately small kernel: it implements the user_stated path,
//! same-content confirmation, user supersede, equal-rank dispute, and lower-rank
//! rejection. Retrieval, Dreaming, and richer policy/grant checks are separate.

use rusqlite::{params, Connection, OptionalExtension};
use serde_json::json;
use ulid::Ulid;

use crate::db::{MemoryDb, Priority};
use crate::error::{MemoryError, Result};
use crate::model::{CommitResult, Layer, Provenance, Scope, SourceTrust, WriteIntent, WriteOp};
use crate::policy::Policy;
use crate::util::{now_ms, sha256_hex};

const IDEMPOTENCY_TTL_MS: i64 = 7 * 24 * 60 * 60 * 1000;

#[tracing::instrument(skip(db, policy), fields(actor = %intent.actor, scope = %intent.scope.label()))]
pub fn write_memory(
    db: &MemoryDb,
    intent: WriteIntent,
    policy: &dyn Policy,
) -> Result<CommitResult> {
    validate_intent(&intent)?;
    policy.allow_write(&intent.actor, &intent.scope)?;

    let request_hash = hash_intent(&intent)?;
    let idem_key = intent
        .idem_key
        .clone()
        .unwrap_or_else(|| request_hash.clone());
    let now = now_ms();

    db.write_tx(Priority::Sync, move |conn| {
        if let Some((stored_hash, stored_result)) = load_idempotent(conn, &idem_key)? {
            if stored_hash != request_hash {
                return Err(MemoryError::IdempotencyMismatch);
            }
            return Ok(serde_json::from_str(&stored_result)?);
        }

        let evidence = validate_evidence(conn, &intent)?;
        let existing = find_current(conn, &intent)?;

        let result = match existing {
            None => {
                if intent.op == WriteOp::Confirm {
                    return Err(MemoryError::InvalidIntent(
                        "confirm requires an existing record".to_string(),
                    ));
                }
                let status = initial_status(&intent);
                create_record(conn, &intent, &evidence, status, "create", "created", now)?
            }
            Some(current) => {
                if let Some(expected) = intent.expected_row_version {
                    if expected != current.row_version {
                        return Err(MemoryError::Conflict);
                    }
                }

                // Confirm and same-content re-statement share the same effect:
                // refresh last_confirmed_at and append evidence.
                if intent.op == WriteOp::Confirm
                    || current.content_hash == content_hash(&intent.content)
                {
                    confirm(conn, &current, &intent, &evidence, now)?
                } else if intent.provenance == Provenance::UserStated {
                    // The user's latest explicit statement wins within its scope.
                    supersede(conn, &current, &intent, &evidence, now)?
                } else {
                    let incoming_rank = intent.provenance.rank(intent.source_trust);
                    let existing_rank = rank_str(&current.provenance, &current.source_trust);
                    if incoming_rank > existing_rank {
                        supersede(conn, &current, &intent, &evidence, now)?
                    } else if incoming_rank == existing_rank {
                        dispute(conn, &current, &intent, &evidence, now)?
                    } else {
                        return Err(MemoryError::LowerRank);
                    }
                }
            }
        };

        let metric = if result.status == "candidate" {
            "write_candidate"
        } else {
            "write_ok"
        };
        crate::metrics::bump(conn, metric, 1, now)?;

        let result_json = serde_json::to_string(&result)?;
        conn.execute(
            "INSERT INTO idempotency \
             (key, actor, request_hash, result_json, created_at, expires_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                idem_key,
                intent.actor,
                request_hash,
                result_json,
                now,
                now + IDEMPOTENCY_TTL_MS
            ],
        )?;
        Ok(result)
    })
}

fn validate_intent(intent: &WriteIntent) -> Result<()> {
    if intent.content.trim().is_empty() {
        return Err(MemoryError::InvalidIntent("content is empty".to_string()));
    }
    if intent.subject.trim().is_empty() || intent.attribute.trim().is_empty() {
        return Err(MemoryError::InvalidIntent(
            "subject and attribute are required".to_string(),
        ));
    }
    if intent.scope.scope_id.trim().is_empty() {
        return Err(MemoryError::InvalidIntent("scope id is empty".to_string()));
    }
    if !["user", "agent", "project", "team"].contains(&intent.scope.scope_type.as_str()) {
        return Err(MemoryError::InvalidIntent(format!(
            "unknown scope type {}",
            intent.scope.scope_type
        )));
    }
    if !["none", "low", "high"].contains(&intent.sensitivity.as_str()) {
        return Err(MemoryError::InvalidIntent(format!(
            "unknown sensitivity {}",
            intent.sensitivity
        )));
    }
    if intent.evidence.is_empty() {
        return Err(MemoryError::InvalidIntent(
            "at least one evidence event is required".to_string(),
        ));
    }
    if intent.provenance == Provenance::UserStated {
        for evidence in &intent.evidence {
            if evidence.quote.as_deref().unwrap_or("").trim().is_empty() {
                return Err(MemoryError::InvalidIntent(
                    "user_stated evidence requires a quote".to_string(),
                ));
            }
        }
    }
    Ok(())
}

#[derive(Debug, Clone)]
struct EvidenceRow {
    event_id: String,
    quote_hash: Option<String>,
    span_end: i64,
    group: String,
}

fn validate_evidence(conn: &Connection, intent: &WriteIntent) -> Result<Vec<EvidenceRow>> {
    let mut out = Vec::with_capacity(intent.evidence.len());

    for evidence in &intent.evidence {
        let row: Option<(String, String, String, String)> = conn
            .query_row(
                "SELECT session_id, role, source_trust, payload FROM raw_event \
                 WHERE id = ?1 AND tombstoned = 0",
                params![evidence.event_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()?;

        let (session_id, role, source_trust, payload) =
            row.ok_or_else(|| MemoryError::EvidenceMissing(evidence.event_id.clone()))?;

        if intent.provenance == Provenance::UserStated && (role != "user" || source_trust != "user")
        {
            return Err(MemoryError::GroundingFailed);
        }

        let quote = evidence.quote.as_deref();
        if let Some(quote) = quote {
            if quote.trim().is_empty() {
                return Err(MemoryError::GroundingFailed);
            }
            if !payload.contains(quote) {
                return Err(MemoryError::GroundingFailed);
            }
        }

        out.push(EvidenceRow {
            event_id: evidence.event_id.clone(),
            quote_hash: quote.map(|quote| sha256_hex(quote.as_bytes())),
            span_end: quote.map(|quote| quote.len() as i64).unwrap_or(0),
            group: format!("session:{session_id}"),
        });
    }
    Ok(out)
}

struct CurrentRecord {
    id: String,
    status: String,
    current_version: i64,
    row_version: i64,
    content_hash: String,
    provenance: String,
    source_trust: String,
    layer: String,
    sensitivity: String,
}

fn find_current(conn: &Connection, intent: &WriteIntent) -> Result<Option<CurrentRecord>> {
    let row = conn
        .query_row(
            "SELECT r.id, r.status, r.current_version, r.row_version, v.content_hash, \
                    v.provenance_class, v.source_trust, r.layer, r.sensitivity \
             FROM memory_record r \
             JOIN memory_version v ON v.record_id = r.id AND v.tx_to IS NULL \
             WHERE r.scope_type = ?1 AND r.scope_id = ?2 \
               AND v.subject = ?3 AND v.attribute = ?4 \
               AND r.status IN ('active','candidate','disputed') \
             ORDER BY CASE r.status WHEN 'active' THEN 0 WHEN 'disputed' THEN 1 ELSE 2 END, \
                      r.updated_at DESC \
             LIMIT 1",
            params![
                intent.scope.scope_type,
                intent.scope.scope_id,
                intent.subject,
                intent.attribute
            ],
            |row| {
                Ok(CurrentRecord {
                    id: row.get(0)?,
                    status: row.get(1)?,
                    current_version: row.get(2)?,
                    row_version: row.get(3)?,
                    content_hash: row.get(4)?,
                    provenance: row.get(5)?,
                    source_trust: row.get(6)?,
                    layer: row.get(7)?,
                    sensitivity: row.get(8)?,
                })
            },
        )
        .optional()?;
    Ok(row)
}

fn rank_str(provenance: &str, trust: &str) -> i32 {
    match provenance {
        "user_stated" => 3,
        "external_observed" => {
            if trust == SourceTrust::ExternalHigh.as_str() {
                2
            } else {
                1
            }
        }
        _ => 0,
    }
}

fn initial_status(intent: &WriteIntent) -> &'static str {
    if intent.provenance.rank(intent.source_trust) >= 2 {
        "active"
    } else {
        "candidate"
    }
}

fn create_record(
    conn: &Connection,
    intent: &WriteIntent,
    evidence: &[EvidenceRow],
    status: &str,
    change_reason: &str,
    audit_reason: &str,
    now: i64,
) -> Result<CommitResult> {
    let record_id = format!("{}-{}", intent.kind.prefix(), Ulid::new());
    let summary = intent.summary_or_truncate();
    let content_hash = content_hash(&intent.content);
    let confidence = confidence_for(intent.provenance, intent.source_trust);
    let last_confirmed_at = if status == "active" { Some(now) } else { None };

    conn.execute(
        "INSERT INTO memory_record \
         (id, kind, layer, scope_type, scope_id, status, current_version, pinned, \
          sensitivity, idem_key, row_version, created_at, updated_at, last_confirmed_at, created_by) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1, ?7, ?8, NULL, 1, ?9, ?9, ?10, ?11)",
        params![
            record_id,
            intent.kind.as_str(),
            intent.layer.as_str(),
            intent.scope.scope_type,
            intent.scope.scope_id,
            status,
            if intent.pinned { 1 } else { 0 },
            intent.sensitivity,
            now,
            last_confirmed_at,
            intent.actor
        ],
    )?;

    insert_version(
        conn,
        &record_id,
        1,
        intent,
        &summary,
        &content_hash,
        confidence,
        None,
        change_reason,
        now,
    )?;
    insert_evidence(conn, &record_id, 1, evidence)?;
    queue_and_audit(
        conn,
        &record_id,
        1,
        &intent.scope,
        intent.layer,
        status,
        &intent.sensitivity,
        &intent.actor,
        now,
        audit_reason,
    )?;

    Ok(CommitResult {
        record_id,
        version: 1,
        status: status.to_string(),
        conflicts: Vec::new(),
    })
}

#[allow(clippy::too_many_arguments)]
fn insert_version(
    conn: &Connection,
    record_id: &str,
    version: i64,
    intent: &WriteIntent,
    summary: &str,
    content_hash: &str,
    confidence: f64,
    supersedes: Option<&str>,
    change_reason: &str,
    now: i64,
) -> Result<()> {
    conn.execute(
        "INSERT INTO memory_version \
         (record_id, version, subject, attribute, content, summary, condition_json, \
          provenance_class, source_trust, confidence, valid_from, valid_to, tx_from, tx_to, \
          supersedes, change_reason, content_hash, embed_state, token_count) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, NULL, NULL, ?11, NULL, \
                 ?12, ?13, ?14, 'pending', ?15)",
        params![
            record_id,
            version,
            intent.subject,
            intent.attribute,
            intent.content,
            summary,
            intent.condition_json.as_deref().unwrap_or("{}"),
            intent.provenance.as_str(),
            intent.source_trust.as_str(),
            confidence,
            now,
            supersedes,
            change_reason,
            content_hash,
            approximate_tokens(&intent.content)
        ],
    )?;
    Ok(())
}

fn insert_evidence(
    conn: &Connection,
    record_id: &str,
    version: i64,
    evidence: &[EvidenceRow],
) -> Result<()> {
    for evidence in evidence {
        conn.execute(
            "INSERT OR IGNORE INTO evidence_link \
             (record_id, version, raw_event_id, span_start, span_end, quote_hash, independence_group) \
             VALUES (?1, ?2, ?3, 0, ?4, ?5, ?6)",
            params![
                record_id,
                version,
                evidence.event_id,
                evidence.span_end,
                evidence.quote_hash,
                evidence.group
            ],
        )?;
    }
    Ok(())
}

fn copy_evidence(
    conn: &Connection,
    record_id: &str,
    from_version: i64,
    to_version: i64,
) -> Result<()> {
    conn.execute(
        "INSERT OR IGNORE INTO evidence_link \
         (record_id, version, raw_event_id, span_start, span_end, quote_hash, independence_group) \
         SELECT record_id, ?1, raw_event_id, span_start, span_end, quote_hash, independence_group \
         FROM evidence_link WHERE record_id = ?2 AND version = ?3",
        params![to_version, record_id, from_version],
    )?;
    Ok(())
}

fn confirm(
    conn: &Connection,
    current: &CurrentRecord,
    intent: &WriteIntent,
    evidence: &[EvidenceRow],
    now: i64,
) -> Result<CommitResult> {
    let status = if current.status == "candidate" {
        "active"
    } else {
        current.status.as_str()
    };

    conn.execute(
        "UPDATE memory_record \
         SET status = ?1, last_confirmed_at = ?2, updated_at = ?2, row_version = row_version + 1 \
         WHERE id = ?3",
        params![status, now, current.id],
    )?;
    insert_evidence(conn, &current.id, current.current_version, evidence)?;

    let layer = if current.layer == "L0" {
        Layer::L0
    } else {
        Layer::L1
    };
    queue_and_audit(
        conn,
        &current.id,
        current.current_version,
        &intent.scope,
        layer,
        status,
        &current.sensitivity,
        &intent.actor,
        now,
        "confirmed",
    )?;

    Ok(CommitResult {
        record_id: current.id.clone(),
        version: current.current_version,
        status: status.to_string(),
        conflicts: Vec::new(),
    })
}

fn supersede(
    conn: &Connection,
    current: &CurrentRecord,
    intent: &WriteIntent,
    evidence: &[EvidenceRow],
    now: i64,
) -> Result<CommitResult> {
    let new_version = current.current_version + 1;
    let summary = intent.summary_or_truncate();
    let content_hash = content_hash(&intent.content);
    let confidence = confidence_for(intent.provenance, intent.source_trust);
    let supersedes = format!("{}:{}", current.id, current.current_version);

    conn.execute(
        "UPDATE memory_version SET tx_to = ?1 \
         WHERE record_id = ?2 AND version = ?3 AND tx_to IS NULL",
        params![now, current.id, current.current_version],
    )?;
    conn.execute(
        "UPDATE memory_record \
         SET current_version = ?1, status = 'active', row_version = row_version + 1, \
             updated_at = ?2, last_confirmed_at = ?2 \
         WHERE id = ?3",
        params![new_version, now, current.id],
    )?;
    insert_version(
        conn,
        &current.id,
        new_version,
        intent,
        &summary,
        &content_hash,
        confidence,
        Some(&supersedes),
        "correct",
        now,
    )?;
    copy_evidence(conn, &current.id, current.current_version, new_version)?;
    insert_evidence(conn, &current.id, new_version, evidence)?;

    let layer = if current.layer == "L0" {
        Layer::L0
    } else {
        Layer::L1
    };
    queue_and_audit(
        conn,
        &current.id,
        new_version,
        &intent.scope,
        layer,
        "active",
        &current.sensitivity,
        &intent.actor,
        now,
        "corrected",
    )?;

    Ok(CommitResult {
        record_id: current.id.clone(),
        version: new_version,
        status: "active".to_string(),
        conflicts: Vec::new(),
    })
}

fn dispute(
    conn: &Connection,
    current: &CurrentRecord,
    intent: &WriteIntent,
    evidence: &[EvidenceRow],
    now: i64,
) -> Result<CommitResult> {
    let mut created = create_record(
        conn, intent, evidence, "disputed", "create", "disputed", now,
    )?;

    conn.execute(
        "UPDATE memory_record \
         SET status = 'disputed', row_version = row_version + 1, updated_at = ?1 \
         WHERE id = ?2",
        params![now, current.id],
    )?;
    conn.execute(
        "INSERT OR IGNORE INTO memory_edge(src, dst, rel, created_at) VALUES \
         (?1, ?2, 'conflicts_with', ?3), (?2, ?1, 'conflicts_with', ?3)",
        params![current.id, created.record_id, now],
    )?;

    enqueue(
        conn,
        "index_upsert",
        json!({"record_id": current.id, "version": current.current_version}).to_string(),
        &format!("index:{}:{}", current.id, current.current_version),
        1,
        now,
    )?;
    if current.layer == "L0" {
        bump_l0_version(conn, &intent.scope, now)?;
        enqueue(
            conn,
            "snapshot_refresh",
            json!({"scope_type": intent.scope.scope_type, "scope_id": intent.scope.scope_id})
                .to_string(),
            &format!(
                "snapshot:{}:{}",
                intent.scope.scope_type, intent.scope.scope_id
            ),
            1,
            now,
        )?;
    }

    created.conflicts = vec![current.id.clone(), created.record_id.clone()];
    Ok(created)
}

#[allow(clippy::too_many_arguments)]
fn queue_and_audit(
    conn: &Connection,
    record_id: &str,
    version: i64,
    scope: &Scope,
    layer: Layer,
    status: &str,
    sensitivity: &str,
    actor: &str,
    now: i64,
    reason: &str,
) -> Result<()> {
    enqueue(
        conn,
        "index_upsert",
        json!({"record_id": record_id, "version": version}).to_string(),
        &format!("index:{record_id}:{version}"),
        1,
        now,
    )?;
    enqueue(
        conn,
        "markdown_render",
        json!({"record_id": record_id}).to_string(),
        &format!("markdown:{record_id}"),
        1,
        now,
    )?;

    if status == "active" && layer == Layer::L0 && sensitivity != "high" {
        bump_l0_version(conn, scope, now)?;
        enqueue(
            conn,
            "snapshot_refresh",
            json!({"scope_type": scope.scope_type, "scope_id": scope.scope_id}).to_string(),
            &format!("snapshot:{}:{}", scope.scope_type, scope.scope_id),
            1,
            now,
        )?;
    }

    let meta = json!({"version": version, "status": status}).to_string();
    crate::audit::append(
        conn,
        &crate::audit::AuditEntry {
            ts: now,
            trace_id: None,
            actor: actor.to_string(),
            action: "write".to_string(),
            resource_type: "memory_record".to_string(),
            resource_id: record_id.to_string(),
            decision: "allow".to_string(),
            reason: reason.to_string(),
            epoch: None,
            meta,
        },
    )?;
    Ok(())
}

pub(crate) fn enqueue(
    conn: &Connection,
    kind: &str,
    payload: String,
    dedupe_key: &str,
    priority: i64,
    now: i64,
) -> Result<()> {
    conn.execute(
        "INSERT OR IGNORE INTO task_queue \
         (type, payload, dedupe_key, priority, state, attempts, max_attempts, run_after, created_at) \
         VALUES (?1, ?2, ?3, ?4, 'ready', 0, 8, ?5, ?5)",
        params![kind, payload, dedupe_key, priority, now],
    )?;
    Ok(())
}

pub(crate) fn bump_l0_version(conn: &Connection, scope: &Scope, now: i64) -> Result<()> {
    conn.execute(
        "INSERT INTO policy_epoch(scope_type, scope_id, epoch, l0_version, updated_at) \
         VALUES (?1, ?2, 0, 1, ?3) \
         ON CONFLICT(scope_type, scope_id) DO UPDATE SET \
           l0_version = policy_epoch.l0_version + 1, updated_at = excluded.updated_at",
        params![scope.scope_type, scope.scope_id, now],
    )?;
    Ok(())
}

fn load_idempotent(conn: &Connection, key: &str) -> Result<Option<(String, String)>> {
    let row = conn
        .query_row(
            "SELECT request_hash, result_json FROM idempotency WHERE key = ?1",
            params![key],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    Ok(row)
}

fn hash_intent(intent: &WriteIntent) -> Result<String> {
    let bytes = serde_json::to_vec(intent)?;
    Ok(sha256_hex(&bytes))
}

fn content_hash(content: &str) -> String {
    sha256_hex(normalize_content(content).as_bytes())
}

fn normalize_content(content: &str) -> String {
    content.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn confidence_for(provenance: Provenance, trust: SourceTrust) -> f64 {
    match provenance {
        Provenance::UserStated => 0.95,
        Provenance::ExternalObserved => {
            if trust == SourceTrust::ExternalHigh {
                0.8
            } else {
                0.6
            }
        }
        Provenance::ModelInferred => 0.4,
    }
}

fn approximate_tokens(content: &str) -> i64 {
    (content.chars().count() as i64 / 4).max(1)
}
