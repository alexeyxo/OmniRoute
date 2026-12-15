//! One SQLite writer. Only explicitly transactional jobs may share a commit.
//! Never wait to fill a batch or cross an ordinary job in the FIFO.
use super::*;
use rusqlite::Transaction;

type Complete = Box<dyn FnOnce() + Send>;
type Write = Box<dyn FnOnce(&mut Transaction<'_>) -> Result<Complete> + Send>;
pub enum Job {
    Single(Box<dyn FnOnce(&Connection) + Send>),
    Write(Write),
}

impl Store {
    pub(crate) async fn write<T: Send + 'static>(
        &self,
        op: impl FnOnce(&mut Transaction<'_>) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let Self::Native(queue, _) = self else {
            return self
                .run(move |db| {
                    let mut tx = db.unchecked_transaction()?;
                    let result = op(&mut tx)?;
                    tx.commit()?;
                    Ok(result)
                })
                .await;
        };
        let timing = profile::start(&op);
        let (send, recv) = oneshot::channel();
        queue
            .send(Job::Write(Box::new(move |tx| {
                tx.execute_batch("SAVEPOINT native_job")?;
                let result = profile::invoke(timing, || op(tx));
                if result.is_err() {
                    tx.execute_batch("ROLLBACK TO native_job")?;
                }
                tx.execute_batch("RELEASE native_job")?;
                Ok(Box::new(move || {
                    let _ = send.send(result);
                }))
            })))
            .await
            .map_err(|_| anyhow::anyhow!("Storage queue closed"))?;
        recv.await
            .map_err(|_| anyhow::anyhow!("Storage transaction aborted"))?
    }
}

fn commit(
    db: &Connection,
    first: Write,
    queue: &mut mpsc::Receiver<Job>,
    pending: &mut Option<Job>,
    limit: usize,
) -> Result<()> {
    // Some jobs read before updating (cache stats, usage and quotas).
    // Reserve the WAL write lock before taking their snapshot. A deferred
    // read-to-write upgrade may fail with SQLITE_BUSY without waiting.
    let mut tx = Transaction::new_unchecked(db, rusqlite::TransactionBehavior::Immediate)?;
    let mut replies = Vec::with_capacity(limit);
    replies.push(first(&mut tx)?);
    while replies.len() < limit {
        match queue.try_recv() {
            Ok(Job::Write(write)) => replies.push(write(&mut tx)?),
            Ok(job) => {
                *pending = Some(job);
                break;
            }
            Err(_) => break,
        }
    }
    let started = profile::commit_start();
    let result = tx.commit();
    if let Some(t) = started {
        profile::record("group-commit", t, t, result.is_err());
    }
    result?;
    // Dropping replies on any outer error makes every waiter observe failure.
    for reply in replies {
        reply()
    }
    Ok(())
}

pub(super) fn serve(db: Connection, mut queue: mpsc::Receiver<Job>, pool: Option<Arc<Readers>>) {
    let limit = std::env::var("OMNIROUTE_SQLITE_BATCH_SIZE")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .filter(|n| (1..=64).contains(n))
        .unwrap_or(16);
    let mut pending = None;
    while let Some(job) = pending.take().or_else(|| queue.blocking_recv()) {
        match job {
            Job::Single(op) => op(&db),
            Job::Write(first) => {
                if let Err(e) = commit(&db, first, &mut queue, &mut pending, limit) {
                    eprintln!("Storage transaction failed: {e}");
                }
            }
        }
        if let Some(pool) = &pool {
            pool.checkpoint();
        }
        if !db.is_autocommit() && db.execute_batch("ROLLBACK").is_err() {
            eprintln!("Storage rollback failed, closing connection");
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn read_modify_write_reserves_before_first_read() -> Result<()> {
        let db = Connection::open_in_memory()?;
        db.execute_batch("CREATE TABLE t(n INTEGER); INSERT INTO t VALUES(1)")?;
        let store = Store::native_with_readers(db, 0)?;
        let state = store
            .write(|tx| {
                let state = tx.transaction_state::<&str>(None)?;
                let current: i64 = tx.query_row("SELECT n FROM t", [], |row| row.get(0))?;
                tx.execute("UPDATE t SET n=?", [current + 1])?;
                Ok(state)
            })
            .await?;
        assert_eq!(state, rusqlite::TransactionState::Write);
        Ok(())
    }

    // Drive the FIFO directly so all three operations are guaranteed to share
    // one physical commit, independent of OS thread scheduling.
    #[tokio::test]
    async fn savepoint_isolates_errors_and_panics() -> Result<()> {
        let db = Connection::open_in_memory()?;
        db.execute_batch("CREATE TABLE t(n INTEGER UNIQUE)")?;
        let (send, mut queue) = mpsc::channel(8);
        let store = Store::Native(send, None);
        let (a, b, c, d, ()) = tokio::join!(biased;
            store.write(|tx|Ok(tx.execute("INSERT INTO t VALUES(1)",[])?)),
            store.write(|tx|Ok(tx.execute_batch("INSERT INTO t VALUES(2); INSERT INTO t VALUES(1)")?)),
            store.write(|tx|->Result<()>{
                tx.execute("INSERT INTO t VALUES(5)",[])?;
                panic!("simulated storage panic")
            }),
            store.write(|tx|Ok(tx.execute("INSERT INTO t VALUES(3)",[])?)),
            async {
                let Job::Write(first)=queue.try_recv().unwrap() else {panic!()};
                assert_eq!(queue.len(),3);
                commit(&db,first,&mut queue,&mut None,16).unwrap();
            }
        );
        assert_eq!((a?, d?), (1, 1));
        assert!(b.is_err() && c.is_err());
        assert_eq!(
            db.query_row("SELECT sum(n) FROM t", [], |r| r.get::<_, i64>(0))?,
            4
        );
        assert!(db.is_autocommit());
        Ok(())
    }

    #[tokio::test]
    async fn commit_failure_never_acknowledges_a_write() -> Result<()> {
        let db = Connection::open_in_memory()?;
        db.execute_batch(
            "PRAGMA foreign_keys=ON; CREATE TABLE parent(id INTEGER PRIMARY KEY);
            CREATE TABLE child(id INTEGER REFERENCES parent(id) DEFERRABLE INITIALLY DEFERRED)",
        )?;
        let (send, mut queue) = mpsc::channel(8);
        let store = Store::Native(send, None);
        let (first, second, ()) = tokio::join!(biased;
            store.write(|tx|Ok(tx.execute("INSERT INTO parent VALUES(1)",[])?)),
            store.write(|tx|Ok(tx.execute("INSERT INTO child VALUES(2)",[])?)),
            async {
                let Job::Write(first)=queue.try_recv().unwrap() else {panic!()};
                assert!(commit(&db,first,&mut queue,&mut None,16).is_err());
            }
        );
        assert!(first.is_err() && second.is_err());
        assert_eq!(
            db.query_row("SELECT count(*) FROM parent", [], |r| r.get::<_, i64>(0))?,
            0
        );
        assert!(db.is_autocommit());
        Ok(())
    }
}
