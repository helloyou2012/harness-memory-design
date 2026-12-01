//! Git-backed Skill registry tests (system git).

mod common;

use std::fs;
use std::path::PathBuf;

use anyhow::Result;
use harness_memory::db::Priority;
use harness_memory::error::MemoryError;
use harness_memory::model::Scope;
use harness_memory::skill::SkillRegistry;

fn temp_root(tag: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("harness-git-skill-{}-{}", std::process::id(), tag));
    fs::create_dir_all(dir.join("db-migration")).unwrap();
    fs::write(
        dir.join("db-migration").join("SKILL.md"),
        "# DB migration v1\n",
    )
    .unwrap();
    dir
}

#[test]
fn test_git_commit_register_activate_load() -> Result<()> {
    let (db, db_path) = common::setup_db("git-skill")?;
    let root = temp_root("basic");
    let skills = SkillRegistry::new(&root);
    let scope = Scope::user("u1");

    let registry = skills.clone();
    let write_scope = scope.clone();
    let v1 = db.write_tx(Priority::Background, move |conn| {
        registry.commit_and_register(
            conn,
            "db-migration",
            "1.0.0",
            &write_scope,
            "low",
            None,
            "skill v1",
        )
    })?;
    assert!(v1.len() >= 7);
    assert!(skills
        .git()
        .show(&v1, "db-migration/SKILL.md")?
        .contains("v1"));

    let registry = skills.clone();
    let activate_scope = scope.clone();
    let activate_commit = v1.clone();
    db.write_tx(Priority::Background, move |conn| {
        registry.activate(
            conn,
            "db-migration",
            &activate_scope,
            &activate_commit,
            "u1",
            common::NOW,
        )?;
        Ok(())
    })?;
    let loaded = db.read(|conn| skills.load(conn, "db-migration", &scope))?;
    assert_eq!(loaded.commit_sha, v1);
    assert!(loaded.body.contains("v1"));

    // Path traversal is rejected before invoking git.
    assert!(matches!(
        skills.git().show("HEAD", "../etc/passwd"),
        Err(MemoryError::InvalidIntent(_))
    ));

    drop(db);
    common::cleanup(&db_path);
    let _ = fs::remove_dir_all(&root);
    Ok(())
}

#[test]
fn test_git_version_switch_keeps_old_commit_readable() -> Result<()> {
    let (db, db_path) = common::setup_db("git-skill-switch")?;
    let root = temp_root("switch");
    let skills = SkillRegistry::new(&root);
    let scope = Scope::user("u1");

    let registry = skills.clone();
    let write_scope = scope.clone();
    let v1 = db.write_tx(Priority::Background, move |conn| {
        registry.commit_and_register(
            conn,
            "db-migration",
            "1.0.0",
            &write_scope,
            "low",
            None,
            "skill v1",
        )
    })?;

    fs::write(
        root.join("db-migration").join("SKILL.md"),
        "# DB migration v2\n",
    )?;
    let registry = skills.clone();
    let write_scope = scope.clone();
    let v2 = db.write_tx(Priority::Background, move |conn| {
        registry.commit_and_register(
            conn,
            "db-migration",
            "2.0.0",
            &write_scope,
            "low",
            None,
            "skill v2",
        )
    })?;
    assert_ne!(v1, v2);
    assert!(skills
        .git()
        .show(&v1, "db-migration/SKILL.md")?
        .contains("v1"));
    assert!(skills
        .git()
        .show(&v2, "db-migration/SKILL.md")?
        .contains("v2"));

    let registry = skills.clone();
    let activate_scope = scope.clone();
    db.write_tx(Priority::Background, move |conn| {
        registry.activate(
            conn,
            "db-migration",
            &activate_scope,
            &v2,
            "u1",
            common::NOW,
        )?;
        Ok(())
    })?;
    let loaded = db.read(|conn| skills.load(conn, "db-migration", &scope))?;
    assert_eq!(loaded.version, "2.0.0");
    assert!(loaded.body.contains("v2"));

    drop(db);
    common::cleanup(&db_path);
    let _ = fs::remove_dir_all(&root);
    Ok(())
}
