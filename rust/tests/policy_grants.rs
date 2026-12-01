//! Grant/role policy tests: role_binding + purpose grant snapshot.

mod common;

use anyhow::Result;
use harness_memory::db::{MemoryDb, Priority};
use harness_memory::error::MemoryError;
use harness_memory::model::Scope;
use harness_memory::policy::{GrantPolicy, LocalOwnerPolicy, Policy, ReadContext};
use harness_memory::retrieval::{memory_read, memory_search, SearchMode, SearchQuery};
use harness_memory::write::write_memory;
use rusqlite::params;

fn seed_role(db: &MemoryDb, actor: &str, role: &str, scope: &Scope) -> Result<()> {
    db.write_tx(Priority::Background, {
        let actor = actor.to_string();
        let role = role.to_string();
        let scope = scope.clone();
        move |conn| {
            conn.execute(
                "INSERT INTO role_binding(actor, role, scope_type, scope_id) \
                 VALUES (?1, ?2, ?3, ?4)",
                params![actor, role, scope.scope_type, scope.scope_id],
            )?;
            Ok(())
        }
    })?;
    Ok(())
}

fn seed_grant(
    db: &MemoryDb,
    id: &str,
    actor: &str,
    scope: &Scope,
    purpose: &str,
    granted: i64,
    revoked_at: Option<i64>,
) -> Result<()> {
    db.write_tx(Priority::Background, {
        let id = id.to_string();
        let actor = actor.to_string();
        let scope = scope.clone();
        let purpose = purpose.to_string();
        move |conn| {
            conn.execute(
                "INSERT INTO grant_record \
                 (id, subject_user, kind, purpose, scope_type, scope_id, granted, \
                  granted_at, revoked_at, source) \
                 VALUES (?1, ?2, 'purpose', ?3, ?4, ?5, ?6, ?7, ?8, 'admin')",
                params![
                    id,
                    actor,
                    purpose,
                    scope.scope_type,
                    scope.scope_id,
                    granted,
                    common::NOW,
                    revoked_at
                ],
            )?;
            Ok(())
        }
    })?;
    Ok(())
}

fn make_record(db: &MemoryDb) -> Result<String> {
    common::add_event(db, "E-1", "user", "user", "I prefer Chinese replies", "s1")?;
    let result = write_memory(
        db,
        common::user_intent(
            "E-1",
            "I prefer Chinese replies",
            "reply in Chinese",
            "language",
            "reply",
            "idem-grant-record",
        ),
        &LocalOwnerPolicy,
    )?;
    Ok(result.record_id)
}

#[test]
fn test_reader_with_purpose_grant_can_read() -> Result<()> {
    let (db, path) = common::setup_db("grant-read")?;
    let record_id = make_record(&db)?;
    let scope = Scope::user("u1");
    seed_role(&db, "agent-1", "reader", &scope)?;
    seed_grant(&db, "g1", "agent-1", &scope, "cross_session", 1, None)?;

    let policy = GrantPolicy::load(&db, "agent-1")?;
    let ctx = ReadContext {
        actor: "agent-1",
        purpose: "cross_session",
    };
    let view = memory_read(&db, &record_id, None, true, &ctx, &policy)?;
    assert_eq!(view.content, "reply in Chinese");

    let hits = memory_search(
        &db,
        &SearchQuery {
            text: "reply".to_string(),
            scopes: vec![scope],
            subject: Some("language".to_string()),
            attribute: Some("reply".to_string()),
            kinds: Vec::new(),
            as_of_valid: None,
            as_of_tx: None,
            vector: None,
            top_k: 5,
            mode: SearchMode::Current,
        },
        &ctx,
        &policy,
    )?;
    assert_eq!(
        hits.first().map(|hit| hit.record_id.as_str()),
        Some(record_id.as_str())
    );

    drop(db);
    common::cleanup(&path);
    Ok(())
}

#[test]
fn test_missing_or_revoked_grant_is_denied() -> Result<()> {
    let (db, path) = common::setup_db("grant-missing")?;
    let record_id = make_record(&db)?;
    let scope = Scope::user("u1");
    seed_role(&db, "agent-1", "reader", &scope)?;

    let policy = GrantPolicy::load(&db, "agent-1")?;
    let ctx = ReadContext {
        actor: "agent-1",
        purpose: "cross_session",
    };
    assert!(matches!(
        memory_read(&db, &record_id, None, true, &ctx, &policy),
        Err(MemoryError::NotFound)
    ));

    seed_grant(
        &db,
        "g1",
        "agent-1",
        &scope,
        "cross_session",
        1,
        Some(common::NOW),
    )?;
    let policy = GrantPolicy::load(&db, "agent-1")?;
    assert!(matches!(
        memory_read(&db, &record_id, None, true, &ctx, &policy),
        Err(MemoryError::NotFound)
    ));

    drop(db);
    common::cleanup(&path);
    Ok(())
}

#[test]
fn test_purpose_mismatch_is_denied() -> Result<()> {
    let (db, path) = common::setup_db("grant-purpose")?;
    let record_id = make_record(&db)?;
    let scope = Scope::user("u1");
    seed_role(&db, "agent-1", "reader", &scope)?;
    seed_grant(&db, "g1", "agent-1", &scope, "personalization", 1, None)?;

    let policy = GrantPolicy::load(&db, "agent-1")?;
    let ctx = ReadContext {
        actor: "agent-1",
        purpose: "cross_session",
    };
    assert!(matches!(
        memory_read(&db, &record_id, None, true, &ctx, &policy),
        Err(MemoryError::NotFound)
    ));

    drop(db);
    common::cleanup(&path);
    Ok(())
}

#[test]
fn test_reader_cannot_write_but_editor_can() -> Result<()> {
    let (db, path) = common::setup_db("grant-write")?;
    let scope = Scope::user("u1");
    common::add_event(&db, "E-1", "user", "user", "I prefer Chinese replies", "s1")?;

    seed_role(&db, "agent-1", "reader", &scope)?;
    let reader_policy = GrantPolicy::load(&db, "agent-1")?;
    let mut intent = common::user_intent(
        "E-1",
        "I prefer Chinese replies",
        "reply in Chinese",
        "language",
        "reply",
        "idem-reader-write",
    );
    intent.actor = "agent-1".to_string();
    assert!(matches!(
        write_memory(&db, intent, &reader_policy),
        Err(MemoryError::Denied)
    ));

    seed_role(&db, "agent-2", "editor", &scope)?;
    let editor_policy = GrantPolicy::load(&db, "agent-2")?;
    let mut intent = common::user_intent(
        "E-1",
        "I prefer Chinese replies",
        "reply in Chinese",
        "language",
        "reply",
        "idem-editor-write",
    );
    intent.actor = "agent-2".to_string();
    write_memory(&db, intent, &editor_policy)?;

    drop(db);
    common::cleanup(&path);
    Ok(())
}

#[test]
fn test_policy_snapshot_is_actor_bound() -> Result<()> {
    let (db, path) = common::setup_db("grant-actor")?;
    let record_id = make_record(&db)?;
    let scope = Scope::user("u1");
    seed_role(&db, "agent-1", "reader", &scope)?;
    seed_grant(&db, "g1", "agent-1", &scope, "cross_session", 1, None)?;

    let policy = GrantPolicy::load(&db, "agent-1")?;
    let ctx = ReadContext {
        actor: "agent-2",
        purpose: "cross_session",
    };
    assert!(matches!(
        memory_read(&db, &record_id, None, true, &ctx, &policy),
        Err(MemoryError::NotFound)
    ));

    drop(db);
    common::cleanup(&path);
    Ok(())
}

#[test]
fn test_admin_metadata_only_without_break_glass() -> Result<()> {
    let (db, path) = common::setup_db("grant-admin")?;
    let record_id = make_record(&db)?;
    let scope = Scope::user("u1");
    seed_role(&db, "admin-1", "admin", &scope)?;
    seed_grant(&db, "g1", "admin-1", &scope, "cross_session", 1, None)?;

    let policy = GrantPolicy::load(&db, "admin-1")?;
    let ctx = ReadContext {
        actor: "admin-1",
        purpose: "cross_session",
    };
    // Body read is withheld: admin gets metadata-only, not NotFound.
    let meta = memory_read(&db, &record_id, None, true, &ctx, &policy)?;
    assert!(meta.content.is_empty(), "admin body must be withheld");
    assert_eq!(meta.status, "active");
    assert!(policy.allow_metadata(&ctx, &scope));

    let meta_ctx = ReadContext {
        actor: "admin-1",
        purpose: "break_glass:incident-42",
    };
    let view = memory_read(&db, &record_id, None, true, &meta_ctx, &policy)?;
    assert_eq!(view.content, "reply in Chinese");

    drop(db);
    common::cleanup(&path);
    Ok(())
}

#[test]
fn test_auditor_metadata_only() -> Result<()> {
    let (db, path) = common::setup_db("grant-auditor")?;
    let record_id = make_record(&db)?;
    let scope = Scope::user("u1");
    seed_role(&db, "aud-1", "auditor", &scope)?;
    seed_grant(&db, "g1", "aud-1", &scope, "cross_session", 1, None)?;

    let policy = GrantPolicy::load(&db, "aud-1")?;
    let ctx = ReadContext {
        actor: "aud-1",
        purpose: "cross_session",
    };
    assert!(policy.allow_metadata(&ctx, &scope));
    assert!(!policy.allow_quarantined(&ctx));
    let meta = memory_read(&db, &record_id, None, true, &ctx, &policy)?;
    assert!(meta.content.is_empty(), "auditor may not read bodies");

    drop(db);
    common::cleanup(&path);
    Ok(())
}

#[test]
fn test_quarantined_requires_break_glass() -> Result<()> {
    let (db, path) = common::setup_db("grant-quarantine")?;
    let record_id = make_record(&db)?;
    let scope = Scope::user("u1");
    seed_role(&db, "admin-1", "admin", &scope)?;
    seed_grant(&db, "g1", "admin-1", &scope, "cross_session", 1, None)?;

    db.write_tx(Priority::Background, {
        let id = record_id.clone();
        move |conn| {
            conn.execute(
                "UPDATE memory_record SET status='quarantined' WHERE id=?1",
                rusqlite::params![id],
            )?;
            Ok(())
        }
    })?;

    let policy = GrantPolicy::load(&db, "admin-1")?;
    let normal = ReadContext {
        actor: "admin-1",
        purpose: "cross_session",
    };
    assert!(matches!(
        memory_read(&db, &record_id, None, true, &normal, &policy),
        Err(MemoryError::NotFound)
    ));

    let break_glass = ReadContext {
        actor: "admin-1",
        purpose: "break_glass:review",
    };
    let view = memory_read(&db, &record_id, None, true, &break_glass, &policy)?;
    assert_eq!(view.status, "quarantined");

    drop(db);
    common::cleanup(&path);
    Ok(())
}
