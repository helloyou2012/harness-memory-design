//! MCP conformance: initialize, tools/list, context/search/read/write.

mod common;

use std::io::{BufRead, BufReader, Write};
use std::process::{ChildStdin, ChildStdout, Command, Stdio};

use anyhow::Result;
use harness_memory::policy::LocalOwnerPolicy;
use harness_memory::write::write_memory;
use serde_json::{json, Value};

fn rpc(
    stdin: &mut ChildStdin,
    stdout: &mut BufReader<ChildStdout>,
    request: Value,
) -> Result<Value> {
    writeln!(stdin, "{}", serde_json::to_string(&request)?)?;
    stdin.flush()?;
    let mut line = String::new();
    stdout.read_line(&mut line)?;
    Ok(serde_json::from_str(&line)?)
}

fn tool_json(response: &Value) -> Result<Value> {
    assert_eq!(response["result"]["isError"], false, "{response}");
    let text = response["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default();
    Ok(serde_json::from_str(text)?)
}

#[test]
fn test_mcp_initialize_tools_and_calls() -> Result<()> {
    let (db, db_path) = common::setup_db("mcp")?;
    common::add_event(&db, "E-1", "user", "user", "I prefer Chinese replies", "s1")?;
    let record = write_memory(
        &db,
        common::user_intent(
            "E-1",
            "I prefer Chinese replies",
            "reply in Chinese",
            "language",
            "reply",
            "idem-mcp",
        ),
        &LocalOwnerPolicy,
    )?;
    drop(db);

    let mut child = Command::new(env!("CARGO_BIN_EXE_memoryd-mcp"))
        .arg("--db")
        .arg(&db_path)
        .arg("--actor")
        .arg("u1")
        .arg("--purpose")
        .arg("cross_session")
        .arg("--scope")
        .arg("user:u1")
        .arg("--policy")
        .arg("local")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;

    let mut stdin = child.stdin.take().expect("stdin");
    let mut stdout = BufReader::new(child.stdout.take().expect("stdout"));

    let init = rpc(
        &mut stdin,
        &mut stdout,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": {"name": "conformance", "version": "0.1"}
            }
        }),
    )?;
    assert_eq!(init["result"]["protocolVersion"], "2024-11-05");
    assert!(init["result"]["capabilities"]["tools"].is_object());

    // Notifications have no response; send it and then issue a normal request.
    writeln!(
        stdin,
        "{}",
        json!({"jsonrpc":"2.0","method":"notifications/initialized"})
    )?;
    stdin.flush()?;

    let tools = rpc(
        &mut stdin,
        &mut stdout,
        json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
    )?;
    let names: Vec<&str> = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect();
    for name in [
        "memory_context",
        "memory_search",
        "memory_read",
        "memory_write",
    ] {
        assert!(names.contains(&name), "missing tool {name}");
    }

    let context = rpc(
        &mut stdin,
        &mut stdout,
        json!({
            "jsonrpc":"2.0","id":3,"method":"tools/call",
            "params":{"name":"memory_context","arguments":{}}
        }),
    )?;
    let context = tool_json(&context)?;
    let text = context["text"].as_str().unwrap_or_default();
    assert!(text.contains("<memory_core"));
    assert!(text.contains(&record.record_id));

    let search = rpc(
        &mut stdin,
        &mut stdout,
        json!({
            "jsonrpc":"2.0","id":4,"method":"tools/call",
            "params":{"name":"memory_search","arguments":{
                "query":"reply","subject":"language","attribute":"reply","top_k":5
            }}
        }),
    )?;
    let hits = tool_json(&search)?;
    assert_eq!(
        hits[0]["record_id"].as_str(),
        Some(record.record_id.as_str())
    );

    let read = rpc(
        &mut stdin,
        &mut stdout,
        json!({
            "jsonrpc":"2.0","id":5,"method":"tools/call",
            "params":{"name":"memory_read","arguments":{"id":record.record_id,"include_evidence":true}}
        }),
    )?;
    let view = tool_json(&read)?;
    assert_eq!(view["content"], "reply in Chinese");
    assert_eq!(view["evidence_refs"][0]["event_id"], "E-1");

    let write = rpc(
        &mut stdin,
        &mut stdout,
        json!({
            "jsonrpc":"2.0","id":6,"method":"tools/call",
            "params":{"name":"memory_write","arguments":{
                "kind":"fact",
                "content":"use Vim",
                "subject":"editor",
                "attribute":"default",
                "evidence":[{"event_id":"E-1","quote":"I prefer Chinese replies"}],
                "idem_key":"mcp-write-1"
            }}
        }),
    )?;
    let written = tool_json(&write)?;
    assert_eq!(written["status"], "candidate");

    let unknown = rpc(
        &mut stdin,
        &mut stdout,
        json!({
            "jsonrpc":"2.0","id":7,"method":"tools/call",
            "params":{"name":"does_not_exist","arguments":{}}
        }),
    )?;
    assert_eq!(unknown["result"]["isError"], true);

    let _ = child.kill();
    let _ = child.wait();
    common::cleanup(&db_path);
    Ok(())
}
