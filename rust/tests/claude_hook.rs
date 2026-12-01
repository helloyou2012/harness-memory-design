//! Claude Code hook adapter: session state, delta injection, transcript ingest.

#![cfg(unix)]
mod common;

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

use anyhow::Result;
use harness_memory::policy::LocalOwnerPolicy;
use harness_memory::write::write_memory;
use rusqlite::Connection;
use serde_json::{json, Value};

fn socket_path(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("harness-hook-{}-{}", std::process::id(), tag));
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("memoryd.sock")
}

fn state_dir(tag: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("harness-hook-state-{}-{}", std::process::id(), tag));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn run_hook(
    socket: &PathBuf,
    state_dir: &Path,
    payload: Value,
    ingest_transcript: bool,
) -> Result<(String, String)> {
    let mut command = Command::new(env!("CARGO_BIN_EXE_claude_hook"));
    command
        .arg("--socket")
        .arg(socket)
        .arg("--state-dir")
        .arg(state_dir)
        .arg("--actor")
        .arg("u1")
        .arg("--scope")
        .arg("user:u1")
        .arg("--policy")
        .arg("local");
    if ingest_transcript {
        command.arg("--ingest-transcript");
    }
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(serde_json::to_string(&payload)?.as_bytes())?;
    }
    let output = child.wait_with_output()?;
    assert!(
        output.status.success(),
        "hook failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok((
        String::from_utf8_lossy(&output.stdout).to_string(),
        String::from_utf8_lossy(&output.stderr).to_string(),
    ))
}

fn sidecar_call(socket: &Path, request: Value) -> Result<Value> {
    let mut stream = UnixStream::connect(socket)?;
    writeln!(stream, "{}", serde_json::to_string(&request)?)?;
    stream.flush()?;
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line)?;
    let response: Value = serde_json::from_str(&line)?;
    assert_eq!(response["ok"], true, "{response}");
    Ok(response["data"].clone())
}

#[test]
fn test_claude_code_hooks_state_delta_and_transcript() -> Result<()> {
    let (db, db_path) = common::setup_db("claude-hook")?;
    common::add_event(&db, "E-1", "user", "user", "I prefer Chinese replies", "s1")?;
    let record = write_memory(
        &db,
        common::user_intent(
            "E-1",
            "I prefer Chinese replies",
            "reply in Chinese",
            "language",
            "reply",
            "idem-claude-hook",
        ),
        &LocalOwnerPolicy,
    )?;
    drop(db);

    let socket = socket_path("hooks");
    let state = state_dir("hooks");
    let mut memoryd = Command::new(env!("CARGO_BIN_EXE_memoryd"))
        .arg("--db")
        .arg(&db_path)
        .arg("--socket")
        .arg(&socket)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    for _ in 0..100 {
        if UnixStream::connect(&socket).is_ok() {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }

    let start = run_hook(
        &socket,
        &state,
        json!({
            "hook_event_name": "SessionStart",
            "session_id": "sess-1",
            "source": "startup",
            "cwd": "/tmp"
        }),
        false,
    )?;
    let start: Value = serde_json::from_str(&start.0)?;
    assert_eq!(start["hookSpecificOutput"]["hookEventName"], "SessionStart");
    let context = start["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap_or_default();
    assert!(context.contains("<memory_core"));
    assert!(context.contains(&record.record_id));

    // Same L0 as SessionStart: no additional context on the first prompt.
    let unchanged = run_hook(
        &socket,
        &state,
        json!({
            "hook_event_name": "UserPromptSubmit",
            "session_id": "sess-1",
            "prompt": "hello"
        }),
        false,
    )?;
    assert!(unchanged.0.trim().is_empty());

    // Explicit "记住" is a trusted adapter write, not an MCP candidate.
    let user_write = run_hook(
        &socket,
        &state,
        json!({
            "hook_event_name": "UserPromptSubmit",
            "session_id": "sess-1",
            "prompt": "记住：我使用 Vim"
        }),
        false,
    )?;
    let user_write: Value = serde_json::from_str(&user_write.0)?;
    let context = user_write["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap_or_default();
    assert!(context.contains("<memory_delta"));
    assert!(context.contains("我使用 Vim"));

    {
        let conn = Connection::open(&db_path)?;
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM memory_record r              JOIN memory_version v ON v.record_id=r.id AND v.tx_to IS NULL              WHERE r.status='active' AND v.provenance_class='user_stated'                AND v.content='我使用 Vim'",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(count, 1);
    }

    // Change L0 through the sidecar; the next prompt must receive a refresh.
    sidecar_call(
        &socket,
        json!({
            "op": "write",
            "actor": "u1",
            "purpose": "cross_session",
            "policy": "local",
            "intent": {
                "op": "create",
                "kind": "preference",
                "scope": {"scope_type": "user", "scope_id": "u1"},
                "subject": "editor",
                "attribute": "default",
                "content": "use Vim",
                "summary": null,
                "provenance": "user_stated",
                "source_trust": "user",
                "layer": "L0",
                "pinned": false,
                "sensitivity": "none",
                "evidence": [{"event_id": "E-1", "quote": "I prefer Chinese replies"}],
                "condition_json": null,
                "idem_key": "hook-delta",
                "expected_row_version": null,
                "actor": "u1",
                "origin": "sync_user"
            }
        }),
    )?;

    let refreshed = run_hook(
        &socket,
        &state,
        json!({
            "hook_event_name": "UserPromptSubmit",
            "session_id": "sess-1",
            "prompt": "what editor?"
        }),
        false,
    )?;
    let refreshed: Value = serde_json::from_str(&refreshed.0)?;
    let context = refreshed["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap_or_default();
    assert!(context.contains("<memory_delta"));
    assert!(context.contains("use Vim"));

    // Removing a line forces a full L0 refresh, not a delta.
    {
        let conn = Connection::open(&db_path)?;
        conn.execute(
            "UPDATE memory_record SET status='tombstoned' WHERE id=?1",
            [&record.record_id],
        )?;
    }
    let removed = run_hook(
        &socket,
        &state,
        json!({
            "hook_event_name": "UserPromptSubmit",
            "session_id": "sess-1",
            "prompt": "forget that"
        }),
        false,
    )?;
    let removed: Value = serde_json::from_str(&removed.0)?;
    let context = removed["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap_or_default();
    assert!(context.contains("<memory_core"));
    assert!(!context.contains(&record.record_id));

    // PreCompact must re-inject L0 so compaction does not drop memory.
    let pre_compact = run_hook(
        &socket,
        &state,
        json!({
            "hook_event_name": "PreCompact",
            "session_id": "sess-1",
            "trigger": "auto"
        }),
        false,
    )?;
    let pre_compact: Value = serde_json::from_str(&pre_compact.0)?;
    assert_eq!(
        pre_compact["hookSpecificOutput"]["hookEventName"],
        "PreCompact"
    );
    assert!(pre_compact["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap_or_default()
        .contains("<memory_core"));

    let tool = run_hook(
        &socket,
        &state,
        json!({
            "hook_event_name": "PostToolUse",
            "session_id": "sess-1",
            "tool_name": "Bash",
            "tool_input": {"command": "ls"},
            "tool_response": {"stdout": "file"}
        }),
        false,
    )?;
    assert!(tool.0.trim().is_empty());

    // Stop with transcript ingestion.
    let transcript_path = state.join("transcript.jsonl");
    std::fs::write(
        &transcript_path,
        "{\"uuid\":\"u1\",\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"hello\"}}\n\
         {\"uuid\":\"a1\",\"type\":\"assistant\",\"message\":{\"role\":\"assistant\",\"content\":\"hi\"}}\n",
    )?;
    let stop = run_hook(
        &socket,
        &state,
        json!({
            "hook_event_name": "Stop",
            "session_id": "sess-1",
            "transcript_path": transcript_path
        }),
        true,
    )?;
    assert!(stop.0.trim().is_empty());

    let conn = Connection::open(&db_path)?;
    let tool_events: i64 = conn.query_row(
        "SELECT COUNT(*) FROM raw_event WHERE session_id='sess-1' AND role='tool'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(tool_events, 1);
    let transcript_events: i64 = conn.query_row(
        "SELECT COUNT(*) FROM raw_event WHERE id LIKE 'tr-%'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(transcript_events, 2);
    let extract_tasks: i64 = conn.query_row(
        "SELECT COUNT(*) FROM task_queue WHERE type='extract_session'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(extract_tasks, 1);
    drop(conn);

    let _ = memoryd.kill();
    let _ = memoryd.wait();
    let _ = std::fs::remove_file(&socket);
    let _ = std::fs::remove_dir_all(&state);
    common::cleanup(&db_path);
    Ok(())
}
