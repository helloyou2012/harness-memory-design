//! Admission pipeline tests with a deterministic mock extractor.

mod common;

use std::sync::{Arc, Mutex};

use anyhow::Result;
use harness_memory::admission::{admit_session, ExtractedCandidate, Extractor, RawEvent};
use harness_memory::db::{MemoryDb, Priority};
use harness_memory::error::MemoryError;
use harness_memory::model::{Kind, Layer, Provenance, Scope, SourceTrust};
use harness_memory::policy::LocalOwnerPolicy;

#[derive(Clone)]
struct MockExtractor {
    candidates: Vec<ExtractedCandidate>,
    seen: Arc<Mutex<Vec<String>>>,
    existing: Arc<Mutex<Vec<String>>>,
    fail: bool,
}

impl Extractor for MockExtractor {
    fn extract(
        &self,
        events: &[RawEvent],
        existing_summaries: &[String],
    ) -> harness_memory::Result<Vec<ExtractedCandidate>> {
        *self.seen.lock().unwrap() = events.iter().map(|event| event.id.clone()).collect();
        *self.existing.lock().unwrap() = existing_summaries.to_vec();
        if self.fail {
            return Err(MemoryError::Other("extractor failed".to_string()));
        }
        Ok(self.candidates.clone())
    }
}

fn candidate(event_id: &str, payload: &str, content: &str) -> ExtractedCandidate {
    ExtractedCandidate {
        kind: Kind::Preference,
        subject: "language".to_string(),
        attribute: "reply".to_string(),
        content: content.to_string(),
        summary: None,
        provenance: Provenance::UserStated,
        source_trust: SourceTrust::User,
        layer: Layer::L0,
        sensitivity: "none".to_string(),
        evidence: vec![harness_memory::model::EvidenceRef {
            event_id: event_id.to_string(),
            quote: Some(payload.to_string()),
        }],
        condition_json: None,
    }
}

fn count(db: &MemoryDb, sql: &str) -> Result<i64> {
    Ok(db.read(|conn| Ok(conn.query_row(sql, [], |row| row.get(0))?))?)
}

#[test]
fn test_admit_session_filters_injected_and_tombstoned_events() -> Result<()> {
    let (db, path) = common::setup_db("admission-filter")?;
    common::add_event(&db, "E-1", "user", "user", "I prefer Chinese replies", "s1")?;
    common::add_event(&db, "E-2", "user", "user", "injected context", "s1")?;
    common::add_event(&db, "E-3", "user", "user", "deleted event", "s1")?;
    db.write_tx(Priority::Sync, |conn| {
        conn.execute("UPDATE raw_event SET injected_region=1 WHERE id='E-2'", [])?;
        conn.execute("UPDATE raw_event SET tombstoned=1 WHERE id='E-3'", [])?;
        Ok(())
    })?;

    let seen = Arc::new(Mutex::new(Vec::new()));
    let extractor = MockExtractor {
        candidates: vec![candidate(
            "E-1",
            "I prefer Chinese replies",
            "reply in Chinese",
        )],
        seen: Arc::clone(&seen),
        existing: Arc::new(Mutex::new(Vec::new())),
        fail: false,
    };

    let outcome = admit_session(
        &db,
        "s1",
        "u1",
        &Scope::user("u1"),
        &extractor,
        &LocalOwnerPolicy,
    )?;
    assert_eq!(outcome.events, 1);
    assert_eq!(outcome.candidates, 1);
    assert_eq!(outcome.committed.len(), 1);
    assert_eq!(outcome.skipped, 0);
    assert_eq!(*seen.lock().unwrap(), vec!["E-1".to_string()]);
    assert_eq!(count(&db, "SELECT COUNT(*) FROM evidence_link")?, 1);

    drop(db);
    common::cleanup(&path);
    Ok(())
}

#[test]
fn test_admission_skips_grounding_failure() -> Result<()> {
    let (db, path) = common::setup_db("admission-skip")?;
    common::add_event(&db, "E-1", "user", "user", "I prefer Chinese replies", "s1")?;

    let extractor = MockExtractor {
        candidates: vec![candidate("E-1", "not in payload", "reply in Chinese")],
        seen: Arc::new(Mutex::new(Vec::new())),
        existing: Arc::new(Mutex::new(Vec::new())),
        fail: false,
    };

    let outcome = admit_session(
        &db,
        "s1",
        "u1",
        &Scope::user("u1"),
        &extractor,
        &LocalOwnerPolicy,
    )?;
    assert_eq!(outcome.committed.len(), 0);
    assert_eq!(outcome.skipped, 1);
    assert_eq!(count(&db, "SELECT COUNT(*) FROM memory_record")?, 0);

    drop(db);
    common::cleanup(&path);
    Ok(())
}

#[test]
fn test_admission_propagates_extractor_error() -> Result<()> {
    let (db, path) = common::setup_db("admission-error")?;
    common::add_event(&db, "E-1", "user", "user", "I prefer Chinese replies", "s1")?;

    let extractor = MockExtractor {
        candidates: Vec::new(),
        seen: Arc::new(Mutex::new(Vec::new())),
        existing: Arc::new(Mutex::new(Vec::new())),
        fail: true,
    };
    let result = admit_session(
        &db,
        "s1",
        "u1",
        &Scope::user("u1"),
        &extractor,
        &LocalOwnerPolicy,
    );
    assert!(matches!(result, Err(MemoryError::Other(_))));

    drop(db);
    common::cleanup(&path);
    Ok(())
}

#[test]
fn test_admission_passes_existing_summaries() -> Result<()> {
    let (db, path) = common::setup_db("admission-existing")?;
    common::add_event(&db, "E-1", "user", "user", "I prefer Chinese replies", "s1")?;

    let first = MockExtractor {
        candidates: vec![candidate(
            "E-1",
            "I prefer Chinese replies",
            "reply in Chinese",
        )],
        seen: Arc::new(Mutex::new(Vec::new())),
        existing: Arc::new(Mutex::new(Vec::new())),
        fail: false,
    };
    admit_session(
        &db,
        "s1",
        "u1",
        &Scope::user("u1"),
        &first,
        &LocalOwnerPolicy,
    )?;

    common::add_event(&db, "E-2", "user", "user", "I use pnpm", "s1")?;
    let existing = Arc::new(Mutex::new(Vec::new()));
    let second = MockExtractor {
        candidates: Vec::new(),
        seen: Arc::new(Mutex::new(Vec::new())),
        existing: Arc::clone(&existing),
        fail: false,
    };
    admit_session(
        &db,
        "s1",
        "u1",
        &Scope::user("u1"),
        &second,
        &LocalOwnerPolicy,
    )?;
    assert!(!existing.lock().unwrap().is_empty());

    drop(db);
    common::cleanup(&path);
    Ok(())
}

#[test]
fn test_admission_skips_policy_denied_candidate() -> Result<()> {
    let (db, path) = common::setup_db("admission-denied")?;
    common::add_event(&db, "E-1", "user", "user", "I prefer Chinese replies", "s1")?;

    let extractor = MockExtractor {
        candidates: vec![candidate(
            "E-1",
            "I prefer Chinese replies",
            "reply in Chinese",
        )],
        seen: Arc::new(Mutex::new(Vec::new())),
        existing: Arc::new(Mutex::new(Vec::new())),
        fail: false,
    };
    let outcome = admit_session(
        &db,
        "s1",
        "u2",
        &Scope::user("u1"),
        &extractor,
        &LocalOwnerPolicy,
    )?;
    assert_eq!(outcome.skipped, 1);
    assert_eq!(count(&db, "SELECT COUNT(*) FROM memory_record")?, 0);

    drop(db);
    common::cleanup(&path);
    Ok(())
}
