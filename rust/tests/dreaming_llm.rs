//! LLM-driven Dreaming with hard-rule verification.

mod common;

use anyhow::Result;
use harness_memory::dreaming_llm::{LlmDreaming, ReflectionOutcome};
use harness_memory::model::Scope;
use harness_memory::policy::LocalOwnerPolicy;
use harness_memory::providers::{ChatModel, ChatRequest, ChatResponse, MockChatModel};
use harness_memory::write::write_memory;

#[test]
fn test_merge_suggestion_rejects_unsupported_claims() -> Result<()> {
    let model = MockChatModel::new([
        "{\"action\":\"merge\",\"keep_id\":\"P-1\",\"merged_content\":\"reply in Chinese\",\"unsupported_claims\":[\"a new fact\"],\"rationale\":\"x\"}".to_string(),
    ]);
    let dreaming = LlmDreaming::new(model, "mock");
    let suggestion = dreaming.suggest_merge(
        "P-1",
        "reply in Chinese",
        "user_stated",
        "P-2",
        "reply in Chinese",
        "user_stated",
    )?;
    assert!(suggestion.is_none());
    Ok(())
}

#[test]
fn test_merge_suggestion_rejects_introduced_words() -> Result<()> {
    let model = MockChatModel::new([
        "{\"action\":\"merge\",\"keep_id\":\"P-1\",\"merged_content\":\"reply in Chinese with Kubernetes\",\"unsupported_claims\":[],\"rationale\":\"x\"}".to_string(),
    ]);
    let dreaming = LlmDreaming::new(model, "mock");
    let suggestion = dreaming.suggest_merge(
        "P-1",
        "reply in Chinese",
        "user_stated",
        "P-2",
        "reply in Chinese",
        "user_stated",
    )?;
    assert!(suggestion.is_none());
    Ok(())
}

#[test]
fn test_merge_suggestion_accepts_grounded_merge() -> Result<()> {
    let model = MockChatModel::new([
        "{\"action\":\"merge\",\"keep_id\":\"P-1\",\"merged_content\":\"reply in Chinese\",\"unsupported_claims\":[],\"rationale\":\"x\"}".to_string(),
    ]);
    let dreaming = LlmDreaming::new(model, "mock");
    let suggestion = dreaming.suggest_merge(
        "P-1",
        "reply in Chinese",
        "user_stated",
        "P-2",
        "reply in Chinese",
        "user_stated",
    )?;
    assert!(suggestion.is_some());
    assert_eq!(suggestion.unwrap().keep_id, "P-1");
    Ok(())
}

#[test]
fn test_reflection_rejects_unknown_cited_segments() -> Result<()> {
    let model = MockChatModel::new([
        "{\"verdict\":\"supports\",\"cited_segment_ids\":[\"missing\"],\"notes\":\"x\"}"
            .to_string(),
    ]);
    let dreaming = LlmDreaming::new(model, "mock");
    let suggestion = dreaming.suggest_reflection(
        "reply in Chinese",
        "user_stated",
        &[("E-1".to_string(), "reply in Chinese".to_string())],
    )?;
    assert_eq!(suggestion.verdict, "insufficient");
    Ok(())
}

#[test]
fn test_user_stated_cannot_be_invalidated_by_llm_alone() -> Result<()> {
    let (db, path) = common::setup_db("dream-guard")?;
    common::add_event(&db, "E-1", "user", "user", "I prefer Chinese", "s1")?;
    let record = write_memory(
        &db,
        common::user_intent(
            "E-1",
            "I prefer Chinese",
            "reply in Chinese",
            "language",
            "reply",
            "dream-guard",
        ),
        &LocalOwnerPolicy,
    )?;

    let model = MockChatModel::new([
        "{\"verdict\":\"contradicts\",\"cited_segment_ids\":[\"E-1\"]}".to_string(),
    ]);
    let dreaming = LlmDreaming::new(model, "mock");
    let outcome = dreaming.apply_reflection(
        &db,
        &record.record_id,
        "user_stated",
        &harness_memory::dreaming_llm::ReflectionSuggestion {
            verdict: "contradicts".to_string(),
            cited_segment_ids: vec!["E-1".to_string()],
            corrected_statement: None,
            notes: None,
        },
        common::NOW,
    )?;
    assert_eq!(outcome, ReflectionOutcome::Guarded);

    let status: String = db.read(|conn| {
        Ok(conn.query_row(
            "SELECT status FROM memory_record WHERE id=?1",
            [&record.record_id],
            |row| row.get(0),
        )?)
    })?;
    assert_eq!(status, "disputed");

    drop(dreaming);
    let _ = model_anchor();
    drop(db);
    common::cleanup(&path);
    Ok(())
}

fn model_anchor() -> Option<Box<dyn ChatModel>> {
    None
}

#[test]
fn test_inferred_can_be_invalidated_by_llm() -> Result<()> {
    let (db, path) = common::setup_db("dream-inferred")?;
    common::add_event(
        &db,
        "E-1",
        "assistant",
        "assistant",
        "user may like Chinese",
        "s1",
    )?;
    let mut intent = common::user_intent(
        "E-1",
        "user may like Chinese",
        "reply in Chinese",
        "language",
        "reply",
        "dream-inferred",
    );
    intent.provenance = harness_memory::model::Provenance::ModelInferred;
    intent.source_trust = harness_memory::model::SourceTrust::Assistant;
    let record = write_memory(&db, intent, &LocalOwnerPolicy)?;

    let model = MockChatModel::new(["{}".to_string()]);
    let dreaming = LlmDreaming::new(model, "mock");
    let outcome = dreaming.apply_reflection(
        &db,
        &record.record_id,
        "model_inferred",
        &harness_memory::dreaming_llm::ReflectionSuggestion {
            verdict: "contradicts".to_string(),
            cited_segment_ids: Vec::new(),
            corrected_statement: None,
            notes: None,
        },
        common::NOW,
    )?;
    // Non-user_stated records may be invalidated by an LLM reflection verdict.
    assert_eq!(outcome, ReflectionOutcome::Invalidated);

    let status: String = db.read(|conn| {
        Ok(conn.query_row(
            "SELECT status FROM memory_record WHERE id=?1",
            [&record.record_id],
            |row| row.get(0),
        )?)
    })?;
    assert_eq!(status, "invalidated");
    let audited: i64 = db.read(|conn| {
        Ok(conn.query_row(
            "SELECT COUNT(*) FROM audit_log WHERE reason='llm_contradicts'",
            [],
            |row| row.get(0),
        )?)
    })?;
    assert_eq!(audited, 1);

    drop(dreaming);
    drop(db);
    common::cleanup(&path);
    Ok(())
}

#[test]
fn test_run_deterministic_pass() -> Result<()> {
    let (db, path) = common::setup_db("dream-pass")?;
    let (merged, promoted, demoted) = harness_memory::dreaming_llm::run_deterministic_pass(
        &db,
        &Scope::user("u1"),
        1_000,
        common::NOW,
    )?;
    assert_eq!((merged, promoted, demoted), (0, 0, 0));
    drop(db);
    common::cleanup(&path);
    Ok(())
}

// Keep imports referenced.
#[allow(dead_code)]
fn _types(_: ChatRequest, _: ChatResponse) {}
