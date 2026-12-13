use super::*;
use rusqlite::OptionalExtension;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Default)]
pub(crate) struct Arena {
    busy: Mutex<bool>, // Set after the first pre-sync backup has completed.
    last: std::sync::Mutex<Option<(DateTime<Utc>, usize)>>,
    scheduled: AtomicBool,
}
fn enabled(db: &Connection) -> Result<bool> {
    flags::enabled(db, "ARENA_ELO_SYNC_ENABLED", true)
}
fn interval() -> i64 {
    env::var("ARENA_ELO_SYNC_INTERVAL")
        .ok()
        .and_then(|s| s.parse::<i64>().ok())
        .filter(|n| *n > 0)
        .and_then(|s| s.checked_mul(1000))
        .unwrap_or(86_400_000)
}
fn iso(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Millis, true)
}
fn timestamp(s: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(s)
        .map(|t| t.to_utc())
        .ok()
        .or_else(|| {
            chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S")
                .ok()
                .map(|t| t.and_utc())
        })
}
fn read(db: &Connection, k: &str) -> Result<Option<String>> {
    Ok(db
        .query_row(
            "SELECT value FROM key_value WHERE namespace='arena_elo' AND key=? AND value<>''",
            [k],
            |r| r.get(0),
        )
        .optional()?)
}
fn write(db: &Connection, k: &str, v: Option<&str>) -> Result<()> {
    if let Some(v) = v {
        db.execute(
            "INSERT OR REPLACE INTO key_value(namespace,key,value) VALUES('arena_elo',?,?)",
            params![k, v],
        )?;
    } else {
        db.execute(
            "DELETE FROM key_value WHERE namespace='arena_elo' AND key=?",
            [k],
        )?;
    }
    Ok(())
}

pub(super) async fn status(app: App) -> Result<Response> {
    let state = app.clone();
    app.store.run(move|db|{
        let arena=&state.server.as_ref().unwrap().arena;
        let mut details=json!({});
        for k in ["arena_elo","models_dev_tier","user_override"]{
            details[k]=json!({"count":0,"lastSync":null,"oldestExpiresAt":null});
        }
        let sql="SELECT source,count(*) AS count,max(synced_at) AS last_sync,min(expires_at) AS oldest_expires_at FROM model_intelligence GROUP BY source";
        for row in native::rows(db,sql,[])?{
            details[row["source"].as_str().unwrap()]=json!({"count":row["count"],"lastSync":row["lastSync"],"oldestExpiresAt":row["oldestExpiresAt"]});
        }
        let last=*arena.last.lock().unwrap();
        let persisted=details["arena_elo"]["lastSync"].as_str().and_then(timestamp);
        let every=interval();
        let next=last.filter(|_|arena.scheduled.load(Ordering::Relaxed)).and_then(|(t,_)|t.checked_add_signed(chrono::Duration::milliseconds(every)));
        let source=read(db,"activeSource")?.filter(|v|matches!(v.as_str(),"wulong"|"huggingface"));
        Ok(Json(json!({"enabled":enabled(db)?,"lastSync":persisted.or_else(||last.map(|(t,_)|t)).map(iso),
        "lastSyncModelCount":last.map_or(0,|(_,n)|n),"nextSync":next.map(iso),"intervalMs":every,
        "sources":["arena_elo"],"lastError":read(db,"lastError")?,"lastFailedAt":read(db,"lastFailedAt")?,
        "activeSource":source,"datasetDate":read(db,"datasetDate")?,"sourcesDetail":details})).into_response())
    }).await
}
fn failure(msg: &str) -> Value {
    json!({"success":false,"source":"arena_elo","modelCount":0,"error":msg})
}
fn success(n: usize) -> Value {
    json!({"success":true,"source":"arena_elo","modelCount":n})
}

async fn sync_once(app: &App, dry: bool) -> Result<Value> {
    let server = app.server.as_ref().unwrap();
    let arena = &server.arena;
    let Ok(mut backed_up) = arena.busy.try_lock() else {
        return Ok(failure("Sync already in progress"));
    };
    if !dry {
        if !*backed_up {
            let directory = server.data.join("backups");
            app.store
                .run(move |db| {
                    std::fs::create_dir_all(&directory)?;
                    backup::snapshot(db, &directory, "pre-arena-elo-sync")?;
                    Ok(())
                })
                .await?;
            *backed_up = true;
        }
        let count = arena.last.lock().unwrap().map_or(0, |(_, n)| n);
        let skip = app
            .store
            .run(move |db| {
                let latest: Option<String> = db.query_row(
                    "SELECT max(synced_at) FROM model_intelligence WHERE source='arena_elo'",
                    [],
                    |r| r.get(0),
                )?;
                let age = |s: &str| timestamp(s).map(|t| (Utc::now() - t).num_milliseconds());
                if latest
                    .as_deref()
                    .and_then(age)
                    .is_some_and(|n| (0..interval()).contains(&n))
                {
                    return Ok(Some(success(count)));
                }
                if read(db, "lastFailedAt")?
                    .as_deref()
                    .and_then(age)
                    .is_some_and(|n| n < interval() / 4)
                {
                    return Ok(Some(failure(
                        "Skipping sync: recent failure within backoff window",
                    )));
                }
                Ok(None)
            })
            .await?;
        if let Some(v) = skip {
            return Ok(v);
        }
    }
    let boards = match feeds::load(app).await {
        Ok(data) => data,
        Err(e) => {
            let message = e.to_string();
            if !dry {
                let short = message.chars().take(500).collect::<String>();
                app.store
                    .run(move |db| {
                        let tx = db.unchecked_transaction()?;
                        write(&tx, "lastError", Some(&short))?;
                        write(&tx, "lastFailedAt", Some(&iso(Utc::now())))?;
                        tx.commit()?;
                        Ok(())
                    })
                    .await?;
            }
            return Ok(failure(&message));
        }
    };
    let entries = scores::transform(&boards);
    let n = entries.len();
    if !dry {
        if n > 0 {
            app.store
                .run(move |db| {
                    let tx = db.unchecked_transaction()?;
                    scores::replace(&tx, "arena_elo", &entries)?;
                    write(&tx, "lastError", None)?;
                    write(&tx, "lastFailedAt", None)?;
                    write(&tx, "activeSource", Some(boards.source))?;
                    write(&tx, "datasetDate", boards.date.as_deref())?;
                    tx.commit()?;
                    Ok(())
                })
                .await?;
        }
        *arena.last.lock().unwrap() = Some((Utc::now(), n));
    }
    Ok(success(n))
}
pub(super) async fn run(app: &App, dry: bool) -> Value {
    sync_once(app, dry).await.unwrap_or_else(|e| {
        eprintln!("Arena sync failed: {e}");
        failure("Failed to apply intelligence refresh")
    })
}
pub(crate) fn start(app: &App) {
    if cfg!(test) {
        return;
    }
    let mut stop = app.server.as_ref().unwrap().shutdown.subscribe();
    let store = app.store.clone();
    let weak = Arc::downgrade(app);
    tokio::spawn(async move {
        if !store.run(enabled).await.unwrap_or(false) {
            return;
        }
        let mut timer = tokio::time::interval(Duration::from_millis(interval() as u64));
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {_=stop.changed()=>break,_=timer.tick()=>{}}
            let Some(app) = weak.upgrade() else {
                break;
            };
            app.server
                .as_ref()
                .unwrap()
                .arena
                .scheduled
                .store(true, Ordering::Relaxed);
            tokio::select! {_=stop.changed()=>break,_=run(&app,false)=>{}}
        }
    });
}
