//! Minimal local sidecar: newline-delimited JSON over a Unix socket.
//!
//! Request examples:
//!   {"op":"health"}
//!   {"op":"search","actor":"u1","purpose":"cross_session","policy":"local",
//!    "text":"reply","scopes":[{"scope_type":"user","scope_id":"u1"}],
//!    "subject":"language","attribute":"reply","top_k":5,"mode":"current"}
//!   {"op":"read","actor":"u1","purpose":"cross_session","policy":"local",
//!    "id":"P-...","include_evidence":true}
//!   {"op":"write","actor":"u1","purpose":"cross_session","policy":"local",
//!    "intent":{...WriteIntent...}}
//!   {"op":"l0","actor":"u1","purpose":"cross_session","policy":"local",
//!    "scopes":[...],"budget":2000}

fn main() {
    if let Err(err) = server_impl::run() {
        eprintln!("memoryd: {err}");
        std::process::exit(1);
    }
}

mod server_impl {
    use anyhow::{bail, Context, Result};
    use rusqlite::OptionalExtension;
    use serde::Deserialize;
    use serde_json::{json, Value};
    use std::fs;
    use std::io::{BufRead, BufReader, Write};
    #[cfg(unix)]
    use std::os::unix::fs::FileTypeExt;
    #[cfg(unix)]
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::Duration;

    use harness_memory::db::{MemoryDb, Priority};
    use harness_memory::error::MemoryError;
    use harness_memory::forget::{forget, restore, ForgetMode, ForgetRequest, ForgetTarget};
    use harness_memory::l0::{context_hash, render_l0};
    use harness_memory::metrics;
    use harness_memory::model::{Kind, Scope, WriteIntent};
    use harness_memory::policy::{GrantPolicy, LocalOwnerPolicy, Policy, ReadContext};
    use harness_memory::retrieval::{memory_read, memory_search, SearchMode, SearchQuery};
    use harness_memory::selfcheck;
    use harness_memory::util::now_ms;
    use harness_memory::write::write_memory;
    use ulid::Ulid;

    pub fn run() -> Result<()> {
        let args = Args::parse()?;
        // P1 observability: structured JSON logs when requested, else text.
        let filter = tracing_subscriber::EnvFilter::try_from_default_env()
            .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
        if args.log_format.as_deref() == Some("json") {
            let _ = tracing_subscriber::fmt()
                .json()
                .with_env_filter(filter)
                .with_writer(std::io::stderr)
                .try_init();
        } else {
            let _ = tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_writer(std::io::stderr)
                .try_init();
        }
        if let Some(parent) = args.db.parent() {
            fs::create_dir_all(parent)?;
        }
        let config = harness_memory::config::MemoryConfig::load(args.config.as_deref())?;
        let db_config = config.db_config();
        // Bootstrap a fresh database (baseline + M1.5) so memoryd can start on
        // an empty data dir; a no-op for an already-migrated database.
        harness_memory::storage::bootstrap_with_key(&args.db, db_config.key.as_deref())?;
        let db = Arc::new(MemoryDb::open(&args.db, db_config)?);

        // P1 migration gating: refuse a schema this build does not understand.
        let version = db.read(harness_memory::storage::schema_version)?;
        if version != harness_memory::storage::CURRENT_SCHEMA_VERSION {
            bail!(
                "database schema version {version} != expected {}; run migrations first",
                harness_memory::storage::CURRENT_SCHEMA_VERSION
            );
        }

        // P0-1: in-process worker keeps a single writer for the whole daemon.
        let worker_stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let _worker_lock;
        let _worker_thread;
        if args.with_worker {
            let lock_path = args
                .db
                .parent()
                .map(|p| p.join("worker.lock"))
                .unwrap_or_else(|| PathBuf::from("worker.lock"));
            _worker_lock = Some(harness_memory::worker::WriterLock::acquire(&lock_path)?);
            let ctx = harness_memory::worker::WorkerCtx {
                views: harness_memory::views::MarkdownViews::new(config.views_dir()),
                retention: config.retention.clone(),
                backups_dir: config.backups_dir(),
                backup_keep: config.backup.keep,
                tombstone_log: config.tombstone_log_path(),
            };
            let extractor = harness_memory::worker::build_extractor(&config)?;
            harness_memory::worker::enqueue_daily_maintenance(
                &db,
                now_ms(),
                config.backup.enabled,
            )?;
            let worker_db = Arc::clone(&db);
            let stop = Arc::clone(&worker_stop);
            _worker_thread = Some(std::thread::spawn(move || {
                if let Err(err) = harness_memory::worker::run_worker_loop(
                    &worker_db,
                    &ctx,
                    extractor.as_deref(),
                    "memoryd-worker",
                    1_000,
                    60_000,
                    false,
                    Some(&stop),
                ) {
                    eprintln!("memoryd worker error: {err}");
                }
            }));
        } else {
            _worker_lock = None;
            _worker_thread = None;
        }

        // Boot self-check: log warnings and repair a lagging index once.
        match db.write_tx(Priority::Background, |conn| {
            let report = selfcheck::run(conn)?;
            let repaired = selfcheck::schedule_repair_if_needed(conn, now_ms())?;
            Ok((report, repaired))
        }) {
            Ok((report, repaired)) => {
                for warning in report.warnings() {
                    eprintln!("memoryd selfcheck: {warning}");
                }
                if repaired {
                    eprintln!("memoryd selfcheck: watermark gap detected; repair queued");
                }
                if !report.ok() {
                    eprintln!("memoryd selfcheck: FAILED {report:?}");
                }
            }
            Err(err) => eprintln!("memoryd selfcheck error: {err}"),
        }

        // P1 graceful shutdown: SIGINT/SIGTERM stop the worker and the accept
        // loop, then checkpoint the WAL before exit.
        let shutdown = Arc::new(std::sync::atomic::AtomicBool::new(false));
        {
            let shutdown = Arc::clone(&shutdown);
            let worker_stop = Arc::clone(&worker_stop);
            let _ = ctrlc::set_handler(move || {
                worker_stop.store(true, std::sync::atomic::Ordering::Relaxed);
                shutdown.store(true, std::sync::atomic::Ordering::Relaxed);
            });
        }

        let auth = Arc::new(AuthState::from_args(&args)?);
        let limits = Arc::new(Limits {
            rate: harness_memory::ratelimit::RateLimiter::new(
                config.security.rate_limit_per_minute,
            ),
            max_records_per_scope: config.security.max_records_per_scope,
        });
        // P0-2: a TCP listener is reachable beyond file permissions, so it must
        // authenticate. Unix sockets may rely on directory/file permissions.
        if args.listen.is_some() && auth.token.is_none() {
            bail!("--listen (TCP) requires --auth-token and --auth-actor");
        }

        if let Some(listen) = &args.listen {
            let listener =
                std::net::TcpListener::bind(listen).with_context(|| format!("bind {listen}"))?;
            listener.set_nonblocking(true)?;
            println!("memoryd listening on {listen}");
            loop {
                if shutdown.load(std::sync::atomic::Ordering::Relaxed) {
                    break;
                }
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let db = Arc::clone(&db);
                        let auth = Arc::clone(&auth);
                        let limits = Arc::clone(&limits);
                        std::thread::spawn(move || {
                            let Ok(read) = stream.try_clone() else {
                                return;
                            };
                            if let Err(err) = handle_stream(read, stream, db, auth, limits) {
                                eprintln!("memoryd connection error: {err}");
                            }
                        });
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(50));
                    }
                    Err(err) => eprintln!("memoryd accept error: {err}"),
                }
            }
            graceful_shutdown(&db);
            return Ok(());
        }

        #[cfg(unix)]
        {
            let socket = args.socket.context("--socket is required")?;
            if let Some(parent) = socket.parent() {
                fs::create_dir_all(parent)?;
            }
            if socket.exists() {
                let meta = fs::symlink_metadata(&socket)?;
                if !meta.file_type().is_socket() {
                    bail!("refusing to replace non-socket path {}", socket.display());
                }
                fs::remove_file(&socket)?;
            }
            let listener = UnixListener::bind(&socket)
                .with_context(|| format!("bind {}", socket.display()))?;
            listener.set_nonblocking(true)?;
            println!("memoryd listening on {}", socket.display());

            loop {
                if shutdown.load(std::sync::atomic::Ordering::Relaxed) {
                    break;
                }
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let db = Arc::clone(&db);
                        let auth = Arc::clone(&auth);
                        let limits = Arc::clone(&limits);
                        std::thread::spawn(move || {
                            if let Err(err) = handle_connection(stream, db, auth, limits) {
                                eprintln!("memoryd connection error: {err}");
                            }
                        });
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(50));
                    }
                    Err(err) => eprintln!("memoryd accept error: {err}"),
                }
            }
            graceful_shutdown(&db);
            let _ = fs::remove_file(&socket);
            Ok(())
        }
        #[cfg(not(unix))]
        {
            let _ = args.socket;
            bail!("Unix sockets are unavailable on this platform; use --listen 127.0.0.1:7331");
        }
    }

    struct Args {
        db: PathBuf,
        socket: Option<PathBuf>,
        listen: Option<String>,
        config: Option<PathBuf>,
        with_worker: bool,
        auth_token: Option<String>,
        auth_actor: Option<String>,
        log_format: Option<String>,
    }

    impl Args {
        fn parse() -> Result<Self> {
            let mut db = None;
            let mut socket = None;
            let mut listen = None;
            let mut config = None;
            let mut with_worker = false;
            let mut auth_token = std::env::var("HARNESS_MEMORY_AUTH_TOKEN").ok();
            let mut auth_actor = std::env::var("HARNESS_MEMORY_AUTH_ACTOR").ok();
            let mut log_format = std::env::var("HARNESS_MEMORY_LOG_FORMAT").ok();
            let mut args = std::env::args().skip(1);
            while let Some(arg) = args.next() {
                match arg.as_str() {
                    "--db" => db = Some(PathBuf::from(args.next().context("--db needs a value")?)),
                    "--socket" => {
                        socket = Some(PathBuf::from(
                            args.next().context("--socket needs a value")?,
                        ))
                    }
                    "--listen" => listen = Some(args.next().context("--listen needs a value")?),
                    "--config" => {
                        config = Some(PathBuf::from(
                            args.next().context("--config needs a value")?,
                        ))
                    }
                    "--with-worker" => with_worker = true,
                    "--auth-token" => {
                        auth_token = Some(args.next().context("--auth-token needs a value")?)
                    }
                    "--auth-actor" => {
                        auth_actor = Some(args.next().context("--auth-actor needs a value")?)
                    }
                    "--log-format" => {
                        log_format = Some(args.next().context("--log-format needs a value")?)
                    }
                    "-h" | "--help" => {
                        println!(
                            "memoryd --db <memory.db> (--socket <path> | --listen 127.0.0.1:7331) \
                             [--config path] [--with-worker] [--auth-token T --auth-actor u1]"
                        );
                        std::process::exit(0);
                    }
                    other => bail!("unknown argument: {other}"),
                }
            }
            if socket.is_none() && listen.is_none() {
                bail!("one of --socket or --listen is required");
            }
            Ok(Self {
                db: db.context("--db is required")?,
                socket,
                listen,
                config,
                with_worker,
                auth_token,
                auth_actor,
                log_format,
            })
        }
    }

    /// Server-side rate limiting + storage quotas (P1).
    struct Limits {
        rate: harness_memory::ratelimit::RateLimiter,
        max_records_per_scope: i64,
    }

    /// Connection authentication (P0-2). When a token is configured the server
    /// authenticates the caller and OVERRIDES the client-supplied actor, so a
    /// client cannot impersonate another principal.
    #[derive(Clone, Default)]
    struct AuthState {
        token: Option<String>,
        actor: Option<String>,
    }

    impl AuthState {
        fn from_args(args: &Args) -> Result<Self> {
            if args.auth_token.is_some() && args.auth_actor.is_none() {
                bail!("--auth-token requires --auth-actor (the token binds one principal)");
            }
            Ok(Self {
                token: args.auth_token.clone(),
                actor: args.auth_actor.clone(),
            })
        }

        /// Returns the authenticated actor, or an error. When no token is
        /// configured (trusted Unix socket) the client actor is accepted.
        fn authenticate(&self, request: &mut Request) -> std::result::Result<(), MemoryError> {
            let Some(expected) = &self.token else {
                return Ok(());
            };
            let provided = request.token.as_deref().unwrap_or("");
            // Constant-time-ish compare is overkill for a local shared secret;
            // a plain equality check is acceptable here.
            if provided != expected {
                return Err(MemoryError::Denied);
            }
            if let Some(bound) = &self.actor {
                request.actor = bound.clone();
            }
            Ok(())
        }
    }

    #[derive(Debug, Deserialize)]
    struct Request {
        op: String,
        #[serde(default)]
        token: Option<String>,
        #[serde(default)]
        actor: String,
        #[serde(default)]
        purpose: String,
        #[serde(default = "default_policy")]
        policy: String,
        text: Option<String>,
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
        id: Option<String>,
        version: Option<i64>,
        include_evidence: Option<bool>,
        intent: Option<WriteIntent>,
        budget: Option<i64>,
        session_id: Option<String>,
        #[serde(default)]
        events: Vec<EventInput>,
        target: Option<Value>,
        tombstone_id: Option<String>,
        #[serde(default)]
        recovery_days: Option<i64>,
    }

    #[derive(Debug, Clone, Deserialize)]
    struct EventInput {
        #[serde(default)]
        id: Option<String>,
        #[serde(default)]
        session_id: Option<String>,
        #[serde(default)]
        seq: i64,
        #[serde(default = "default_role")]
        role: String,
        #[serde(default = "default_event_type")]
        #[serde(rename = "type")]
        event_type: String,
        #[serde(default)]
        payload: String,
        #[serde(default = "default_source_trust")]
        source_trust: String,
        #[serde(default)]
        injected_region: i64,
        created_at: Option<i64>,
    }

    fn default_policy() -> String {
        "grant".to_string()
    }

    fn default_role() -> String {
        "user".to_string()
    }

    fn default_event_type() -> String {
        "message".to_string()
    }

    fn default_source_trust() -> String {
        "user".to_string()
    }

    #[cfg(unix)]
    fn handle_connection(
        stream: UnixStream,
        db: Arc<MemoryDb>,
        auth: Arc<AuthState>,
        limits: Arc<Limits>,
    ) -> Result<()> {
        handle_stream(stream.try_clone()?, stream, db, auth, limits)
    }

    /// Transport-agnostic request loop. Works for Unix sockets and TCP, so the
    /// same protocol is available on platforms without Unix sockets.
    fn handle_stream<R: std::io::Read, W: Write>(
        read: R,
        mut writer: W,
        db: Arc<MemoryDb>,
        auth: Arc<AuthState>,
        limits: Arc<Limits>,
    ) -> Result<()> {
        let reader = BufReader::new(read);
        for line in reader.lines() {
            let line = line?;
            if line.trim().is_empty() {
                continue;
            }
            let response = match serde_json::from_str::<Request>(&line) {
                Ok(mut request) => match auth.authenticate(&mut request) {
                    Ok(()) => match handle_request(&db, request, &limits) {
                        Ok(data) => json!({"ok": true, "data": data}),
                        Err(err) => error_response(err),
                    },
                    Err(err) => error_response(err),
                },
                Err(err) => error_response(MemoryError::InvalidIntent(format!(
                    "invalid request: {err}"
                ))),
            };
            writeln!(writer, "{}", serde_json::to_string(&response)?)?;
            writer.flush()?;
        }
        Ok(())
    }

    fn handle_request(
        db: &MemoryDb,
        request: Request,
        limits: &Limits,
    ) -> std::result::Result<Value, MemoryError> {
        // P1 rate limiting: everything except cheap introspection is metered
        // per (authenticated) actor.
        if !matches!(
            request.op.as_str(),
            "health" | "ready" | "stats" | "selfcheck" | "audit.verify"
        ) && !limits.rate.allow(&request.actor, now_ms())
        {
            return Err(MemoryError::RateLimited);
        }
        match request.op.as_str() {
            "stats" => stats_op(db, &request),
            "selfcheck" => selfcheck_op(db),
            "audit.verify" => {
                let report = db.read(harness_memory::audit::verify_chain)?;
                Ok(json!({"ok": report.ok, "rows": report.rows, "broken_at": report.broken_at}))
            }
            "forget" => forget_op(db, &request),
            "restore" => restore_op(db, &request),
            "session.start" => session_start(db, &request),
            "context.get" => context_get(db, &request),
            "event.append" => append_events(db, &request),
            "session.end" => session_end(db, &request),
            "health" => {
                let records: i64 = db.read(|conn| {
                    Ok(conn.query_row("SELECT COUNT(*) FROM memory_record", [], |row| row.get(0))?)
                })?;
                Ok(json!({"status": "ok", "records": records}))
            }
            // P1 readiness: liveness is "process up"; readiness additionally
            // requires the schema to match and the writer to accept a commit.
            "ready" => {
                let version = db.read(harness_memory::storage::schema_version)?;
                let schema_ok = version == harness_memory::storage::CURRENT_SCHEMA_VERSION;
                // write_tx wraps this in BEGIN IMMEDIATE ... COMMIT, so an Ok
                // here proves the single writer can still commit.
                let writer_ok = db.write_tx(Priority::Background, |_conn| Ok(())).is_ok();
                let ready = schema_ok && writer_ok;
                Ok(json!({"ready": ready, "schema_ok": schema_ok, "writer_ok": writer_ok}))
            }
            "search" => {
                let policy = policy_for(db, &request)?;
                let ctx = ReadContext {
                    actor: &request.actor,
                    purpose: &request.purpose,
                };
                let query = SearchQuery {
                    text: request.text.unwrap_or_default(),
                    scopes: request.scopes,
                    subject: request.subject,
                    attribute: request.attribute,
                    kinds: request.kinds,
                    as_of_valid: request.as_of_valid,
                    as_of_tx: request.as_of_tx,
                    vector: request.vector,
                    top_k: request.top_k.unwrap_or(10),
                    mode: parse_mode(request.mode.as_deref()),
                };
                let hits = memory_search(db, &query, &ctx, policy.as_ref())?;
                let _ = db.audit_read(&request.actor, "search", "memory_search", "allow", "served");
                let _ = db.write_tx(Priority::Background, |conn| {
                    metrics::bump(conn, "search", 1, now_ms())?;
                    Ok(())
                });
                Ok(serde_json::to_value(hits)?)
            }
            "read" => {
                let policy = policy_for(db, &request)?;
                let ctx = ReadContext {
                    actor: &request.actor,
                    purpose: &request.purpose,
                };
                let id = request
                    .id
                    .ok_or_else(|| MemoryError::InvalidIntent("read requires id".to_string()))?;
                let view = memory_read(
                    db,
                    &id,
                    request.version,
                    request.include_evidence.unwrap_or(true),
                    &ctx,
                    policy.as_ref(),
                )?;
                let _ = db.audit_read(&request.actor, "read", "memory_read", "allow", "served");
                let _ = db.write_tx(Priority::Background, |conn| {
                    metrics::bump(conn, "read", 1, now_ms())?;
                    Ok(())
                });
                Ok(serde_json::to_value(view)?)
            }
            "write" => {
                let policy = policy_for(db, &request)?;
                let intent = request.intent.ok_or_else(|| {
                    MemoryError::InvalidIntent("write requires intent".to_string())
                })?;
                // P1 per-scope storage quota (only for new records, not updates).
                if intent.op == harness_memory::model::WriteOp::Create {
                    let scope = intent.scope.clone();
                    let max = limits.max_records_per_scope;
                    let under = db.read(|conn| {
                        harness_memory::ratelimit::under_scope_quota(
                            conn,
                            &scope.scope_type,
                            &scope.scope_id,
                            max,
                        )
                    })?;
                    if !under {
                        return Err(MemoryError::QuotaExceeded);
                    }
                }
                let result = write_memory(db, intent, policy.as_ref())?;
                Ok(serde_json::to_value(result)?)
            }
            "l0" => {
                let policy = policy_for(db, &request)?;
                let ctx = ReadContext {
                    actor: &request.actor,
                    purpose: &request.purpose,
                };
                let scopes: Vec<Scope> = request
                    .scopes
                    .iter()
                    .filter(|scope| policy.allow_read(&ctx, scope).is_ok())
                    .cloned()
                    .collect();
                if scopes.is_empty() {
                    return Err(MemoryError::Denied);
                }
                let budget = request.budget.unwrap_or(2_000);
                let rendered = db.read(|conn| render_l0(conn, &scopes, budget, now_ms()))?;
                let _ = db.audit_read(&request.actor, "read", "memory_l0", "allow", "served");
                Ok(json!({"text": rendered.text, "selected_ids": rendered.selected_ids}))
            }
            other => Err(MemoryError::InvalidIntent(format!("unknown op: {other}"))),
        }
    }

    fn requested_scopes(request: &Request) -> Vec<Scope> {
        if request.scopes.is_empty() {
            vec![Scope::user(request.actor.clone())]
        } else {
            request.scopes.clone()
        }
    }

    fn allowed_scopes(
        request: &Request,
        policy: &dyn Policy,
    ) -> std::result::Result<Vec<Scope>, MemoryError> {
        let ctx = ReadContext {
            actor: &request.actor,
            purpose: &request.purpose,
        };
        let scopes: Vec<Scope> = requested_scopes(request)
            .into_iter()
            .filter(|scope| policy.allow_read(&ctx, scope).is_ok())
            .collect();
        if scopes.is_empty() {
            Err(MemoryError::Denied)
        } else {
            Ok(scopes)
        }
    }

    fn stats_op(db: &MemoryDb, request: &Request) -> std::result::Result<Value, MemoryError> {
        let days = request.recovery_days.unwrap_or(7).clamp(1, 90) as usize;
        let now = now_ms();
        let days = db.read(|conn| metrics::snapshot(conn, days, now))?;
        let payload: Vec<Value> = days
            .into_iter()
            .map(|day| json!({"day": day.day, "metrics": day.values}))
            .collect();
        Ok(json!({"days": payload}))
    }

    fn selfcheck_op(db: &MemoryDb) -> std::result::Result<Value, MemoryError> {
        let report = db.read(selfcheck::run)?;
        Ok(json!({
            "ok": report.ok(),
            "integrity": report.integrity,
            "foreign_key_violations": report.foreign_key_violations,
            "duplicate_current_versions": report.duplicate_current_versions,
            "tombstoned_in_index": report.tombstoned_in_index,
            "current_without_evidence": report.current_without_evidence,
            "watermark_gap": report.watermark_gap,
            "active_tombstones": report.active_tombstones,
            "quarantined": report.quarantined,
            "warnings": report.warnings()
        }))
    }

    fn parse_target(value: &Value) -> std::result::Result<ForgetTarget, MemoryError> {
        if let Some(record_id) = value.get("record_id").and_then(Value::as_str) {
            return Ok(ForgetTarget::Record(record_id.to_string()));
        }
        if let Some(session_id) = value.get("session_id").and_then(Value::as_str) {
            return Ok(ForgetTarget::Session(session_id.to_string()));
        }
        if let Some(scope) = value.get("scope") {
            let scope_type = scope
                .get("scope_type")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    MemoryError::InvalidIntent("scope.scope_type missing".to_string())
                })?;
            let scope_id = scope
                .get("scope_id")
                .and_then(Value::as_str)
                .ok_or_else(|| MemoryError::InvalidIntent("scope.scope_id missing".to_string()))?;
            return Ok(ForgetTarget::Scope(
                scope_type.to_string(),
                scope_id.to_string(),
            ));
        }
        if let Some(user) = value.get("user").and_then(Value::as_str) {
            return Ok(ForgetTarget::User(user.to_string()));
        }
        Err(MemoryError::InvalidIntent(
            "forget target must be record_id/session_id/scope/user".to_string(),
        ))
    }

    fn forget_op(db: &MemoryDb, request: &Request) -> std::result::Result<Value, MemoryError> {
        let target = request
            .target
            .as_ref()
            .ok_or_else(|| MemoryError::InvalidIntent("forget requires target".to_string()))?;
        let target = parse_target(target)?;
        // Destructive: the adapter must have confirmed with the user.
        let mode = match request.mode.as_deref() {
            Some("hard") => ForgetMode::Hard,
            _ => ForgetMode::Soft,
        };
        let recovery_ms = request.recovery_days.unwrap_or(14).max(0) * 24 * 60 * 60 * 1000;
        let receipt = forget(
            db,
            ForgetRequest {
                target,
                mode,
                actor: request.actor.clone(),
                reason: request.text.clone(),
                recovery_ms,
            },
            now_ms(),
        )?;
        Ok(json!({
            "tombstone_id": receipt.tombstone_id,
            "affected_records": receipt.affected_records,
            "affected_events": receipt.affected_events,
            "affected_scopes": receipt.affected_scopes,
            "recover_until": receipt.recover_until
        }))
    }

    fn restore_op(db: &MemoryDb, request: &Request) -> std::result::Result<Value, MemoryError> {
        let tombstone_id = request.tombstone_id.clone().ok_or_else(|| {
            MemoryError::InvalidIntent("restore requires tombstone_id".to_string())
        })?;
        let receipt = restore(db, &tombstone_id, &request.actor, now_ms())?;
        Ok(json!({
            "tombstone_id": receipt.tombstone_id,
            "restored_records": receipt.restored_records
        }))
    }

    fn context_meta(
        conn: &rusqlite::Connection,
        scopes: &[Scope],
    ) -> std::result::Result<(String, i64), MemoryError> {
        let mut parts = Vec::new();
        let mut l0_version = 0;
        let mut any = false;
        for scope in scopes {
            let row: Option<(i64, i64)> = conn
                .query_row(
                    "SELECT epoch, l0_version FROM policy_epoch \
                     WHERE scope_type = ?1 AND scope_id = ?2",
                    rusqlite::params![scope.scope_type, scope.scope_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            match row {
                Some((epoch, version)) => {
                    any = true;
                    l0_version = l0_version.max(version);
                    parts.push(format!("{}:{}:{}", scope.scope_type, scope.scope_id, epoch));
                }
                None => parts.push(format!("{}:{}:0", scope.scope_type, scope.scope_id)),
            }
        }
        if !any {
            return Ok(("none".to_string(), 0));
        }
        parts.sort();
        Ok((parts.join("|"), l0_version))
    }

    fn session_start(db: &MemoryDb, request: &Request) -> std::result::Result<Value, MemoryError> {
        let policy = policy_for(db, request)?;
        let scopes = allowed_scopes(request, policy.as_ref())?;
        let session_id = request
            .session_id
            .clone()
            .unwrap_or_else(|| format!("session-{}", Ulid::new()));
        let now = now_ms();
        let write_scopes = scopes.clone();
        let write_session = session_id.clone();
        db.write_tx(Priority::Background, move |conn| {
            for scope in &write_scopes {
                conn.execute(
                    "INSERT OR IGNORE INTO session_scope(session_id, scope_type, scope_id) \
                     VALUES (?1, ?2, ?3)",
                    rusqlite::params![write_session, scope.scope_type, scope.scope_id],
                )?;
            }
            Ok(())
        })?;
        let budget = request.budget.unwrap_or(2_000);
        let (epoch_token, l0_version, rendered) = db.read(|conn| {
            let meta = context_meta(conn, &scopes)?;
            let rendered = render_l0(conn, &scopes, budget, now)?;
            Ok((meta.0, meta.1, rendered))
        })?;
        Ok(json!({
            "session_id": session_id,
            "scopes": scopes,
            "l0": rendered.text,
            "selected_ids": rendered.selected_ids,
            "epoch_token": epoch_token,
            "l0_version": l0_version,
            "context_hash": context_hash(&rendered.text)
        }))
    }

    fn context_get(db: &MemoryDb, request: &Request) -> std::result::Result<Value, MemoryError> {
        let policy = policy_for(db, request)?;
        let scopes = allowed_scopes(request, policy.as_ref())?;
        let budget = request.budget.unwrap_or(2_000);
        let (epoch_token, l0_version, rendered) = db.read(|conn| {
            let meta = context_meta(conn, &scopes)?;
            let rendered = render_l0(conn, &scopes, budget, now_ms())?;
            Ok((meta.0, meta.1, rendered))
        })?;
        Ok(json!({
            "l0": rendered.text,
            "selected_ids": rendered.selected_ids,
            "epoch_token": epoch_token,
            "l0_version": l0_version,
            "context_hash": context_hash(&rendered.text)
        }))
    }

    fn append_events(db: &MemoryDb, request: &Request) -> std::result::Result<Value, MemoryError> {
        let session_id = request
            .session_id
            .clone()
            .or_else(|| {
                request
                    .events
                    .first()
                    .and_then(|event| event.session_id.clone())
            })
            .ok_or_else(|| MemoryError::InvalidIntent("session_id is required".to_string()))?;
        if request.events.is_empty() {
            return Err(MemoryError::InvalidIntent("events is empty".to_string()));
        }

        let scopes = requested_scopes(request);
        let project_id = scopes
            .iter()
            .find(|scope| scope.scope_type == "project")
            .map(|scope| scope.scope_id.clone());
        let actor = request.actor.clone();
        let events = request.events.clone();
        let write_session = session_id.clone();
        let accepted = db.write_tx(Priority::Background, move |conn| {
            let mut accepted = 0;
            for scope in &scopes {
                conn.execute(
                    "INSERT OR IGNORE INTO session_scope(session_id, scope_type, scope_id) \
                     VALUES (?1, ?2, ?3)",
                    rusqlite::params![write_session, scope.scope_type, scope.scope_id],
                )?;
            }
            for event in events {
                let event_session = event.session_id.unwrap_or_else(|| write_session.clone());
                let id = match event.id {
                    Some(id) if !id.is_empty() => id,
                    _ => format!("E-{}", Ulid::new()),
                };
                let seq = if event.seq > 0 {
                    event.seq
                } else {
                    conn.query_row(
                        "SELECT COALESCE(MAX(seq), 0) + 1 FROM raw_event WHERE session_id = ?1",
                        rusqlite::params![event_session],
                        |row| row.get(0),
                    )?
                };
                let created_at = event.created_at.unwrap_or_else(now_ms);
                let changed = conn.execute(
                    "INSERT OR IGNORE INTO raw_event \
                     (id, session_id, seq, role, type, payload, source_trust, injected_region, \
                      owner_user, project_id, created_at, tombstoned) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 0)",
                    rusqlite::params![
                        id,
                        event_session,
                        seq,
                        event.role,
                        event.event_type,
                        event.payload,
                        event.source_trust,
                        event.injected_region,
                        actor,
                        project_id,
                        created_at
                    ],
                )?;
                accepted += changed;
            }
            Ok(accepted)
        })?;
        Ok(json!({"accepted": accepted, "session_id": session_id}))
    }

    fn session_end(db: &MemoryDb, request: &Request) -> std::result::Result<Value, MemoryError> {
        let session_id = request
            .session_id
            .clone()
            .ok_or_else(|| MemoryError::InvalidIntent("session_id is required".to_string()))?;
        let now = now_ms();
        let dedupe = format!("extract:{session_id}");
        let scope = requested_scopes(request)
            .into_iter()
            .next()
            .unwrap_or_else(|| Scope::user(request.actor.clone()));
        let payload = json!({
            "session_id": session_id,
            "actor": request.actor,
            "purpose": request.purpose,
            "scope": scope,
            "policy": request.policy
        })
        .to_string();
        db.write_tx(Priority::Background, move |conn| {
            conn.execute(
                "INSERT OR IGNORE INTO task_queue \
                 (type, payload, dedupe_key, priority, state, attempts, max_attempts, \
                  run_after, created_at) \
                 VALUES ('extract_session', ?1, ?2, 2, 'ready', 0, 8, ?3, ?3)",
                rusqlite::params![payload, dedupe, now],
            )?;
            Ok(())
        })?;
        Ok(json!({"session_id": session_id, "scheduled": true}))
    }

    fn policy_for(
        db: &MemoryDb,
        request: &Request,
    ) -> std::result::Result<Box<dyn Policy>, MemoryError> {
        if request.policy == "local" {
            Ok(Box::new(LocalOwnerPolicy))
        } else {
            Ok(Box::new(GrantPolicy::load(db, &request.actor)?))
        }
    }

    fn parse_mode(mode: Option<&str>) -> SearchMode {
        match mode {
            Some("history") => SearchMode::History,
            _ => SearchMode::Current,
        }
    }

    /// Checkpoint the WAL so a clean shutdown leaves a compact main db file.
    fn graceful_shutdown(db: &MemoryDb) {
        let _ = db.write_tx(Priority::Background, |conn| {
            conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
            Ok(())
        });
        eprintln!("memoryd: shutdown complete (WAL checkpointed)");
    }

    fn error_response(err: MemoryError) -> Value {
        let code = match &err {
            MemoryError::Denied => "DENIED",
            MemoryError::RateLimited => "RATE_LIMITED",
            MemoryError::QuotaExceeded => "QUOTA_EXCEEDED",
            MemoryError::NotFound => "NOT_FOUND",
            MemoryError::InvalidIntent(_) => "INVALID_ARGUMENT",
            MemoryError::IdempotencyMismatch => "IDEMPOTENCY_MISMATCH",
            MemoryError::Conflict => "CONFLICT",
            MemoryError::LowerRank => "LOWER_RANK",
            MemoryError::GroundingFailed => "GROUNDING_FAILED",
            MemoryError::EvidenceMissing(_) => "EVIDENCE_MISSING",
            MemoryError::InvalidSpan => "INVALID_SPAN",
            MemoryError::BudgetExceeded => "BUDGET_EXCEEDED",
            MemoryError::DigestMismatch => "DIGEST_MISMATCH",
            MemoryError::QueueFull => "QUEUE_FULL",
            MemoryError::WriterStopped => "WRITER_STOPPED",
            MemoryError::Sqlite(_) => "SQLITE",
            MemoryError::Io(_) => "IO",
            MemoryError::Json(_) => "JSON",
            MemoryError::Other(_) => "ERROR",
        };
        json!({"ok": false, "error": {"code": code, "message": err.to_string()}})
    }
}
