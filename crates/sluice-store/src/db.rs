use rusqlite::{Connection, OpenFlags};
use sluice_core::{ErrorKind, GatewayError};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{Semaphore, mpsc, oneshot};

const MIGRATIONS: &[&str] = &[include_str!("../migrations/0001_init.sql")];
/// Jobs committed together at most.
const MAX_BATCH: usize = 256;
const QUEUE: usize = 4096;
const READERS: usize = 2;

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("database error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("database commit failed: {0}")]
    Commit(String),
    #[error("database writer is unavailable")]
    Closed,
    #[error("database queue is full")]
    Full,
    #[error("invalid stored value: {0}")]
    Corrupt(String),
    #[error("{0}")]
    Conflict(String),
    #[error("{0} not found")]
    NotFound(String),
    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),
    #[error("database schema version {0} is newer than this binary supports")]
    TooNew(i64),
}

impl From<serde_json::Error> for StoreError {
    fn from(e: serde_json::Error) -> Self {
        Self::Corrupt(e.to_string())
    }
}

impl From<StoreError> for GatewayError {
    fn from(e: StoreError) -> Self {
        match e {
            StoreError::Conflict(m) => GatewayError::new(ErrorKind::Conflict, m),
            StoreError::NotFound(m) => GatewayError::not_found(m),
            other => {
                tracing::error!(error = %other, "storage failure");
                GatewayError::new(ErrorKind::StorageUnavailable, "storage is unavailable")
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct StoreOptions {
    pub path: PathBuf,
    pub busy_timeout_ms: u64,
    pub full_sync: bool,
}

impl StoreOptions {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into(), busy_timeout_ms: 5000, full_sync: true }
    }
}

type Completion = Box<dyn FnOnce(Result<(), String>) + Send>;
type Job = Box<dyn FnOnce(&Connection) -> Completion + Send>;

/// Cheaply cloneable handle to the database.
#[derive(Clone)]
pub struct Store {
    tx: mpsc::Sender<Job>,
    readers: Arc<Readers>,
    path: PathBuf,
}

struct Readers {
    conns: Mutex<Vec<Connection>>,
    permits: Semaphore,
}

fn configure(c: &Connection, o: &StoreOptions) -> Result<(), StoreError> {
    c.busy_timeout(Duration::from_millis(o.busy_timeout_ms))?;
    c.pragma_update(None, "foreign_keys", "ON")?;
    c.pragma_update(None, "synchronous", if o.full_sync { "FULL" } else { "NORMAL" })?;
    c.pragma_update(None, "cache_size", -2048)?;
    c.set_prepared_statement_cache_capacity(64);
    Ok(())
}

/// Applies pending migrations, each in its own transaction.
fn migrate(c: &mut Connection) -> Result<i64, StoreError> {
    let v: i64 = c.pragma_query_value(None, "user_version", |r| r.get(0))?;
    if v as usize > MIGRATIONS.len() {
        return Err(StoreError::TooNew(v));
    }
    for (i, sql) in MIGRATIONS.iter().enumerate().skip(v as usize) {
        let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        // Another process may have migrated while we waited for the lock.
        let now: i64 = tx.pragma_query_value(None, "user_version", |r| r.get(0))?;
        if now as usize <= i {
            tx.execute_batch(sql)?;
            tx.pragma_update(None, "user_version", i as i64 + 1)?;
        }
        tx.commit()?;
    }
    Ok(MIGRATIONS.len() as i64)
}

impl Store {
    pub fn open(o: StoreOptions) -> Result<Self, StoreError> {
        if let Some(dir) = o.path.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir)?;
        }
        let mut c = Connection::open(&o.path)?;
        restrict_permissions(&o.path);
        configure(&c, &o)?;
        c.pragma_update(None, "journal_mode", "WAL")?;
        migrate(&mut c)?;
        let mut conns = Vec::new();
        for _ in 0..READERS {
            let r = Connection::open_with_flags(&o.path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
            r.busy_timeout(Duration::from_millis(o.busy_timeout_ms))?;
            conns.push(r);
        }
        let (tx, rx) = mpsc::channel(QUEUE);
        std::thread::Builder::new().name("sluice-db".into()).spawn(move || writer(c, rx))?;
        Ok(Self { tx, readers: Arc::new(Readers { conns: Mutex::new(conns), permits: Semaphore::new(READERS) }), path: o.path })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn job<T, F>(f: F, reply: oneshot::Sender<Result<T, StoreError>>) -> Job
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> Result<T, StoreError> + Send + 'static,
    {
        Box::new(move |c| {
            let run = || -> Result<T, StoreError> {
                c.execute_batch("SAVEPOINT job")?;
                let r = f(c);
                if r.is_err() {
                    c.execute_batch("ROLLBACK TO job")?;
                }
                c.execute_batch("RELEASE job")?;
                r
            };
            let out = run();
            Box::new(move |commit| {
                let _ = reply.send(match commit {
                    Ok(()) => out,
                    Err(e) => out.and(Err(StoreError::Commit(e))),
                });
            })
        })
    }

    /// Runs `f` in the writer transaction; resolves only after commit.
    pub async fn write<T, F>(&self, f: F) -> Result<T, StoreError>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> Result<T, StoreError> + Send + 'static,
    {
        let (tx, rx) = oneshot::channel();
        self.tx.send(Self::job(f, tx)).await.map_err(|_| StoreError::Closed)?;
        rx.await.map_err(|_| StoreError::Closed)?
    }

    /// Best-effort write for telemetry: fails instead of waiting when busy.
    pub fn try_write<F>(&self, f: F) -> Result<(), StoreError>
    where
        F: FnOnce(&Connection) -> Result<(), StoreError> + Send + 'static,
    {
        // Leave headroom so telemetry can never crowd out accounting.
        if self.tx.capacity() < QUEUE / 2 {
            return Err(StoreError::Full);
        }
        let (tx, _) = oneshot::channel();
        self.tx.try_send(Self::job(f, tx)).map_err(|_| StoreError::Full)
    }

    /// Jobs waiting for the writer.
    pub fn backlog(&self) -> usize {
        QUEUE - self.tx.capacity()
    }

    pub async fn read<T, F>(&self, f: F) -> Result<T, StoreError>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> Result<T, StoreError> + Send + 'static,
    {
        let readers = self.readers.clone();
        let _permit = self.readers.permits.acquire().await.map_err(|_| StoreError::Closed)?;
        tokio::task::spawn_blocking(move || {
            let conn = readers.conns.lock().unwrap_or_else(|p| p.into_inner()).pop();
            let Some(conn) = conn else { return Err(StoreError::Closed) };
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(&conn)));
            readers.conns.lock().unwrap_or_else(|p| p.into_inner()).push(conn);
            r.unwrap_or(Err(StoreError::Closed))
        })
        .await
        .map_err(|_| StoreError::Closed)?
    }

    pub async fn integrity_check(&self) -> Result<Vec<String>, StoreError> {
        self.read(|c| {
            let mut out: Vec<String> = c.prepare("PRAGMA integrity_check")?.query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?;
            out.retain(|s| s != "ok");
            let fk: i64 = c.query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |r| r.get(0))?;
            if fk > 0 {
                out.push(format!("{fk} foreign key violations"));
            }
            Ok(out)
        })
        .await
    }

    /// Changes whenever another process commits to the database.
    pub async fn data_version(&self) -> Result<i64, StoreError> {
        self.write(|c| Ok(c.pragma_query_value(None, "data_version", |r| r.get(0))?)).await
    }
}

fn writer(mut conn: Connection, mut rx: mpsc::Receiver<Job>) {
    while let Some(first) = rx.blocking_recv() {
        let mut done: Vec<Completion> = Vec::new();
        let result = (|| -> Result<(), rusqlite::Error> {
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            done.push(first(&tx));
            while done.len() < MAX_BATCH {
                match rx.try_recv() {
                    Ok(job) => done.push(job(&tx)),
                    Err(_) => break,
                }
            }
            tx.commit()
        })()
        .map_err(|e| e.to_string());
        if let Err(e) = &result {
            tracing::error!(error = %e, jobs = done.len(), "database commit failed");
        }
        for d in done {
            d(result.clone());
        }
    }
    let _ = conn.execute_batch("PRAGMA optimize; PRAGMA wal_checkpoint(TRUNCATE);");
}

fn restrict_permissions(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    let _ = path;
}

/// Consistent online copy, safe while a gateway is running.
pub fn backup_file(src: &Path, dst: &Path) -> Result<(), StoreError> {
    if dst.exists() {
        return Err(StoreError::Conflict(format!("{} already exists", dst.display())));
    }
    let s = Connection::open_with_flags(src, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let mut d = Connection::open(dst)?;
    restrict_permissions(dst);
    rusqlite::backup::Backup::new(&s, &mut d)?.run_to_completion(256, Duration::from_millis(5), None)?;
    Ok(())
}

/// Replaces `dst` with a verified backup, keeping the previous file alongside.
pub fn restore_file(backup: &Path, dst: &Path) -> Result<Option<PathBuf>, StoreError> {
    {
        let c = Connection::open_with_flags(backup, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let ok: String = c.query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
        let v: i64 = c.pragma_query_value(None, "user_version", |r| r.get(0))?;
        if ok != "ok" || v == 0 {
            return Err(StoreError::Corrupt(format!("backup failed verification: {ok}, schema version {v}")));
        }
        if v as usize > MIGRATIONS.len() {
            return Err(StoreError::TooNew(v));
        }
    }
    let _lock = InstanceLock::acquire(dst)?;
    let mut kept = None;
    if dst.exists() {
        // Fold the WAL into the main file before moving it aside.
        Connection::open(dst)?.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
        let k = dst.with_extension(format!("before-restore-{}.db", chrono::Utc::now().timestamp_millis()));
        std::fs::rename(dst, &k)?;
        for ext in ["-wal", "-shm"] {
            let side = PathBuf::from(format!("{}{ext}", dst.display()));
            if side.exists() {
                std::fs::remove_file(side)?;
            }
        }
        kept = Some(k);
    }
    backup_file(backup, dst)?;
    Ok(kept)
}

/// Prevents two gateways from sharing one database file.
pub struct InstanceLock(#[allow(dead_code)] std::fs::File);

impl InstanceLock {
    pub fn acquire(db: &Path) -> Result<Self, StoreError> {
        let p = PathBuf::from(format!("{}.lock.instance", db.display()));
        if let Some(d) = p.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(d)?;
        }
        let f = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(&p)?;
        match f.try_lock() {
            Ok(()) => Ok(Self(f)),
            Err(std::fs::TryLockError::WouldBlock) => {
                Err(StoreError::Conflict(format!("another gateway is using {}; run one process per database", db.display())))
            }
            Err(std::fs::TryLockError::Error(e)) => Err(e.into()),
        }
    }
}
