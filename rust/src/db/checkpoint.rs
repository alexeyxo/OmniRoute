//! Move PASSIVE checkpoints off the request path without changing synchronous.
//! The WAL hook replaces SQLite's autocheckpoint on the native writer only.
use super::*;
use std::cell::Cell;

thread_local! {
    static DUE: Cell<bool> = const { Cell::new(false) };
    static NEXT: Cell<i32> = const { Cell::new(1000) };
    static LAST: Cell<i32> = const { Cell::new(0) };
}

// A PASSIVE checkpoint can finish while the writer is already appending
// new frames. Avoid syncing again after every small commit until 128 more
// frames accrue. A smaller frame number means SQLite reused the WAL.
fn schedule(pages: i32) -> bool {
    if pages < LAST.replace(pages) {
        NEXT.set(1000);
    }
    if pages < NEXT.get() {
        return false;
    }
    let next = pages.saturating_add(128);
    NEXT.set(if pages < 4096 { next.min(4096) } else { next });
    true
}

pub(super) fn install(db: &Connection) {
    db.wal_hook(Some(|wal, pages| {
        // A long-lived snapshot may still prevent progress. Retain an inline
        // PASSIVE fallback for sustained contention or a failed worker.
        if schedule(pages) {
            if pages >= 4096 {
                DUE.set(false);
                let _ = wal.checkpoint();
            } else {
                DUE.set(true);
            }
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

    #[test]
    fn checkpoint_spacing_handles_reuse_and_pinned_snapshots() {
        for (pages, expected) in [
            (999, false),
            (1000, true),
            (1001, false),
            (1127, false),
            (1128, true),
            (4001, true),
            (4096, true),
            (4097, false),
            (4224, true),
            (10, false),
            (1000, true),
            (4000, true),
            (1200, true),
        ] {
            assert_eq!(schedule(pages), expected, "{pages} frames");
        }
    }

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
