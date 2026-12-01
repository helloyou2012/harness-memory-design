//! Tamper-evident audit chain: valid chain verifies, editing a row breaks it.

mod common;

use anyhow::Result;
use harness_memory::audit;
use harness_memory::policy::LocalOwnerPolicy;
use harness_memory::write::write_memory;

#[test]
fn test_audit_chain_verifies_and_detects_tamper() -> Result<()> {
    let (db, path) = common::setup_db("audit-chain")?;
    common::add_event(&db, "E-1", "user", "user", "I prefer Chinese replies", "s1")?;
    common::add_event(&db, "E-2", "user", "user", "I use pnpm", "s1")?;
    write_memory(
        &db,
        common::user_intent(
            "E-1",
            "I prefer Chinese replies",
            "reply in Chinese",
            "language",
            "reply",
            "a1",
        ),
        &LocalOwnerPolicy,
    )?;
    write_memory(
        &db,
        common::user_intent("E-2", "I use pnpm", "use pnpm", "pkg", "manager", "a2"),
        &LocalOwnerPolicy,
    )?;

    let report = db.read(audit::verify_chain)?;
    assert!(report.ok, "{report:?}");
    assert!(report.rows >= 2);

    // Tamper with an earlier audit row's reason; the chain must break.
    db.write_tx(harness_memory::db::Priority::Background, |conn| {
        conn.execute(
            "UPDATE audit_log SET reason='tampered' WHERE id=(SELECT MIN(id) FROM audit_log)",
            [],
        )?;
        Ok(())
    })?;
    let broken = db.read(audit::verify_chain)?;
    assert!(!broken.ok);
    assert!(broken.broken_at.is_some());

    drop(db);
    common::cleanup(&path);
    Ok(())
}

#[test]
fn test_deleting_a_row_breaks_chain() -> Result<()> {
    let (db, path) = common::setup_db("audit-delete")?;
    common::add_event(&db, "E-1", "user", "user", "I prefer Chinese replies", "s1")?;
    write_memory(
        &db,
        common::user_intent(
            "E-1",
            "I prefer Chinese replies",
            "reply in Chinese",
            "language",
            "reply",
            "d1",
        ),
        &LocalOwnerPolicy,
    )?;
    // Append a couple more chained entries directly.
    db.write_tx(harness_memory::db::Priority::Background, |conn| {
        for i in 0..3 {
            audit::append(
                conn,
                &audit::AuditEntry {
                    ts: common::NOW + i,
                    trace_id: None,
                    actor: "t".into(),
                    action: "read".into(),
                    resource_type: "memory".into(),
                    resource_id: format!("r{i}"),
                    decision: "allow".into(),
                    reason: "x".into(),
                    epoch: None,
                    meta: "{}".into(),
                },
            )?;
        }
        Ok(())
    })?;
    assert!(db.read(audit::verify_chain)?.ok);
    // Delete a middle row -> the next row's prev_hash no longer matches.
    db.write_tx(harness_memory::db::Priority::Background, |conn| {
        conn.execute(
            "DELETE FROM audit_log WHERE id=(SELECT MIN(id)+1 FROM audit_log)",
            [],
        )?;
        Ok(())
    })?;
    assert!(!db.read(audit::verify_chain)?.ok);
    drop(db);
    common::cleanup(&path);
    Ok(())
}
