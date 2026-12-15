use super::*;
use axum::{
    extract::Path,
    http::{HeaderMap, Method, Uri},
};
use rusqlite::{OptionalExtension, params};
use std::sync::atomic::Ordering;
pub fn routes() -> Router<App> {
    Router::new()
        .route("/api/cloud/auth", post(cloud))
        .route("/api/cloud/credentials/update", axum::routing::put(cloud))
        .route("/api/cloud/model/resolve", post(cloud))
        .route("/api/cloud/models/alias", get(cloud).put(cloud))
        .route("/api/sync/initialize", get(initialize).post(initialize))
        .route("/api/v1/issues/report", post(report))
        .route("/api/usage/{connectionId}", get(usage))
}

async fn cloud(
    State(app): State<App>,
    headers: HeaderMap,
    uri: Uri,
    method: Method,
    bytes: axum::body::Bytes,
) -> Response {
    let alias_get = method == Method::GET && uri.path() == "/api/cloud/models/alias";
    let unauthorized = move |message: &'static str| {
        if alias_get {
            (StatusCode::UNAUTHORIZED, Json(json!({"error":message}))).into_response()
        } else {
            error(StatusCode::UNAUTHORIZED, message)
        }
    };
    let Some(key) = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .map(str::to_owned)
    else {
        return unauthorized("Missing API key");
    };
    let data: Value = if bytes.is_empty() {
        json!({})
    } else {
        match serde_json::from_slice(&bytes) {
            Ok(v) => v,
            Err(_) => return bad("Invalid JSON"),
        }
    };
    let secrets = app.shared.clone().unwrap();
    let logged = auth::valid(&app, &headers);
    app.store.run(move|db|{
        let Ok(policy)=keys::authorize(db,key,None,false)? else{return Ok(unauthorized("Invalid API key"))};
        let tx=db.unchecked_transaction()?;
        let mut aliases=dashboard::values(&tx,"modelAliases")?;
        aliases.retain(|_,v|v.as_str().is_some_and(|model|policy.allows(model)));
        let path=uri.path();
        if method==Method::PUT && !logged{return Ok(error(StatusCode::FORBIDDEN,"Changes require an administrator session"))}
        if path=="/api/cloud/auth"{
            let mut connections=native::rows(&tx,"SELECT id,provider,auth_type,api_key IS NOT NULL AND api_key<>'' has_api_key,access_token IS NOT NULL AND access_token<>'' has_access_token,refresh_token IS NOT NULL AND refresh_token<>'' has_refresh_token,project_id,expires_at,priority,global_priority,default_model FROM provider_connections WHERE is_active=1 ORDER BY priority",[])?;
            connections.retain(|r| (policy.connections.is_empty()||policy.connections.iter().any(|id|r["id"]==*id))&&policy.provider.as_ref().is_none_or(|p|r["provider"]==*p));
            for c in &mut connections{
                c.as_object_mut().unwrap().remove("id");
                for k in ["hasApiKey","hasAccessToken","hasRefreshToken"]{c[k]=json!(c[k]==1||c[k]==true)}
                c["isActive"]=true.into();
                if c["expiresAt"].is_null(){c.as_object_mut().unwrap().remove("expiresAt");}
                c.as_object_mut().unwrap().entry("projectId").or_insert(Value::Null);
                c["maskedApiKey"]=if c["hasApiKey"]==true{json!("****")}else{Value::Null};
            }
            return Ok(Json(json!({"connections":connections,"modelAliases":aliases})).into_response())
        }
        if path=="/api/cloud/credentials/update"{
            let Some(provider)=data["provider"].as_str() else{return Ok(bad("Missing provider"))};
            let v=&data["credentials"];
            let token=|k:&str|v[k].as_str().filter(|s|!s.is_empty()&&s.len()<=65536).map(|s|secrets.encode(s)).transpose();
            let (a,r)=(token("accessToken")?,token("refreshToken")?);
            if a.is_none()&&r.is_none(){return Ok(bad("Missing credentials"))}
            let expiration=v["expiresIn"].as_i64().filter(|n|(1..=31536000).contains(n)).map(|n|(chrono::Utc::now()+chrono::Duration::seconds(n)).to_rfc3339());
            if tx.execute("UPDATE provider_connections SET access_token=coalesce(?1,access_token),refresh_token=coalesce(?2,refresh_token),expires_at=coalesce(?3,expires_at),updated_at=datetime('now') WHERE id=(SELECT id FROM provider_connections WHERE provider=?4 AND auth_type='oauth' AND is_active=1 ORDER BY priority LIMIT 1)",params![a,r,expiration,provider])?==0{return Ok((StatusCode::NOT_FOUND,Json(json!({"error":format!("No active connection found for provider: {provider}")}))).into_response())}
            tx.commit()?;
            return Ok(Json(json!({"success":true,"message":format!("Credentials updated for provider: {provider}")})).into_response())
        }
        if method==Method::GET{return Ok(Json(json!({"aliases":aliases})).into_response())}
        let Some(alias)=data["alias"].as_str().filter(|a|!a.trim().is_empty()&&a.len()<=256) else{return Ok(bad("Missing alias"))};
        if method==Method::PUT{
            let Some(model)=data["model"].as_str().filter(|m|m.len()<=512&&m.split_once('/').is_some_and(|(p,id)|!p.is_empty()&&!id.is_empty())) else{return Ok(bad("Expected provider/model"))};
            if !policy.allows(model){return Ok(error(StatusCode::FORBIDDEN,"Model outside key policy"))}
            if dashboard::values(&tx,"modelAliases")?.get(alias).is_some_and(|v|v!=model){return Ok(bad("Alias already in use"))}
            native::put(&tx,"modelAliases",alias,&json!(model))?;
            tx.commit()?;
            return Ok(Json(json!({"success":true,"model":model,"alias":alias,"message":format!("Alias '{alias}' set for model '{model}'")})).into_response())
        }
        let Some((provider,model))=aliases.get(alias).and_then(Value::as_str).and_then(|m|m.split_once('/')) else{return Ok(admin::missing())};
        Ok(Json(json!({"provider":provider,"model":model,"alias":alias})).into_response())
    }).await.unwrap_or_else(internal)
}

fn model_interval() -> Option<Duration> {
    let hours = env::var("MODEL_SYNC_INTERVAL_HOURS")
        .ok()
        .and_then(|s| s.trim().parse::<f64>().ok())
        .filter(|n| n.is_finite())
        .unwrap_or(6.);
    if hours <= 0. {
        return None;
    }
    let ms = (hours * 3_600_000.).round();
    Some(Duration::from_millis(if ms < 1000. {
        21_600_000
    } else {
        ms.min(i32::MAX as f64) as u64
    }))
}

async fn initialize(State(app): State<App>, method: Method) -> Response {
    let state = app.server.as_ref().unwrap();
    let models = model_interval().is_some();
    if method == Method::GET {
        return Json(json!({"initialized":true,"modelSyncInitialized":models,"message":"Cloud sync is running"})).into_response();
    }
    let already = state.sync_requested.swap(true, Ordering::AcqRel);
    Json(json!({"success":true,"modelSyncEnabled":models,"message":if already{"Cloud sync already initialized"}else{"Cloud sync initialized successfully"}})).into_response()
}

// Both workers are armed once on boot. A timer never opts a user into cloud sync.
pub(super) fn start(app: &App) {
    let state = app.server.as_ref().unwrap();
    let weak = Arc::downgrade(app);
    let mut stop = state.shutdown.subscribe();
    tokio::spawn(async move {
        let mut ticks = tokio::time::interval_at(
            tokio::time::Instant::now() + Duration::from_secs(30),
            Duration::from_secs(15 * 60),
        );
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _=stop.changed()=>break,
                _=ticks.tick()=>{}
            }
            let Some(app) = weak.upgrade() else { break };
            tokio::select! {
                _=stop.changed()=>break,
                _=cloud_sync::scheduled(&app)=>{}
            }
        }
    });
    if let Some(interval) = model_interval() {
        let weak = Arc::downgrade(app);
        let mut stop = state.shutdown.subscribe();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _=stop.changed()=>break,
                    _=tokio::time::sleep(interval)=>{}
                }
                let Some(app) = weak.upgrade() else { break };
                let ids=app.store.run(|db|native::rows(db,"SELECT id FROM provider_connections WHERE is_active=1 AND json_valid(provider_specific_data) AND json_extract(provider_specific_data,'$.autoSync')=1",[])).await;
                for id in ids.unwrap_or_default() {
                    let Some(id) = id["id"].as_str().filter(|id| config::valid_name(id)) else {
                        continue;
                    };
                    if let Ok(uri) = format!("/api/providers/{id}/sync-models").parse() {
                        tokio::select! {
                            _=stop.changed()=>return,
                            _=providers::probe(State(app.clone()),uri,Default::default())=>{}
                        }
                    }
                }
            }
        });
    }
}

async fn report(State(app): State<App>, headers: HeaderMap, Json(data): Json<Value>) -> Response {
    if !auth::valid(&app, &headers) {
        return error(StatusCode::UNAUTHORIZED, "Sign in to submit a report");
    }
    let Some(title) = data["title"]
        .as_str()
        .filter(|s| !s.trim().is_empty() && s.chars().count() <= 300)
    else {
        return bad("Invalid issue title");
    };
    let mut fields = json!({});
    for (name, max) in [
        ("provider", 80),
        ("accountId", 120),
        ("requestId", 200),
        ("errorCode", 100),
    ] {
        if let Some(v) = data.get(name) {
            if !v.as_str().is_some_and(|s| s.len() <= max) {
                return bad("Invalid report field");
            }
            fields[name] = v.clone()
        }
    }
    if let Some(details) = data.get("details") {
        if !details.is_object() || details.to_string().len() > 40000 {
            return bad("Invalid details");
        }
        fields["details"] = details.clone()
    }
    let labels = data.get("labels").cloned().unwrap_or(json!([]));
    if !labels.as_array().is_some_and(|l| {
        l.len() <= 50 && l.iter().all(|v| v.as_str().is_some_and(|s| s.len() <= 50))
    }) {
        return bad("Invalid labels");
    }
    eprintln!(
        "OmniRoute issue {}",
        json!({"title":title,"provider":fields["provider"],"errorCode":fields["errorCode"]})
    );
    let repo = env::var("GITHUB_ISSUES_REPO").unwrap_or_default();
    let token = env::var("GITHUB_ISSUES_TOKEN").unwrap_or_default();
    if token.is_empty()
        || !repo.split_once('/').is_some_and(|(owner, name)| {
            [owner, name].iter().all(|x| {
                !x.is_empty()
                    && *x != ".."
                    && x.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
            })
        })
    {
        return (StatusCode::ACCEPTED,Json(json!({"logged":true,"githubIssueCreated":false,"reason":if repo.is_empty() {"GITHUB_ISSUES_REPO not configured"} else if token.is_empty() {"GITHUB_ISSUES_TOKEN not configured"} else {"Invalid GITHUB_ISSUES_REPO"}}))).into_response();
    }
    let reply=app.client.post(format!("https://api.github.com/repos/{repo}/issues")).bearer_auth(token).header("user-agent","OmniRoute").json(&json!({"title":title,"body":serde_json::to_string_pretty(&fields).unwrap(),"labels":labels})).send().await;
    if let Ok(r) = reply
        && r.status().is_success()
        && let Ok(v) = r.json::<Value>().await
    {
        return Json(json!({"logged":true,"githubIssueCreated":true,"githubIssueUrl":v["html_url"],"githubIssueNumber":v["number"]})).into_response();
    }
    (
        StatusCode::MULTI_STATUS,
        Json(json!({"logged":true,"githubIssueCreated":false,"error":"GitHub request failed"})),
    )
        .into_response()
}

fn claude_windows(data: &Value) -> Value {
    let mut quotas = json!({});
    let mut add = |key: &str, window: &Value| {
        let Some(used) = window["utilization"]
            .as_f64()
            .or_else(|| window["used_percent"].as_f64())
            .or_else(|| window["usedPercent"].as_f64())
        else {
            return;
        };
        let remain = (100. - used).clamp(0., 100.);
        let reset = window["resets_at"].as_str().map(str::to_owned).or_else(|| {
            window["reset_at"]
                .as_i64()
                .or_else(|| window["resetAt"].as_i64())
                .and_then(|v| chrono::DateTime::from_timestamp(v, 0))
                .map(|d| d.to_rfc3339())
        });
        quotas[key] = json!({"used":used,"total":100,"remaining":remain,"remainingPercentage":remain,"resetAt":reset,"unlimited":false})
    };

    add("session (5h)", &data["five_hour"]);
    add("weekly (7d)", &data["seven_day"]);
    if let Some(map) = data.as_object() {
        for (k, w) in map {
            if let Some(name) = k.strip_prefix("seven_day_") {
                add(&format!("weekly {name} (7d)"), w)
            }
        }
    }
    quotas
}
pub(crate) fn codex_usage(data: &Value) -> Value {
    let r = data.get("rate_limit").unwrap_or(&data["rateLimit"]);
    let mut quotas = json!({});
    let fetched = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    for slot in ["primary", "secondary"] {
        let win = r
            .get(format!("{slot}_window"))
            .unwrap_or(&r[format!("{slot}Window")]);
        let Some(used) = win
            .get("used_percent")
            .unwrap_or(&win["usedPercent"])
            .as_f64()
            .filter(|x| (0.0..=100.0).contains(x))
        else {
            continue;
        };
        let seconds = [
            "limit_window_seconds",
            "limitWindowSeconds",
            "window_seconds",
            "windowSeconds",
        ]
        .iter()
        .find_map(|k| win[*k].as_u64().filter(|n| *n > 0));
        let key = match seconds {
            Some(18000) => "session".into(),
            Some(604800) => "weekly".into(),
            _ => format!("unknown_{slot}"),
        };
        let reset = win
            .get("reset_at")
            .unwrap_or(&win["resetAt"])
            .as_i64()
            .and_then(|v| chrono::DateTime::from_timestamp(v, 0))
            .map(|d| d.to_rfc3339_opts(chrono::SecondsFormat::Millis, true));
        let classified = matches!(key.as_str(), "session" | "weekly");
        quotas[key] = if classified {
            json!({"used":used,"total":100,"remainingPercentage":100.-used,"resetAt":reset,"observedAt":fetched})
        } else {
            json!({"used":used,"total":100,"remaining":100.-used,"resetAt":reset,"unlimited":false,"windowSeconds":seconds})
        };
    }
    let reached = r["allowed"] == false || r["limit_reached"] == true || r["limitReached"] == true;
    let plan = ["plan_type", "planType", "tier"]
        .iter()
        .find_map(|k| data[*k].as_str())
        .unwrap_or("unknown");
    json!({"plan":plan,"limitReached":reached,"quotas":quotas,"fetchedAt":fetched})
}

pub async fn usage(
    State(app): State<App>,
    Path(id): Path<String>,
    fixture: Option<axum::Extension<AudioFixturePort>>,
) -> Response {
    let key = id.clone();
    let result = app
        .store
        .run(move |db| {
            Ok(db
                .query_row(
                    "SELECT provider,access_token FROM provider_connections WHERE id=?",
                    [key],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)),
                )
                .optional()?)
        })
        .await;
    let (provider, token) = match result {
        Ok(Some(pair)) => pair,
        Ok(None) => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({"error":"Connection not found"})),
            )
                .into_response();
        }
        Err(e) => return internal(e),
    };
    let req = match provider.as_str() {
        "claude" => app
            .client
            .get(crate::endpoint("https://api.anthropic.com/api/oauth/usage"))
            .header("anthropic-beta", "oauth-2025-04-20"),
        "codex" => app.client.get(native::fixture_url(
            "https://chatgpt.com/backend-api/wham/usage",
            &fixture,
        )),
        "kiro" => app
            .client
            .get(kiro::CREDITS)
            .header("content-type", "application/json"),
        _ => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error":"Usage not available for this connection"})),
            )
                .into_response();
        }
    };
    let Some(token) = token
        .and_then(|v| app.shared.as_ref()?.decode(v).ok())
        .filter(|v| !v.is_empty())
    else {
        return bad("Reconnect provider");
    };
    let Ok(r) = req
        .bearer_auth(token)
        .timeout(Duration::from_secs(15))
        .send()
        .await
    else {
        return error(StatusCode::BAD_GATEWAY, "Usage service unavailable");
    };
    if !r.status().is_success() {
        return error(StatusCode::BAD_GATEWAY, "Provider rejected usage request");
    }
    let Ok(data) = r.json::<Value>().await else {
        return error(StatusCode::BAD_GATEWAY, "Invalid provider response");
    };
    let (quotas, result) = if provider == "kiro" {
        let Some(credits) = kiro::credits(&data) else {
            return Json(json!({"message":"Kiro connected. Credit data unavailable."}))
                .into_response();
        };
        (json!({"credits":credits["credits"]}), credits)
    } else if provider == "codex" {
        let result = codex_usage(&data);
        (result["quotas"].clone(), result)
    } else {
        let quotas = claude_windows(&data);
        let result = {
            let plan = ["tier", "plan", "subscription_type"]
                .iter()
                .find_map(|k| data[*k].as_str())
                .filter(|p| !p.is_empty())
                .unwrap_or("Claude Code");
            json!({"quotas":quotas,"plan":plan,"extraUsage":data["extra_usage"]})
        };
        (quotas, result)
    };
    if quotas == json!({}) {
        return error(StatusCode::BAD_GATEWAY, "Missing quota data");
    }
    app.store.run(move|db|{
        let tx=db.unchecked_transaction()?;
        for (name,w) in quotas.as_object().unwrap(){
            let remaining=w["remainingPercentage"].as_f64().or_else(||w["remaining"].as_f64()).unwrap_or_default();
            tx.execute("INSERT INTO quota_snapshots(provider,connection_id,window_key,remaining_percentage,is_exhausted,next_reset_at) VALUES(?,?,?,?,?,?)",params![provider,id,name,remaining,remaining<=0.,w["resetAt"].as_str()])?;
        }
        tx.commit()?;
        Ok(Json(result).into_response())
    }).await.unwrap_or_else(internal)
}
#[test]
fn normalize_limits() {
    let c = claude_windows(&json!({"five_hour":{"utilization":73.5}}));
    assert_eq!(c["session (5h)"]["remaining"], 26.5);
    let v = codex_usage(
        &json!({"rate_limit":{"primary_window":{"used_percent":10},"secondary_window":{"used_percent":100,"limit_window_seconds":604800}}}),
    );
    assert_eq!(v["quotas"]["unknown_primary"]["remaining"], 90.);
    assert_eq!(v["quotas"]["weekly"]["remainingPercentage"], 0.);
    assert!(v["quotas"]["session"].is_null());
    let v = codex_usage(
        &json!({"rateLimit":{"secondaryWindow":{"usedPercent":44,"limitWindowSeconds":18000}}}),
    );
    assert_eq!(v["quotas"]["session"]["remainingPercentage"], 56.);
    assert_eq!(v["quotas"]["session"]["observedAt"], v["fetchedAt"]);
}
