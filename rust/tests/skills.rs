//! Skill registry tests: activate/load, digest mismatch, switching, usage.

mod common;

use std::fs;
use std::path::PathBuf;

use anyhow::Result;
use harness_memory::db::{MemoryDb, Priority};
use harness_memory::error::MemoryError;
use harness_memory::model::Scope;
use harness_memory::skill::SkillRegistry;

fn skill_root(tag: &str, body: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("harness-skill-{}-{}", std::process::id(), tag));
    let skill_dir = dir.join("db-migration");
    fs::create_dir_all(&skill_dir).expect("create skill dir");
    fs::write(skill_dir.join("SKILL.md"), body).expect("write SKILL.md");
    dir
}

fn count(db: &MemoryDb, sql: &str) -> Result<i64> {
    Ok(db.read(|conn| Ok(conn.query_row(sql, [], |row| row.get(0))?))?)
}

#[test]
fn test_register_activate_load_and_digest_mismatch() -> Result<()> {
    let (db, path) = common::setup_db("skill")?;
    let root = skill_root("base", "# DB migration\n\nRun migrations and rollback.\n");
    let skills = SkillRegistry::new(&root);
    let scope = Scope::user("u1");

    let registry = skills.clone();
    let write_scope = scope.clone();
    db.write_tx(Priority::Background, move |conn| {
        registry.register(
            conn,
            "db-migration",
            "1.0.0",
            "commit-a",
            &write_scope,
            "low",
            None,
        )?;
        Ok(())
    })?;

    let registry = skills.clone();
    let activate_scope = scope.clone();
    db.write_tx(Priority::Background, move |conn| {
        registry.activate(
            conn,
            "db-migration",
            &activate_scope,
            "commit-a",
            "u1",
            common::NOW,
        )?;
        Ok(())
    })?;

    let loaded = db.read(|conn| skills.load(conn, "db-migration", &scope))?;
    assert_eq!(loaded.version, "1.0.0");
    assert_eq!(loaded.commit_sha, "commit-a");
    assert!(loaded.body.contains("Run migrations"));

    fs::write(root.join("db-migration").join("SKILL.md"), "# tampered\n")?;
    let mismatch = db.read(|conn| skills.load(conn, "db-migration", &scope));
    assert!(matches!(mismatch, Err(MemoryError::DigestMismatch)));

    drop(db);
    common::cleanup(&path);
    let _ = fs::remove_dir_all(&root);
    Ok(())
}

#[test]
fn test_activate_switches_single_active_and_records_usage() -> Result<()> {
    let (db, path) = common::setup_db("skill-switch")?;
    let root = skill_root("switch", "# DB migration v1\n");
    let skills = SkillRegistry::new(&root);
    let scope = Scope::user("u1");

    let registry = skills.clone();
    let write_scope = scope.clone();
    db.write_tx(Priority::Background, move |conn| {
        registry.register(
            conn,
            "db-migration",
            "1.0.0",
            "commit-a",
            &write_scope,
            "low",
            None,
        )?;
        registry.activate(
            conn,
            "db-migration",
            &write_scope,
            "commit-a",
            "u1",
            common::NOW,
        )?;
        Ok(())
    })?;

    fs::write(
        root.join("db-migration").join("SKILL.md"),
        "# DB migration v2\n",
    )?;
    let registry = skills.clone();
    let switch_scope = scope.clone();
    db.write_tx(Priority::Background, move |conn| {
        registry.register(
            conn,
            "db-migration",
            "2.0.0",
            "commit-b",
            &switch_scope,
            "low",
            None,
        )?;
        registry.activate(
            conn,
            "db-migration",
            &switch_scope,
            "commit-b",
            "u1",
            common::NOW + 1,
        )?;
        Ok(())
    })?;

    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM skill_registry WHERE state='active'"
        )?,
        1
    );
    let active_sha: String = db.read(|conn| {
        Ok(conn.query_row(
            "SELECT commit_sha FROM skill_registry WHERE state='active'",
            [],
            |row| row.get(0),
        )?)
    })?;
    assert_eq!(active_sha, "commit-b");
    let loaded = db.read(|conn| skills.load(conn, "db-migration", &scope))?;
    assert!(loaded.body.contains("v2"));

    db.write_tx(Priority::Background, move |conn| {
        skills.record_usage(
            conn,
            "db-migration",
            "commit-b",
            Some("session-1"),
            "success",
            Some(120),
            common::NOW + 2,
        )?;
        Ok(())
    })?;
    assert_eq!(count(&db, "SELECT COUNT(*) FROM skill_usage")?, 1);

    drop(db);
    common::cleanup(&path);
    let _ = fs::remove_dir_all(&root);
    Ok(())
}
