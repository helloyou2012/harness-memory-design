//! Operator CLI: backup, restore, self-check.
//!
//!   memory_ops backup  --db memory.db --to /backups/2026-11-30.db [--tombstone-log log]
//!   memory_ops restore --db memory.db --from /backups/x.db [--tombstone-log log]
//!   memory_ops check   --db memory.db [--repair]
//!   memory_ops pending --db memory.db --from backup.db --tombstone-log log

use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{bail, Context, Result};
use serde_json::json;

use harness_memory::backup;
use harness_memory::db::MemoryDb;
use harness_memory::selfcheck;
use harness_memory::util::now_ms;

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("memory_ops: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<()> {
    let args = Args::parse()?;
    match args.command.as_str() {
        "backup" => {
            let to = args.to.context("backup requires --to")?;
            let receipt = backup::create(&args.db, &to)?;
            println!(
                "{}",
                serde_json::to_string(&json!({
                    "path": receipt.path,
                    "bytes": receipt.bytes,
                    "integrity_ok": receipt.integrity_ok
                }))?
            );
            if let Some(log) = &args.tombstone_log {
                println!(
                    "{}",
                    serde_json::to_string(&json!({
                        "note": "copy the tombstone log alongside the backup",
                        "tombstone_log": log
                    }))?
                );
            }
        }
        "restore" => {
            let from = args.from.context("restore requires --from")?;
            let receipt = backup::restore(&from, &args.db, args.tombstone_log.as_deref())?;
            println!(
                "{}",
                serde_json::to_string(&json!({
                    "restored_from": receipt.restored_from,
                    "integrity_ok": receipt.integrity_ok,
                    "replayed_tombstones": receipt.replayed_tombstones,
                    "revived_blocked": receipt.revived_blocked
                }))?
            );
        }
        "pending" => {
            let from = args.from.context("pending requires --from")?;
            let log = args
                .tombstone_log
                .context("pending requires --tombstone-log")?;
            let count = backup::pending_revivals(&from, &log)?;
            println!("{}", serde_json::to_string(&json!({"revivals": count}))?);
        }
        "check" => {
            let db = MemoryDb::open(&args.db, harness_memory::db::DbConfig::default())?;
            let repair = args.repair;
            let (report, scheduled) =
                db.write_tx(harness_memory::db::Priority::Background, move |conn| {
                    let report = selfcheck::run(conn)?;
                    let scheduled = if repair {
                        selfcheck::schedule_repair_if_needed(conn, now_ms())?
                    } else {
                        false
                    };
                    Ok((report, scheduled))
                })?;
            println!(
                "{}",
                serde_json::to_string(&json!({
                    "ok": report.ok(),
                    "integrity": report.integrity,
                    "foreign_key_violations": report.foreign_key_violations,
                    "duplicate_current_versions": report.duplicate_current_versions,
                    "tombstoned_in_index": report.tombstoned_in_index,
                    "current_without_evidence": report.current_without_evidence,
                    "watermark_gap": report.watermark_gap,
                    "active_tombstones": report.active_tombstones,
                    "quarantined": report.quarantined,
                    "warnings": report.warnings(),
                    "repair_scheduled": scheduled
                }))?
            );
            if !report.ok() {
                std::process::exit(2);
            }
        }
        other => bail!("unknown command: {other}"),
    }
    Ok(())
}

struct Args {
    command: String,
    db: PathBuf,
    to: Option<PathBuf>,
    from: Option<PathBuf>,
    tombstone_log: Option<PathBuf>,
    repair: bool,
}

impl Args {
    fn parse() -> Result<Self> {
        let mut args = std::env::args().skip(1);
        let command = args.next().context("missing command")?;
        if command == "-h" || command == "--help" {
            println!(
                "memory_ops <backup|restore|check|pending> --db memory.db \
                 [--to path] [--from path] [--tombstone-log path] [--repair]"
            );
            std::process::exit(0);
        }
        let mut db = None;
        let mut to = None;
        let mut from = None;
        let mut tombstone_log = None;
        let mut repair = false;
        while let Some(flag) = args.next() {
            match flag.as_str() {
                "--db" => db = Some(PathBuf::from(args.next().context("--db needs a value")?)),
                "--to" => to = Some(PathBuf::from(args.next().context("--to needs a value")?)),
                "--from" => {
                    from = Some(PathBuf::from(args.next().context("--from needs a value")?))
                }
                "--tombstone-log" => {
                    tombstone_log = Some(PathBuf::from(
                        args.next().context("--tombstone-log needs a value")?,
                    ))
                }
                "--repair" => repair = true,
                other => bail!("unknown flag: {other}"),
            }
        }
        Ok(Self {
            command,
            db: db.context("--db is required")?,
            to,
            from,
            tombstone_log,
            repair,
        })
    }
}
