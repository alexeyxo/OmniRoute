//! Move PASSIVE checkpoints off the request path without changing synchronous.
//! The WAL hook replaces SQLite's autocheckpoint on the native writer only.
use super::*;
use std::cell::Cell;

thread_local! {
    static DUE: Cell<bool> = const { Cell::new(false) };
}

pub(super) fn install(db: &Connection) {
    db.wal_hook(Some(|wal, pages| {
        // A long-lived snapshot may still prevent progress. Retain an inline
        // PASSIVE fallback for sustained contention or a failed worker.
        if pages >= 4096 {
            let _ = wal.checkpoint();
        } else if pages >= 1000 {
            DUE.set(true);
        }
        Ok(())
    }));
}

pub(super) fn due() -> bool {
    DUE.replace(false)
}

pub(super) fn run(db: Result<&Connection>) {
    let started = profile::commit_start();
    let result = db.and_then(|conn| {
        Ok(conn.query_row("PRAGMA main.wal_checkpoint(PASSIVE)", [], |_| Ok(()))?)
    });
    if let Some(t) = started {
        profile::record("checkpoint", t, t, result.is_err());
    }
    if let Err(e) = result {
        eprintln!("SQLite checkpoint deferred: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn checkpoint_drains_before_exclusive_access() -> Result<()> {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir(&dir)?;
        let path = dir.join("test.sqlite");
        let db = Connection::open(&path)?;
        db.execute_batch("PRAGMA page_size=1024; PRAGMA journal_mode=WAL; CREATE TABLE t(b BLOB)")?;
        let pool = Readers::open(path.to_str().unwrap(), 1)?.unwrap();
        install(&db);
        db.execute_batch("INSERT INTO t VALUES(zeroblob(1200000))")?;
        assert!(DUE.get());
        assert!(path.metadata()?.len() < 1200000);
        pool.checkpoint();
        let _exclusive =
            tokio::time::timeout(std::time::Duration::from_secs(5), pool.drain()).await??;
        assert!(path.metadata()?.len() >= 1200000);
        db.execute_batch("PRAGMA journal_mode=DELETE")?;
        assert_eq!(
            db.query_row("SELECT length(b) FROM t", [], |r| r.get::<_, usize>(0))?,
            1200000
        );
        drop(pool);
        drop(db);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }
}
