// Native handlers share the same job and run-history tables as the web dashboard.
use super::*;
use axum::{
    extract::{Path, Request},
    http::{HeaderMap, Uri},
};
use chrono::{SecondsFormat, Utc};
use rusqlite::{Connection, OptionalExtension, params};
use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant},
};
use tokio::sync::oneshot;
pub(crate) type Runs = Mutex<HashMap<String, Option<oneshot::Sender<Value>>>>;
const HANDLERS: [&str; 3] = ["budget_reset", "token_health_check", "log_export"];

fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}
fn budget_interval() -> u64 {
    env::var("OMNIROUTE_BUDGET_RESET_JOB_INTERVAL_MS")
        .ok()
        .and_then(|s| s.parse().ok())
        .filter(|ms| (10_000..=i32::MAX as u64).contains(ms))
        .unwrap_or(600000)
}
pub(crate) fn register(db: &Connection) -> Result<()> {
    let stamp = now();
    db.execute("INSERT INTO jobs(id,type,cron,enabled,config,created_at,updated_at)
    VALUES ('log_export','cron',?,1,?,?3,?3)
    ON CONFLICT(id) DO UPDATE SET cron=excluded.cron,config=excluded.config,updated_at=excluded.updated_at",
    params![log_export::expression(),r#"{"timezone":"UTC"}"#,stamp])?;
    db.execute(
        "UPDATE jobs SET interval_ms=?,updated_at=? WHERE id='budget_reset'",
        params![budget_interval(), stamp],
    )?;
    db.execute(
        "UPDATE jobs SET interval_ms=60000,updated_at=? WHERE id='token_health_check'",
        [stamp],
    )?;
    Ok(())
}
pub(crate) fn history(db: &Connection, id: &str, limit: i64) -> Result<Value> {
    let mut stmt=db.prepare("SELECT id,job_id AS jobId,started_at AS startedAt,finished_at AS finishedAt,status,
    error_message AS errorMessage,coalesce(records_affected,0) AS recordsAffected,duration_ms AS durationMs
    FROM job_runs WHERE job_id=? ORDER BY started_at DESC,id DESC LIMIT ?")?;
    Ok(Value::Array(
        stmt.query_map(params![id, limit], |r| admin::row_value(r, true))?
            .collect::<rusqlite::Result<_>>()?,
    ))
}
pub(crate) fn lookup(db: &Connection, id: &str) -> Result<Option<Value>> {
    let mut stmt = db.prepare(
        "SELECT id,type,cron,interval_ms AS intervalMs,enabled,env_flag AS envFlag,config,
    created_at AS createdAt,updated_at AS updatedAt FROM jobs WHERE id=?",
    )?;
    let Some(row) = stmt
        .query_row([id], |r| admin::row_value(r, true))
        .optional()?
    else {
        return Ok(None);
    };
    let mut v = row;
    v["config"] = serde_json::from_str(v["config"].as_str().unwrap_or("{}"))?;
    Ok(Some(v))
}
fn list(db: &Connection) -> Result<Value> {
    let ids = db
        .prepare("SELECT id FROM jobs ORDER BY id")?
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut jobs = vec![];
    for id in ids {
        if let Some(mut job) = lookup(db, &id)? {
            job["lastRun"] = history(db, &id, 1)?[0].clone();
            jobs.push(job)
        }
    }
    Ok(json!({"data":jobs}))
}
pub(crate) async fn execute(app: &App, id: &str) -> Result<()> {
    let stamp = now();
    let started = Instant::now();
    let result = match id {
        "log_export" => log_export::run_all(app).await,
        "budget_reset" => app.store.run(billing::reset_all).await.map(|n| (n, None)),
        "token_health_check" => maintenance::renew(app).await.map(|n| (n, None)),
        _ => anyhow::bail!("Unknown job"),
    };
    let (count, err) = result.unwrap_or_else(|_| (0, Some("Job execution failed".into())));
    let id = id.to_owned();
    let ms = started.elapsed().as_millis() as i64;
    let finished = now();
    app.store.run(move|db|{
    let tx=db.unchecked_transaction()?;
    tx.execute("INSERT INTO job_runs(job_id,started_at,finished_at,status,error_message,records_affected,duration_ms)
        VALUES(?,?,?,?,?,?,?)",params![id,stamp,finished,if err.is_some(){"failure"}else{"success"},err,count,ms])?;
    tx.execute("DELETE FROM job_runs WHERE job_id=?1 AND (julianday(started_at)<julianday('now','-30 days')
        OR id NOT IN (SELECT id FROM job_runs WHERE job_id=?1 ORDER BY started_at DESC,id DESC LIMIT 100))",[id])?;
    tx.commit()?;
    Ok(())
 }).await
}
fn skipped(reason: &str) -> Value {
    json!({"started":false,"reason":reason})
}
async fn eligible(app: &App, id: &str) -> Result<Option<Value>> {
    let key = id.to_owned();
    let job = app.store.run(move |db| lookup(db, &key)).await?;
    let reason = match job {
        None => "not_found",
        Some(v) if v["enabled"] != true => "disabled",
        _ if !HANDLERS.contains(&id) => "no_handler",
        _ => return Ok(None),
    };
    Ok(Some(skipped(reason)))
}
// Keep at most one waiting manual request. A timeout only disconnects its HTTP
// waiter, it must never cancel the job or lose its queued successor.
async fn worker(app: App, id: String) {
    let server = app.server.as_ref().unwrap();
    let mut stop = server.shutdown.subscribe();
    loop {
        tokio::select! {_=stop.changed()=>break,r=execute(&app,&id)=>if r.is_err(){eprintln!("Failed to record {id} job")}}
        let waiter = {
            let mut active = server.job_runs.lock().unwrap();
            let next = active.get_mut(&id).and_then(Option::take);
            if next.is_none() {
                active.remove(&id);
                return;
            }
            next.unwrap()
        };
        let refused = eligible(&app, &id)
            .await
            .unwrap_or_else(|_| Some(skipped("not_found")));
        if let Some(reason) = refused {
            let _ = waiter.send(reason);
            break;
        }
        let _ = waiter.send(json!({"started":true}));
    }
    server.job_runs.lock().unwrap().remove(&id);
}
async fn launch(app: &App, id: String, manual: bool) -> Result<Value> {
    if let Some(reason) = eligible(app, &id).await? {
        return Ok(reason);
    }
    let rx = {
        let mut active = app.server.as_ref().unwrap().job_runs.lock().unwrap();
        if let Some(waiter) = active.get_mut(&id) {
            if !manual || waiter.is_some() {
                return Ok(skipped("already_queued"));
            }
            let (tx, rx) = oneshot::channel();
            *waiter = Some(tx);
            rx
        } else {
            active.insert(id.clone(), None);
            tokio::spawn(worker(app.clone(), id));
            return Ok(json!({"started":true}));
        }
    };
    let ms = env::var("OMNIROUTE_RUNNOW_TIMEOUT_MS")
        .ok()
        .and_then(|s| s.parse().ok())
        .filter(|n| *n > 0)
        .unwrap_or(30000);
    Ok(tokio::time::timeout(Duration::from_millis(ms), rx).await??)
}
pub(crate) fn start(app: &App) {
    let cron = log_export::expression();
    for (index, id) in HANDLERS.into_iter().enumerate() {
        let reset = app.server.as_ref().unwrap().job_timers.get(index).cloned();
        let weak = Arc::downgrade(app);
        let mut stop = app.server.as_ref().unwrap().shutdown.subscribe();
        let pattern = cron.clone();
        if id == "log_export" && log_export::due(&pattern, Utc::now()).is_none() {
            eprintln!("Invalid OMNIROUTE_LOG_EXPORT_CRON, scheduled export disabled");
            continue;
        }
        let resolution = if pattern.split_whitespace().count() == 6 {
            1000
        } else {
            60000
        };
        tokio::spawn(async move {
            let mut first = true;
            loop {
                let ms = match id {
                    "log_export" => {
                        (resolution - Utc::now().timestamp_millis().rem_euclid(resolution)) as u64
                    }
                    _ if first => 0,
                    "budget_reset" => budget_interval(),
                    _ => 60000,
                };
                first = false;
                let restart = async {
                    match &reset {
                        Some(notify) => notify.notified().await,
                        None => std::future::pending().await,
                    }
                };
                tokio::select! {
                    _=stop.changed()=>break,
                    _=tokio::time::sleep(Duration::from_millis(ms))=>{},
                    _=restart=>{}
                }
                if id == "log_export" && log_export::due(&pattern, Utc::now()) != Some(true) {
                    continue;
                }
                let Some(app) = weak.upgrade() else { break };
                if launch(&app, id.into(), false).await.is_err() {
                    eprintln!("Failed to start {id} job")
                }
            }
        });
    }
}
pub(crate) fn routes() -> Router<App> {
    Router::new()
        .route("/api/jobs", get(index))
        .route("/api/jobs/{id}/enable", post(action))
        .route("/api/jobs/{id}/disable", post(action))
        .route("/api/jobs/{id}/runs", get(action))
        .route("/api/jobs/{id}/run-now", post(action))
        .route_layer(axum::middleware::from_fn(local))
}
async fn local(req: Request, next: axum::middleware::Next) -> Response {
    let direct = req
        .extensions()
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .is_some_and(|ip| ip.0.ip().to_canonical().is_loopback());
    if !direct
        || [
            "forwarded",
            "x-forwarded-for",
            "x-real-ip",
            "x-forwarded-host",
        ]
        .iter()
        .any(|h| req.headers().contains_key(*h))
    {
        return error(StatusCode::FORBIDDEN, "Local access required");
    }
    next.run(req).await
}
fn failed(message: &str) -> Response {
    (StatusCode::INTERNAL_SERVER_ERROR,Json(json!({"error":{"message":message,"type":"server_error","code":"internal_server_error"}}))).into_response()
}
async fn index(State(app): State<App>, headers: HeaderMap) -> Response {
    if !auth::valid(&app, &headers) {
        return error(StatusCode::UNAUTHORIZED, "Administrator session required");
    }
    match app.store.run(list).await {
        Ok(v) => Json(v).into_response(),
        Err(_) => failed("Failed to list jobs"),
    }
}
async fn action(
    State(app): State<App>,
    headers: HeaderMap,
    Path(id): Path<String>,
    uri: Uri,
) -> Response {
    if !auth::valid(&app, &headers) {
        return error(StatusCode::UNAUTHORIZED, "Administrator session required");
    }
    let action = uri.path().rsplit('/').next().unwrap().to_owned();
    let run = action == "run-now";
    let key = id.clone();
    let response = app
        .store
        .run(move |db| {
            if lookup(db, &key)?.is_none() {
                return Ok(None);
            }
            let data = match action.as_str() {
                "enable" | "disable" => {
                    let enabled = action == "enable";
                    db.execute(
                        "UPDATE jobs SET enabled=?,updated_at=? WHERE id=?",
                        params![enabled, now(), key],
                    )?;
                    json!({"id":key,"enabled":enabled})
                }
                "runs" => history(db, &key, 20)?,
                _ => Value::Null,
            };
            Ok(Some(data))
        })
        .await;
    if matches!(response, Ok(Some(_)))
        && matches!(uri.path().rsplit('/').next(), Some("enable" | "disable"))
        && let Some(index) = HANDLERS.iter().position(|job| job == &id)
        && let Some(timer) = app.server.as_ref().unwrap().job_timers.get(index)
    {
        timer.notify_one();
    }
    let missing = json!({"error":{"message":"Job not found","type":"invalid_request_error","code":"model_not_found"}});
    let data = match response {
        Ok(None) => return (StatusCode::NOT_FOUND, Json(missing)).into_response(),
        Ok(Some(v)) if !run => v,
        Ok(Some(_)) => match launch(&app, id, true).await {
            Ok(v) => v,
            Err(_) => return failed("Failed to run job"),
        },
        Err(_) => return failed("Failed to load job"),
    };
    Json(json!({"data":data})).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::Notify;

    #[tokio::test]
    async fn queue_is_bounded_and_disable_survives_restart() -> Result<()> {
        let received = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let gate = release.clone();
        let ready = received.clone();
        let collector = Router::new().route(
            "/traces",
            post(move || async move {
                ready.notify_one();
                gate.notified().await;
                Json(json!({}))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let endpoint = format!("http://{}/traces", listener.local_addr()?);
        let mock = tokio::spawn(async move { axum::serve(listener, collector).await.unwrap() });
        let data = env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let server = bootstrap::init(&data, 0)?;
        let path = data.join("storage.sqlite");
        let app = build_state(
            None,
            None,
            Some(path.to_string_lossy().into_owned()),
            Some(server.storage.clone()),
            Some(server),
        )?;
        app.store.run(move|db|{
       db.execute("INSERT INTO call_logs(id,timestamp,path) VALUES ('q','2026-11-05T00:00:00Z','/v1/responses')",[])?;
       db.execute("INSERT INTO log_export_destinations(id,name,type,config,enabled,created_at,updated_at)
          VALUES ('q','q','otlp-http',json_object('endpoint',?),1,'a','b')",[endpoint])?;
       Ok(())
    }).await?;
        {
            let trigger = || launch(&app, "log_export".into(), true);
            assert_eq!(trigger().await?, json!({"started":true}));
            tokio::time::timeout(Duration::from_secs(5), received.notified()).await?;
            let queued = trigger();
            tokio::pin!(queued);
            // Poll the first waiter until the second manual request can see it.
            let third = async {
                loop {
                    if app
                        .server
                        .as_ref()
                        .unwrap()
                        .job_runs
                        .lock()
                        .unwrap()
                        .get("log_export")
                        .is_some_and(Option::is_some)
                    {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
                trigger().await
            };
            tokio::select! {
                result=&mut queued=>panic!("unexpected early start {result:?}"),
                result=tokio::time::timeout(Duration::from_secs(3),third)=>assert_eq!(result??,skipped("already_queued"))
            }
            app.store
                .run(|db| {
                    db.execute("UPDATE jobs SET enabled=0 WHERE id='log_export'", [])?;
                    Ok(())
                })
                .await?;
            release.notify_one();
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(5), queued).await??,
                skipped("disabled")
            );
        }
        mock.abort();
        drop(app);
        let _restarted = bootstrap::init(&data, 0)?;
        {
            let db = Connection::open(path)?;
            assert_eq!(lookup(&db, "log_export")?.unwrap()["enabled"], false);
            let runs = history(&db, "log_export", 20)?;
            assert_eq!(runs.as_array().unwrap().len(), 1);
            assert_eq!(runs[0]["recordsAffected"], 1);
        }
        std::fs::remove_dir_all(data)?;
        Ok(())
    }
}
