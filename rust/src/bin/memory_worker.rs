//! Standalone memory worker: leases queue tasks and dispatches them via the
//! shared library dispatcher. For the recommended single-process deployment use
//! `memoryd --with-worker` instead; this binary is for scaling workers out, and
//! a cross-process lock prevents two workers driving the same database.
//!
//! Run `--once` for tests/CI.

use std::path::PathBuf;

use anyhow::{bail, Context, Result};

use harness_memory::config::MemoryConfig;
use harness_memory::db::MemoryDb;
use harness_memory::util::now_ms;
use harness_memory::views::MarkdownViews;
use harness_memory::worker::{self, WorkerCtx, WriterLock};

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

    // Only one worker may drive a given database (P0-1).
    let lock_path = args
        .db
        .parent()
        .map(|p| p.join("worker.lock"))
        .unwrap_or_else(|| PathBuf::from("worker.lock"));
    let _lock = WriterLock::acquire(&lock_path)?;

    let ctx = WorkerCtx {
        views: MarkdownViews::new(config.views_dir()),
        retention: config.retention.clone(),
        backups_dir: config.backups_dir(),
        backup_keep: config.backup.keep,
        tombstone_log: config.tombstone_log_path(),
    };
    let extractor = worker::build_extractor(&config)?;

    worker::enqueue_daily_maintenance(&db, now_ms(), config.backup.enabled)?;
    worker::run_worker_loop(
        &db,
        &ctx,
        extractor.as_deref(),
        &args.worker_id,
        args.interval_ms,
        args.lease_ms,
        args.once,
        None,
    )?;
    Ok(())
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
