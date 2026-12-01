//! SQLite access: one dedicated writer thread + a small read-only pool.
//!
//! The writer thread serializes every `BEGIN IMMEDIATE` transaction. Sync user
//! writes and background worker writes use separate bounded queues; the writer
//! drains the sync queue first and then the background queue.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crossbeam_channel::{bounded, Receiver, Sender, TrySendError};
use rusqlite::{Connection, OpenFlags};

use crate::capability::{probe, Capabilities};
use crate::config::MemoryConfig;
use crate::error::{MemoryError, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Priority {
    /// User-initiated writes; drained first.
    Sync,
    /// Worker / Dreaming writes.
    Background,
}

#[derive(Debug, Clone)]
pub struct DbConfig {
    pub read_pool_size: usize,
    pub sync_queue: usize,
    pub background_queue: usize,
    pub busy_timeout_ms: u64,
    /// SQLCipher key. Ignored by the plain bundled build; when set on a
    /// non-SQLCipher build every connection still opens, but unencrypted.
    pub key: Option<String>,
}

impl Default for DbConfig {
    fn default() -> Self {
        Self {
            read_pool_size: 4,
            sync_queue: 64,
            background_queue: 256,
            busy_timeout_ms: 5_000,
            key: None,
        }
    }
}

pub struct MemoryDb {
    writer: WriterHandle,
    read_pool: Arc<ReadPool>,
}

impl MemoryDb {
    pub fn open(path: impl AsRef<Path>, config: DbConfig) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let writer = WriterHandle::start(&path, &config)?;
        let read_pool = Arc::new(ReadPool::new(
            path,
            config.read_pool_size,
            config.key.clone(),
        ));
        Ok(Self { writer, read_pool })
    }

    pub fn from_config(config: &MemoryConfig) -> Result<Self> {
        fs::create_dir_all(&config.data_dir)?;
        Self::open(config.data_dir.join("memory.db"), config.db_config())
    }

    /// Run `f` inside a single `BEGIN IMMEDIATE` transaction on the writer
    /// thread. The closure receives the writer connection; it must not start
    /// another transaction.
    pub fn write_tx<T, F>(&self, priority: Priority, f: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> Result<T> + Send + 'static,
    {
        self.writer.submit_tx(priority, false, f)
    }

    /// Like `write_tx`, but with `synchronous=FULL` around the transaction so a
    /// power loss cannot lose it (P1 durability). Use for tombstones,
    /// grant/revocation, and other security-critical commits. The pragma is set
    /// outside the transaction (SQLite forbids changing it mid-transaction).
    pub fn write_tx_durable<T, F>(&self, priority: Priority, f: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> Result<T> + Send + 'static,
    {
        self.writer.submit_tx(priority, true, f)
    }

    /// Run `f` on a pooled read-only connection.
    pub fn read<T, F>(&self, f: F) -> Result<T>
    where
        F: FnOnce(&Connection) -> Result<T>,
    {
        self.read_pool.with(f)
    }

    pub fn path(&self) -> &Path {
        self.read_pool.path()
    }

    pub fn capabilities(&self, vec_extension: Option<&Path>) -> Result<Capabilities> {
        self.read(|conn| probe(conn, vec_extension))
    }

    /// Best-effort read/audit event. It is queued on the background writer so
    /// a read does not wait for an fsync; failures should be surfaced by the
    /// caller's telemetry, not by failing the read.
    pub fn audit_read(
        &self,
        actor: &str,
        action: &str,
        resource: &str,
        decision: &str,
        reason: &str,
    ) -> Result<()> {
        let actor = actor.to_string();
        let action = action.to_string();
        let resource = resource.to_string();
        let decision = decision.to_string();
        let reason = reason.to_string();
        let now = crate::util::now_ms();
        self.write_tx(Priority::Background, move |conn| {
            crate::audit::append(
                conn,
                &crate::audit::AuditEntry {
                    ts: now,
                    trace_id: None,
                    actor,
                    action,
                    resource_type: "memory".to_string(),
                    resource_id: resource,
                    decision,
                    reason,
                    epoch: None,
                    meta: "{}".to_string(),
                },
            )?;
            Ok(())
        })
    }
}

type Job = Box<dyn FnOnce(&mut Connection) + Send + 'static>;

pub struct WriterHandle {
    sync_tx: Sender<Job>,
    bg_tx: Sender<Job>,
    stop_tx: Sender<()>,
    join: Option<JoinHandle<()>>,
}

impl WriterHandle {
    fn start(path: &Path, config: &DbConfig) -> Result<Self> {
        let (sync_tx, sync_rx) = bounded(config.sync_queue);
        let (bg_tx, bg_rx) = bounded(config.background_queue);
        let (stop_tx, stop_rx) = bounded(1);
        let conn = open_writer(path, config.key.as_deref(), config.busy_timeout_ms)?;

        let join = thread::Builder::new()
            .name("memory-writer".to_string())
            .spawn(move || writer_loop(conn, sync_rx, bg_rx, stop_rx))?;

        Ok(Self {
            sync_tx,
            bg_tx,
            stop_tx,
            join: Some(join),
        })
    }

    fn submit_tx<T, F>(&self, priority: Priority, durable: bool, f: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> Result<T> + Send + 'static,
    {
        let (done_tx, done_rx) = mpsc::channel::<Result<T>>();
        let job: Job = Box::new(move |conn| {
            // Durability level must be set outside any transaction.
            if durable {
                if let Err(err) = conn.execute_batch("PRAGMA synchronous=FULL;") {
                    let _ = done_tx.send(Err(err.into()));
                    return;
                }
            }
            if let Err(err) = conn.execute_batch("BEGIN IMMEDIATE;") {
                let _ = done_tx.send(Err(err.into()));
                if durable {
                    let _ = conn.execute_batch("PRAGMA synchronous=NORMAL;");
                }
                return;
            }

            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(conn)));
            let result = match outcome {
                Ok(Ok(value)) => match conn.execute_batch("COMMIT;") {
                    Ok(()) => Ok(value),
                    Err(err) => {
                        let _ = conn.execute_batch("ROLLBACK;");
                        Err(err.into())
                    }
                },
                Ok(Err(err)) => {
                    let _ = conn.execute_batch("ROLLBACK;");
                    Err(err)
                }
                Err(_) => {
                    // A panicking closure must not leave the writer connection
                    // inside an open transaction.
                    let _ = conn.execute_batch("ROLLBACK;");
                    Err(MemoryError::Other("write closure panicked".to_string()))
                }
            };
            if durable {
                let _ = conn.execute_batch("PRAGMA synchronous=NORMAL;");
            }
            let _ = done_tx.send(result);
        });

        let tx = match priority {
            Priority::Sync => &self.sync_tx,
            Priority::Background => &self.bg_tx,
        };
        match tx.try_send(job) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => return Err(MemoryError::QueueFull),
            Err(TrySendError::Disconnected(_)) => return Err(MemoryError::WriterStopped),
        }

        done_rx.recv().map_err(|_| MemoryError::WriterStopped)?
    }
}

impl Drop for WriterHandle {
    fn drop(&mut self) {
        let _ = self.stop_tx.try_send(());
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

fn writer_loop(
    mut conn: Connection,
    sync_rx: Receiver<Job>,
    bg_rx: Receiver<Job>,
    stop_rx: Receiver<()>,
) {
    loop {
        // Draining sync first preserves the documented priority: user writes
        // do not queue behind background work that is already pending.
        if let Ok(job) = sync_rx.try_recv() {
            run_job(job, &mut conn);
            continue;
        }

        crossbeam_channel::select! {
            recv(sync_rx) -> msg => match msg {
                Ok(job) => run_job(job, &mut conn),
                Err(_) => break,
            },
            recv(bg_rx) -> msg => {
                if let Ok(job) = msg {
                    run_job(job, &mut conn);
                }
            }
            recv(stop_rx) -> _ => break,
        }
    }
}

fn run_job(job: Job, conn: &mut Connection) {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| job(conn)));
    if result.is_err() {
        // The caller observes a dropped response channel and maps it to
        // WriterStopped; the writer thread itself stays alive for later jobs.
        eprintln!("memory writer job panicked");
    }
}

fn open_writer(path: &Path, key: Option<&str>, busy_timeout_ms: u64) -> Result<Connection> {
    let conn = Connection::open(path)?;
    if let Some(key) = key {
        conn.pragma_update(None, "key", key)?;
    }
    conn.busy_timeout(Duration::from_millis(busy_timeout_ms))?;
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;\n\
         PRAGMA synchronous = NORMAL;\n\
         PRAGMA foreign_keys = ON;",
    )?;
    Ok(conn)
}

struct ReadPool {
    path: PathBuf,
    max_idle: usize,
    key: Option<String>,
    idle: Mutex<Vec<Connection>>,
}

impl ReadPool {
    fn new(path: PathBuf, max_idle: usize, key: Option<String>) -> Self {
        Self {
            path,
            max_idle,
            key,
            idle: Mutex::new(Vec::new()),
        }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn checkout(&self) -> Result<Connection> {
        let pooled = {
            let mut idle = self
                .idle
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            idle.pop()
        };
        match pooled {
            Some(conn) => Ok(conn),
            None => open_reader(&self.path, self.key.as_deref()),
        }
    }

    fn checkin(&self, conn: Connection) {
        let mut idle = self
            .idle
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if idle.len() < self.max_idle {
            idle.push(conn);
        }
    }

    fn with<T, F>(&self, f: F) -> Result<T>
    where
        F: FnOnce(&Connection) -> Result<T>,
    {
        let conn = self.checkout()?;
        let result = f(&conn);
        if result.is_ok() {
            self.checkin(conn);
        }
        result
    }
}

fn open_reader(path: &Path, key: Option<&str>) -> Result<Connection> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    if let Some(key) = key {
        conn.pragma_update(None, "key", key)?;
    }
    conn.busy_timeout(Duration::from_millis(5_000))?;
    Ok(conn)
}
