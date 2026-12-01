//! Generic adapter CLI + shared client over TCP (works on any platform).

mod common;

use std::io::Write;
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

use anyhow::Result;
use harness_memory::client::{Endpoint, MemoryClient};
use harness_memory::policy::LocalOwnerPolicy;
use harness_memory::write::write_memory;
use serde_json::Value;

fn start_sidecar(db_path: &std::path::Path) -> Result<(std::process::Child, String)> {
    let port = {
        let probe = std::net::TcpListener::bind("127.0.0.1:0")?;
        probe.local_addr()?.port()
    };
    let addr = format!("127.0.0.1:{port}");
    let child = Command::new(env!("CARGO_BIN_EXE_memoryd"))
        .arg("--db")
        .arg(db_path)
        .arg("--listen")
        .arg(&addr)
        .arg("--auth-token")
        .arg(TEST_TOKEN)
        .arg("--auth-actor")
        .arg("u1")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let client = MemoryClient::new(Endpoint::tcp(addr.clone())).with_token(TEST_TOKEN);
    for _ in 0..150 {
        if client.health().is_ok() {
            return Ok((child, addr));
        }
        thread::sleep(Duration::from_millis(20));
    }
    anyhow::bail!("memoryd did not become healthy on {addr}");
}

const TEST_TOKEN: &str = "test-auth-token";

fn run_adapter(args: &[&str], stdin: Option<&str>) -> Result<Value> {
    let mut command = Command::new(env!("CARGO_BIN_EXE_memory_adapter"));
    command
        .args(args)
        .env("HARNESS_MEMORY_AUTH_TOKEN", TEST_TOKEN)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if stdin.is_some() {
        command.stdin(Stdio::piped());
    }
    let mut child = command.spawn()?;
    if let (Some(input), Some(mut pipe)) = (stdin, child.stdin.take()) {
        pipe.write_all(input.as_bytes())?;
    }
    let output = child.wait_with_output()?;
    assert!(
        output.status.success(),
        "adapter failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    Ok(serde_json::from_str(stdout.trim()).unwrap_or(Value::String(stdout)))
}

#[test]
fn test_generic_adapter_session_flow_over_tcp() -> Result<()> {
    let (db, db_path) = common::setup_db("generic-adapter")?;
    common::add_event(&db, "E-1", "user", "user", "I prefer Chinese replies", "s1")?;
    let record = write_memory(
        &db,
        common::user_intent(
            "E-1",
            "I prefer Chinese replies",
            "reply in Chinese",
            "language",
            "reply",
            "idem-generic",
        ),
        &LocalOwnerPolicy,
    )?;
    drop(db);

    let (mut sidecar, addr) = start_sidecar(&db_path)?;
    let endpoint = format!("tcp:{addr}");
    let scope = "user:u1";

    // start
    let started = run_adapter(
        &[
            "start",
            "--endpoint",
            &endpoint,
            "--actor",
            "u1",
            "--scope",
            scope,
            "--session",
            "s-generic",
        ],
        None,
    )?;
    assert_eq!(started["session_id"], "s-generic");
    assert!(started["l0"]
        .as_str()
        .unwrap_or_default()
        .contains(&record.record_id));

    // context prints raw L0 by default
    let context = run_adapter(
        &[
            "context",
            "--endpoint",
            &endpoint,
            "--actor",
            "u1",
            "--scope",
            scope,
            "--session",
            "s-generic",
        ],
        None,
    )?;
    assert!(context
        .as_str()
        .unwrap_or_default()
        .contains("<memory_core"));

    // event with stdin
    let appended = run_adapter(
        &[
            "event",
            "--endpoint",
            &endpoint,
            "--actor",
            "u1",
            "--scope",
            scope,
            "--session",
            "s-generic",
        ],
        Some(r#"{"role":"user","payload":"remember this","source_trust":"user"}"#),
    )?;
    assert_eq!(appended["accepted"], 1);

    // search / read
    let search = run_adapter(
        &[
            "search",
            "--endpoint",
            &endpoint,
            "--actor",
            "u1",
            "--scope",
            scope,
            "--query",
            "Chinese",
            "--subject",
            "language",
            "--attribute",
            "reply",
        ],
        None,
    )?;
    assert_eq!(
        search[0]["record_id"].as_str(),
        Some(record.record_id.as_str())
    );
    let read = run_adapter(
        &[
            "read",
            "--endpoint",
            &endpoint,
            "--actor",
            "u1",
            "--id",
            &record.record_id,
        ],
        None,
    )?;
    assert_eq!(read["content"], "reply in Chinese");

    // end
    let ended = run_adapter(
        &[
            "end",
            "--endpoint",
            &endpoint,
            "--actor",
            "u1",
            "--session",
            "s-generic",
        ],
        None,
    )?;
    assert_eq!(ended["scheduled"], true);

    let _ = sidecar.kill();
    let _ = sidecar.wait();
    common::cleanup(&db_path);
    Ok(())
}

#[test]
fn test_client_rejects_bad_endpoint() -> Result<()> {
    assert!(Endpoint::parse("http://example.com").is_err());
    #[cfg(unix)]
    assert_eq!(
        Endpoint::parse("unix:/tmp/x.sock").unwrap(),
        Endpoint::unix("/tmp/x.sock")
    );
    assert_eq!(
        Endpoint::parse("tcp:127.0.0.1:1").unwrap(),
        Endpoint::tcp("127.0.0.1:1")
    );
    Ok(())
}
