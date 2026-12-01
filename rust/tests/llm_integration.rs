//! Real LLM provider integration (P2). Env-gated: skipped unless credentials are
//! provided, so CI without secrets still passes. NEVER hardcode keys here.
//!
//! Run against an Anthropic-protocol endpoint:
//!   HARNESS_TEST_ANTHROPIC_BASE_URL=... \
//!   HARNESS_TEST_ANTHROPIC_TOKEN=... \
//!   HARNESS_TEST_ANTHROPIC_MODEL=... \
//!   cargo test --features http-llm --test llm_integration -- --nocapture
#![cfg(feature = "http-llm")]

use std::time::Duration;

use anyhow::Result;
use harness_memory::providers::chat::{ChatMessage, ChatModel, ChatRequest};
use harness_memory::providers::AnthropicMessagesModel;

fn env_creds() -> Option<(String, String, String)> {
    let base = std::env::var("HARNESS_TEST_ANTHROPIC_BASE_URL").ok()?;
    let token = std::env::var("HARNESS_TEST_ANTHROPIC_TOKEN").ok()?;
    let model = std::env::var("HARNESS_TEST_ANTHROPIC_MODEL")
        .unwrap_or_else(|_| "claude-3-5-haiku-latest".to_string());
    if base.is_empty() || token.is_empty() {
        return None;
    }
    Some((base, token, model))
}

#[test]
fn test_real_anthropic_protocol_roundtrip() -> Result<()> {
    let Some((base, token, model)) = env_creds() else {
        eprintln!("skipped: HARNESS_TEST_ANTHROPIC_* not set");
        return Ok(());
    };
    let client = AnthropicMessagesModel::new(base, token, Duration::from_secs(60))?;
    let resp = client.complete(&ChatRequest {
        model,
        messages: vec![
            ChatMessage::system("You are a terse assistant."),
            ChatMessage::user("Reply with exactly the single word: ok"),
        ],
        temperature_milli: 0,
        max_tokens: 32,
    })?;
    assert!(!resp.content.trim().is_empty(), "empty LLM response");
    eprintln!("real LLM response: {:?}", resp.content);
    Ok(())
}

#[test]
fn test_real_llm_extractor_grounding() -> Result<()> {
    use harness_memory::admission::Extractor;
    use harness_memory::providers::LlmExtractor;

    let Some((base, token, model)) = env_creds() else {
        eprintln!("skipped: HARNESS_TEST_ANTHROPIC_* not set");
        return Ok(());
    };
    let client = AnthropicMessagesModel::new(base, token, Duration::from_secs(60))?;
    let extractor = LlmExtractor::new(client, model).with_limits(1024, 5);

    let events = vec![harness_memory::admission::RawEvent {
        id: "E-1".to_string(),
        session_id: "s1".to_string(),
        seq: 1,
        role: "user".to_string(),
        payload: "Please remember that I prefer replies in Chinese.".to_string(),
        source_trust: "user".to_string(),
        injected_region: 0,
        tombstoned: 0,
    }];
    let candidates = extractor.extract(&events, &[])?;
    // The model may or may not produce a candidate, but any candidate it does
    // produce must be grounded (the extractor enforces this). Just assert the
    // call succeeded and log what came back.
    eprintln!("real extractor produced {} candidate(s)", candidates.len());
    for c in &candidates {
        assert!(!c.evidence.is_empty(), "candidate must carry evidence");
    }
    Ok(())
}
