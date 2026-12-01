//! Synchronous write path tests: create, idempotency, grounding, supersede,
//! confirm, lower-rank rejection, and equal-rank dispute.

mod common;

use anyhow::Result;
use harness_memory::db::{MemoryDb, Priority};
use harness_memory::error::MemoryError;
use harness_memory::model::{Kind, Layer, Provenance, SourceTrust, WriteOp};
use harness_memory::policy::LocalOwnerPolicy;
use harness_memory::write::write_memory;

fn count(db: &MemoryDb, sql: &str) -> Result<i64> {
    Ok(db.read(|conn| Ok(conn.query_row(sql, [], |row| row.get(0))?))?)
}

#[test]
fn test_create_user_stated_active() -> Result<()> {
    let (db, path) = common::setup_db("create")?;
    common::add_event(&db, "E-1", "user", "user", "I prefer Chinese replies", "s1")?;

    let intent = common::user_intent(
        "E-1",
        "I prefer Chinese replies",
        "reply in Chinese",
        "language",
        "reply",
        "idem-1",
    );
    let result = write_memory(&db, intent, &LocalOwnerPolicy)?;

    assert!(result.record_id.starts_with("P-"));
    assert_eq!(result.status, "active");
    assert_eq!(result.version, 1);
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM memory_version WHERE tx_to IS NULL"
        )?,
        1
    );
    assert_eq!(count(&db, "SELECT COUNT(*) FROM evidence_link")?, 1);
    assert!(count(&db, "SELECT COUNT(*) FROM audit_log")? >= 1);
    assert!(count(&db, "SELECT COUNT(*) FROM task_queue")? >= 1);
    assert_eq!(
        count(
            &db,
            "SELECT l0_version FROM policy_epoch \
             WHERE scope_type='user' AND scope_id='u1'"
        )?,
        1
    );

    drop(db);
    common::cleanup(&path);
    Ok(())
}

#[test]
fn test_idempotent_retry_returns_same_result() -> Result<()> {
    let (db, path) = common::setup_db("idem")?;
    common::add_event(&db, "E-1", "user", "user", "I prefer Chinese replies", "s1")?;
    let intent = common::user_intent(
        "E-1",
        "I prefer Chinese replies",
        "reply in Chinese",
        "language",
        "reply",
        "idem-retry",
    );

    let first = write_memory(&db, intent.clone(), &LocalOwnerPolicy)?;
    let second = write_memory(&db, intent, &LocalOwnerPolicy)?;

    assert_eq!(first, second);
    assert_eq!(count(&db, "SELECT COUNT(*) FROM memory_record")?, 1);
    assert_eq!(count(&db, "SELECT COUNT(*) FROM idempotency")?, 1);

    drop(db);
    common::cleanup(&path);
    Ok(())
}

#[test]
fn test_user_stated_requires_user_role_and_quote() -> Result<()> {
    let (db, path) = common::setup_db("grounding")?;

    common::add_event(
        &db,
        "E-1",
        "assistant",
        "assistant",
        "I prefer Chinese",
        "s1",
    )?;
    let wrong_role = common::user_intent(
        "E-1",
        "I prefer Chinese",
        "reply in Chinese",
        "language",
        "reply",
        "idem-role",
    );
    assert!(matches!(
        write_memory(&db, wrong_role, &LocalOwnerPolicy),
        Err(MemoryError::GroundingFailed)
    ));

    common::add_event(&db, "E-2", "user", "user", "hello there", "s1")?;
    let wrong_quote = common::user_intent(
        "E-2",
        "not in the payload",
        "reply in Chinese",
        "language",
        "reply",
        "idem-quote",
    );
    assert!(matches!(
        write_memory(&db, wrong_quote, &LocalOwnerPolicy),
        Err(MemoryError::GroundingFailed)
    ));

    common::add_event(&db, "E-3", "user", "tool", "I prefer French", "s1")?;
    let wrong_trust = common::user_intent(
        "E-3",
        "I prefer French",
        "reply in French",
        "language",
        "reply",
        "idem-trust",
    );
    assert!(matches!(
        write_memory(&db, wrong_trust, &LocalOwnerPolicy),
        Err(MemoryError::GroundingFailed)
    ));

    drop(db);
    common::cleanup(&path);
    Ok(())
}

#[test]
fn test_user_correction_supersedes_and_copies_evidence() -> Result<()> {
    let (db, path) = common::setup_db("correct")?;
    common::add_event(&db, "E-1", "user", "user", "I prefer Chinese", "s1")?;
    common::add_event(&db, "E-2", "user", "user", "I now prefer bilingual", "s2")?;

    let first = write_memory(
        &db,
        common::user_intent(
            "E-1",
            "I prefer Chinese",
            "reply in Chinese",
            "language",
            "reply",
            "idem-a",
        ),
        &LocalOwnerPolicy,
    )?;

    let mut second = common::user_intent(
        "E-2",
        "I now prefer bilingual",
        "reply bilingually",
        "language",
        "reply",
        "idem-b",
    );
    second.op = WriteOp::Correct;

    let corrected = write_memory(&db, second, &LocalOwnerPolicy)?;
    assert_eq!(corrected.record_id, first.record_id);
    assert_eq!(corrected.version, 2);
    assert_eq!(corrected.status, "active");

    let rid = first.record_id.clone();
    assert_eq!(
        count(
            &db,
            &format!(
                "SELECT COUNT(*) FROM memory_version WHERE record_id='{rid}' AND tx_to IS NULL"
            )
        )?,
        1
    );
    assert_eq!(
        count(
            &db,
            &format!(
                "SELECT COUNT(*) FROM memory_version WHERE record_id='{rid}' AND tx_to IS NOT NULL"
            )
        )?,
        1
    );
    assert_eq!(
        count(
            &db,
            &format!("SELECT COUNT(*) FROM evidence_link WHERE record_id='{rid}' AND version=2")
        )?,
        2
    );
    assert_eq!(
        count(
            &db,
            "SELECT l0_version FROM policy_epoch \
             WHERE scope_type='user' AND scope_id='u1'"
        )?,
        2
    );

    drop(db);
    common::cleanup(&path);
    Ok(())
}

#[test]
fn test_same_content_confirms_without_new_version() -> Result<()> {
    let (db, path) = common::setup_db("confirm")?;
    common::add_event(&db, "E-1", "user", "user", "I prefer Chinese", "s1")?;
    common::add_event(&db, "E-2", "user", "user", "Chinese please", "s2")?;

    let first = write_memory(
        &db,
        common::user_intent(
            "E-1",
            "I prefer Chinese",
            "reply in Chinese",
            "language",
            "reply",
            "idem-a",
        ),
        &LocalOwnerPolicy,
    )?;

    let confirmed = write_memory(
        &db,
        common::user_intent(
            "E-2",
            "Chinese please",
            "reply in Chinese",
            "language",
            "reply",
            "idem-b",
        ),
        &LocalOwnerPolicy,
    )?;

    assert_eq!(confirmed.record_id, first.record_id);
    assert_eq!(confirmed.version, 1);
    assert_eq!(
        count(
            &db,
            &format!(
                "SELECT COUNT(*) FROM memory_version WHERE record_id='{}'",
                first.record_id
            )
        )?,
        1
    );
    assert_eq!(
        count(
            &db,
            &format!(
                "SELECT COUNT(*) FROM evidence_link WHERE record_id='{}' AND version=1",
                first.record_id
            )
        )?,
        2
    );

    drop(db);
    common::cleanup(&path);
    Ok(())
}

#[test]
fn test_lower_rank_is_rejected() -> Result<()> {
    let (db, path) = common::setup_db("lower")?;
    common::add_event(&db, "E-1", "user", "user", "I prefer Chinese", "s1")?;
    common::add_event(
        &db,
        "E-2",
        "assistant",
        "assistant",
        "inferred preference",
        "s2",
    )?;

    write_memory(
        &db,
        common::user_intent(
            "E-1",
            "I prefer Chinese",
            "reply in Chinese",
            "language",
            "reply",
            "idem-a",
        ),
        &LocalOwnerPolicy,
    )?;

    let mut low = common::user_intent(
        "E-2",
        "inferred preference",
        "reply in English",
        "language",
        "reply",
        "idem-low",
    );
    low.provenance = Provenance::ModelInferred;
    low.source_trust = SourceTrust::Assistant;

    assert!(matches!(
        write_memory(&db, low, &LocalOwnerPolicy),
        Err(MemoryError::LowerRank)
    ));

    drop(db);
    common::cleanup(&path);
    Ok(())
}

#[test]
fn test_equal_rank_dispute_creates_two_records_and_edges() -> Result<()> {
    let (db, path) = common::setup_db("dispute")?;
    common::add_event(&db, "E-1", "tool", "external-high", "source says Vim", "s1")?;
    common::add_event(
        &db,
        "E-2",
        "tool",
        "external-high",
        "source says Emacs",
        "s2",
    )?;

    let mut first = common::user_intent(
        "E-1",
        "source says Vim",
        "preferred editor is Vim",
        "editor",
        "default",
        "idem-ext-a",
    );
    first.kind = Kind::Fact;
    first.provenance = Provenance::ExternalObserved;
    first.source_trust = SourceTrust::ExternalHigh;
    first.layer = Layer::L1;

    let mut second = common::user_intent(
        "E-2",
        "source says Emacs",
        "preferred editor is Emacs",
        "editor",
        "default",
        "idem-ext-b",
    );
    second.kind = Kind::Fact;
    second.provenance = Provenance::ExternalObserved;
    second.source_trust = SourceTrust::ExternalHigh;
    second.layer = Layer::L1;

    let first_result = write_memory(&db, first, &LocalOwnerPolicy)?;
    assert_eq!(first_result.status, "active");

    let disputed = write_memory(&db, second, &LocalOwnerPolicy)?;
    assert_eq!(disputed.status, "disputed");
    assert_eq!(disputed.conflicts.len(), 2);
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM memory_record WHERE status='disputed'"
        )?,
        2
    );
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM memory_edge WHERE rel='conflicts_with'"
        )?,
        2
    );

    drop(db);
    common::cleanup(&path);
    Ok(())
}

#[test]
fn test_policy_denies_other_user_scope() -> Result<()> {
    let (db, path) = common::setup_db("policy")?;
    common::add_event(&db, "E-1", "user", "user", "I prefer Chinese", "s1")?;

    let mut intent = common::user_intent(
        "E-1",
        "I prefer Chinese",
        "reply in Chinese",
        "language",
        "reply",
        "idem-policy",
    );
    intent.actor = "u2".to_string();

    assert!(matches!(
        write_memory(&db, intent, &LocalOwnerPolicy),
        Err(MemoryError::Denied)
    ));

    drop(db);
    common::cleanup(&path);
    Ok(())
}

#[test]
fn test_write_idempotency_mismatch() -> Result<()> {
    let (db, path) = common::setup_db("write-idem-mismatch")?;
    common::add_event(&db, "E-1", "user", "user", "I prefer Chinese", "s1")?;
    common::add_event(&db, "E-2", "user", "user", "I prefer French", "s2")?;

    write_memory(
        &db,
        common::user_intent(
            "E-1",
            "I prefer Chinese",
            "reply in Chinese",
            "language",
            "reply",
            "same-key",
        ),
        &LocalOwnerPolicy,
    )?;

    let second = common::user_intent(
        "E-2",
        "I prefer French",
        "reply in French",
        "language",
        "reply",
        "same-key",
    );
    assert!(matches!(
        write_memory(&db, second, &LocalOwnerPolicy),
        Err(MemoryError::IdempotencyMismatch)
    ));

    drop(db);
    common::cleanup(&path);
    Ok(())
}

#[test]
fn test_expected_row_version_conflict() -> Result<()> {
    let (db, path) = common::setup_db("write-rv")?;
    common::add_event(&db, "E-1", "user", "user", "I prefer Chinese", "s1")?;
    common::add_event(&db, "E-2", "user", "user", "I prefer French", "s2")?;

    write_memory(
        &db,
        common::user_intent(
            "E-1",
            "I prefer Chinese",
            "reply in Chinese",
            "language",
            "reply",
            "rv-a",
        ),
        &LocalOwnerPolicy,
    )?;

    let mut second = common::user_intent(
        "E-2",
        "I prefer French",
        "reply in French",
        "language",
        "reply",
        "rv-b",
    );
    second.expected_row_version = Some(99);
    assert!(matches!(
        write_memory(&db, second, &LocalOwnerPolicy),
        Err(MemoryError::Conflict)
    ));

    drop(db);
    common::cleanup(&path);
    Ok(())
}

#[test]
fn test_missing_and_tombstoned_evidence() -> Result<()> {
    let (db, path) = common::setup_db("write-evidence")?;

    let missing = common::user_intent(
        "E-missing",
        "quote",
        "reply in Chinese",
        "language",
        "reply",
        "ev-missing",
    );
    assert!(matches!(
        write_memory(&db, missing, &LocalOwnerPolicy),
        Err(MemoryError::EvidenceMissing(_))
    ));

    common::add_event(&db, "E-1", "user", "user", "I prefer Chinese", "s1")?;
    db.write_tx(Priority::Sync, |conn| {
        conn.execute("UPDATE raw_event SET tombstoned=1 WHERE id='E-1'", [])?;
        Ok(())
    })?;
    let tombstoned = common::user_intent(
        "E-1",
        "I prefer Chinese",
        "reply in Chinese",
        "language",
        "reply",
        "ev-tombstoned",
    );
    assert!(matches!(
        write_memory(&db, tombstoned, &LocalOwnerPolicy),
        Err(MemoryError::EvidenceMissing(_))
    ));

    drop(db);
    common::cleanup(&path);
    Ok(())
}

#[test]
fn test_invalid_intent_rejected() -> Result<()> {
    let (db, path) = common::setup_db("write-invalid")?;
    common::add_event(&db, "E-1", "user", "user", "I prefer Chinese", "s1")?;

    let mut intent = common::user_intent(
        "E-1",
        "I prefer Chinese",
        "reply in Chinese",
        "language",
        "reply",
        "invalid-1",
    );
    intent.content = "   ".to_string();
    assert!(matches!(
        write_memory(&db, intent, &LocalOwnerPolicy),
        Err(MemoryError::InvalidIntent(_))
    ));

    let mut intent = common::user_intent(
        "E-1",
        "I prefer Chinese",
        "reply in Chinese",
        "language",
        "reply",
        "invalid-2",
    );
    intent.scope.scope_type = "galaxy".to_string();
    assert!(matches!(
        write_memory(&db, intent, &LocalOwnerPolicy),
        Err(MemoryError::InvalidIntent(_))
    ));

    drop(db);
    common::cleanup(&path);
    Ok(())
}

#[test]
fn test_inferred_record_is_candidate() -> Result<()> {
    let (db, path) = common::setup_db("write-inferred")?;
    common::add_event(
        &db,
        "E-1",
        "assistant",
        "assistant",
        "user seems to like Chinese",
        "s1",
    )?;

    let mut intent = common::user_intent(
        "E-1",
        "user seems to like Chinese",
        "reply in Chinese",
        "language",
        "reply",
        "inferred-1",
    );
    intent.kind = harness_memory::model::Kind::Fact;
    intent.provenance = Provenance::ModelInferred;
    intent.source_trust = SourceTrust::Assistant;
    intent.layer = Layer::L1;

    let result = write_memory(&db, intent, &LocalOwnerPolicy)?;
    assert_eq!(result.status, "candidate");
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM memory_record WHERE status='candidate'"
        )?,
        1
    );
    assert_eq!(
        count(
            &db,
            "SELECT l0_version FROM policy_epoch \
             WHERE scope_type='user' AND scope_id='u1'"
        )?,
        0
    );

    drop(db);
    common::cleanup(&path);
    Ok(())
}
