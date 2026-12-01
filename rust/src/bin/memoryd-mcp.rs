//! Minimal MCP server (stdio JSON-RPC) for the Harness memory subsystem.
//!
//! MCP exposes tools. It does not automatically inject context; a framework
//! adapter/hook should call `memory_context` at session start and after writes.
//!
//! Security: `memory_write` from a model is always `model_inferred/candidate`;
//! user_stated writes must go through an adapter that can ground the content in
//! the actual user message.

use std::io::{self, BufRead, BufWriter, Write};
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use serde::Deserialize;
use serde_json::{json, Value};

use harness_memory::db::{DbConfig, MemoryDb};
use harness_memory::error::MemoryError;
use harness_memory::l0::render_l0;
use harness_memory::model::{
    EvidenceRef, Kind, Layer, Provenance, Scope, SourceTrust, WriteIntent, WriteOp,
};
use harness_memory::policy::{GrantPolicy, LocalOwnerPolicy, Policy, ReadContext};
use harness_memory::retrieval::{memory_read, memory_search, SearchMode, SearchQuery};
use harness_memory::util::now_ms;
use harness_memory::write::write_memory;

const PROTOCOL_VERSION: &str = "2024-11-05";

fn main() {
    if let Err(err) = run() {
        eprintln!("memoryd-mcp: {err}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .try_init();

    let args = Args::parse()?;
    let db = Arc::new(MemoryDb::open(&args.db, DbConfig::default())?);
    let server = Server {
        db,
        actor: args.actor,
        purpose: args.purpose,
        scope: args.scope,
        policy_mode: args.policy,
    };
    let stdin = io::stdin();
    let stdout = io::stdout();
    serve(server, stdin.lock(), BufWriter::new(stdout.lock()))
}

struct Args {
    db: PathBuf,
    actor: String,
    purpose: String,
    scope: Scope,
    policy: String,
}

impl Args {
    fn parse() -> Result<Self> {
        let mut db = None;
        let mut actor = std::env::var("USER").unwrap_or_else(|_| "local".to_string());
        let mut purpose = "cross_session".to_string();
        let mut scope: Option<Scope> = None;
        let mut policy = "local".to_string();

        let mut args = std::env::args().skip(1);
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--db" => db = Some(PathBuf::from(args.next().context("--db needs a value")?)),
                "--actor" => actor = args.next().context("--actor needs a value")?,
                "--purpose" => purpose = args.next().context("--purpose needs a value")?,
                "--scope" => {
                    let value = args.next().context("--scope needs a value")?;
                    let (scope_type, scope_id) =
                        value.split_once(':').context("--scope must be type:id")?;
                    scope = Some(Scope {
                        scope_type: scope_type.to_string(),
                        scope_id: scope_id.to_string(),
                    });
                }
                "--policy" => policy = args.next().context("--policy needs a value")?,
                "-h" | "--help" => {
                    println!(
                        "memoryd-mcp --db <memory.db> [--actor u1] [--purpose cross_session] \
                         [--scope user:u1] [--policy local|grant]"
                    );
                    std::process::exit(0);
                }
                other => bail!("unknown argument: {other}"),
            }
        }

        let scope = scope.unwrap_or_else(|| Scope::user(actor.clone()));
        Ok(Self {
            db: db.context("--db is required")?,
            actor,
            purpose,
            scope,
            policy,
        })
    }
}

struct Server {
    db: Arc<MemoryDb>,
    actor: String,
    purpose: String,
    scope: Scope,
    policy_mode: String,
}

fn serve<R: BufRead, W: Write>(server: Server, reader: R, mut writer: W) -> Result<()> {
    for line in reader.lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        if let Some(response) = handle_line(&server, &line) {
            writeln!(writer, "{}", serde_json::to_string(&response)?)?;
            writer.flush()?;
        }
    }
    Ok(())
}

fn handle_line(server: &Server, line: &str) -> Option<Value> {
    let message: Value = match serde_json::from_str(line) {
        Ok(value) => value,
        Err(err) => {
            return Some(json!({
                "jsonrpc": "2.0",
                "id": Value::Null,
                "error": {"code": -32700, "message": format!("parse error: {err}")}
            }))
        }
    };

    let id = message.get("id").cloned().unwrap_or(Value::Null);
    let method = message.get("method").and_then(Value::as_str).unwrap_or("");
    if id.is_null() {
        // Notifications (e.g. notifications/initialized) have no response.
        return None;
    }

    let response = match method {
        "initialize" => Ok(json!({
            "protocolVersion": PROTOCOL_VERSION,
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "memoryd-mcp", "version": "0.1.0"}
        })),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({"tools": tool_definitions()})),
        "tools/call" => {
            let name = message
                .pointer("/params/name")
                .and_then(Value::as_str)
                .unwrap_or("");
            let arguments = message
                .pointer("/params/arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            Ok(call_tool(server, name, arguments))
        }
        other => Err(json!({
            "code": -32601,
            "message": format!("method not found: {other}")
        })),
    };

    Some(match response {
        Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
        Err(error) => json!({"jsonrpc": "2.0", "id": id, "error": error}),
    })
}

fn call_tool(server: &Server, name: &str, arguments: Value) -> Value {
    match run_tool(server, name, arguments) {
        Ok(value) => json!({
            "content": [{"type": "text", "text": serde_json::to_string(&value).unwrap_or_default()}],
            "isError": false
        }),
        Err(err) => json!({
            "content": [{"type": "text", "text": err.to_string()}],
            "isError": true
        }),
    }
}

fn run_tool(
    server: &Server,
    name: &str,
    arguments: Value,
) -> std::result::Result<Value, MemoryError> {
    let policy = policy_for(server)?;
    match name {
        "memory_context" => {
            let args: ContextArgs = parse_args(arguments)?;
            let ctx = ReadContext {
                actor: &server.actor,
                purpose: &server.purpose,
            };
            let requested = if args.scopes.is_empty() {
                vec![server.scope.clone()]
            } else {
                args.scopes
            };
            let scopes: Vec<Scope> = requested
                .into_iter()
                .filter(|scope| policy.allow_read(&ctx, scope).is_ok())
                .collect();
            if scopes.is_empty() {
                return Err(MemoryError::Denied);
            }
            let budget = args.budget.unwrap_or(2_000);
            let rendered = server
                .db
                .read(|conn| render_l0(conn, &scopes, budget, now_ms()))?;
            Ok(json!({"text": rendered.text, "selected_ids": rendered.selected_ids}))
        }
        "memory_search" => {
            let args: SearchArgs = parse_args(arguments)?;
            let ctx = ReadContext {
                actor: &server.actor,
                purpose: &server.purpose,
            };
            let scopes = if args.scopes.is_empty() {
                vec![server.scope.clone()]
            } else {
                args.scopes
            };
            let query = SearchQuery {
                text: args.query,
                scopes,
                subject: args.subject,
                attribute: args.attribute,
                kinds: args.kinds,
                as_of_valid: args.as_of_valid,
                as_of_tx: args.as_of_tx,
                vector: args.vector,
                top_k: args.top_k.unwrap_or(10),
                mode: match args.mode.as_deref() {
                    Some("history") => SearchMode::History,
                    _ => SearchMode::Current,
                },
            };
            let hits = memory_search(&server.db, &query, &ctx, policy.as_ref())?;
            serde_json::to_value(hits).map_err(MemoryError::from)
        }
        "memory_read" => {
            let args: ReadArgs = parse_args(arguments)?;
            let ctx = ReadContext {
                actor: &server.actor,
                purpose: &server.purpose,
            };
            let view = memory_read(
                &server.db,
                &args.id,
                args.version,
                args.include_evidence.unwrap_or(true),
                &ctx,
                policy.as_ref(),
            )?;
            serde_json::to_value(view).map_err(MemoryError::from)
        }
        "memory_write" => {
            let args: WriteArgs = parse_args(arguments)?;
            if args.evidence.is_empty() {
                return Err(MemoryError::InvalidIntent(
                    "memory_write requires evidence".to_string(),
                ));
            }
            let pinned = args.pinned.unwrap_or(false);
            let intent = WriteIntent {
                op: WriteOp::Create,
                kind: args.kind,
                scope: server.scope.clone(),
                subject: args.subject,
                attribute: args.attribute,
                content: args.content,
                summary: args.summary,
                // Model-originated writes never claim user_stated via MCP.
                provenance: Provenance::ModelInferred,
                source_trust: SourceTrust::Assistant,
                layer: if pinned { Layer::L0 } else { Layer::L1 },
                pinned,
                sensitivity: args.sensitivity.unwrap_or_else(|| "none".to_string()),
                evidence: args.evidence,
                condition_json: args.condition_json,
                idem_key: args.idem_key,
                expected_row_version: None,
                actor: server.actor.clone(),
                origin: "mcp_model".to_string(),
            };
            let result = write_memory(&server.db, intent, policy.as_ref())?;
            serde_json::to_value(result).map_err(MemoryError::from)
        }
        other => Err(MemoryError::InvalidIntent(format!("unknown tool: {other}"))),
    }
}

fn policy_for(server: &Server) -> std::result::Result<Box<dyn Policy>, MemoryError> {
    if server.policy_mode == "local" {
        Ok(Box::new(LocalOwnerPolicy))
    } else {
        Ok(Box::new(GrantPolicy::load(&server.db, &server.actor)?))
    }
}

fn parse_args<T: for<'de> Deserialize<'de>>(
    arguments: Value,
) -> std::result::Result<T, MemoryError> {
    serde_json::from_value(arguments)
        .map_err(|err| MemoryError::InvalidIntent(format!("invalid arguments: {err}")))
}

#[derive(Debug, Deserialize)]
struct ContextArgs {
    #[serde(default)]
    scopes: Vec<Scope>,
    budget: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct SearchArgs {
    query: String,
    #[serde(default)]
    scopes: Vec<Scope>,
    subject: Option<String>,
    attribute: Option<String>,
    #[serde(default)]
    kinds: Vec<Kind>,
    as_of_valid: Option<i64>,
    as_of_tx: Option<i64>,
    vector: Option<Vec<f32>>,
    top_k: Option<usize>,
    mode: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ReadArgs {
    id: String,
    version: Option<i64>,
    include_evidence: Option<bool>,
}

#[derive(Debug, Deserialize)]
struct WriteArgs {
    kind: Kind,
    content: String,
    subject: String,
    attribute: String,
    summary: Option<String>,
    #[serde(default)]
    evidence: Vec<EvidenceRef>,
    condition_json: Option<String>,
    pinned: Option<bool>,
    sensitivity: Option<String>,
    idem_key: Option<String>,
}

fn tool_definitions() -> Vec<Value> {
    vec![
        json!({
            "name": "memory_context",
            "description": "Return the current L0 memory context for a scope set. Call at session start and after memory-changing turns.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "scopes": {"type": "array", "items": {"type": "object", "properties": {"scope_type": {"type": "string"}, "scope_id": {"type": "string"}}, "required": ["scope_type", "scope_id"]}},
                    "budget": {"type": "integer", "minimum": 0}
                }
            }
        }),
        json!({
            "name": "memory_search",
            "description": "Search long-term memory. Returns summaries; use memory_read for details.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": {"type": "string"},
                    "scopes": {"type": "array", "items": {"type": "object"}},
                    "subject": {"type": "string"},
                    "attribute": {"type": "string"},
                    "kinds": {"type": "array", "items": {"type": "string"}},
                    "top_k": {"type": "integer", "minimum": 1, "maximum": 20},
                    "mode": {"type": "string", "enum": ["current", "history"]}
                },
                "required": ["query"]
            }
        }),
        json!({
            "name": "memory_read",
            "description": "Read a memory record, optionally including evidence references.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": {"type": "string"},
                    "version": {"type": "integer"},
                    "include_evidence": {"type": "boolean"}
                },
                "required": ["id"]
            }
        }),
        json!({
            "name": "memory_write",
            "description": "Propose a memory. MCP-originated writes are always model_inferred/candidate; user_stated writes must come from an adapter with user grounding.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "kind": {"type": "string", "enum": ["preference", "fact", "decision", "domain", "experience"]},
                    "content": {"type": "string"},
                    "subject": {"type": "string"},
                    "attribute": {"type": "string"},
                    "summary": {"type": "string"},
                    "evidence": {"type": "array", "items": {"type": "object", "properties": {"event_id": {"type": "string"}, "quote": {"type": "string"}}, "required": ["event_id"]}},
                    "condition_json": {"type": "string"},
                    "pinned": {"type": "boolean"},
                    "sensitivity": {"type": "string", "enum": ["none", "low", "high"]},
                    "idem_key": {"type": "string"}
                },
                "required": ["kind", "content", "subject", "attribute", "evidence"]
            }
        }),
    ]
}
