// Sync routing configuration with a configured service, never forward local credentials.
// Connection status updates are conditional on the original snapshot still being current.
use super::*;
use axum::http::{HeaderMap, Method};
use rusqlite::params;

pub fn base() -> Option<String> {
    let raw = env::var("CLOUD_URL")
        .or_else(|_| env::var("NEXT_PUBLIC_CLOUD_URL"))
        .ok()?;
    let url = reqwest::Url::parse(&raw).ok()?;
    if url.query().is_some()
        || url.fragment().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    match (url.scheme(), url.host_str()?) {
        ("https", _) | ("http", "localhost" | "127.0.0.1" | "[::1]") => {
            Some(url.as_str().trim_end_matches('/').into())
        }
        _ => None,
    }
}
fn authorize(request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
    if let Ok(token) = env::var("CLOUD_SYNC_TOKEN")
        && !token.is_empty()
    {
        request.bearer_auth(token)
    } else {
        request
    }
}
fn timeout() -> Duration {
    Duration::from_millis(
        env::var("CLOUD_SYNC_TIMEOUT_MS")
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(12000)
            .clamp(100, 60000),
    )
}
async fn verify(app: &App, url: &str) -> bool {
    authorize(app.client.get(format!("{url}/v1/verify")))
        .timeout(timeout().min(Duration::from_secs(5)))
        .send()
        .await
        .is_ok_and(|r| r.status().is_success())
}
fn snapshot(db: &rusqlite::Connection) -> Result<Value> {
    let tx = db.unchecked_transaction()?;
    let providers = native::rows(
        &tx,
        "SELECT id,provider,auth_type,is_active,priority,global_priority,default_model,test_status,updated_at FROM provider_connections ORDER BY priority",
        [],
    )?;
    let aliases = dashboard::values(&tx, "modelAliases")?;
    let mut combos = dashboard::combo_rows(&tx)?;
    for c in &mut combos {
        if let Some(fields) = c.as_object_mut() {
            fields.retain(|k, _| {
                matches!(
                    k.as_str(),
                    "id" | "name" | "models" | "strategy" | "isActive" | "priority" | "updatedAt"
                )
            });
        }
    }
    Ok(json!({"providers":providers,"modelAliases":aliases,"combos":combos,"scope":"routing"}))
}
async fn send(app: &App, url: &str, body: &Value) -> Result<Value> {
    let mut response = authorize(app.client.post(url))
        .timeout(timeout())
        .json(body)
        .send()
        .await?;
    ensure!(response.status().is_success(), "Sync rejected");
    let mut buf = vec![];
    while let Some(chunk) = response.chunk().await? {
        ensure!(
            buf.len() + chunk.len() <= 4 * 1024 * 1024,
            "Cloud response too large"
        );
        buf.extend_from_slice(&chunk);
    }
    let data: Value = serde_json::from_slice(&buf)?;
    ensure!(
        data.is_object() && data["success"] != false && data["error"].is_null(),
        "Cloud rejected sync"
    );
    Ok(data)
}
fn merge(
    db: &rusqlite::Connection,
    snapshot: &Value,
    result: &Value,
    enable: bool,
) -> Result<usize> {
    let tx = db.unchecked_transaction()?;
    let mut applied = 0;
    for local in snapshot["providers"].as_array().unwrap() {
        let Some(id) = local["id"].as_str() else {
            continue;
        };
        let remote = &result["data"]["providers"][id];
        let Some(updated) = remote["updatedAt"].as_str() else {
            continue;
        };
        let Some(status) = remote["status"].as_str().filter(|s| {
            matches!(
                *s,
                "active" | "error" | "limited" | "rate_limited" | "expired"
            )
        }) else {
            continue;
        };
        if chrono::DateTime::parse_from_rfc3339(updated).is_err() {
            continue;
        }
        applied+=tx.execute("UPDATE provider_connections SET test_status=?1, updated_at=?2 WHERE id=?3 AND updated_at=?4 AND julianday(?2)>julianday(updated_at)",params![status,updated,id,local["updatedAt"].as_str()])?;
    }
    if enable {
        native::put(&tx, "settings", "cloudEnabled", &json!(true))?;
    }
    native::put(&tx, "settings", "lastCloudSync", &json!(chrono::Utc::now()))?;
    tx.commit()?;
    Ok(applied)
}
fn failed(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({"success":false,"error":message}))).into_response()
}
pub(super) async fn scheduled(app: &App) {
    let Some(base) = base() else { return };
    let server = app.server.as_ref().unwrap();
    let Ok(_lock) = server.sync_lock.try_lock() else {
        return;
    };
    if !valid_machine(&server.machine) {
        return;
    }
    let Ok(Some(config)) = app
        .store
        .run(|db| {
            if dashboard::values(db, "settings")?.get("cloudEnabled") != Some(&json!(true)) {
                return Ok(None);
            }
            snapshot(db).map(Some)
        })
        .await
    else {
        return;
    };
    let url = format!("{base}/sync/{}", server.machine);
    if let Ok(result) = send(app, &url, &config).await {
        let _ = app
            .store
            .run(move |db| merge(db, &config, &result, false))
            .await;
    }
}

fn valid_machine(machine: &str) -> bool {
    !machine.is_empty()
        && machine
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}
pub async fn handle(
    State(app): State<App>,
    headers: HeaderMap,
    method: Method,
    bytes: axum::body::Bytes,
) -> Response {
    let server = app.server.as_ref().unwrap();
    if !auth::valid(&app, &headers) {
        return failed(StatusCode::UNAUTHORIZED, "Sign in to manage cloud sync");
    }
    // Multiple sidebar instances can poll the last committed state concurrently.
    // Keep enable, disable and sync mutually exclusive through the final write.
    let _lock = if method == Method::GET {
        None
    } else {
        let Ok(lock) = server.sync_lock.try_lock() else {
            return failed(StatusCode::CONFLICT, "Cloud sync in progress");
        };
        Some(lock)
    };
    let settings = match app.store.run(|db| dashboard::values(db, "settings")).await {
        Ok(s) => s,
        Err(e) => return internal(e),
    };
    let enabled = settings.get("cloudEnabled") == Some(&json!(true));
    let base = base();
    if method == Method::GET {
        let connected = if let Some(base) = &base
            && enabled
        {
            verify(&app, &format!("{base}/{}", server.machine)).await
        } else {
            false
        };
        return Json(json!({"enabled":enabled,"connected":connected,"configured":base.is_some(),"lastSync":settings.get("lastCloudSync"),"scope":"routing"})).into_response();
    }
    let input: Value = serde_json::from_slice(&bytes).unwrap_or_default();
    let Some(action @ ("enable" | "disable" | "sync")) = input["action"].as_str() else {
        return validation::invalid(vec![validation::choice(
            "action",
            &["enable", "sync", "disable"],
        )]);
    };
    let Some(base) = base else {
        return failed(
            StatusCode::SERVICE_UNAVAILABLE,
            "Configure CLOUD_URL with HTTPS or loopback",
        );
    };
    if !valid_machine(&server.machine) {
        return bad("Invalid machine ID");
    }
    let url = format!("{base}/sync/{}", server.machine);
    let cloud_url = format!("{base}/{}", server.machine);
    if action == "disable" {
        let result = authorize(app.client.delete(url))
            .timeout(timeout())
            .send()
            .await;
        if !result.is_ok_and(|r| r.status().is_success() || r.status() == StatusCode::NOT_FOUND) {
            return failed(StatusCode::BAD_GATEWAY, "Cloud disable failed");
        }
        if let Err(e) = app
            .store
            .run(|db| native::put(db, "settings", "cloudEnabled", &json!(false)))
            .await
        {
            return internal(e);
        }
        let changed = cli::reset_cloud_url(app.clone(), cloud_url).await;
        return Json(json!({"success":true,"message":"Cloud disabled","localConfigUpdated":changed.as_ref().is_ok_and(|v|*v),"localConfigError":changed.is_err()})).into_response();
    }
    let config = match app.store.run(snapshot).await {
        Ok(s) => s,
        Err(e) => return internal(e),
    };
    let Ok(result) = send(&app, &url, &config).await else {
        return failed(StatusCode::BAD_GATEWAY, "Cloud sync failed");
    };
    let enable = action == "enable";
    let changes = result["changes"].clone();
    let applied = match app
        .store
        .run(move |db| merge(db, &config, &result, enable))
        .await
    {
        Ok(n) => n,
        Err(e) => return internal(e),
    };
    if !enable {
        return Json(json!({"success":true,"message":"Synced successfully","changes":changes}))
            .into_response();
    }
    let mut verified = verify(&app, &cloud_url).await;
    if enable && !verified {
        tokio::time::sleep(Duration::from_millis(1500)).await;
        verified = verify(&app, &cloud_url).await;
    }
    Json(json!({"success":true,"scope":"routing","message":"Routing configuration synced","changes":changes,"applied":applied,"cloudUrl":cloud_url,"verified":verified,"verifyError":(!verified).then_some("Cloud verification failed")})).into_response()
}
