//! Memory worker daemon: leases queue tasks and dispatches them.
//!
//! `extract_session` uses the configured LLM extractor (mock or HTTP) and calls
//! admission outside any write transaction. Index/render tasks use the writer
//! transaction path. Run `--once` for tests/CI.

use std::env;
use std::path::PathBuf;
use std::thread::sleep;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde_json::Value;
use ulid::Ulid;

use harness_memory::admission::Extractor;
use harness_memory::backup;
use harness_memory::config::MemoryConfig;
use harness_memory::db::{MemoryDb, Priority};
use harness_memory::error::MemoryError;
use harness_memory::index;
#[cfg(feature = "http-llm")]
use harness_memory::providers::{
    AnthropicMessagesModel, OpenAiCompatibleChatModel, OpenAiResponsesModel,
};
use harness_memory::providers::{LlmExtractor, MockChatModel};
use harness_memory::util::now_ms;
use harness_memory::views::MarkdownViews;
use harness_memory::worker::{self, complete_task, fail_task, lease_task, Task};

fn main() {
    if let Err(err) = run() {
        eprintln!("memory_worker: {err}");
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
    let config = MemoryConfig::load(args.config.as_deref())?;
    let db = MemoryDb::open(&args.db, config.db_config())?;
    let views = MarkdownViews::new(config.views_dir());

    if config.backup.enabled {
        // One backup per UTC day; the task is deduped by day.
        let now = now_ms();
        let day = harness_memory::metrics::day_of(now);
        db.write_tx(Priority::Background, move |conn| {
            conn.execute(
                "INSERT OR IGNORE INTO task_queue \
                 (type, payload, dedupe_key, priority, state, attempts, max_attempts, \
                  run_after, created_at) \
                 VALUES ('backup_create','{}',?1,3,'ready',0,8,?2,?2)",
                rusqlite::params![format!("backup:{day}"), now],
            )?;
            Ok(())
        })?;
    }
    let extractor = build_extractor(&config)?;

    loop {
        let now = now_ms();
        let token = format!("{}:{}", args.worker_id, Ulid::new());
        let task = db.write_tx(Priority::Background, move |conn| {
            lease_task(conn, now, args.lease_ms, &token)
        })?;
        let Some(task) = task else {
            if args.once {
                return Ok(());
            }
            sleep(Duration::from_millis(args.interval_ms));
            continue;
        };

        match task.kind.as_str() {
            "extract_session" => {
                let Some(extractor) = extractor.as_deref() else {
                    fail(&db, &task, "llm extractor is disabled")?;
                    if args.once {
                        return Ok(());
                    }
                    continue;
                };
                match worker::process_extract_task(&db, &task.payload, extractor) {
                    Ok(_) => complete(&db, &task)?,
                    Err(err) => fail(&db, &task, &err.to_string())?,
                }
            }
            "index_upsert" => {
                let task_id = task.id;
                let token = task.lease_token.clone();
                let result = parse_index_payload(&task.payload).and_then(|(record, version)| {
                    Ok(db.write_tx(Priority::Background, move |conn| {
                        match index::upsert(conn, &record, version, now) {
                            Ok(()) | Err(MemoryError::NotFound) => {
                                complete_task(conn, task_id, &token, now)?;
                                Ok(())
                            }
                            Err(err) => {
                                fail_task(
                                    conn,
                                    task_id,
                                    &token,
                                    &err.to_string(),
                                    now + 60_000,
                                    now,
                                )?;
                                Ok(())
                            }
                        }
                    })?)
                });
                if let Err(err) = result {
                    fail(&db, &task, &err.to_string())?;
                }
            }
            "watermark_repair" => {
                let task_id = task.id;
                let token = task.lease_token.clone();
                let result = db.write_tx(Priority::Background, move |conn| {
                    worker::repair_watermark(conn, now)?;
                    complete_task(conn, task_id, &token, now)?;
                    Ok(())
                });
                if let Err(err) = result {
                    fail(&db, &task, &err.to_string())?;
                }
            }
            "markdown_render" => {
                let result = record_id_from_payload(&task.payload).and_then(|record_id| {
                    match db.read(|conn| views.render_record(conn, &record_id, now)) {
                        Ok(_) | Err(MemoryError::NotFound) => Ok(()),
                        Err(err) => Err(err.into()),
                    }
                });
                match result {
                    Ok(()) => complete(&db, &task)?,
                    Err(err) => fail(&db, &task, &err.to_string())?,
                }
            }
            "snapshot_refresh" => {
                let result = snapshot_scope(&task.payload).and_then(|scope| {
                    Ok(db
                        .read(|conn| views.render_scope_snapshot(conn, &scope, 2_000, now))
                        .map(|_| ())?)
                });
                match result {
                    Ok(()) => complete(&db, &task)?,
                    Err(err) => fail(&db, &task, &err.to_string())?,
                }
            }
            "tombstone_cleanup" => {
                let outcome = match tombstone_id_from_payload(&task.payload) {
                    Ok(tombstone_id) => {
                        harness_memory::cleanup::run(&db, views.clone(), &tombstone_id, now)
                            .map(|_| ())
                    }
                    Err(err) => Err(MemoryError::InvalidIntent(err.to_string())),
                };
                match outcome {
                    Ok(()) => complete(&db, &task)?,
                    Err(MemoryError::NotFound) => complete(&db, &task)?,
                    Err(err) => fail(&db, &task, &err.to_string())?,
                }
            }
            "backup_create" => {
                let dir = config.backups_dir();
                let _ = std::fs::create_dir_all(&dir);
                let dest = dir.join(format!("memory-{}.db", now / 1000));
                let result = backup::create(db.path(), &dest);
                match result {
                    Ok(receipt) if receipt.integrity_ok => {
                        prune_backups(&dir, config.backup.keep);
                        complete(&db, &task)?;
                    }
                    Ok(_) => fail(&db, &task, "backup failed integrity check")?,
                    Err(err) => fail(&db, &task, &err.to_string())?,
                }
            }
            "tag_normalize" => complete(&db, &task)?,
            other => fail(&db, &task, &format!("unsupported task type: {other}"))?,
        }

        if args.once {
            return Ok(());
        }
    }
}

fn prune_backups(dir: &std::path::Path, keep: usize) {
    if keep == 0 {
        return;
    }
    let mut files: Vec<_> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().and_then(|e| e.to_str()) == Some("db"))
        .collect();
    files.sort();
    let excess = files.len().saturating_sub(keep);
    for path in files.into_iter().take(excess) {
        let _ = std::fs::remove_file(path);
    }
}

fn complete(db: &MemoryDb, task: &Task) -> Result<()> {
    let now = now_ms();
    let id = task.id;
    let token = task.lease_token.clone();
    db.write_tx(Priority::Background, move |conn| {
        complete_task(conn, id, &token, now)?;
        Ok(())
    })?;
    Ok(())
}

fn fail(db: &MemoryDb, task: &Task, error: &str) -> Result<()> {
    let now = now_ms();
    let id = task.id;
    let token = task.lease_token.clone();
    let error = error.to_string();
    db.write_tx(Priority::Background, move |conn| {
        fail_task(conn, id, &token, &error, now + 60_000, now)?;
        Ok(())
    })?;
    Ok(())
}

fn parse_index_payload(payload: &str) -> Result<(String, i64)> {
    let value: Value = serde_json::from_str(payload)?;
    let record_id = value
        .get("record_id")
        .and_then(Value::as_str)
        .context("index payload missing record_id")?
        .to_string();
    let version = value
        .get("version")
        .and_then(Value::as_i64)
        .context("index payload missing version")?;
    Ok((record_id, version))
}

fn tombstone_id_from_payload(payload: &str) -> Result<String> {
    let value: Value = serde_json::from_str(payload)?;
    Ok(value
        .get("tombstone_id")
        .and_then(Value::as_str)
        .context("tombstone payload missing tombstone_id")?
        .to_string())
}

fn record_id_from_payload(payload: &str) -> Result<String> {
    let value: Value = serde_json::from_str(payload)?;
    Ok(value
        .get("record_id")
        .and_then(Value::as_str)
        .context("payload missing record_id")?
        .to_string())
}

fn snapshot_scope(payload: &str) -> Result<harness_memory::model::Scope> {
    let value: Value = serde_json::from_str(payload)?;
    Ok(harness_memory::model::Scope {
        scope_type: value
            .get("scope_type")
            .and_then(Value::as_str)
            .context("snapshot payload missing scope_type")?
            .to_string(),
        scope_id: value
            .get("scope_id")
            .and_then(Value::as_str)
            .context("snapshot payload missing scope_id")?
            .to_string(),
    })
}

fn build_extractor(config: &MemoryConfig) -> Result<Option<Box<dyn Extractor>>> {
    let llm = &config.providers.llm;
    match llm.kind.as_str() {
        "disabled" => Ok(None),
        "mock" => {
            let response = env::var("HARNESS_LLM_MOCK_RESPONSE")
                .unwrap_or_else(|_| "{\"candidates\":[]}".to_string());
            let model = MockChatModel::new([response]);
            let extractor = LlmExtractor::new(model, "mock")
                .with_limits(llm.max_tokens, llm.max_candidates)
                .with_retry(llm.max_retries, 0)
                .with_rate_limit(llm.max_requests_per_minute)
                .with_budget(llm.daily_token_budget);
            Ok(Some(Box::new(extractor)))
        }
        "openai-chat" | "openai-compatible" | "openai-responses" | "anthropic" => {
            #[cfg(feature = "http-llm")]
            {
                let api_key = env::var(&llm.api_key_env).unwrap_or_default();
                let timeout = Duration::from_millis(llm.timeout_ms);
                let model_box: Box<dyn harness_memory::providers::ChatModel> =
                    match llm.kind.as_str() {
                        "openai-chat" | "openai-compatible" => Box::new(
                            OpenAiCompatibleChatModel::new(&llm.base_url, api_key, timeout)?,
                        ),
                        "openai-responses" => {
                            Box::new(OpenAiResponsesModel::new(&llm.base_url, api_key, timeout)?)
                        }
                        "anthropic" => Box::new(AnthropicMessagesModel::new(
                            &llm.base_url,
                            api_key,
                            timeout,
                        )?),
                        _ => unreachable!(),
                    };
                let extractor = LlmExtractor::new(model_box, llm.model.clone())
                    .with_limits(llm.max_tokens, llm.max_candidates)
                    .with_retry(llm.max_retries, 0)
                    .with_rate_limit(llm.max_requests_per_minute)
                    .with_budget(llm.daily_token_budget);
                Ok(Some(Box::new(extractor)))
            }
            #[cfg(not(feature = "http-llm"))]
            {
                bail!("HTTP llm providers require --features http-llm")
            }
        }
        other => bail!("unsupported providers.llm.kind: {other}"),
    }
}

struct Args {
    db: PathBuf,
    config: Option<PathBuf>,
    worker_id: String,
    interval_ms: u64,
    lease_ms: i64,
    once: bool,
}

impl Args {
    fn parse() -> Result<Self> {
        let mut db = None;
        let mut config = None;
        let mut worker_id = "memory-worker".to_string();
        let mut interval_ms = 1_000;
        let mut lease_ms = 60_000;
        let mut once = false;
        let mut args = std::env::args().skip(1);
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--db" => db = Some(PathBuf::from(args.next().context("--db needs a value")?)),
                "--config" => {
                    config = Some(PathBuf::from(
                        args.next().context("--config needs a value")?,
                    ))
                }
                "--worker-id" => worker_id = args.next().context("--worker-id needs a value")?,
                "--interval-ms" => {
                    interval_ms = args
                        .next()
                        .context("--interval-ms needs a value")?
                        .parse()
                        .context("--interval-ms must be an integer")?
                }
                "--lease-ms" => {
                    lease_ms = args
                        .next()
                        .context("--lease-ms needs a value")?
                        .parse()
                        .context("--lease-ms must be an integer")?
                }
                "--once" => once = true,
                "-h" | "--help" => {
                    println!(
                        "memory_worker --db <memory.db> [--config path] [--worker-id id] \
                         [--interval-ms 1000] [--lease-ms 60000] [--once]"
                    );
                    std::process::exit(0);
                }
                other => bail!("unknown argument: {other}"),
            }
        }
        Ok(Self {
            db: db.context("--db is required")?,
            config,
            worker_id,
            interval_ms,
            lease_ms,
            once,
        })
    }
}
