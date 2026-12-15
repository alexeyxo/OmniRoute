// Long-lived work belongs to the native server and stops with its shutdown signal.
use super::*;
use chrono::{DateTime, Utc};
use futures_util::{StreamExt, stream};
use rusqlite::Connection;

const LAST_LIMITS: &str = "provider_limits_auto_sync_last_run";
pub fn interval_minutes() -> u64 {
    env::var("PROVIDER_LIMITS_SYNC_INTERVAL_MINUTES")
        .ok()
        .and_then(|s| s.parse().ok())
        .filter(|x| (1..=525600).contains(x))
        .unwrap_or(70)
}
pub fn last_limits(db: &Connection) -> Result<Value> {
    Ok(dashboard::values(db, "settings")?
        .remove(LAST_LIMITS)
        .unwrap_or(Value::Null))
}
fn remaining(last: &Value, now: DateTime<Utc>, minutes: u64) -> Duration {
    let interval = Duration::from_secs(minutes * 60);
    let elapsed = last
        .as_str()
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|time| (now - time.to_utc()).to_std().unwrap_or_default())
        .unwrap_or(interval);
    interval.saturating_sub(elapsed).max(Duration::from_secs(5))
}
pub async fn limits(app: &App, scheduled: bool) -> Result<(usize, Vec<Value>)> {
    let _guard = app.server.as_ref().unwrap().limits_lock.lock().await;
    let items=app.store.run(|db|native::rows(db,"SELECT id FROM provider_connections WHERE is_active=1 AND auth_type='oauth' AND provider IN ('claude','codex','kiro') AND access_token IS NOT NULL AND (coalesce(expires_at,token_expires_at) IS NULL OR unixepoch(coalesce(expires_at,token_expires_at))>unixepoch())",[])).await?;
    let total = items.len();
    let errors = stream::iter(items)
        .map(|v| {
            let app = app.clone();
            async move {
                let id = v["id"].as_str().unwrap_or_default().to_string();
                let res = bridge::usage(State(app), axum::extract::Path(id.clone()), None).await;
                (!res.status().is_success())
                    .then(|| json!({"connectionId":id,"error":res.status().to_string()}))
            }
        })
        .buffer_unordered(4)
        .filter_map(std::future::ready)
        .collect()
        .await;
    if scheduled {
        app.store
            .run(|db| native::put(db, "settings", LAST_LIMITS, &json!(Utc::now())))
            .await?;
    }
    Ok((total, errors))
}
fn due(db: &Connection) -> Result<Vec<(String, String)>> {
    let mut statement=db.prepare("SELECT id,refresh_token FROM provider_connections
        WHERE is_active=1 AND auth_type='oauth' AND provider IN ('claude','codex','kiro','qwen','kimi-coding')
        AND length(refresh_token)>0 AND coalesce(health_check_interval,60)>0
        AND (coalesce(unixepoch(last_health_check_at),0) <= unixepoch()-60*coalesce(health_check_interval,60)
          OR unixepoch(coalesce(expires_at,token_expires_at))<=unixepoch()+300)
        AND NOT EXISTS(SELECT 1 FROM native_refresh_failures f WHERE f.connection_id=provider_connections.id AND f.retry_at>unixepoch())
        ORDER BY coalesce(expires_at,token_expires_at)")?;
    Ok(statement
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?)
}
pub(crate) async fn renew(app: &App) -> Result<i64> {
    if env::var("OMNIROUTE_DISABLE_TOKEN_HEALTHCHECK")
        .is_ok_and(|s| s == "1" || s.eq_ignore_ascii_case("true"))
        || env::var("NEXT_PHASE").as_deref() == Ok("phase-production-build")
    {
        return Ok(0);
    }
    let jobs = app.store.run(due).await?;
    let swept = jobs.len() as i64;
    stream::iter(jobs)
        .for_each_concurrent(4, |(id, previous)| async move {
            let result = oauth::renew(app.clone(), id.to_owned(), Some(previous.to_owned())).await;
            if !result.status().is_success()
                && result.status() != StatusCode::CONFLICT
                && let Err(e) = app.store.run(move |db| failure(db, &id, &previous)).await
            {
                eprintln!("Cannot record refresh retry: {e}");
            }
        })
        .await;
    Ok(swept)
}
fn failure(db: &Connection, id: &str, previous: &str) -> Result<()> {
    db.execute("INSERT INTO native_refresh_failures(connection_id,attempts,retry_at)
        SELECT id,1,unixepoch()+300 FROM provider_connections WHERE id=? AND refresh_token=? AND is_active=1
        ON CONFLICT(connection_id) DO UPDATE SET retry_at=unixepoch()+min(3600,300*(1<<min(attempts,4))),attempts=attempts+1",
        [id,previous])?;
    Ok(())
}
pub const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS native_route_events(
    call_id TEXT PRIMARY KEY REFERENCES call_logs(id) ON DELETE CASCADE,cost REAL NOT NULL,attempt INTEGER NOT NULL);
    CREATE TABLE IF NOT EXISTS native_refresh_failures(
    connection_id TEXT PRIMARY KEY REFERENCES provider_connections(id) ON DELETE CASCADE,
    attempts INTEGER NOT NULL,retry_at INTEGER NOT NULL);";
pub fn start(app: &App) {
    database::cleanup::start(app);
    let weak = Arc::downgrade(app);
    let mut stop = app.server.as_ref().unwrap().shutdown.subscribe();
    let mut other = stop.clone();
    let quotas = weak.clone();
    tokio::spawn(async move {
        let Some(app) = quotas.upgrade() else { return };
        let last = app.store.run(last_limits).await.unwrap_or_default();
        drop(app);
        let minutes = interval_minutes();
        let mut wait = remaining(&last, Utc::now(), minutes);
        loop {
            tokio::select! {_=stop.changed()=>break,_=tokio::time::sleep(wait)=>{}}
            let Some(app) = quotas.upgrade() else { break };
            tokio::select! {_=stop.changed()=>break,result=limits(&app,true)=>if let Err(e)=result{eprintln!("Provider limit sync failed: {e}")}}
            wait = Duration::from_secs(minutes * 60);
        }
    });
    tokio::spawn(async move {
        let mut wait = Duration::from_secs(2);
        loop {
            tokio::select! {_=other.changed()=>break,_=tokio::time::sleep(wait)=>{}}
            let Some(app) = weak.upgrade() else { break };
            app.server.as_ref().unwrap().key_devices.cleanup();
            app.server.as_ref().unwrap().cache.active().await;
            if let Err(e) = database::tick(&app).await {
                eprintln!("Database maintenance failed: {e}");
            }
            if let Err(e) = native::wakeup_tick(&app).await {
                eprintln!("Wakeup scheduling failed: {e}")
            }
            let _ = app.store.run(|db|{
                agents::expire_tasks(db)?;
                db.execute("DELETE FROM context_handoffs WHERE julianday(expires_at)<=julianday('now')",[])?;
                cache::cleanup(db)
            }).await;
            wait = Duration::from_secs(60);
        }
    });
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn restart_respects_last_sync() {
        let now = Utc::now();
        assert_eq!(remaining(&Value::Null, now, 70).as_secs(), 5);
        assert_eq!(
            remaining(&json!(now - chrono::Duration::minutes(20)), now, 70).as_secs(),
            3000
        );
        assert_eq!(
            remaining(&json!(now - chrono::Duration::minutes(80)), now, 70).as_secs(),
            5
        );
    }
    #[test]
    fn expired_due_disabled_and_retry() -> Result<()> {
        let db = Connection::open_in_memory()?;
        db.execute_batch("CREATE TABLE provider_connections(id TEXT PRIMARY KEY,provider TEXT,auth_type TEXT,refresh_token TEXT,is_active INTEGER,health_check_interval INTEGER,last_health_check_at TEXT,expires_at TEXT, token_expires_at TEXT);
        INSERT INTO provider_connections VALUES
        ('soon','claude','oauth','mock',1,60,datetime('now'),datetime('now','+2 minutes'),NULL),
        ('disabled','codex','oauth','mock',1,0,NULL,datetime('now'),NULL),
        ('off','kiro','oauth','mock',0,60,NULL,NULL,NULL),
        ('later','kiro','oauth','mock',1,60,datetime('now'),NULL,datetime('now','+1 hour')),
        ('due','codex','oauth','mock',1,NULL,datetime('now','-2 hours'),NULL,NULL),
        ('api','claude','apikey','mock',1,NULL,NULL,NULL,NULL);")?;
        db.execute_batch(SCHEMA)?;
        let selected = due(&db)?;
        assert_eq!(selected.len(), 2);
        assert_eq!(selected[0].0, "due");
        assert_eq!(selected[1].0, "soon");
        assert_eq!(selected[1].1, "mock");
        failure(&db, "soon", "stale")?;
        assert_eq!(due(&db)?.len(), 2);
        failure(&db, "soon", "mock")?;
        assert_eq!(due(&db)?.len(), 1);
        failure(&db, "soon", "mock")?;
        let retry: i64 = db.query_row(
            "SELECT retry_at-unixepoch() FROM native_refresh_failures",
            [],
            |r| r.get(0),
        )?;
        assert!((599..=600).contains(&retry));
        Ok(())
    }
}
