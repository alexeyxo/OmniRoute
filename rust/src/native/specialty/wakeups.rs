//! Scheduled and manual account wakeups. Each run owns a bounded SQLite lease.
use super::*;
use chrono::Utc;
use sha2::Digest;
use uuid::Uuid;

pub(super) fn routes() -> Router<App> {
    Router::new()
        .route("/api/settings/codex-wakeups", post(tasks))
        .route("/api/providers/{id}/ping", post(manual))
        .route("/api/token-health", post(sweep))
}
fn now() -> String {
    Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}
fn denied() -> Response {
    management::denied(StatusCode::UNAUTHORIZED, "Authentication required")
}
async fn sweep(State(app): State<App>, headers: HeaderMap) -> Response {
    if !auth::valid(&app, &headers) {
        return denied();
    }
    let targets=app.store.run(|db|rows(db,"SELECT id,provider,length(refresh_token)>0 AS eligible,length(access_token)>0 AND unixepoch(coalesce(expires_at,token_expires_at))>unixepoch()+300 AS fresh FROM provider_connections WHERE is_active=1 AND auth_type='oauth' AND provider<>''",[])).await;
    let mut skipped = 0;
    let mut refreshed = 0;
    let mut failed = 0;
    for r in match targets {
        Ok(v) => v,
        Err(e) => return internal(e),
    } {
        let p = string(&r["provider"]);
        let has = r["eligible"] == 1 || r["eligible"] == true;
        if matches!(p, "codex" | "chatgpt-web-codex" | "cursor" | "gemini-cli")
            || (!has && matches!(p, "github" | "ghe-copilot"))
        {
            skipped += 1;
            continue;
        }
        if !has {
            continue;
        }
        if r["fresh"] == 1 {
            refreshed += 1;
            continue;
        }
        let res = oauth::renew(app.clone(), string(&r["id"]).to_owned(), None).await;
        if res.status().is_success() {
            refreshed += 1
        } else {
            failed += 1
        }
    }
    Json(json!({"refreshed":refreshed,"skipped":skipped,"failed":failed})).into_response()
}
async fn manual(
    State(app): State<App>,
    axum::extract::Path(id): axum::extract::Path<String>,
    fixture: Fixture,
    h: HeaderMap,
) -> Response {
    if !auth::valid(&app, &h) {
        return denied();
    }
    let bad = |n, code: &str, msg: &str| {
        (n, Json(json!({"error":{"message":msg},"reason":code}))).into_response()
    };
    if id.len() > 200
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._:-".contains(&b))
    {
        return bad(StatusCode::BAD_REQUEST, "invalid", "Invalid connection id");
    }
    let result = ping(&app, id, fixture).await;
    match string(&result["reason"]) {
        "not_found" => bad(StatusCode::NOT_FOUND, "not_found", "Connection not found"),
        "unsupported" => bad(
            StatusCode::BAD_REQUEST,
            "unsupported",
            "Ping now is only available for Codex OAuth connections",
        ),
        _ => Json(result).into_response(),
    }
}
fn outcome(s: &str) -> Value {
    let status = match s {
        "completed" => "succeeded",
        "error" | "timeout" | "auth_failed" | "not_completed" => "failed",
        _ => "skipped",
    };
    json!({"reason":s,"status":status})
}
async fn ping(app: &App, id: String, fixture: Fixture) -> Value {
    match tokio::time::timeout(Duration::from_secs(30), perform(app, id, fixture)).await {
        Ok(Ok(reason)) => outcome(reason),
        Ok(Err(_)) => outcome("error"),
        Err(_) => outcome("timeout"),
    }
}
async fn perform(app: &App, id: String, fixture: Fixture) -> Result<&'static str> {
    let secret = app.shared.clone().unwrap();
    let key = id.clone();
    let row = app.store.run(move |db| {
            Ok(db.query_row("SELECT provider='codex' AND coalesce(auth_type,'')='oauth',is_active,coalesce(unixepoch(rate_limited_until)>unixepoch(),0) OR EXISTS(SELECT 1 FROM domain_circuit_breakers WHERE name IN ('codex',?1) AND state='OPEN'),access_token,provider_specific_data,default_model,coalesce(unixepoch(expires_at)<=unixepoch(),0) FROM provider_connections WHERE id=?1",[key],|r|Ok((r.get::<_,bool>(0)?,r.get::<_,bool>(1)?,r.get::<_,bool>(2)?,r.get::<_,Option<String>>(3)?,r.get::<_,Option<String>>(4)?,r.get::<_,Option<String>>(5)?,r.get::<_,bool>(6)?))).optional()?)
    }).await?;
    let Some((supported, active, blocked, token, meta, model, expired)) = row else {
        return Ok("not_found");
    };
    if !supported {
        return Ok("unsupported");
    }
    if !active {
        return Ok("inactive");
    }
    if blocked {
        return Ok("unavailable");
    }
    let Some(token) = token.filter(|s| !s.is_empty()) else {
        return Ok("no_token");
    };
    if expired {
        return Ok("auth_failed");
    }
    let locks = &app.server.as_ref().unwrap().refresh_locks;
    let slot = sha2::Sha256::digest(id.as_bytes())[0] as usize % locks.len();
    let Ok(_guard) = locks[slot].try_lock() else {
        return Ok("busy");
    };
    let token = secret.decode(token)?;
    let data: Value = serde_json::from_str(meta.as_deref().unwrap_or("{}")).unwrap_or_default();
    let account = string(&data["workspaceId"]);
    let auth = |req: reqwest::RequestBuilder| {
        let req = req.bearer_auth(&token);
        if account.is_empty() {
            req
        } else {
            req.header("chatgpt-account-id", account)
        }
    };
    let c = client()?;
    let (status, v) = fetch(auth(
        c.get(url("https://chatgpt.com/backend-api/wham/usage", &fixture)),
    ))
    .await?;
    if !status.is_success() || !v["rate_limit"]["primary_window"].is_object() {
        return Ok("quota_unavailable");
    }
    let limits = &v["rate_limit"];
    if limits["limit_reached"] == true
        || limits["allowed"] == false
        || ["primary_window", "secondary_window"].iter().any(|w| {
            limits[w]["used_percent"]
                .as_f64()
                .is_some_and(|n| n >= 100.0)
        })
    {
        return Ok("quota_exhausted");
    }
    let model = model
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or("gpt-5.4-mini");
    let mut res=auth(c.post(url("https://chatgpt.com/backend-api/codex/responses",&fixture))).json(&json!({"model":model,"input":[{"role":"user","type":"message","content":[{"type":"input_text","text":"hi"}]}],"instructions":"Reply with OK.","reasoning":{"effort":"none"},"store":false,"stream":true})).send().await?;
    if !res.status().is_success() {
        return Ok("not_completed");
    }
    let mut bytes = vec![];
    while let Some(chunk) = res.chunk().await? {
        anyhow::ensure!(
            bytes.len() + chunk.len() <= 1024 * 1024,
            "Response too large"
        );
        bytes.extend_from_slice(&chunk)
    }
    if !String::from_utf8_lossy(&bytes).lines().any(|line| {
        serde_json::from_str::<Value>(line.trim_start_matches("data:").trim())
            .is_ok_and(|v| v["type"] == "response.completed" || v["status"] == "completed")
    }) {
        return Ok("not_completed");
    }
    let reset = limits["primary_window"]["reset_at"]
        .as_i64()
        .and_then(|t| chrono::DateTime::from_timestamp(t, 0))
        .map(|d| d.to_rfc3339());
    app.store.run(move|db|{db.execute("UPDATE provider_connections SET last_ping_at=?,last_pinged_reset_key=coalesce(?,last_pinged_reset_key) WHERE id=?",params![now(),reset,id])?;Ok(())}).await?;
    Ok("completed")
}
async fn tasks(
    State(app): State<App>,
    fixture: Fixture,
    h: HeaderMap,
    Json(v): Json<Value>,
) -> Response {
    if !auth::valid(&app, &h) {
        return denied();
    }
    if v["action"] != "run" {
        let ctx = app.clone();
        return app
            .store
            .run(move |db| panel::sessions::save(db, ctx, v))
            .await
            .unwrap_or_else(internal);
    }
    match start(&app, string(&v["id"]).to_owned(), false, fixture).await {
        Ok(Some(run)) => (StatusCode::ACCEPTED, Json(json!({"run":run}))).into_response(),
        Ok(None) => (
            StatusCode::CONFLICT,
            Json(relay::error_body(
                409,
                "Wakeup task is running; wait for it to finish",
            )),
        )
            .into_response(),
        Err(e)
            if e.is::<rusqlite::Error>()
                && matches!(
                    e.downcast_ref::<rusqlite::Error>(),
                    Some(rusqlite::Error::QueryReturnedNoRows)
                ) =>
        {
            (
                StatusCode::NOT_FOUND,
                Json(relay::error_body(404, "Wakeup task not found")),
            )
                .into_response()
        }
        Err(e) => internal(e),
    }
}
pub(crate) async fn tick(app: &App) -> Result<()> {
    let due = app.store.run(|db| {
            db.execute("UPDATE codex_wakeup_runs SET status='interrupted',finished_at=? WHERE status='running' AND lease_expires_at<=?",params![now(),Utc::now().timestamp_millis()])?;
            rows(
                db,
                "SELECT id FROM codex_wakeup_tasks WHERE enabled=1 AND next_run_at<=? ORDER BY next_run_at LIMIT 100",
                [now()],
            )
    }).await?;
    for r in due {
        start(app, string(&r["id"]).to_owned(), true, None).await?;
    }
    Ok(())
}
async fn start(app: &App, id: String, scheduled: bool, fixture: Fixture) -> Result<Option<Value>> {
    let claim = app.store.run(move |db| {
            let tx = db.unchecked_transaction()?;
            let ts = Utc::now().timestamp_millis();
            // Take the SQLite writer lock before checking existing claims.
            tx.execute("UPDATE codex_wakeup_runs SET status='interrupted',finished_at=? WHERE task_id=? AND status='running' AND lease_expires_at<=?",params![now(),id,ts])?;
            let (name,accounts,schedule,due)=tx.query_row("SELECT name,connection_ids,schedule,coalesce(enabled=1 AND next_run_at<=?,0) FROM codex_wakeup_tasks WHERE id=?",params![now(),id],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?,r.get::<_,bool>(3)?)))?;
            if (scheduled && !due)
                || tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM codex_wakeup_runs WHERE task_id=? AND status='running')",
                    [&id],
                    |r| r.get::<_, bool>(0),
                )?
            {
                return Ok(None);
            }
            let accounts: Vec<String> = serde_json::from_str(&accounts)?;
            anyhow::ensure!((1..=20).contains(&accounts.len()), "invalid account count");
            if scheduled {
                let next = panel::sessions::next(&serde_json::from_str(&schedule)?);
                tx.execute(
                    "UPDATE codex_wakeup_tasks SET next_run_at=? WHERE id=?",
                    params![next, id],
                )?;
            }
            let run = Uuid::new_v4().to_string();
            let started = now();
            let trigger = if scheduled { "scheduled" } else { "manual" };
            let lease = ts + 60000 + accounts.len() as i64 * 30000;
            tx.execute("INSERT INTO codex_wakeup_runs(id,task_id,task_name,trigger_kind,status,started_at,lease_expires_at) VALUES(?,?,?,?,'running',?,?)",params![run,id,name,trigger,started,lease])?;
            tx.commit()?;
            Ok(Some((
                accounts,
                json!({"id":run,"taskId":id,"taskName":name,"trigger":trigger,"status":"running","results":[],"startedAt":started,"finishedAt":null,"leaseExpiresAt":lease}),
            )))
    }).await?;
    let Some((accounts, run)) = claim else {
        return Ok(None);
    };
    let ctx = app.clone();
    let run_id = string(&run["id"]).to_owned();
    tokio::spawn(async move {
        if let Err(e) = execute(&ctx, run_id, accounts, fixture).await {
            eprintln!("Wakeup persistence failed: {e}")
        }
    });
    Ok(Some(run))
}
async fn execute(app: &App, run: String, accounts: Vec<String>, fixture: Fixture) -> Result<()> {
    let mut statuses = std::collections::BTreeSet::new();
    let n = accounts.len();
    for (i, id) in accounts.into_iter().enumerate() {
        let t = Instant::now();
        let mut result = ping(app, id.clone(), fixture).await;
        result["connectionId"] = json!(id);
        result["durationMs"] = json!(t.elapsed().as_millis());
        statuses.insert(string(&result["status"]).to_owned());
        let status = if i + 1 < n {
            "running"
        } else if statuses.len() > 1 {
            "partial"
        } else {
            statuses.first().unwrap().as_str()
        }
        .to_owned();
        let r = run.clone();
        let updated = app.store.run(move |db| {
                let tx = db.unchecked_transaction()?;
                let count=tx.execute("UPDATE codex_wakeup_runs SET results=json_insert(results,'$[#]',json(?)),status=?,finished_at=? WHERE id=? AND status='running' AND lease_expires_at>?",params![result.to_string(),status,(status!="running").then(now),r,Utc::now().timestamp_millis()])?;
                tx.execute("DELETE FROM codex_wakeup_runs WHERE status!='running' AND id NOT IN(SELECT id FROM codex_wakeup_runs WHERE status!='running' ORDER BY started_at DESC,id DESC LIMIT 100)",[])?;
                tx.commit()?;
                Ok(count)
        }).await?;
        if updated == 0 {
            break;
        }
    }
    Ok(())
}
