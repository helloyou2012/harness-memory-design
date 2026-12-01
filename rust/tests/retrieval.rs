//! Retrieval tests: structured + text route, RRF, finalization, read view, and
//! recent-write supplemental recall.

mod common;

use anyhow::Result;
use harness_memory::db::{MemoryDb, Priority};
use harness_memory::error::MemoryError;
use harness_memory::model::{Kind, Scope};
use harness_memory::policy::{LocalOwnerPolicy, ReadContext};
use harness_memory::retrieval::{memory_read, memory_search, SearchMode, SearchQuery};
use harness_memory::write::write_memory;
use rusqlite::params;

fn ctx(actor: &str) -> ReadContext<'_> {
    ReadContext {
        actor,
        purpose: "cross_session",
    }
}

fn search_as(
    db: &MemoryDb,
    text: &str,
    scopes: Vec<Scope>,
    actor: &str,
) -> Result<Vec<harness_memory::retrieval::SearchHit>> {
    let context = ctx(actor);
    Ok(memory_search(
        db,
        &SearchQuery {
            text: text.to_string(),
            scopes,
            subject: None,
            attribute: None,
            kinds: Vec::new(),
            as_of_valid: None,
            as_of_tx: None,
            vector: None,
            top_k: 5,
            mode: SearchMode::Current,
        },
        &context,
        &LocalOwnerPolicy,
    )?)
}

fn search(
    db: &MemoryDb,
    text: &str,
    scopes: Vec<Scope>,
) -> Result<Vec<harness_memory::retrieval::SearchHit>> {
    search_as(db, text, scopes, "u1")
}

#[test]
fn test_structured_and_text_search() -> Result<()> {
    let (db, path) = common::setup_db("search")?;
    common::create_fts(&db)?;
    common::add_event(&db, "E-1", "user", "user", "I prefer Chinese replies", "s1")?;
    common::add_event(&db, "E-2", "user", "user", "use pnpm for packages", "s2")?;

    let first = write_memory(
        &db,
        common::user_intent(
            "E-1",
            "I prefer Chinese replies",
            "reply in Chinese",
            "language",
            "reply",
            "idem-search-a",
        ),
        &LocalOwnerPolicy,
    )?;
    let second = write_memory(
        &db,
        common::user_intent(
            "E-2",
            "use pnpm for packages",
            "use pnpm for packages",
            "package_manager",
            "tool",
            "idem-search-b",
        ),
        &LocalOwnerPolicy,
    )?;
    common::index_record(&db, &first.record_id, first.version)?;
    common::index_record(&db, &second.record_id, second.version)?;

    let text_hits = search(&db, "Chinese", vec![Scope::user("u1")])?;
    assert_eq!(
        text_hits.first().map(|hit| hit.record_id.as_str()),
        Some(first.record_id.as_str())
    );

    let structured_ctx = ctx("u1");
    let structured = memory_search(
        &db,
        &SearchQuery {
            text: "reply".to_string(),
            scopes: vec![Scope::user("u1")],
            subject: Some("language".to_string()),
            attribute: Some("reply".to_string()),
            kinds: Vec::new(),
            as_of_valid: None,
            as_of_tx: None,
            vector: None,
            top_k: 5,
            mode: SearchMode::Current,
        },
        &structured_ctx,
        &LocalOwnerPolicy,
    )?;
    assert_eq!(
        structured.first().map(|hit| hit.record_id.as_str()),
        Some(first.record_id.as_str())
    );

    let kind_ctx = ctx("u1");
    let facts_only = memory_search(
        &db,
        &SearchQuery {
            text: "Chinese".to_string(),
            scopes: vec![Scope::user("u1")],
            subject: None,
            attribute: None,
            kinds: vec![Kind::Fact],
            as_of_valid: None,
            as_of_tx: None,
            vector: None,
            top_k: 5,
            mode: SearchMode::Current,
        },
        &kind_ctx,
        &LocalOwnerPolicy,
    )?;
    assert!(facts_only.is_empty());

    drop(db);
    common::cleanup(&path);
    Ok(())
}

#[test]
fn test_tombstoned_record_is_filtered() -> Result<()> {
    let (db, path) = common::setup_db("search-tombstone")?;
    common::create_fts(&db)?;
    common::add_event(&db, "E-1", "user", "user", "I prefer Chinese replies", "s1")?;
    let record = write_memory(
        &db,
        common::user_intent(
            "E-1",
            "I prefer Chinese replies",
            "reply in Chinese",
            "language",
            "reply",
            "idem-tomb",
        ),
        &LocalOwnerPolicy,
    )?;
    common::index_record(&db, &record.record_id, record.version)?;

    let hits = search(&db, "Chinese", vec![Scope::user("u1")])?;
    assert!(!hits.is_empty());

    db.write_tx(Priority::Sync, {
        let id = record.record_id.clone();
        move |conn| {
            conn.execute(
                "UPDATE memory_record SET status='tombstoned' WHERE id=?1",
                params![id],
            )?;
            Ok(())
        }
    })?;

    let hits = search(&db, "Chinese", vec![Scope::user("u1")])?;
    assert!(hits.is_empty());
    let read_ctx = ctx("u1");
    assert!(matches!(
        memory_read(
            &db,
            &record.record_id,
            None,
            true,
            &read_ctx,
            &LocalOwnerPolicy
        ),
        Err(MemoryError::NotFound)
    ));

    drop(db);
    common::cleanup(&path);
    Ok(())
}

#[test]
fn test_scope_isolation() -> Result<()> {
    let (db, path) = common::setup_db("search-scope")?;
    common::create_fts(&db)?;
    common::add_event(&db, "E-1", "user", "user", "I prefer French replies", "s1")?;

    let mut intent = common::user_intent(
        "E-1",
        "I prefer French replies",
        "reply in French",
        "language",
        "reply",
        "idem-u2",
    );
    intent.scope = Scope::user("u2");
    intent.actor = "u2".to_string();
    let record = write_memory(&db, intent, &LocalOwnerPolicy)?;
    common::index_record(&db, &record.record_id, record.version)?;

    let u1_hits = search(&db, "French", vec![Scope::user("u1")])?;
    assert!(u1_hits.is_empty());
    let u2_hits = search_as(&db, "French", vec![Scope::user("u2")], "u2")?;
    assert_eq!(
        u2_hits.first().map(|hit| hit.record_id.as_str()),
        Some(record.record_id.as_str())
    );

    let denied_ctx = ctx("u1");
    let denied = memory_search(
        &db,
        &SearchQuery {
            text: "French".to_string(),
            scopes: vec![Scope::user("u2")],
            subject: None,
            attribute: None,
            kinds: Vec::new(),
            as_of_valid: None,
            as_of_tx: None,
            vector: None,
            top_k: 5,
            mode: SearchMode::Current,
        },
        &denied_ctx,
        &LocalOwnerPolicy,
    );
    assert!(matches!(denied, Err(MemoryError::Denied)));

    drop(db);
    common::cleanup(&path);
    Ok(())
}

#[test]
fn test_recent_write_supplemental_recall() -> Result<()> {
    let (db, path) = common::setup_db("search-supplemental")?;
    common::create_fts(&db)?;
    common::add_event(
        &db,
        "E-1",
        "user",
        "user",
        "use Kubernetes for deployment",
        "s1",
    )?;

    // Deliberately do not index this record: the supplemental route reads the
    // main table for tx_from > watermark.
    let record = write_memory(
        &db,
        common::user_intent(
            "E-1",
            "use Kubernetes for deployment",
            "use Kubernetes for deployment",
            "deployment",
            "orchestrator",
            "idem-supplemental",
        ),
        &LocalOwnerPolicy,
    )?;

    let hits = search(&db, "Kubernetes", vec![Scope::user("u1")])?;
    assert_eq!(
        hits.first().map(|hit| hit.record_id.as_str()),
        Some(record.record_id.as_str())
    );

    drop(db);
    common::cleanup(&path);
    Ok(())
}

#[test]
fn test_as_of_tx_returns_historical_version() -> Result<()> {
    let (db, path) = common::setup_db("history")?;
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
            "idem-history-a",
        ),
        &LocalOwnerPolicy,
    )?;
    let mut second = common::user_intent(
        "E-2",
        "I now prefer bilingual",
        "reply bilingually",
        "language",
        "reply",
        "idem-history-b",
    );
    second.op = harness_memory::model::WriteOp::Correct;
    let corrected = write_memory(&db, second, &LocalOwnerPolicy)?;
    assert_eq!(corrected.record_id, first.record_id);

    // Pin deterministic tx intervals: v1 [1000, 2000), v2 [2000, ∞).
    db.write_tx(Priority::Sync, {
        let id = first.record_id.clone();
        move |conn| {
            conn.execute(
                "UPDATE memory_version SET tx_from=1000, tx_to=2000 \
                 WHERE record_id=?1 AND version=1",
                params![id],
            )?;
            conn.execute(
                "UPDATE memory_version SET tx_from=2000, tx_to=NULL \
                 WHERE record_id=?1 AND version=2",
                params![id],
            )?;
            Ok(())
        }
    })?;

    let history_ctx = ctx("u1");
    let at_1500 = memory_search(
        &db,
        &SearchQuery {
            text: "reply".to_string(),
            scopes: vec![Scope::user("u1")],
            subject: Some("language".to_string()),
            attribute: Some("reply".to_string()),
            kinds: Vec::new(),
            as_of_valid: None,
            as_of_tx: Some(1_500),
            vector: None,
            top_k: 5,
            mode: SearchMode::History,
        },
        &history_ctx,
        &LocalOwnerPolicy,
    )?;
    assert_eq!(at_1500.first().map(|hit| hit.version), Some(1));

    let at_2000 = memory_search(
        &db,
        &SearchQuery {
            text: "reply".to_string(),
            scopes: vec![Scope::user("u1")],
            subject: Some("language".to_string()),
            attribute: Some("reply".to_string()),
            kinds: Vec::new(),
            as_of_valid: None,
            as_of_tx: Some(2_000),
            vector: None,
            top_k: 5,
            mode: SearchMode::History,
        },
        &history_ctx,
        &LocalOwnerPolicy,
    )?;
    assert_eq!(at_2000.first().map(|hit| hit.version), Some(2));

    let before_creation = memory_search(
        &db,
        &SearchQuery {
            text: "reply".to_string(),
            scopes: vec![Scope::user("u1")],
            subject: Some("language".to_string()),
            attribute: Some("reply".to_string()),
            kinds: Vec::new(),
            as_of_valid: None,
            as_of_tx: Some(500),
            vector: None,
            top_k: 5,
            mode: SearchMode::History,
        },
        &history_ctx,
        &LocalOwnerPolicy,
    )?;
    assert!(before_creation.is_empty());

    drop(db);
    common::cleanup(&path);
    Ok(())
}

#[test]
fn test_memory_read_returns_evidence_and_edges() -> Result<()> {
    let (db, path) = common::setup_db("read")?;
    common::add_event(&db, "E-1", "user", "user", "I prefer Chinese replies", "s1")?;

    let record = write_memory(
        &db,
        common::user_intent(
            "E-1",
            "I prefer Chinese replies",
            "reply in Chinese",
            "language",
            "reply",
            "idem-read",
        ),
        &LocalOwnerPolicy,
    )?;

    let read_ctx = ctx("u1");
    let view = memory_read(
        &db,
        &record.record_id,
        None,
        true,
        &read_ctx,
        &LocalOwnerPolicy,
    )?;
    assert_eq!(view.status, "active");
    assert_eq!(view.content, "reply in Chinese");
    assert_eq!(view.evidence_refs.len(), 1);
    assert_eq!(view.evidence_refs[0].event_id, "E-1");
    assert!(view.edges.is_empty());

    drop(db);
    common::cleanup(&path);
    Ok(())
}

#[test]
fn test_as_of_valid_filters_current_version() -> Result<()> {
    let (db, path) = common::setup_db("valid-time")?;
    common::add_event(&db, "E-1", "user", "user", "I prefer Chinese replies", "s1")?;
    let record = write_memory(
        &db,
        common::user_intent(
            "E-1",
            "I prefer Chinese replies",
            "reply in Chinese",
            "language",
            "reply",
            "idem-valid",
        ),
        &LocalOwnerPolicy,
    )?;

    db.write_tx(Priority::Sync, {
        let id = record.record_id.clone();
        move |conn| {
            conn.execute(
                "UPDATE memory_version SET valid_from=1000, valid_to=2000 \
                 WHERE record_id=?1 AND version=1",
                params![id],
            )?;
            Ok(())
        }
    })?;

    let ctx = ctx("u1");
    let query = |as_of_valid| SearchQuery {
        text: "reply".to_string(),
        scopes: vec![Scope::user("u1")],
        subject: Some("language".to_string()),
        attribute: Some("reply".to_string()),
        kinds: Vec::new(),
        as_of_valid,
        as_of_tx: None,
        vector: None,
        top_k: 5,
        mode: SearchMode::Current,
    };

    let inside = memory_search(&db, &query(Some(1_500)), &ctx, &LocalOwnerPolicy)?;
    assert_eq!(
        inside.first().map(|hit| hit.record_id.as_str()),
        Some(record.record_id.as_str())
    );
    let outside = memory_search(&db, &query(Some(2_500)), &ctx, &LocalOwnerPolicy)?;
    assert!(outside.is_empty());

    drop(db);
    common::cleanup(&path);
    Ok(())
}

#[test]
fn test_empty_query_is_rejected() -> Result<()> {
    let (db, path) = common::setup_db("empty-query")?;
    let ctx = ctx("u1");
    let result = memory_search(
        &db,
        &SearchQuery {
            text: "   ".to_string(),
            scopes: vec![Scope::user("u1")],
            subject: None,
            attribute: None,
            kinds: Vec::new(),
            as_of_valid: None,
            as_of_tx: None,
            vector: None,
            top_k: 5,
            mode: SearchMode::Current,
        },
        &ctx,
        &LocalOwnerPolicy,
    );
    assert!(matches!(result, Err(MemoryError::InvalidIntent(_))));

    drop(db);
    common::cleanup(&path);
    Ok(())
}

#[test]
fn test_memory_read_denied_for_other_user() -> Result<()> {
    let (db, path) = common::setup_db("read-denied")?;
    common::add_event(&db, "E-1", "user", "user", "I prefer Chinese replies", "s1")?;
    let record = write_memory(
        &db,
        common::user_intent(
            "E-1",
            "I prefer Chinese replies",
            "reply in Chinese",
            "language",
            "reply",
            "idem-read-denied",
        ),
        &LocalOwnerPolicy,
    )?;

    let other_ctx = ctx("u2");
    assert!(matches!(
        memory_read(
            &db,
            &record.record_id,
            None,
            true,
            &other_ctx,
            &LocalOwnerPolicy
        ),
        Err(MemoryError::NotFound)
    ));

    drop(db);
    common::cleanup(&path);
    Ok(())
}

#[test]
fn test_vector_route_orders_by_cosine() -> Result<()> {
    let (db, path) = common::setup_db("vector")?;
    common::add_event(&db, "E-1", "user", "user", "I prefer Chinese replies", "s1")?;
    common::add_event(
        &db,
        "E-2",
        "user",
        "user",
        "use Kubernetes for deployment",
        "s2",
    )?;

    let first = write_memory(
        &db,
        common::user_intent(
            "E-1",
            "I prefer Chinese replies",
            "reply in Chinese",
            "language",
            "reply",
            "idem-vector-a",
        ),
        &LocalOwnerPolicy,
    )?;
    let second = write_memory(
        &db,
        common::user_intent(
            "E-2",
            "use Kubernetes for deployment",
            "use Kubernetes for deployment",
            "deployment",
            "orchestrator",
            "idem-vector-b",
        ),
        &LocalOwnerPolicy,
    )?;

    db.write_tx(Priority::Sync, {
        let first_id = first.record_id.clone();
        let second_id = second.record_id.clone();
        move |conn| {
            harness_memory::vector::put(conn, &first_id, 1, "test", &[1.0, 0.0], common::NOW)?;
            harness_memory::vector::put(conn, &second_id, 1, "test", &[0.0, 1.0], common::NOW)?;
            Ok(())
        }
    })?;

    let ctx = ctx("u1");
    let hits = memory_search(
        &db,
        &SearchQuery {
            text: "semantic".to_string(),
            scopes: vec![Scope::user("u1")],
            subject: None,
            attribute: None,
            kinds: Vec::new(),
            as_of_valid: None,
            as_of_tx: None,
            vector: Some(vec![0.9, 0.1]),
            top_k: 5,
            mode: SearchMode::Current,
        },
        &ctx,
        &LocalOwnerPolicy,
    )?;
    assert_eq!(
        hits.first().map(|hit| hit.record_id.as_str()),
        Some(first.record_id.as_str())
    );

    drop(db);
    common::cleanup(&path);
    Ok(())
}
