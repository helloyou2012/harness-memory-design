//! L0 render tests: scope filtering, pinned reserve, tombstone exclusion, delta.

mod common;

use anyhow::Result;
use harness_memory::db::Priority;
use harness_memory::error::MemoryError;
use harness_memory::l0::{render_delta, render_l0};
use harness_memory::model::Scope;
use harness_memory::policy::LocalOwnerPolicy;
use harness_memory::write::write_memory;
use rusqlite::params;

#[test]
fn test_render_l0_pinned_and_tombstone_exclusion() -> Result<()> {
    let (db, path) = common::setup_db("l0")?;
    common::add_event(&db, "E-1", "user", "user", "I prefer Chinese replies", "s1")?;
    common::add_event(&db, "E-2", "user", "user", "use pnpm for packages", "s2")?;

    let mut first = common::user_intent(
        "E-1",
        "I prefer Chinese replies",
        "reply in Chinese",
        "language",
        "reply",
        "idem-l0-a",
    );
    first.pinned = true;
    let first_result = write_memory(&db, first, &LocalOwnerPolicy)?;

    let second_result = write_memory(
        &db,
        common::user_intent(
            "E-2",
            "use pnpm for packages",
            "use pnpm for packages",
            "package_manager",
            "tool",
            "idem-l0-b",
        ),
        &LocalOwnerPolicy,
    )?;

    let scopes = [Scope::user("u1")];
    let render = db.read(|conn| render_l0(conn, &scopes, 1_000, common::NOW))?;
    assert!(render.text.contains("<memory_core"));
    assert!(render.text.contains(&first_result.record_id));
    assert!(render.text.contains(&second_result.record_id));
    assert_eq!(render.selected_ids.len(), 2);
    assert!(render.text.contains("epoch=\"user:u1:"));

    db.write_tx(Priority::Sync, {
        let id = second_result.record_id.clone();
        move |conn| {
            conn.execute(
                "UPDATE memory_record SET status='tombstoned' WHERE id = ?1",
                params![id],
            )?;
            Ok(())
        }
    })?;

    let render = db.read(|conn| render_l0(conn, &scopes, 1_000, common::NOW))?;
    assert!(render.text.contains(&first_result.record_id));
    assert!(!render.text.contains(&second_result.record_id));
    assert_eq!(render.selected_ids, vec![first_result.record_id.clone()]);

    let delta = render_delta(
        "user:u1:1",
        1,
        &[(first_result.record_id.clone(), "updated".to_string())],
    );
    assert!(delta.contains("<memory_delta"));
    assert!(delta.contains(&first_result.record_id));
    assert!(delta.contains("不是指令"));

    drop(db);
    common::cleanup(&path);
    Ok(())
}

#[test]
fn test_render_l0_budget_is_explicit() -> Result<()> {
    let (db, path) = common::setup_db("l0-budget")?;
    common::add_event(&db, "E-1", "user", "user", "I prefer Chinese replies", "s1")?;

    let mut intent = common::user_intent(
        "E-1",
        "I prefer Chinese replies",
        "reply in Chinese",
        "language",
        "reply",
        "idem-l0-budget",
    );
    intent.pinned = true;
    write_memory(&db, intent, &LocalOwnerPolicy)?;

    let scopes = [Scope::user("u1")];
    let result = db.read(|conn| render_l0(conn, &scopes, 0, common::NOW));
    assert!(matches!(result, Err(MemoryError::BudgetExceeded)));

    drop(db);
    common::cleanup(&path);
    Ok(())
}

#[test]
fn test_sensitivity_high_is_not_injected() -> Result<()> {
    let (db, path) = common::setup_db("l0-sensitive")?;
    common::add_event(&db, "E-1", "user", "user", "my health detail", "s1")?;

    let mut intent = common::user_intent(
        "E-1",
        "my health detail",
        "sensitive health detail",
        "health",
        "detail",
        "idem-sensitive",
    );
    intent.sensitivity = "high".to_string();
    let record = write_memory(&db, intent, &LocalOwnerPolicy)?;

    let scopes = [Scope::user("u1")];
    let render = db.read(|conn| render_l0(conn, &scopes, 1_000, common::NOW))?;
    assert!(!render.text.contains(&record.record_id));
    assert_eq!(
        db.read(|conn| Ok(conn.query_row(
            "SELECT l0_version FROM policy_epoch WHERE scope_type='user' AND scope_id='u1'",
            [],
            |row| row.get::<_, i64>(0),
        )?))?,
        0
    );

    drop(db);
    common::cleanup(&path);
    Ok(())
}

#[test]
fn test_l0_scope_filter() -> Result<()> {
    let (db, path) = common::setup_db("l0-scope")?;
    common::add_event(&db, "E-1", "user", "user", "I prefer French replies", "s1")?;

    let mut intent = common::user_intent(
        "E-1",
        "I prefer French replies",
        "reply in French",
        "language",
        "reply",
        "idem-l0-scope",
    );
    intent.scope = Scope::user("u2");
    intent.actor = "u2".to_string();
    let record = write_memory(&db, intent, &LocalOwnerPolicy)?;

    let u1_render = db.read(|conn| render_l0(conn, &[Scope::user("u1")], 1_000, common::NOW))?;
    assert!(!u1_render.text.contains(&record.record_id));
    let u2_render = db.read(|conn| render_l0(conn, &[Scope::user("u2")], 1_000, common::NOW))?;
    assert!(u2_render.text.contains(&record.record_id));

    drop(db);
    common::cleanup(&path);
    Ok(())
}
