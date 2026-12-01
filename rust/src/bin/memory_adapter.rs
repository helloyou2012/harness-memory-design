//! Generic adapter CLI for frameworks without native hooks (Codex, OpenCode,
//! Pi Agent, or any shell wrapper).
//!
//! Usage:
//!   memory_adapter context --endpoint unix:/path/memoryd.sock --actor u1 \
//!     --scope user:u1 --session s-1 --budget 2000
//!   echo '[{"role":"user","payload":"..."}]' | memory_adapter event ... --session s-1
//!   memory_adapter end ... --session s-1
//!   memory_adapter search ... --query "deploy" [--subject x --attribute y]
//!   memory_adapter read ... --id F-...
//!
//! `context` prints the `<memory_core>` block to stdout so a wrapper can
//! prepend it to the system prompt. Everything else prints JSON.

use std::io::Read;
use std::process::ExitCode;

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};

use harness_memory::client::{Endpoint, MemoryClient};
use harness_memory::util::now_ms;

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("memory_adapter: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<()> {
    let args = Args::parse()?;
    let client = MemoryClient::new(Endpoint::parse(&args.endpoint)?);
    let base = |op: &str| {
        json!({
            "op": op,
            "actor": args.actor,
            "purpose": args.purpose,
            "policy": args.policy
        })
    };

    match args.command.as_str() {
        "health" => {
            let data = client.call(base("health"))?;
            println!("{}", serde_json::to_string_pretty(&data)?);
        }
        "context" => {
            let mut request = base("context.get");
            request["scopes"] = json!([args.scope]);
            if let Some(session) = &args.session {
                request["session_id"] = json!(session);
            }
            request["budget"] = json!(args.budget);
            let data = client.call(request)?;
            let l0 = data["l0"].as_str().unwrap_or_default();
            if args.json {
                println!("{}", serde_json::to_string(&data)?);
            } else {
                println!("{l0}");
            }
        }
        "start" => {
            let mut request = base("session.start");
            request["scopes"] = json!([args.scope]);
            request["budget"] = json!(args.budget);
            if let Some(session) = &args.session {
                request["session_id"] = json!(session);
            }
            println!("{}", serde_json::to_string(&client.call(request)?)?);
        }
        "event" => {
            let session = args.session.clone().context("event requires --session")?;
            let mut input = String::new();
            std::io::stdin().read_to_string(&mut input)?;
            let events = parse_events(&input)?;
            let mut request = base("event.append");
            request["session_id"] = json!(session);
            request["scopes"] = json!([args.scope]);
            request["events"] = Value::Array(events);
            println!("{}", serde_json::to_string(&client.call(request)?)?);
        }
        "end" => {
            let session = args.session.clone().context("end requires --session")?;
            let mut request = base("session.end");
            request["session_id"] = json!(session);
            println!("{}", serde_json::to_string(&client.call(request)?)?);
        }
        "search" => {
            let query = args.query.clone().context("search requires --query")?;
            let mut request = base("search");
            request["text"] = json!(query);
            request["scopes"] = json!([args.scope]);
            if let Some(subject) = &args.subject {
                request["subject"] = json!(subject);
            }
            if let Some(attribute) = &args.attribute {
                request["attribute"] = json!(attribute);
            }
            println!("{}", serde_json::to_string(&client.call(request)?)?);
        }
        "read" => {
            let id = args.id.clone().context("read requires --id")?;
            let mut request = base("read");
            request["id"] = json!(id);
            request["include_evidence"] = json!(true);
            println!("{}", serde_json::to_string(&client.call(request)?)?);
        }
        other => bail!("unknown command: {other}"),
    }
    Ok(())
}

fn parse_events(input: &str) -> Result<Vec<Value>> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        bail!("event input is empty");
    }
    let value: Value = serde_json::from_str(trimmed)?;
    let items = match value {
        Value::Array(items) => items,
        Value::Object(object) => vec![Value::Object(object)],
        _ => bail!("event input must be a JSON object or array"),
    };
    Ok(items
        .into_iter()
        .map(|item| {
            json!({
                "role": item.get("role").cloned().unwrap_or(json!("user")),
                "type": item.get("type").cloned().unwrap_or(json!("message")),
                "payload": item.get("payload").cloned().unwrap_or(json!("")),
                "source_trust": item.get("source_trust").cloned().unwrap_or(json!("user")),
                "injected_region": item.get("injected_region").cloned().unwrap_or(json!(0)),
                "created_at": item.get("created_at").cloned().unwrap_or(json!(now_ms())),
                "id": item.get("id").cloned().unwrap_or(Value::Null)
            })
        })
        .collect())
}

struct Args {
    command: String,
    endpoint: String,
    actor: String,
    purpose: String,
    policy: String,
    scope: Value,
    session: Option<String>,
    budget: i64,
    query: Option<String>,
    subject: Option<String>,
    attribute: Option<String>,
    id: Option<String>,
    json: bool,
}

impl Args {
    fn parse() -> Result<Self> {
        let mut args = std::env::args().skip(1);
        let command = args.next().context("missing command")?;
        if command == "-h" || command == "--help" {
            println!(
                "memory_adapter <health|context|start|event|end|search|read> \
                 --endpoint unix:/path/memoryd.sock --actor u1 --scope user:u1 \
                 [--purpose cross_session] [--policy local|grant] [--session s-1] \
                 [--budget 2000] [--query text] [--subject s --attribute a] [--id F-1] [--json]"
            );
            std::process::exit(0);
        }
        let mut endpoint = std::env::var("HARNESS_MEMORY_ENDPOINT")
            .unwrap_or_else(|_| "unix:/tmp/harness-memory.sock".to_string());
        let mut actor = std::env::var("USER").unwrap_or_else(|_| "local".to_string());
        let mut purpose = "cross_session".to_string();
        let mut policy = "local".to_string();
        let mut scope_type = "user".to_string();
        let mut scope_id = actor.clone();
        let mut session = None;
        let mut budget = 2_000;
        let mut query = None;
        let mut subject = None;
        let mut attribute = None;
        let mut id = None;
        let mut json_out = false;

        while let Some(flag) = args.next() {
            match flag.as_str() {
                "--endpoint" => endpoint = args.next().context("--endpoint needs a value")?,
                "--actor" => actor = args.next().context("--actor needs a value")?,
                "--purpose" => purpose = args.next().context("--purpose needs a value")?,
                "--policy" => policy = args.next().context("--policy needs a value")?,
                "--scope" => {
                    let value = args.next().context("--scope needs a value")?;
                    let (kind, id_part) =
                        value.split_once(':').context("--scope must be type:id")?;
                    scope_type = kind.to_string();
                    scope_id = id_part.to_string();
                }
                "--session" => session = Some(args.next().context("--session needs a value")?),
                "--budget" => budget = args.next().context("--budget needs a value")?.parse()?,
                "--query" => query = Some(args.next().context("--query needs a value")?),
                "--subject" => subject = Some(args.next().context("--subject needs a value")?),
                "--attribute" => {
                    attribute = Some(args.next().context("--attribute needs a value")?)
                }
                "--id" => id = Some(args.next().context("--id needs a value")?),
                "--json" => json_out = true,
                other => bail!("unknown flag: {other}"),
            }
        }

        Ok(Self {
            command,
            endpoint,
            actor,
            purpose,
            policy,
            scope: json!({"scope_type": scope_type, "scope_id": scope_id}),
            session,
            budget,
            query,
            subject,
            attribute,
            id,
            json: json_out,
        })
    }
}
