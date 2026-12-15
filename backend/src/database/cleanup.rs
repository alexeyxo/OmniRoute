//! Native retention uses the existing writer queue. Give inference a turn
//! between bounded transactions, including while catching up after downtime.
use super::*;
use std::time::Duration;

mod prune;
mod usage;

const BATCH: usize = 256;
const DAY: i64 = 86400;
const STATE: &str = "cleanup.state";
const LOW_SPACE: u64 = 1024 * 1024 * 1024;

pub(super) fn disabled() -> bool {
    env::var("OMNIROUTE_DISABLE_BACKGROUND_SERVICES")
        .is_ok_and(|s| s == "1" || s.eq_ignore_ascii_case("true"))
}

fn target_bytes() -> Option<u64> {
    env::var("OMNIROUTE_DB_MAX_MIB")
        .ok()?
        .parse::<u64>()
        .ok()?
        .checked_mul(1024 * 1024)
        .filter(|x| *x > 0)
}

#[cfg(unix)]
fn available(dir: &Path) -> Option<u64> {
    use std::{ffi::CString, mem::MaybeUninit, os::unix::ffi::OsStrExt};
    let name = CString::new(dir.as_os_str().as_bytes()).ok()?;
    let mut info = MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: the path is NUL terminated and a successful call initializes info.
    let stat = unsafe {
        if libc::statvfs(name.as_ptr(), info.as_mut_ptr()) != 0 {
            return None;
        }
        info.assume_init()
    };
    u64::try_from(u128::from(stat.f_bavail) * u128::from(stat.f_frsize)).ok()
}
#[cfg(not(unix))]
fn available(_: &Path) -> Option<u64> {
    None
}

fn live_bytes(db: &Connection) -> Result<u64> {
    Ok(
        ((number(db, "page_count")? - number(db, "freelist_count")?) * number(db, "page_size")?)
            as u64,
    )
}

pub(super) fn status(db: &Connection, dir: &Path) -> Result<Value> {
    let size = live_bytes(db)?;
    let target = target_bytes();
    let free = available(dir);
    Ok(
        json!({"enabled":!disabled()&&read(db)?["retention"]["autoCleanupEnabled"]==true,
        "liveBytes":size,"targetBytes":target,"overTarget":target.is_some_and(|t|size>t),
        "availableBytes":free,"lowDiskSpace":free.is_some_and(|v|v<LOW_SPACE),
        "lastRun":dashboard::values(db,NS)?.remove(STATE)}),
    )
}

pub(crate) fn start(app: &App) {
    if disabled() {
        return;
    }
    let weak = Arc::downgrade(app);
    let mut stop = app.server.as_ref().unwrap().shutdown.subscribe();
    tokio::spawn(async move {
        let mut delay = Duration::from_secs(30);
        let mut next = tokio::time::Instant::now();
        loop {
            tokio::select! {_=stop.changed()=>break,_=tokio::time::sleep(delay)=>{}}
            let Some(app) = weak.upgrade() else { break };
            let due = tokio::time::Instant::now() >= next;
            tokio::select! {
                _=stop.changed()=>break,
                result=run(&app,due)=>match result{
                    Ok(true)=>next=tokio::time::Instant::now()+Duration::from_secs(6*3600),
                    Ok(false)=>{},
                    Err(e)=>eprintln!("SQLite retention failed: {e}"),
                }
            }
            delay = Duration::from_secs(60);
        }
    });
}

fn needs_pruning(db: &Connection) -> Result<bool> {
    if let Some(target) = target_bytes()
        && live_bytes(db)? > target
    {
        return Ok(true);
    }
    for (table, key) in [
        ("call_logs", "CALL_LOGS_TABLE_MAX_ROWS"),
        ("proxy_logs", "PROXY_LOGS_TABLE_MAX_ROWS"),
    ] {
        let max = native::positive(key, 100000);
        if db.query_row(&format!("SELECT count(*)>? FROM {table}"), [max], |r| {
            r.get::<_, bool>(0)
        })? {
            return Ok(true);
        }
    }
    Ok(false)
}

async fn run(app: &App, due: bool) -> Result<bool> {
    let server = app.server.as_ref().unwrap();
    let dir = server.data.clone();
    let free = available(&dir);
    let low = free.is_some_and(|n| n < LOW_SPACE);
    if low {
        eprintln!(
            "SQLite disk space low: {} bytes available",
            free.unwrap_or_default()
        )
    }
    let Ok(_lock) = server.vacuum_lock.try_lock() else {
        return Ok(false);
    };
    let Some((config, before)) = app
        .store
        .run(move |db| {
            let config = read(db)?;
            if config["retention"]["autoCleanupEnabled"] != true
                || !(due || low || needs_pruning(db)?)
            {
                return Ok(None);
            }
            Ok(Some((config, live_bytes(db)?)))
        })
        .await?
    else {
        return Ok(false);
    };
    let now = Utc::now().timestamp();
    let mut counts = json!({});
    let mut errors = Vec::new();
    let mut artifacts = 0usize;
    let mut total = 0usize;
    let target = target_bytes();
    for table in prune::tables() {
        let mut count = 0usize;
        loop {
            let expected = config.clone();
            let result = app
                .store
                .run(move |db| {
                    let current = read(db)?;
                    if current["retention"] != expected["retention"]
                        || current["aggregation"] != expected["aggregation"]
                    {
                        return Ok(prune::Batch {
                            stopped: true,
                            ..Default::default()
                        });
                    }
                    prune::batch(db, table, now, target, &current)
                })
                .await;
            let batch = match result {
                Ok(b) => b,
                Err(e) => {
                    eprintln!("SQLite cleanup of {table} failed: {e}");
                    errors.push(table);
                    break;
                }
            };
            if batch.stopped {
                return Ok(false);
            }
            count += batch.count;
            if !batch.files.is_empty() {
                let root = dir.join("call_logs");
                artifacts += tokio::task::spawn_blocking(move || {
                    batch
                        .files
                        .iter()
                        .filter(|f| preferences::purge::remove_one(&root, f))
                        .count()
                })
                .await?;
            }
            if !batch.more {
                break;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        if count > 0 {
            counts[table] = count.into();
            total += count
        }
    }
    let mut reclaimed = 0;
    if total > 0 || low || target.is_some_and(|t| before > t) {
        // Limit work to pages already free at the end of the pass.
        let max = app.store.run(|db| number(db, "freelist_count")).await?;
        while reclaimed < max {
            let n = app.store.run(compact).await?;
            if n == 0 {
                break;
            }
            reclaimed += n;
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }
    app.store.run(move |db| {
        let after = live_bytes(db)?;
        if target.is_some_and(|t|after>t){eprintln!("SQLite live data ({after} bytes) exceeds the configured soft limit")}
        native::put(db,NS,STATE,&json!({"finishedAt":timestamp(),"rows":counts,"artifactsRemoved":artifacts,
            "errors":errors,"liveBytesBefore":before,"liveBytesAfter":after,"reclaimedPages":reclaimed}))?;
        checkpoint(db,total>0)?;
        Ok(true)
    }).await
}

// TRUNCATE may be blocked by another reader. Never wait for that reader on
// the inference connection. SQLite can reuse the WAL on the next write.
fn checkpoint(db: &Connection, truncate: bool) -> Result<()> {
    db.execute_batch("PRAGMA wal_checkpoint(PASSIVE)")?;
    if truncate {
        let wait = number(db, "busy_timeout")?;
        db.busy_timeout(Duration::ZERO)?;
        let result = db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)");
        db.busy_timeout(Duration::from_millis(wait as u64))?;
        result?;
    }
    Ok(())
}

fn compact(db: &Connection) -> Result<i64> {
    if number(db, "auto_vacuum")? != 2 {
        return Ok(0);
    }
    let before = number(db, "freelist_count")?;
    if before == 0 {
        return Ok(0);
    }
    // Step through every result row. A single step only frees one page.
    let mut stmt = db.prepare("PRAGMA incremental_vacuum(256)")?;
    let mut rows = stmt.query([])?;
    while rows.next()?.is_some() {}
    Ok((before - number(db, "freelist_count")?).max(0))
}
