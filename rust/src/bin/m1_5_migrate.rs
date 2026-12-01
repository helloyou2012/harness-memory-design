//! M1.5 migration runner (Rust reference implementation).
//!
//! Usage:
//!   cargo run --manifest-path rust/Cargo.toml --bin m1_5_migrate -- \
//!       --db ~/.harness/memory/memory.db --backup
//!   cargo run ... -- --db ... --dry-run
//!
//! Preconditions: v0.3 baseline (schema_version = 1), no writers, backup.
//! Ambiguous duplicates in index_meta or pending/running tombstones abort
//! before any DDL.

use std::env;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use rusqlite::{params, Connection};

const SCHEMA: &str = include_str!("../../../migrations/0001_m1_5_schema.sql");
const BACKFILL: &str = include_str!("../../../migrations/0001_m1_5_backfill.sql");
const VALIDATE: &str = include_str!("../../../migrations/0002_m1_5_validation.sql");
const TARGET_VERSION: i64 = 2;

const PRECHECKS: &[(&str, &str)] = &[
    (
        "index_meta duplicate (record_id, version)",
        r#"
        SELECT record_id, version, COUNT(*) AS c
        FROM index_meta
        GROUP BY record_id, version
        HAVING c > 1
        "#,
    ),
    (
        "active tombstone duplicate (target_type, target_id, mode)",
        r#"
        SELECT target_type, target_id, mode, COUNT(*) AS c
        FROM tombstone
        WHERE cleanup_state IN ('pending','running')
        GROUP BY target_type, target_id, mode
        HAVING c > 1
        "#,
    ),
];

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<()> {
    let args = Args::parse()?;
    if !args.db.exists() {
        bail!("DB not found: {}", args.db.display());
    }

    let conn = Connection::open(&args.db).with_context(|| format!("open {}", args.db.display()))?;
    conn.busy_timeout(Duration::from_millis(5_000))?;
    conn.execute_batch("PRAGMA foreign_keys = ON;")?;

    let version = current_version(&conn)?;
    if version >= TARGET_VERSION {
        println!("already at schema version {version}; nothing to do");
        return Ok(());
    }
    if version != 0 && version != 1 {
        bail!("unexpected schema version {version}; expected 0 or 1");
    }

    run_prechecks(&conn)?;

    if args.dry_run {
        print!("{}", composed_sql());
        return Ok(());
    }

    if args.backup {
        let path = backup(&conn, &args.db)?;
        println!("backup: {}", path.display());
    }

    apply(&conn)?;
    let failures = validate(&conn)?;
    if !failures.is_empty() {
        eprintln!("Migration committed but validation failed; restore the backup:");
        for failure in &failures {
            eprintln!("  - {failure}");
        }
        bail!("validation failed");
    }

    println!("migration applied: schema_version -> {TARGET_VERSION}");
    Ok(())
}

struct Args {
    db: PathBuf,
    backup: bool,
    dry_run: bool,
}

impl Args {
    fn parse() -> Result<Self> {
        let mut db = None;
        let mut backup = false;
        let mut dry_run = false;
        let mut args = env::args().skip(1);

        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--db" => {
                    let value = args.next().context("--db needs a value")?;
                    db = Some(PathBuf::from(value));
                }
                "--backup" => backup = true,
                "--dry-run" => dry_run = true,
                "-h" | "--help" => {
                    print_help();
                    std::process::exit(0);
                }
                other => bail!("unknown argument: {other}"),
            }
        }

        Ok(Self {
            db: db.context("--db is required")?,
            backup,
            dry_run,
        })
    }
}

fn print_help() {
    println!(
        "m1_5_migrate --db <memory.db> [--backup] [--dry-run]\n\
         \n\
         Applies the M1.5 schema delta to a v0.3 baseline Harness memory DB.\n\
         --backup  create a VACUUM INTO backup before migrating\n\
         --dry-run print SQL without executing"
    );
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

fn current_version(conn: &Connection) -> Result<i64> {
    let exists: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='schema_version'",
        [],
        |row| row.get(0),
    )?;
    if exists == 0 {
        bail!("schema_version not found; is this a baseline Harness memory DB?");
    }
    Ok(conn.query_row(
        "SELECT COALESCE(MAX(version), 0) FROM schema_version",
        [],
        |row| row.get(0),
    )?)
}

fn run_prechecks(conn: &Connection) -> Result<()> {
    let mut failures = Vec::new();
    for (name, sql) in PRECHECKS {
        let mut stmt = conn.prepare(sql)?;
        let count = stmt
            .query_map([], |_row| -> rusqlite::Result<()> { Ok(()) })?
            .count();
        if count > 0 {
            failures.push((*name, count));
        }
    }

    if failures.is_empty() {
        return Ok(());
    }

    eprintln!("Pre-migration checks failed:");
    for (name, count) in &failures {
        eprintln!("  - {name}: {count} duplicate group(s)");
    }
    eprintln!(
        "Resolve before retrying: run index.rebuild for index_meta duplicates; \
         resolve cleanup_state manually for tombstone duplicates."
    );
    bail!("pre-migration checks failed");
}

fn backup(conn: &Connection, db: &Path) -> Result<PathBuf> {
    let path = PathBuf::from(format!("{}.m1_5.{}.bak", db.display(), now_ms()));
    conn.execute("VACUUM INTO ?1", params![path.to_string_lossy()])?;
    Ok(path)
}

fn composed_sql() -> String {
    format!(
        "BEGIN IMMEDIATE;\n{SCHEMA}\n{BACKFILL}\n\
         INSERT INTO schema_version(version, applied_at) VALUES({TARGET_VERSION}, {});\n\
         COMMIT;\n",
        now_ms()
    )
}

fn apply(conn: &Connection) -> Result<()> {
    if let Err(err) = conn.execute_batch(&composed_sql()) {
        let _ = conn.execute_batch("ROLLBACK;");
        return Err(err.into());
    }
    Ok(())
}

fn validate(conn: &Connection) -> Result<Vec<String>> {
    let mut failures = Vec::new();

    for statement in split_statements(VALIDATE) {
        let upper = statement.to_ascii_uppercase();

        if upper.starts_with("PRAGMA INTEGRITY_CHECK") {
            let result: String = conn.query_row(&statement, [], |row| row.get(0))?;
            if result != "ok" {
                failures.push(format!("integrity_check: {result}"));
            }
            continue;
        }

        if upper.starts_with("PRAGMA FOREIGN_KEY_CHECK") {
            let mut stmt = conn.prepare(&statement)?;
            if stmt.query([])?.next()?.is_some() {
                failures.push("foreign_key_check: violation(s)".to_string());
            }
            continue;
        }

        let (name, violations): (String, i64) =
            conn.query_row(&statement, [], |row| Ok((row.get(0)?, row.get(1)?)))?;
        if violations != 0 {
            failures.push(format!("{name}: {violations} violation(s)"));
        }
    }

    Ok(failures)
}

fn split_statements(sql: &str) -> Vec<String> {
    let filtered = sql
        .lines()
        .filter(|line| !line.trim_start().starts_with("--"))
        .collect::<Vec<_>>()
        .join("\n");
    filtered
        .split(';')
        .map(str::trim)
        .filter(|statement| !statement.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}
