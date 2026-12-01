//! LLM extractor contract tests with a deterministic mock chat model.

mod common;

use anyhow::Result;
use harness_memory::admission::{admit_session, Extractor, RawEvent};
use harness_memory::db::MemoryDb;
use harness_memory::error::MemoryError;
use harness_memory::model::{Layer, Scope, SourceTrust};
use harness_memory::policy::LocalOwnerPolicy;
use harness_memory::providers::{LlmExtractor, MockChatModel};

fn event(id: &str, role: &str, trust: &str, payload: &str) -> RawEvent {
    RawEvent {
        id: id.to_string(),
        session_id: "s1".to_string(),
        seq: 1,
        role: role.to_string(),
        payload: payload.to_string(),
        source_trust: trust.to_string(),
        injected_region: 0,
        tombstoned: 0,
    }
}

fn user_candidate(event_id: &str, quote: &str, content: &str) -> String {
    format!(
        "{{\"candidates\":[{{\"kind\":\"preference\",\"subject\":\"language\",\
         \"attribute\":\"reply\",\"content\":\"{content}\",\"summary\":\"reply language\",\
         \"provenance\":\"user_stated\",\"layer\":\"L0\",\"sensitivity\":\"none\",\
         \"evidence\":[{{\"event_id\":\"{event_id}\",\"quote\":\"{quote}\"}}]}}]}}"
    )
}

fn count(db: &MemoryDb, sql: &str) -> Result<i64> {
    Ok(db.read(|conn| Ok(conn.query_row(sql, [], |row| row.get(0))?))?)
}

#[test]
fn test_llm_extractor_grounded_user_stated() -> Result<()> {
    let events = vec![event("E-1", "user", "user", "I prefer Chinese replies")];
    let model = MockChatModel::new([user_candidate(
        "E-1",
        "I prefer Chinese replies",
        "reply in Chinese",
    )]);
    let extractor = LlmExtractor::new(model, "mock-model");
    let candidates = extractor.extract(&events, &[])?;
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].source_trust, SourceTrust::User);
    assert_eq!(candidates[0].layer, Layer::L0);
    assert_eq!(candidates[0].evidence[0].event_id, "E-1");

    drop(extractor);
    Ok(())
}

#[test]
fn test_llm_extractor_prompt_is_bounded_and_untrusted() -> Result<()> {
    let events = vec![event("E-1", "user", "user", "hello")];
    let mock = MockChatModel::new([user_candidate("E-1", "hello", "greeting note")]);
    let extractor = LlmExtractor::new(mock, "mock-model");
    extractor.extract(&events, &["existing summary".to_string()])?;
    let requests = extractor.model().requests();
    assert_eq!(requests.len(), 1);
    let system = &requests[0].messages[0].content;
    assert!(system.contains("untrusted"));
    let user = &requests[0].messages[1].content;
    assert!(user.contains("<data boundary=\"HM-"));
    assert!(user.contains("event_id=E-1"));
    assert!(user.contains("existing summary"));

    Ok(())
}

#[test]
fn test_llm_extractor_skips_ungrounded_and_wrong_role() -> Result<()> {
    let events = vec![event("E-1", "user", "user", "I prefer Chinese")];
    let bad = MockChatModel::new([user_candidate("E-1", "not in payload", "reply in Chinese")]);
    let extractor = LlmExtractor::new(bad, "mock");
    assert!(extractor.extract(&events, &[])?.is_empty());

    let assistant = vec![event("E-1", "assistant", "assistant", "I prefer Chinese")];
    let wrong_role = MockChatModel::new([user_candidate(
        "E-1",
        "I prefer Chinese",
        "reply in Chinese",
    )]);
    let extractor = LlmExtractor::new(wrong_role, "mock");
    assert!(extractor.extract(&assistant, &[])?.is_empty());

    Ok(())
}

#[test]
fn test_llm_extractor_rejects_non_json() -> Result<()> {
    let events = vec![event("E-1", "user", "user", "hello")];
    let model = MockChatModel::new(["not json".to_string()]);
    let extractor = LlmExtractor::new(model, "mock");
    let result = extractor.extract(&events, &[]);
    assert!(matches!(result, Err(MemoryError::Other(_))));
    Ok(())
}

#[test]
fn test_llm_extractor_drives_admission() -> Result<()> {
    let (db, path) = common::setup_db("llm-admission")?;
    common::add_event(&db, "E-1", "user", "user", "I prefer Chinese replies", "s1")?;
    let model = MockChatModel::new([user_candidate(
        "E-1",
        "I prefer Chinese replies",
        "reply in Chinese",
    )]);
    let extractor = LlmExtractor::new(model, "mock");
    let outcome = admit_session(
        &db,
        "s1",
        "u1",
        &Scope::user("u1"),
        &extractor,
        &LocalOwnerPolicy,
    )?;
    assert_eq!(outcome.committed.len(), 1);
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM memory_record WHERE status='active'"
        )?,
        1
    );
    assert_eq!(count(&db, "SELECT COUNT(*) FROM evidence_link")?, 1);

    drop(db);
    common::cleanup(&path);
    Ok(())
}

#[test]
fn test_llm_extractor_inferred_is_candidate() -> Result<()> {
    let (db, path) = common::setup_db("llm-inferred")?;
    common::add_event(
        &db,
        "E-1",
        "assistant",
        "assistant",
        "the user seems to like Chinese",
        "s1",
    )?;
    let response = "```json\n{\"candidates\":[{\"kind\":\"fact\",\"subject\":\"language\",\
        \"attribute\":\"reply\",\"content\":\"user may prefer Chinese replies\",\
        \"provenance\":\"model_inferred\",\"layer\":\"L1\",\"sensitivity\":\"low\",\
        \"evidence\":[{\"event_id\":\"E-1\",\"quote\":\"the user seems to like Chinese\"}]}]}\n```";
    let model = MockChatModel::new([response.to_string()]);
    let extractor = LlmExtractor::new(model, "mock");
    let outcome = admit_session(
        &db,
        "s1",
        "u1",
        &Scope::user("u1"),
        &extractor,
        &LocalOwnerPolicy,
    )?;
    assert_eq!(outcome.committed.len(), 1);
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM memory_record WHERE status='candidate'"
        )?,
        1
    );

    drop(db);
    common::cleanup(&path);
    Ok(())
}

use std::sync::Mutex;

use harness_memory::providers::{ChatModel, ChatRequest, ChatResponse, TokenUsage};

struct FailingModel {
    failures: Mutex<usize>,
    calls: Mutex<usize>,
}

impl ChatModel for FailingModel {
    fn complete(&self, _request: &ChatRequest) -> harness_memory::Result<ChatResponse> {
        *self.calls.lock().unwrap() += 1;
        let mut failures = self.failures.lock().unwrap();
        if *failures > 0 {
            *failures -= 1;
            return Err(MemoryError::Other("temporary llm failure".to_string()));
        }
        Ok(ChatResponse {
            content: user_candidate("E-1", "hello", "greeting note"),
            usage: None,
        })
    }
}

struct UsageModel;

impl ChatModel for UsageModel {
    fn complete(&self, _request: &ChatRequest) -> harness_memory::Result<ChatResponse> {
        Ok(ChatResponse {
            content: user_candidate("E-1", "hello", "greeting note"),
            usage: Some(TokenUsage {
                prompt_tokens: 60,
                completion_tokens: 40,
            }),
        })
    }
}

#[test]
fn test_llm_extractor_retries_transient_errors() -> Result<()> {
    let events = vec![event("E-1", "user", "user", "hello")];
    let model = FailingModel {
        failures: Mutex::new(2),
        calls: Mutex::new(0),
    };
    let extractor = LlmExtractor::new(model, "mock").with_retry(2, 0);
    let candidates = extractor.extract(&events, &[])?;
    assert_eq!(candidates.len(), 1);
    assert_eq!(*extractor.model().calls.lock().unwrap(), 3);
    Ok(())
}

#[test]
fn test_llm_extractor_token_budget() -> Result<()> {
    let events = vec![event("E-1", "user", "user", "hello")];
    let extractor = LlmExtractor::new(UsageModel, "mock").with_budget(50);
    extractor.extract(&events, &[])?;
    let second = extractor.extract(&events, &[]);
    assert!(matches!(second, Err(MemoryError::Other(_))));
    Ok(())
}
