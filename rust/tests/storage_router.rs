//! Multi-tenant storage routing: one DB per physical boundary.

use std::fs;
use std::path::PathBuf;

use anyhow::Result;
use harness_memory::db::DbConfig;
use harness_memory::model::Scope;
use harness_memory::policy::LocalOwnerPolicy;
use harness_memory::storage::{bootstrap, ScopeRouter, StorageLayout};
use harness_memory::write::write_memory;

const NOW: i64 = 1_700_000_000_000;

fn root(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("harness-storage-{}-{}", std::process::id(), tag));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn router(root: &PathBuf) -> ScopeRouter {
    ScopeRouter::new(StorageLayout::new(root), DbConfig::default())
}

#[test]
fn test_personal_and_shared_scopes_route_to_different_files() -> Result<()> {
    let dir = root("route");
    let router = router(&dir);
    let user = Scope::user("u1");
    let project = Scope::project("p9");

    let user_path = router.layout().path_for("t1", &user);
    let project_path = router.layout().path_for("t1", &project);
    let other_tenant = router.layout().path_for("t2", &project);
    assert_ne!(user_path, project_path);
    assert_ne!(project_path, other_tenant);
    assert!(user_path.ends_with("tenant/t1/user/u1/memory.db"));

    let user_db = router.db_for("t1", &user)?;
    let project_db = router.db_for("t1", &project)?;
    assert_ne!(user_db.path(), project_db.path());

    // Cached: same handle for the same scope.
    let again = router.db_for("t1", &user)?;
    assert_eq!(again.path(), user_db.path());

    // Every routed DB has schema v2 from bootstrap.
    let version: i64 = user_db.read(|conn| {
        Ok(
            conn.query_row("SELECT MAX(version) FROM schema_version", [], |row| {
                row.get(0)
            })?,
        )
    })?;
    assert_eq!(version, 2);

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn test_writes_stay_inside_their_scope_database() -> Result<()> {
    let dir = root("isolation");
    let router = router(&dir);
    let tenant = "t1";

    let user_db = router.db_for(tenant, &Scope::user("u1"))?;
    let project_db = router.db_for(tenant, &Scope::project("p9"))?;

    // Seed an event in the user DB only.
    user_db.write_tx(harness_memory::db::Priority::Background, |conn| {
        conn.execute(
            "INSERT INTO raw_event(id, session_id, seq, role, type, payload, source_trust, \
             owner_user, created_at) VALUES ('E-1','s1',1,'user','message','I prefer Chinese',\
             'user','u1',?1)",
            rusqlite::params![NOW],
        )?;
        Ok(())
    })?;

    let user_intent = harness_memory::model::WriteIntent {
        op: harness_memory::model::WriteOp::Create,
        kind: harness_memory::model::Kind::Preference,
        scope: Scope::user("u1"),
        subject: "language".to_string(),
        attribute: "reply".to_string(),
        content: "reply in Chinese".to_string(),
        summary: None,
        provenance: harness_memory::model::Provenance::UserStated,
        source_trust: harness_memory::model::SourceTrust::User,
        layer: harness_memory::model::Layer::L0,
        pinned: false,
        sensitivity: "none".to_string(),
        evidence: vec![harness_memory::model::EvidenceRef {
            event_id: "E-1".to_string(),
            quote: Some("I prefer Chinese".to_string()),
        }],
        condition_json: None,
        idem_key: Some("iso-1".to_string()),
        expected_row_version: None,
        actor: "u1".to_string(),
        origin: "test".to_string(),
    };
    write_memory(&user_db, user_intent, &LocalOwnerPolicy)?;

    let user_records: i64 = user_db.read(|conn| {
        Ok(conn.query_row("SELECT COUNT(*) FROM memory_record", [], |row| row.get(0))?)
    })?;
    let project_records: i64 = project_db.read(|conn| {
        Ok(conn.query_row("SELECT COUNT(*) FROM memory_record", [], |row| row.get(0))?)
    })?;
    assert_eq!(user_records, 1);
    assert_eq!(project_records, 0, "tenant/scope DBs must not share rows");

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn test_group_returns_one_db_per_file() -> Result<()> {
    let dir = root("group");
    let router = router(&dir);
    let scopes = vec![Scope::user("u1"), Scope::user("u1"), Scope::project("p9")];
    let groups = router.group("t1", &scopes)?;
    assert_eq!(groups.len(), 2);
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn test_bootstrap_is_idempotent() -> Result<()> {
    let dir = root("bootstrap");
    let path = dir.join("memory.db");
    assert!(bootstrap(&path)?, "first bootstrap creates schema");
    assert!(!bootstrap(&path)?, "second bootstrap is a no-op");
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn test_validate_scope_stays_under_root() -> Result<()> {
    let dir = root("validate");
    let router = router(&dir);
    router.validate_scope("t1", &Scope::user("u1"))?;
    // Path traversal in scope ids is neutralised by the sanitiser, so the
    // resolved path must still be under the root.
    let crafted = Scope::user("../../etc");
    router.validate_scope("t1", &crafted)?;
    let path = router.layout().path_for("t1", &crafted);
    assert!(path.starts_with(router.layout().root()));
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

use harness_memory::fanout;
use harness_memory::forget::ForgetMode;

#[test]
fn test_membership_syncs_role_binding() -> Result<()> {
    let dir = root("membership");
    let router = router(&dir);
    let project = Scope::project("p9");

    router.add_member("t1", &project, "alice", "editor", 1_000)?;
    let db = router.db_for("t1", &project)?;
    let roles: Vec<String> = db.read(|conn| {
        Ok(conn
            .prepare("SELECT role FROM role_binding WHERE actor='alice'")?
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    })?;
    assert_eq!(roles, vec!["editor".to_string()]);
    assert_eq!(router.members("t1", &project)?.len(), 1);

    // Membership changes bump epoch so cached grants invalidate.
    let epoch_before: i64 = db.read(|conn| {
        Ok(conn.query_row(
            "SELECT epoch FROM policy_epoch WHERE scope_type='project' AND scope_id='p9'",
            [],
            |row| row.get(0),
        )?)
    })?;
    router.remove_member("t1", &project, "alice", 2_000)?;
    assert!(router.members("t1", &project)?.is_empty());
    let epoch_after: i64 = db.read(|conn| {
        Ok(conn.query_row(
            "SELECT epoch FROM policy_epoch WHERE scope_type='project' AND scope_id='p9'",
            [],
            |row| row.get(0),
        )?)
    })?;
    assert_eq!(epoch_after, epoch_before + 1);

    // User scopes refuse membership (single owner).
    assert!(router
        .add_member("t1", &Scope::user("u1"), "alice", "reader", 3_000)
        .is_err());
    assert!(router
        .add_member("t1", &project, "alice", "superuser", 3_000)
        .is_err());

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn test_forget_user_fans_out_across_tenant_databases() -> Result<()> {
    let dir = root("fanout");
    let router = router(&dir);
    let user = Scope::user("u1");
    let project = Scope::project("p9");

    // Create both databases, then give each one a user-owned record.
    let user_db = router.db_for("t1", &user)?;
    let project_db = router.db_for("t1", &project)?;
    for (db, event_id) in [(&user_db, "E-u"), (&project_db, "E-p")] {
        db.write_tx(harness_memory::db::Priority::Background, move |conn| {
            conn.execute(
                "INSERT INTO raw_event(id, session_id, seq, role, type, payload, source_trust, \
                 owner_user, created_at) VALUES (?1,'s1',1,'user','message','I prefer Chinese',\
                 'user','u1',1)",
                rusqlite::params![event_id],
            )?;
            Ok(())
        })?;
        harness_memory::write::write_memory(
            db,
            harness_memory::model::WriteIntent {
                op: harness_memory::model::WriteOp::Create,
                kind: harness_memory::model::Kind::Preference,
                scope: Scope::user("u1"),
                subject: "language".to_string(),
                attribute: "reply".to_string(),
                content: "reply in Chinese".to_string(),
                summary: None,
                provenance: harness_memory::model::Provenance::UserStated,
                source_trust: harness_memory::model::SourceTrust::User,
                layer: harness_memory::model::Layer::L1,
                pinned: false,
                sensitivity: "none".to_string(),
                evidence: vec![harness_memory::model::EvidenceRef {
                    event_id: event_id.to_string(),
                    quote: Some("I prefer Chinese".to_string()),
                }],
                condition_json: None,
                idem_key: Some(format!("fanout-{event_id}")),
                expected_row_version: None,
                actor: "u1".to_string(),
                origin: "test".to_string(),
            },
            &LocalOwnerPolicy,
        )?;
    }

    assert_eq!(router.tenant_databases("t1")?.len(), 2);
    let report = fanout::forget_user_everywhere(
        &router,
        "t1",
        "u1",
        ForgetMode::Hard,
        "admin",
        harness_memory::util::now_ms(),
    )?;
    assert_eq!(report.failed().len(), 0);
    assert_eq!(
        report.total_affected(),
        2,
        "both tenant DBs must be cleaned"
    );

    for db in [&user_db, &project_db] {
        let tombstoned: i64 = db.read(|conn| {
            Ok(conn.query_row(
                "SELECT COUNT(*) FROM memory_record WHERE status='tombstoned'",
                [],
                |row| row.get(0),
            )?)
        })?;
        assert_eq!(tombstoned, 1);
    }

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}
