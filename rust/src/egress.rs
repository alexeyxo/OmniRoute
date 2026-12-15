pub(crate) mod rotation;
use super::*;
use axum::{extract::Query, http::Method};
use native::rows;
use rusqlite::OptionalExtension;
use rusqlite::{Connection, params};
use std::collections::BTreeMap;
use uuid::Uuid;
type QueryMap = BTreeMap<String, String>;

pub fn routes() -> Router<App> {
    let mut app = Router::new()
        .route("/api/settings/proxies/migrate", post(migrate))
        .route("/api/settings/proxy/test", post(test_proxy));
    for path in ["/api/settings/proxies", "/api/v1/management/proxies"] {
        app = app.route(path, get(handle).post(handle).patch(handle).delete(handle))
    }
    for path in [
        "/api/settings/proxies/assignments",
        "/api/v1/management/proxies/assignments",
    ] {
        app = app.route(path, get(handle).put(handle))
    }
    for path in [
        "/api/settings/proxies/bulk-assign",
        "/api/v1/management/proxies/bulk-assign",
    ] {
        app = app.route(path, axum::routing::put(handle))
    }
    for path in [
        "/api/settings/proxies/health",
        "/api/v1/management/proxies/health",
    ] {
        app = app.route(path, get(handle))
    }
    app
}
fn mask(mut v: Value) -> Value {
    v["password"] = json!(if v["password"].as_str().is_some_and(|s| !s.is_empty()) {
        "***"
    } else {
        ""
    });
    v
}
// Public registry projection. Do not include raw credentials or internal quality scores.
fn registry_view(v: Value) -> Value {
    let mut out = json!({});
    for field in [
        "id",
        "name",
        "type",
        "host",
        "port",
        "region",
        "notes",
        "status",
        "source",
        "family",
        "subscriptionId",
        "createdAt",
        "updatedAt",
    ] {
        out[field] = v[field].clone();
    }
    for field in ["username", "password"] {
        out[field] = json!(if v[field].as_str().is_some_and(|s| !s.is_empty()) {
            "***"
        } else {
            ""
        });
    }
    out["rotatingEgress"] = json!(v["rotatingEgress"] == 1 || v["rotatingEgress"] == true);
    out
}
fn address(v: &Value) -> Option<String> {
    let kind = v["type"].as_str()?;
    let host = v["host"].as_str()?;
    let port = v["port"]
        .as_u64()
        .or_else(|| v["port"].as_str()?.parse().ok())?;
    if !matches!(kind, "http" | "https")
        || !(1..=65535).contains(&port)
        || host.is_empty()
        || !host
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b".-:[]".contains(&c))
    {
        return None;
    }
    let address = format!("{kind}://{host}:{port}");
    reqwest::Url::parse(&address).ok()?;
    Some(address)
}
fn resolve(
    db: &Connection,
    connection: &str,
    provider: &str,
    combo: &str,
    session: Option<&str>,
    advance: bool,
) -> Result<Option<Value>> {
    if db.query_row("SELECT EXISTS(SELECT 1 FROM key_value WHERE namespace='settings' AND key='proxyEnabled' AND value='false') OR EXISTS(SELECT 1 FROM provider_connections WHERE id=? AND proxy_enabled=0)",[connection],|r|r.get::<_,bool>(0))? {return Ok(None)}
    let mut stmt=db.prepare_cached("SELECT p.*,a.scope AS level,a.scope_id FROM proxy_assignments a JOIN proxy_registry p ON p.id=a.proxy_id
      WHERE (scope='account' AND scope_id=?1) OR (scope='provider' AND scope_id=?2)
      OR (scope='combo' AND scope_id IN (?3,(SELECT id FROM combos WHERE name=?3))) OR scope='global'
      ORDER BY CASE scope WHEN 'account' THEN 0 WHEN 'provider' THEN 1 WHEN 'combo' THEN 2 ELSE 3 END, a.position, a.id")?;
    let mut members = Vec::new();
    let mut assigned = false;
    let mut level = String::new();
    for row in stmt.query_map(params![connection, provider, combo], |row| {
        crate::admin::row_value(row, false)
    })? {
        let row = row?;
        assigned = true;
        if !level.is_empty() && row["level"] != level {
            break;
        }
        if matches!(
            row["status"]
                .as_str()
                .unwrap_or_default()
                .to_ascii_lowercase()
                .as_str(),
            "inactive" | "error" | "disabled" | "dead" | "down"
        ) {
            continue;
        }
        if level.is_empty() {
            level = row["level"].as_str().unwrap().to_owned()
        }
        members.push(row);
    }
    if !members.is_empty() {
        let index = rotation::select(db, &members, session, advance)?;
        return Ok(Some(members.swap_remove(index)));
    }
    let settings = dashboard::values(db, "proxyConfig")?;
    for (group, id, level) in [
        ("keys", connection, "account"),
        ("combos", combo, "combo"),
        ("providers", provider, "provider"),
        ("global", "", "global"),
    ] {
        let Some(value) = settings.get(group) else {
            continue;
        };
        let raw = if group == "global" { value } else { &value[id] };
        if raw.is_null() {
            continue;
        }
        let mut proxy =
            legacy(raw.clone()).ok_or_else(|| anyhow::anyhow!("Invalid legacy proxy"))?;
        proxy["level"] = json!(level);
        proxy["scopeId"] = json!(id);
        return Ok(Some(proxy));
    }
    ensure!(!assigned || !advance, "Configured proxy pool unavailable");
    Ok(None)
}
pub async fn client(
    app: &App,
    p: &config::Provider,
    combo: &str,
    key_proxy: Option<String>,
    session: Option<String>,
) -> Result<(reqwest::Client, Option<Value>)> {
    if app.server.is_none() {
        return Ok((app.client.clone(), None));
    }
    // No cursor can advance when neither registry assignments nor legacy
    // settings exist. A single statement checks both in one snapshot.
    if key_proxy.is_none()
        && app
            .store
            .read(|db| {
                Ok(db
                    .prepare_cached(
                        "SELECT NOT EXISTS(SELECT 1 FROM proxy_assignments)
            AND NOT EXISTS(SELECT 1 FROM key_value WHERE namespace='proxyConfig')",
                    )?
                    .query_row([], |row| row.get::<_, bool>(0))?)
            })
            .await?
    {
        return Ok((app.client.clone(), None));
    }
    let id = p.connection.clone().unwrap_or_default();
    let name = p.id.clone();
    let combo = combo.to_owned();
    let Some(mut entry) = app
        .store
        .write(move |db| {
            if let Some(proxy) = key_proxy {
                let entry = rows(
                    db,
                    "SELECT *, 'key' AS level FROM proxy_registry WHERE id=? AND status='active'",
                    [proxy],
                )?
                .pop()
                .ok_or_else(|| anyhow::anyhow!("Configured key proxy unavailable"))?;
                return Ok(Some(entry));
            }
            resolve(db, &id, &name, &combo, session.as_deref(), true)
        })
        .await?
    else {
        return Ok((app.client.clone(), None));
    };
    let url = address(&entry).ok_or_else(|| anyhow::anyhow!("Invalid proxy address"))?;
    let mut proxy = reqwest::Proxy::all(url)?;
    if let Some(user) = entry["username"].as_str().filter(|s| !s.is_empty()) {
        let pw = app
            .shared
            .as_ref()
            .unwrap()
            .decode(entry["password"].as_str().unwrap_or_default().into())?;
        proxy = proxy.basic_auth(user, &pw)
    }
    entry["password"] = Value::Null;
    let client = reqwest::Client::builder()
        .proxy(proxy)
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(Duration::from_secs(120))
        .build()?;
    Ok((client, Some(entry)))
}
pub async fn log(app: &App, entry: Value, provider: &config::Provider, status: u16, ms: u64) {
    let id = provider.connection.clone();
    let name = provider.id.clone();
    if let Err(e)=app.store.run(move|db|{
        db.execute("INSERT INTO proxy_logs(id,timestamp,status,proxy_type,proxy_host,proxy_port,level,level_id,provider,latency_ms,connection_id) VALUES(?,datetime('now'),?,?,?,?,?,?,?,?,?)",
          params![Uuid::new_v4().to_string(),if status<400{"success"}else{"error"},entry["type"].as_str(),entry["host"].as_str(),entry["port"].as_i64(),entry["level"].as_str(),entry["scopeId"].as_str(),name,ms,id])?;
        Ok(())
    }).await{eprintln!("Could not log proxy usage: {e}")}
}
async fn handle(
    State(app): State<App>,
    uri: axum::http::Uri,
    method: Method,
    Query(q): Query<QueryMap>,
    bytes: axum::body::Bytes,
) -> Response {
    let secret = app.shared.clone().unwrap();
    let data: Value = if bytes.is_empty() {
        json!({})
    } else {
        match serde_json::from_slice(&bytes) {
            Ok(v) => v,
            Err(_) => return bad("Invalid JSON"),
        }
    };
    let action = move |db: &Connection| -> Result<Response> {
        let tx = db.unchecked_transaction()?;
        let path = uri.path();
        let paged = |items: Vec<Value>| {
            let total = items.len();
            if !path.starts_with("/api/v1/management/") {
                return json!({"items":items,"total":total});
            }
            let limit = q
                .get("limit")
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(if path.ends_with("/assignments") {
                    100
                } else {
                    50
                })
                .clamp(1, 200);
            let offset = q
                .get("offset")
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or_default();
            let items = items
                .into_iter()
                .skip(offset)
                .take(limit)
                .collect::<Vec<_>>();
            json!({"items":items,"page":{"total":total,"limit":limit,"offset":offset}})
        };
        let mut status = StatusCode::OK;
        let id = q
            .get("id")
            .map(String::as_str)
            .or_else(|| data["id"].as_str());
        let result = if path.ends_with("/health") {
            let hours = q
                .get("hours")
                .and_then(|s| s.parse::<u32>().ok())
                .unwrap_or(24)
                .clamp(1, 720);
            let items = rows(
                &tx,
                "SELECT proxy_type,proxy_host,proxy_port,count(*) total_requests,count(*) FILTER(WHERE status='success') successes,avg(latency_ms) avg_latency_ms FROM proxy_logs WHERE unixepoch(timestamp)>=unixepoch()-?*3600 GROUP BY proxy_host,proxy_port,proxy_type",
                [hours],
            )?;
            json!({"items":items,"total":items.len(),"windowHours":hours})
        } else if path.ends_with("/assignments") || path.ends_with("/bulk-assign") {
            if method == Method::GET {
                if let Some(conn) = q.get("resolveConnectionId") {
                    let provider = tx
                        .query_row(
                            "SELECT provider FROM provider_connections WHERE id=?",
                            [conn],
                            |r| r.get::<_, String>(0),
                        )
                        .unwrap_or_default();
                    let selected = resolve(&tx, conn, &provider, "", None, false)?.map(mask);
                    json!({"level":selected.as_ref().map(|v|&v["level"]),"proxy":selected})
                } else {
                    let items = rows(
                        &tx,
                        "SELECT * FROM proxy_assignments WHERE (?1 IS NULL OR scope=?1) AND (?2 IS NULL OR scope_id=?2) AND (?3 IS NULL OR proxy_id=?3)",
                        params![q.get("scope"), q.get("scopeId"), q.get("proxyId")],
                    )?;
                    paged(items)
                }
            } else {
                let scope = match data["scope"].as_str() {
                    Some("key") => "account",
                    Some(s @ ("global" | "account" | "provider" | "combo")) => s,
                    _ => return Ok(bad("Invalid scope")),
                };
                let proxy = data["proxyId"].as_str();
                if !data["proxyId"].is_null() && proxy.is_none() {
                    return Ok(bad("Invalid proxyId"));
                }
                if let Some(id) = proxy
                    && !tx.query_row(
                        "SELECT EXISTS(SELECT 1 FROM proxy_registry WHERE id=?)",
                        [id],
                        |r| r.get::<_, bool>(0),
                    )?
                {
                    return Ok(admin::missing());
                }
                let ids = if scope == "global" {
                    vec![String::new()]
                } else if path.ends_with("/bulk-assign") {
                    serde_json::from_value::<Vec<String>>(data["scopeIds"].clone())
                        .unwrap_or_default()
                } else {
                    vec![data["scopeId"].as_str().unwrap_or_default().into()]
                };
                if ids.is_empty() || scope != "global" && ids.iter().any(String::is_empty) {
                    return Ok(bad("Missing scope id"));
                }
                for key in &ids {
                    tx.execute(
                        "DELETE FROM proxy_assignments WHERE scope=?1 AND (scope='global' OR coalesce(scope_id,'')=?2)",
                        params![scope, key],
                    )?;
                    let rotation_id = if scope == "global" { "__global__" } else { key };
                    if proxy.is_some() {
                        tx.execute("UPDATE proxy_scope_rotation SET cursor=0,rotated_at=NULL,updated_at=datetime('now') WHERE scope=? AND scope_id=?",params![scope,rotation_id])?;
                    } else {
                        tx.execute(
                            "DELETE FROM proxy_scope_rotation WHERE scope=? AND scope_id=?",
                            params![scope, rotation_id],
                        )?;
                    }
                    if let Some(proxy) = proxy {
                        tx.execute(
                            "INSERT INTO proxy_assignments(proxy_id,scope,scope_id) VALUES(?,?,?)",
                            params![proxy, scope, key],
                        )?;
                    }
                }
                if path.ends_with("/bulk-assign") {
                    json!({"success":true,"scope":scope,"requested":ids.len(),"updated":ids.len(),"failed":[]})
                } else {
                    json!({"success":true,"assignment":data})
                }
            }
        } else if method == Method::GET {
            if let Some(id) = id {
                if q.get("whereUsed").is_some_and(|s| s == "1") {
                    let usage = rows(
                        &tx,
                        "SELECT * FROM proxy_assignments WHERE proxy_id=?",
                        [id],
                    )?;
                    json!({"assignments":usage,"count":usage.len()})
                } else if let Some(v) =
                    rows(&tx, "SELECT * FROM proxy_registry WHERE id=?", [id])?.pop()
                {
                    registry_view(v)
                } else {
                    return Ok(admin::missing());
                }
            } else {
                let items = rows(
                    &tx,
                    "SELECT * FROM proxy_registry ORDER BY created_at DESC",
                    [],
                )?
                .into_iter()
                .map(registry_view)
                .collect::<Vec<_>>();
                let mut page = paged(items);
                if path == "/api/settings/proxies" {
                    // This server supports HTTP(S) proxies and has no relay sidecar.
                    page["socks5Enabled"] = json!(false);
                    page["relayProbeStats"] = json!({"tested":0,"alive":0});
                }
                page
            }
        } else if method == Method::DELETE {
            let Some(id) = id else {
                return Ok(bad("Missing proxy id"));
            };
            if tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM proxy_assignments WHERE proxy_id=?)",
                [id],
                |r| r.get::<_, bool>(0),
            )? {
                return Ok(error(StatusCode::CONFLICT, "Proxy in use"));
            }
            if tx.execute("DELETE FROM proxy_registry WHERE id=?", [id])? == 0 {
                return Ok(admin::missing());
            }
            json!({"success":true})
        } else {
            let mut v = if method == Method::POST {
                status = StatusCode::CREATED;
                json!({"id":Uuid::new_v4().to_string(),"type":"http","status":"active"})
            } else if let Some(v) =
                rows(&tx, "SELECT * FROM proxy_registry WHERE id=?", [id])?.pop()
            {
                v
            } else {
                return Ok(admin::missing());
            };
            for key in [
                "host", "port", "type", "name", "username", "region", "notes", "status",
            ] {
                if let Some(x) = data.get(key) {
                    v[key] = x.clone()
                }
            }
            if let Some(pw) = data["password"].as_str().filter(|s| *s != "***") {
                v["password"] = secret.encode(pw)?.into();
            }
            if let Some(port) = v["port"].as_str().and_then(|p| p.parse::<u16>().ok()) {
                v["port"] = port.into()
            }
            if address(&v).is_none()
                || !v["name"].as_str().is_some_and(|s| !s.trim().is_empty())
                || !matches!(
                    v["status"].as_str(),
                    Some("active" | "disabled" | "inactive")
                )
            {
                return Ok(bad("Invalid HTTP(S) proxy"));
            }
            tx.execute("INSERT INTO proxy_registry(id,name,type,host,port,username,password,region,notes,status) VALUES(?,?,?,?,?,?,?,?,?,?) ON CONFLICT(id) DO UPDATE SET name=excluded.name,type=excluded.type,host=excluded.host,port=excluded.port,username=excluded.username,password=excluded.password,region=excluded.region,notes=excluded.notes,status=excluded.status,updated_at=datetime('now')",params![v["id"].as_str(),v["name"].as_str(),v["type"].as_str(),v["host"].as_str(),v["port"].as_i64(),v["username"].as_str(),v["password"].as_str(),v["region"].as_str(),v["notes"].as_str(),v["status"].as_str()])?;
            if let Some(rotating) = data.get("rotatingEgress") {
                let Some(enabled) = rotating.as_bool() else {
                    return Ok(bad("Invalid rotatingEgress"));
                };
                tx.execute(
                    "UPDATE proxy_registry SET rotating_egress=? WHERE id=?",
                    params![enabled, v["id"].as_str()],
                )?;
            }
            let stored = tx.query_row(
                "SELECT * FROM proxy_registry WHERE id=?",
                [v["id"].as_str()],
                |r| admin::row_value(r, false),
            )?;
            registry_view(stored)
        };
        tx.commit()?;
        Ok((status, Json(result)).into_response())
    };
    app.store.run(action).await.unwrap_or_else(internal)
}

fn legacy(mut value: Value) -> Option<Value> {
    if let Some(raw) = value.as_str() {
        let url = reqwest::Url::parse(raw).ok()?;
        value = json!({"type":url.scheme(),"host":url.host_str()?,"port":url.port_or_known_default()?,"username":url.username(),"password":url.password()});
    }
    if !value.is_object() {
        return None;
    }
    if value["type"].is_null() {
        value["type"] = json!("http")
    }
    if let Some(port) = value["port"].as_str() {
        value["port"] = port.parse::<u16>().ok()?.into()
    }
    address(&value)?;
    Some(value)
}
pub fn redact_legacy(view: &mut Value) {
    let redact = |v: &mut Value| *v = legacy(v.take()).map(mask).unwrap_or_default();
    redact(&mut view["global"]);
    for key in ["providers", "combos", "keys"] {
        if let Some(group) = view[key].as_object_mut() {
            for entry in group.values_mut() {
                redact(entry)
            }
        }
    }
}
async fn migrate(State(app): State<App>, Json(data): Json<Value>) -> Response {
    if !data.is_object() || data.get("force").is_some_and(|v| !v.is_boolean()) {
        return bad("Invalid migration options");
    }
    let secret = app.shared.clone().unwrap();
    app.store.run(move|db|{
        let tx=db.unchecked_transaction()?;
        if data["force"]!=true && tx.query_row("SELECT EXISTS(SELECT 1 FROM proxy_registry)",[],|r|r.get::<_,bool>(0))?{
            return Ok(Json(json!({"migrated":0,"skipped":true,"reason":"registry_not_empty"})).into_response())
        }
        let old=dashboard::values(&tx,"proxyConfig")?;
        let mut entries=vec![];
        if let Some(global)=old.get("global"){entries.push(("global","",global))}
        for (key,scope) in [("providers","provider"),("combos","combo"),("keys","account")]{
            if let Some(group)=old.get(key).and_then(Value::as_object){
                entries.extend(group.iter().map(|(id,v)|(scope,id.as_str(),v)));
            }
        }
        let mut migrated=0;
        for (scope,key,raw) in entries{
            let Some(entry)=legacy(raw.clone()) else{continue};
            let id=Uuid::new_v4().to_string();
            let password=entry["password"].as_str().filter(|s|!s.is_empty()).map(|s|secret.encode(&secret.decode(s.into())?)).transpose()?;
            tx.execute("INSERT INTO proxy_registry(id,name,type,host,port,username,password,status) VALUES(?,?,?,?,?,?,?,'active')",params![id,format!("Legacy {scope} proxy {key}").trim(),entry["type"].as_str(),entry["host"].as_str(),entry["port"].as_u64(),entry["username"].as_str(),password])?;
            tx.execute("DELETE FROM proxy_assignments WHERE scope=? AND coalesce(scope_id,'')=?",params![scope,key])?;
            tx.execute("INSERT INTO proxy_assignments(proxy_id,scope,scope_id) VALUES(?,?,?)",params![id,scope,key])?;
            migrated+=1;
        }
        tx.commit()?;
        Ok(Json(json!({"migrated":migrated,"skipped":false})).into_response())
    }).await.unwrap_or_else(internal)
}

async fn echo(
    client: &reqwest::Client,
    target: impl AsRef<str>,
    seconds: u64,
) -> Result<std::net::IpAddr> {
    let target = reqwest::Url::parse(target.as_ref())?;
    ensure!(
        matches!(target.scheme(), "https" | "http")
            && target.username().is_empty()
            && target.password().is_none(),
        "Invalid echo target"
    );
    let mut r = client
        .get(target)
        .timeout(Duration::from_secs(seconds))
        .send()
        .await?
        .error_for_status()?;
    let mut body = vec![];
    while let Some(chunk) = r.chunk().await? {
        ensure!(body.len() + chunk.len() <= 1024, "Invalid IP response");
        body.extend_from_slice(&chunk);
    }
    let text = std::str::from_utf8(&body)?.trim();
    let parsed = serde_json::from_str::<Value>(text).unwrap_or_default();
    Ok(parsed["ip"]
        .as_str()
        .or_else(|| parsed.as_str())
        .unwrap_or(text)
        .trim()
        .parse()?)
}
pub(crate) async fn test_proxy(State(app): State<App>, Json(data): Json<Value>) -> Response {
    // Always use the stored endpoint with stored credentials.
    let proxy = if let Some(id) = data["proxyId"].as_str().filter(|s| !s.is_empty()) {
        let id = id.to_owned();
        match app
            .store
            .run(move |db| Ok(rows(db, "SELECT * FROM proxy_registry WHERE id=?", [id])?.pop()))
            .await
        {
            Ok(Some(v)) => v,
            Ok(None) => return admin::missing(),
            Err(e) => return internal(e),
        }
    } else {
        if data.get("proxy").is_none() {
            return (StatusCode::BAD_REQUEST,Json(json!({"error":{"message":"Invalid request","type":"invalid_request","details":[{"field":"proxy","message":"Invalid input: expected object, received undefined"}]},"requestId":uuid::Uuid::new_v4().to_string()}))).into_response();
        }
        let Some(p) = legacy(data["proxy"].clone()) else {
            return bad("Invalid proxy");
        };
        p
    };
    let Some(url) = address(&proxy) else {
        return bad("Invalid HTTP(S) proxy");
    };
    let Ok(mut route) = reqwest::Proxy::all(&url) else {
        return bad("Invalid address");
    };
    if let Some(user) = proxy["username"].as_str().filter(|s| !s.is_empty()) {
        let raw = proxy["password"].as_str().unwrap_or_default();
        let pw = if data["proxyId"].as_str().is_some_and(|s| !s.is_empty()) {
            match app.shared.as_ref().unwrap().decode(raw.into()) {
                Ok(v) => v,
                Err(e) => return internal(e),
            }
        } else {
            raw.into()
        };
        route = route.basic_auth(user, &pw);
    }
    let now = std::time::Instant::now();
    let check = async {
        let client = reqwest::Client::builder()
            .proxy(route)
            .timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        let configured = env::var("OMNIROUTE_PROXY_ECHO_URL").ok();
        if let Some(target) = configured
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            return echo(&client, target, 10).await;
        }
        match echo(
            &client,
            crate::endpoint("https://api64.ipify.org?format=json"),
            5,
        )
        .await
        {
            Ok(ip) => Ok(ip),
            Err(_) => {
                echo(
                    &client,
                    crate::endpoint("https://api4.ipify.org?format=json"),
                    5,
                )
                .await
            }
        }
    }
    .await;
    let mut result = json!({"success":check.is_ok(),"proxyUrl":url,"latencyMs":now.elapsed().as_millis() as u64});
    match check {
        Ok(ip) => result["publicIp"] = json!(ip),
        Err(_) => result["error"] = json!("Proxy connection failed"),
    }
    Json(result).into_response()
}

pub fn update_legacy(
    view: &mut Value,
    secrets: &Secrets,
    method: Method,
    q: &QueryMap,
    mut data: BTreeMap<String, Value>,
) -> Result<()> {
    if method == Method::DELETE || data.contains_key("level") {
        let level = if method == Method::DELETE {
            q.get("level").map(String::as_str)
        } else {
            data.get("level").and_then(Value::as_str)
        };
        let group = match level {
            Some("global") => "global",
            Some("key") => "keys",
            Some("provider") => "providers",
            Some("combo") => "combos",
            _ => anyhow::bail!("Invalid proxy level"),
        };
        let value = if method == Method::DELETE {
            Value::Null
        } else {
            data.remove("proxy")
                .ok_or_else(|| anyhow::anyhow!("Missing proxy"))?
        };
        let changes = if group == "global" {
            value
        } else {
            let id = if method == Method::DELETE {
                q.get("id").map(String::as_str)
            } else {
                data.get("id").and_then(Value::as_str)
            };
            let Some(id) = id.filter(|v| !v.is_empty()) else {
                anyhow::bail!("Missing proxy id")
            };
            json!({(id):value})
        };
        data = BTreeMap::from([(group.into(), changes)]);
    }
    let apply = |new: Value, old: &Value| -> Result<Value> {
        if new.is_null() {
            return Ok(new);
        }
        ensure!(new.is_object(), "Invalid proxy");
        let mut entry = legacy(new).ok_or_else(|| anyhow::anyhow!("Invalid proxy address"))?;
        if let Some(pw) = entry["password"].as_str() {
            entry["password"] = if pw == "***" {
                ensure!(
                    old["host"] == entry["host"]
                        && old["port"] == entry["port"]
                        && old["username"] == entry["username"]
                        && old["type"] == entry["type"],
                    "Enter the password for the new proxy"
                );
                old["password"].clone()
            } else if !pw.is_empty() {
                json!(secrets.encode(pw)?)
            } else {
                json!("")
            };
        } else {
            ensure!(entry["password"].is_null(), "Invalid password")
        }
        Ok(entry)
    };
    for (name, changes) in data {
        if name == "global" {
            view["global"] = apply(changes, &view["global"])?;
            continue;
        }
        ensure!(
            matches!(name.as_str(), "keys" | "combos" | "providers"),
            "Unknown proxy group"
        );
        let Value::Object(map) = changes else {
            anyhow::bail!("Invalid proxy map")
        };
        let Some(target) = view[name].as_object_mut() else {
            anyhow::bail!("Invalid saved proxy map")
        };
        for (id, v) in map {
            if v.is_null() {
                target.remove(&id);
            } else {
                let new = apply(v, target.get(&id).unwrap_or(&Value::Null))?;
                target.insert(id, new);
            }
        }
    }
    Ok(())
}
