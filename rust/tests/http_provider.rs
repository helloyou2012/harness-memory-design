#![cfg(feature = "http-llm")]

use std::io::{Read, Write};
use std::net::TcpListener;
use std::thread;
use std::time::Duration;

use anyhow::Result;
use harness_memory::providers::{
    AnthropicMessagesModel, ChatMessage, ChatModel, ChatRequest, Embedder,
    OpenAiCompatibleChatModel, OpenAiCompatibleEmbedder, OpenAiResponsesModel,
};

fn serve_once(status: &'static str, body: &'static str) -> (String, thread::JoinHandle<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            let n = stream.read(&mut chunk).unwrap();
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
            if let Some(headers_end) = find_headers_end(&buf) {
                if let Some(length) = content_length(&buf[..headers_end]) {
                    if buf.len() >= headers_end + 4 + length {
                        break;
                    }
                }
            }
        }
        let request = String::from_utf8_lossy(&buf).to_string();
        write!(
            stream,
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        request
    });
    (format!("http://{addr}/v1"), handle)
}

fn find_headers_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|window| window == b"\r\n\r\n")
}

fn content_length(headers: &[u8]) -> Option<usize> {
    let text = String::from_utf8_lossy(headers);
    text.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        if name.eq_ignore_ascii_case("content-length") {
            value.trim().parse().ok()
        } else {
            None
        }
    })
}

#[test]
fn test_openai_compatible_chat_model() -> Result<()> {
    let (base, server) = serve_once(
        "200 OK",
        "{\"choices\":[{\"message\":{\"content\":\"hello\"}}],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":2}}",
    );
    let model = OpenAiCompatibleChatModel::new(base, "test-key", Duration::from_secs(5))?;
    let response = model.complete(&ChatRequest {
        model: "mock-model".to_string(),
        messages: vec![
            ChatMessage::system("you are a test"),
            ChatMessage::user("say hello"),
        ],
        temperature_milli: 0,
        max_tokens: 32,
    })?;
    assert_eq!(response.content, "hello");
    assert_eq!(response.usage.unwrap().completion_tokens, 2);

    let request = server.join().unwrap();
    assert!(request.starts_with("POST /v1/chat/completions"));
    assert!(request.contains("\"model\":\"mock-model\""));
    assert!(request.contains("\"messages\""));
    assert!(request.contains("Bearer test-key"));
    Ok(())
}

#[test]
fn test_openai_compatible_http_error() -> Result<()> {
    let (base, server) = serve_once("500 Internal Server Error", "{\"error\":\"boom\"}");
    let model = OpenAiCompatibleChatModel::new(base, "test-key", Duration::from_secs(5))?;
    let result = model.complete(&ChatRequest {
        model: "mock-model".to_string(),
        messages: vec![ChatMessage::user("fail")],
        temperature_milli: 0,
        max_tokens: 32,
    });
    assert!(result.is_err());
    assert!(result.unwrap_err().to_string().contains("500"));
    let _ = server.join().unwrap();
    Ok(())
}

#[test]
fn test_openai_compatible_embedder() -> Result<()> {
    let (base, server) = serve_once(
        "200 OK",
        "{\"data\":[{\"embedding\":[1.0,0.0]},{\"embedding\":[0.0,1.0]}]}",
    );
    let embedder =
        OpenAiCompatibleEmbedder::new(base, "test-key", "mock-embed", 2, Duration::from_secs(5))?;
    let vectors = embedder.embed(&["a".to_string(), "b".to_string()])?;
    assert_eq!(vectors, vec![vec![1.0, 0.0], vec![0.0, 1.0]]);
    let request = server.join().unwrap();
    assert!(request.starts_with("POST /v1/embeddings"));
    assert!(request.contains("\"input\""));
    Ok(())
}

#[test]
fn test_anthropic_messages_protocol() -> Result<()> {
    let (base, server) = serve_once(
        "200 OK",
        "{\"content\":[{\"type\":\"text\",\"text\":\"hello\"}],\"usage\":{\"input_tokens\":3,\"output_tokens\":2}}",
    );
    let model = AnthropicMessagesModel::new(base, "test-key", Duration::from_secs(5))?;
    let response = model.complete(&ChatRequest {
        model: "claude-test".to_string(),
        messages: vec![
            ChatMessage::system("you are a test"),
            ChatMessage::user("say hello"),
        ],
        temperature_milli: 0,
        max_tokens: 32,
    })?;
    assert_eq!(response.content, "hello");
    assert_eq!(response.usage.unwrap().completion_tokens, 2);

    let request = server.join().unwrap();
    assert!(request.starts_with("POST /v1/messages"));
    assert!(request.to_lowercase().contains("x-api-key: test-key"));
    assert!(request.to_lowercase().contains("anthropic-version"));
    assert!(request.contains("\"system\":\"you are a test\""));
    assert!(request.contains("\"max_tokens\":32"));
    Ok(())
}

#[test]
fn test_openai_responses_protocol() -> Result<()> {
    let (base, server) = serve_once(
        "200 OK",
        "{\"output\":[{\"type\":\"message\",\"content\":[{\"type\":\"output_text\",\"text\":\"hello\"}]}],\"usage\":{\"input_tokens\":3,\"output_tokens\":2}}",
    );
    let model = OpenAiResponsesModel::new(base, "test-key", Duration::from_secs(5))?;
    let response = model.complete(&ChatRequest {
        model: "gpt-test".to_string(),
        messages: vec![
            ChatMessage::system("you are a test"),
            ChatMessage::user("say hello"),
        ],
        temperature_milli: 0,
        max_tokens: 32,
    })?;
    assert_eq!(response.content, "hello");
    assert_eq!(response.usage.unwrap().prompt_tokens, 3);

    let request = server.join().unwrap();
    assert!(request.starts_with("POST /v1/responses"));
    assert!(request.contains("\"instructions\":\"you are a test\""));
    assert!(request.contains("\"input\""));
    assert!(request.contains("\"max_output_tokens\":32"));
    Ok(())
}
