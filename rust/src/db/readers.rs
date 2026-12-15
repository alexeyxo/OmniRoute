//! Native WAL readers have their own connection and statement cache. Only
//! audited read-only operations opt in. All other jobs stay on the writer.
use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::RwLock;

type Query = Box<dyn FnOnce(Result<&Connection>) + Send>;

enum Request {
    Query(Query),
    Close(oneshot::Sender<()>),
}

pub struct Readers {
    workers: Vec<mpsc::Sender<Request>>,
    next: AtomicUsize,
    pending: Vec<AtomicUsize>,
    gate: Arc<RwLock<()>>,
    checkpoints: mpsc::Sender<Request>,
}

fn connect(path: &str) -> Result<Connection> {
    let db = Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_URI,
    )?;
    db.busy_timeout(std::time::Duration::from_secs(5))?;
    db.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA query_only=ON; PRAGMA cache_size=-2048;")?;
    db.set_prepared_statement_cache_capacity(64);
    Ok(db)
}

fn connect_checkpoint(path: &str) -> Result<Connection> {
    let db = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    db.busy_timeout(std::time::Duration::ZERO)?;
    db.execute_batch("PRAGMA trusted_schema=OFF")?;
    db.query_row("PRAGMA main.schema_version", [], |_| Ok(()))?;
    Ok(db)
}

fn serve(path: String, mut queue: mpsc::Receiver<Request>, open: fn(&str) -> Result<Connection>) {
    let mut db = None;
    while let Some(job) = queue.blocking_recv() {
        match job {
            Request::Close(done) => {
                drop(db.take());
                let _ = done.send(());
            }
            Request::Query(op) => {
                if db.is_none() {
                    match open(&path) {
                        Ok(conn) => db = Some(conn),
                        Err(err) => {
                            op(Err(err));
                            continue;
                        }
                    }
                }
                let conn = db.as_ref().unwrap();
                op(Ok(conn));
                if !conn.is_autocommit() && conn.execute_batch("ROLLBACK").is_err() {
                    db = None
                }
            }
        }
    }
}

impl Readers {
    pub(super) fn open(path: &str, count: usize) -> Result<Option<Arc<Self>>> {
        if path.is_empty() || count == 0 {
            return Ok(None);
        }
        let mut workers = Vec::new();
        for i in 0..count {
            let (send, recv) = mpsc::channel(64);
            let path = path.to_owned();
            std::thread::Builder::new()
                .name(format!("sqlite-read-{i}"))
                .spawn(move || serve(path, recv, connect))?;
            workers.push(send);
        }
        let (checkpoints, recv) = mpsc::channel(1);
        let path = path.to_owned();
        std::thread::Builder::new()
            .name("sqlite-checkpoint".into())
            .spawn(move || serve(path, recv, connect_checkpoint))?;
        Ok(Some(Arc::new(Self {
            checkpoints,
            workers,
            next: AtomicUsize::new(0),
            pending: (0..count).map(|_| AtomicUsize::new(0)).collect(),
            gate: Arc::new(RwLock::new(())),
        })))
    }
    // Count both queued and executing reads. A slow routing snapshot should
    // not hold up a settings read when another connection is available.
    fn select(self: &Arc<Self>) -> Ticket {
        let n = self.workers.len();
        let start = self.next.fetch_add(1, Ordering::Relaxed) % n;
        let mut index = start;
        let mut best = usize::MAX;
        for offset in 0..n {
            let i = (start + offset) % n;
            let count = self.pending[i].load(Ordering::Relaxed);
            if count < best {
                index = i;
                best = count;
                if best == 0 {
                    break;
                }
            }
        }
        self.pending[index].fetch_add(1, Ordering::Relaxed);
        Ticket {
            pool: self.clone(),
            index,
        }
    }

    pub(super) fn checkpoint(&self) {
        // Coalesce requests without blocking the writer. The same gate
        // orders checkpoint submissions and reads against maintenance.
        if checkpoint::due()
            && let Ok(_guard) = self.gate.try_read()
        {
            let _ = self
                .checkpoints
                .try_send(Request::Query(Box::new(checkpoint::run)));
        }
    }
    pub(super) async fn drain(&self) -> Result<tokio::sync::OwnedRwLockWriteGuard<()>> {
        let guard = self.gate.clone().write_owned().await;
        for worker in self.workers.iter().chain([&self.checkpoints]) {
            let (send, recv) = oneshot::channel();
            worker
                .send(Request::Close(send))
                .await
                .map_err(|_| anyhow::anyhow!("SQLite reader closed"))?;
            recv.await?;
        }
        Ok(guard)
    }
    pub(super) fn count() -> usize {
        std::env::var("OMNIROUTE_SQLITE_READERS")
            .ok()
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or_else(|| {
                std::thread::available_parallelism()
                    .map_or(2, |n| n.get().saturating_sub(1).clamp(1, 4))
            })
            .min(16)
    }
}

// The queued closure owns the ticket, including while waiting for channel
// capacity. Dropping a cancelled send releases its count automatically.
struct Ticket {
    pool: Arc<Readers>,
    index: usize,
}
impl Drop for Ticket {
    fn drop(&mut self) {
        self.pool.pending[self.index].fetch_sub(1, Ordering::Relaxed);
    }
}

impl Store {
    pub(crate) async fn read<T: Send + 'static>(
        &self,
        op: impl FnOnce(&Connection) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let Self::Native(_, Some(pool)) = self else {
            return self.run(op).await;
        };
        let timing = profile::start(&op);
        let (send, recv) = oneshot::channel();
        {
            let _guard = pool.gate.read().await;
            let ticket = pool.select();
            pool.workers[ticket.index]
                .send(Request::Query(Box::new(move |db| {
                    let result = profile::invoke(timing, || op(db?));
                    drop(ticket);
                    let _ = send.send(result);
                })))
                .await
                .map_err(|_| anyhow::anyhow!("SQLite reader closed"))?;
        }
        recv.await?
    }

    // Even an idle connection can prevent SQLite from leaving WAL mode.
    // Queue a barrier behind every reader, then hold the gate on the writer
    // itself so a cancelled HTTP request cannot reopen readers mid-restore.
    pub(crate) async fn exclusive<T: Send + 'static>(
        &self,
        op: impl FnOnce(&Connection) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let Self::Native(_, Some(pool)) = self else {
            return self.run(op).await;
        };
        let guard = pool.drain().await?;
        self.run(move |db| {
            let _guard = guard;
            op(db)
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn selection_skips_busy_readers_and_releases_cancelled_work() -> Result<()> {
        let pool = Readers::open("unused", 2)?.unwrap();
        let held = pool.select();
        for _ in 0..8 {
            let next = pool.select();
            assert_ne!(next.index, held.index);
        }
        drop(held);
        assert!(pool.pending.iter().all(|v| v.load(Ordering::Relaxed) == 0));
        let a = pool.select();
        let b = pool.select();
        assert_ne!(a.index, b.index);
        Ok(())
    }

    fn value(db: &Connection) -> Result<i64> {
        Ok(db.query_row("SELECT n FROM t", [], |r| r.get(0))?)
    }

    #[tokio::test]
    async fn reads_overlap_writer_and_reopen_after_maintenance() -> Result<()> {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir(&dir)?;
        let path = dir.join("storage.sqlite");
        let db = Connection::open(&path)?;
        db.execute_batch(
            "PRAGMA journal_mode=WAL; CREATE TABLE t(n INTEGER); INSERT INTO t VALUES(1)",
        )?;
        let store = Store::native_with_readers(db, 2)?;
        let (begun, started) = oneshot::channel();
        let (end, release) = std::sync::mpsc::channel();
        let other = store.clone();
        let writing = tokio::spawn(async move {
            other
                .write(move |tx| {
                    tx.execute("UPDATE t SET n=2", [])?;
                    begun.send(()).unwrap();
                    release.recv_timeout(Duration::from_secs(5))?;
                    Ok(())
                })
                .await
        });
        started.await?;
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), store.read(value)).await??,
            1
        );
        assert!(
            store
                .read(|db| Ok(db.execute("DELETE FROM t", [])?))
                .await
                .is_err()
        );
        end.send(())?;
        writing.await??;
        assert_eq!(store.read(value).await?, 2);
        store
            .exclusive(|db| {
                db.execute_batch(
                    "PRAGMA journal_mode=DELETE; VACUUM; PRAGMA journal_mode=WAL; UPDATE t SET n=3",
                )?;
                Ok(())
            })
            .await?;
        assert_eq!(store.read(value).await?, 3);
        assert_eq!(store.read(value).await?, 3);
        store
            .exclusive(|db| Ok(db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")?))
            .await?;
        drop(store);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }
}
