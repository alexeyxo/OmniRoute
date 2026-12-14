use crate::routing::Combo;
use anyhow::Result;
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

use tokio::sync::{mpsc, oneshot};

type Job = Box<dyn FnOnce(&Connection) + Send>;

#[derive(Clone)]
pub enum Store {
    Standalone(Arc<Mutex<Connection>>),
    Dashboard(String),
    Native(mpsc::Sender<Job>),
}

impl Store {
    pub fn open(
        path: &str,
        mut initial: Vec<Combo>,
        shared: bool,
        native: bool,
    ) -> Result<(Self, Vec<Combo>)> {
        if native {
            let db = Connection::open_with_flags(
                path,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_URI,
            )?;
            crate::database::configure(&db)?;
            return Ok((Self::native(db)?, initial));
        }
        if shared {
            // Next initializes and migrates storage.sqlite. Reopen after dashboard restores.
            return Ok((Self::Dashboard(path.to_owned()), initial));
        }
        let conn = Connection::open(path)?;
        conn.execute_batch("CREATE TABLE IF NOT EXISTS rust_settings(id INTEGER PRIMARY KEY, combos TEXT NOT NULL);
        CREATE TABLE IF NOT EXISTS rust_usage(provider TEXT,model TEXT,status INTEGER,attempts INTEGER,latency_ms INTEGER,PRIMARY KEY(provider,model,status))")?;
        let saved = conn
            .prepare("SELECT combos FROM rust_settings WHERE id=1")?
            .query_map([], |r| r.get::<_, String>(0))?
            .next()
            .transpose()?;
        if let Some(data) = saved {
            initial = serde_json::from_str(&data)?
        }
        for c in &mut initial {
            if c.id.is_empty() {
                c.id = uuid::Uuid::new_v4().to_string()
            }
        }
        Ok((Self::Standalone(Arc::new(Mutex::new(conn))), initial))
    }
    // Only the native process owns this file. Serialize operations off the async
    // runtime and let SQLite checkpoint its WAL at the normal page threshold.
    fn native(db: Connection) -> Result<Self> {
        db.busy_timeout(std::time::Duration::from_secs(5))?;
        db.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA foreign_keys=ON;")?;
        // Keep the common inference statements compiled across calls.
        // Each execution still binds fresh parameters and reads current data.
        db.set_prepared_statement_cache_capacity(64);
        let (sender, mut queue) = mpsc::channel::<Job>(256);
        std::thread::Builder::new()
            .name("omniroute-sqlite".into())
            .spawn(move || {
                while let Some(job) = queue.blocking_recv() {
                    job(&db);
                    if !db.is_autocommit() && db.execute_batch("ROLLBACK").is_err() {
                        eprintln!("Storage rollback failed, closing connection");
                        break;
                    }
                }
            })?;
        Ok(Self::Native(sender))
    }

    pub async fn run<T: Send + 'static>(
        &self,
        op: impl FnOnce(&Connection) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        match self {
            Self::Native(queue) => {
                let (send, recv) = oneshot::channel();
                queue
                    .send(Box::new(move |db| {
                        let result =
                            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| op(db)))
                                .unwrap_or_else(|_| {
                                    Err(anyhow::anyhow!("Storage operation panicked"))
                                });
                        let _ = send.send(result);
                    }))
                    .await
                    .map_err(|_| anyhow::anyhow!("Storage queue closed"))?;
                recv.await?
            }
            Self::Standalone(db) => {
                let db = db.clone();
                tokio::task::spawn_blocking(move || op(&db.lock().unwrap())).await?
            }
            Self::Dashboard(path) => {
                let path = path.clone();
                tokio::task::spawn_blocking(move || {
                    let db = Connection::open_with_flags(
                        path,
                        rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE,
                    )?;
                    db.busy_timeout(std::time::Duration::from_secs(5))?;
                    let result = op(&db)?;
                    if db.changes() > 0 {
                        // The dashboard backup check uses the main file size even in WAL mode.
                        db.query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |_| Ok(()))?;
                    }
                    Ok(result)
                })
                .await?
            }
        }
    }
    pub async fn ping(&self) -> Result<bool> {
        self.run(|db| Ok(db.query_row("SELECT 1", [], |row| row.get::<_, i64>(0))? == 1))
            .await
    }

    pub async fn save(&self, combos: &[Combo]) -> Result<()> {
        let data = serde_json::to_string(combos)?;
        self.run(move |db| {
            db.execute("INSERT OR REPLACE INTO rust_settings VALUES(1,?)", [data])?;
            Ok(())
        })
        .await
    }
    pub async fn record(&self, provider: String, model: String, status: u16, ms: u64) {
        let result=self.run(move |db|{
            db.execute("INSERT INTO rust_usage VALUES(?,?,?,1,?)
            ON CONFLICT(provider,model,status) DO UPDATE SET attempts=attempts+1, latency_ms=latency_ms+excluded.latency_ms",params![provider,model,status,ms])?;
            Ok(())
        }).await;
        if let Err(err) = result {
            eprintln!("Usage storage failed: {err}")
        }
    }
    pub async fn usage(&self) -> Result<Vec<Value>> {
        self.run(|db|{
            let mut statement=db.prepare("SELECT provider,model,status,attempts,latency_ms/attempts FROM rust_usage ORDER BY attempts DESC LIMIT 1000")?;
            let rows=statement.query_map([],|r|Ok(json!({"provider":r.get::<_,String>(0)?,"model":r.get::<_,String>(1)?,
                "status":r.get::<_,u16>(2)?,"attempts":r.get::<_,u64>(3)?,"meanHeaderMs":r.get::<_,u64>(4)?})))?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        }).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn native_queue_preserves_updates_and_recovers_from_errors() -> Result<()> {
        let store = Store::native(Connection::open_in_memory()?)?;
        store
            .run(|db| Ok(db.execute_batch("CREATE TABLE t(n INTEGER); INSERT INTO t VALUES(0)")?))
            .await?;
        let mut jobs = tokio::task::JoinSet::new();
        for _ in 0..512 {
            let db = store.clone();
            jobs.spawn(async move { db.run(|db| Ok(db.execute("UPDATE t SET n=n+1", [])?)).await });
        }
        while let Some(result) = jobs.join_next().await {
            assert_eq!(result??, 1);
        }
        assert!(
            store
                .run(|db| Ok(
                    db.execute_batch("BEGIN; UPDATE t SET n=-1; SELECT * FROM nonexistent")?
                ))
                .await
                .is_err()
        );
        assert_eq!(
            store
                .run(|db| Ok(db.query_row("SELECT n FROM t", [], |row| row.get::<_, i64>(0))?))
                .await?,
            512
        );
        Ok(())
    }
}
