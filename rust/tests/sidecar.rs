//! Unix-socket sidecar test: health, search, read, write.

#![cfg(unix)]
mod common;

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

use anyhow::Result;
use harness_memory::policy::LocalOwnerPolicy;
use harness_memory::write::write_memory;
use serde_json::{json, Value};

fn socket_path(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("harness-sidecar-{}-{}", std::process::id(), tag));
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("memoryd.sock")
}

fn request(
    stream: &mut UnixStream,
    reader: &mut BufReader<UnixStream>,
    value: Value,
) -> Result<Value> {
    writeln!(stream, "{}", value)?;
    stream.flush()?;
    let mut line = String::new();
    reader.read_line(&mut line)?;
    Ok(serde_json::from_str(&line)?)
}

#[test]
fn test_sidecar_health_search_read_write() -> Result<()> {
    let (db, db_path) = common::setup_db("sidecar")?;
    common::add_event(&db, "E-1", "user", "user", "I prefer Chinese replies", "s1")?;
    let record = write_memory(
        &db,
        common::user_intent(
            "E-1",
            "I prefer Chinese replies",
            "reply in Chinese",
            "language",
            "reply",
            "idem-sidecar",
        ),
        &LocalOwnerPolicy,
    )?;
    drop(db);

    let socket = socket_path("basic");
    let mut child = Command::new(env!("CARGO_BIN_EXE_memoryd"))
        .arg("--db")
        .arg(&db_path)
        .arg("--socket")
        .arg(&socket)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;

    let mut stream = None;
    for _ in 0..100 {
        if let Ok(connected) = UnixStream::connect(&socket) {
            stream = Some(connected);
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    let mut stream = stream.expect("memoryd did not create socket");
    let mut reader = BufReader::new(stream.try_clone()?);

    let health = request(&mut stream, &mut reader, json!({"op": "health"}))?;
    assert_eq!(health["ok"], true);
    assert_eq!(health["data"]["status"], "ok");

    let search = request(
        &mut stream,
        &mut reader,
        json!({
            "op": "search",
            "actor": "u1",
            "purpose": "cross_session",
            "policy": "local",
            "text": "reply",
            "scopes": [{"scope_type": "user", "scope_id": "u1"}],
            "subject": "language",
            "attribute": "reply",
            "top_k": 5,
            "mode": "current"
        }),
    )?;
    assert_eq!(search["ok"], true);
    assert_eq!(
        search["data"][0]["record_id"].as_str(),
        Some(record.record_id.as_str())
    );

    let read = request(
        &mut stream,
        &mut reader,
        json!({
            "op": "read",
            "actor": "u1",
            "purpose": "cross_session",
            "policy": "local",
            "id": record.record_id,
            "include_evidence": true
        }),
    )?;
    assert_eq!(read["ok"], true);
    assert_eq!(read["data"]["content"], "reply in Chinese");

    let written = request(
        &mut stream,
        &mut reader,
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
                "idem_key": "idem-sidecar-write",
                "expected_row_version": null,
                "actor": "u1",
                "origin": "sync_user"
            }
        }),
    )?;
    assert_eq!(written["ok"], true);
    assert_eq!(written["data"]["status"], "active");

    let _ = child.kill();
    let _ = child.wait();
    let _ = std::fs::remove_file(&socket);
    common::cleanup(&db_path);
    Ok(())
}

#[test]
fn test_sidecar_tcp_transport() -> Result<()> {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpStream;

    let (db, db_path) = common::setup_db("sidecar-tcp")?;
    common::add_event(&db, "E-1", "user", "user", "I prefer Chinese replies", "s1")?;
    drop(db);

    // Bind an ephemeral port ourselves, then hand it to the child by re-using
    // the concrete address (test-only shortcut; production passes an address).
    let port = {
        let probe = std::net::TcpListener::bind("127.0.0.1:0")?;
        probe.local_addr()?.port()
    };
    let addr = format!("127.0.0.1:{port}");
    let mut child = Command::new(env!("CARGO_BIN_EXE_memoryd"))
        .arg("--db")
        .arg(&db_path)
        .arg("--listen")
        .arg(&addr)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;

    let mut stream = None;
    for _ in 0..150 {
        if let Ok(connected) = TcpStream::connect(&addr) {
            stream = Some(connected);
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    let mut stream = stream.expect("memoryd did not listen on tcp");
    let mut reader = BufReader::new(stream.try_clone()?);
    writeln!(stream, "{}", json!({"op": "health"}))?;
    stream.flush()?;
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let health: Value = serde_json::from_str(&line)?;
    assert_eq!(health["ok"], true);
    assert_eq!(health["data"]["status"], "ok");

    let _ = child.kill();
    let _ = child.wait();
    common::cleanup(&db_path);
    Ok(())
}
