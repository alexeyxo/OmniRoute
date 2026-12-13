// Read models for the web dashboard. Only normal management sessions reach these handlers.
use super::*;
use axum::http::HeaderMap;
// SQL NULL is meaningful here, including an account whose connection was deleted.
fn rows(db: &Connection, sql: &str, params: impl rusqlite::Params) -> Result<Vec<Value>> {
    Ok(db
        .prepare(sql)?
        .query_map(params, |row| admin::row_value(row, true))?
        .collect::<rusqlite::Result<_>>()?)
}
use rusqlite::Connection;
use std::collections::HashSet;

pub fn routes() -> Router<App> {
    Router::new()
        .route("/api/auth/csrf", get(auth::csrf))
        .route("/api/network/info", get(network))
        .route("/api/cli-tools/keys", get(client_keys))
        .route("/api/usage/call-logs/filters", get(filters))
}

async fn network(State(app): State<App>) -> Response {
    let port = app.server.as_ref().unwrap().port;
    let mut lan = Vec::new();
    let mut tailscale = None;
    let interfaces = match tokio::task::spawn_blocking(if_addrs::get_if_addrs).await {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => return internal(e.into()),
        Err(e) => return internal(e.into()),
    };
    for interface in interfaces {
        let std::net::IpAddr::V4(ip) = interface.ip() else {
            continue;
        };
        if ip.is_loopback() {
            continue;
        }
        let url = format!("http://{ip}:{port}/v1");
        if interface.name.to_lowercase().starts_with("tailscale") || ip.octets()[0] == 100 {
            tailscale = Some(url);
        } else {
            lan.push(url);
        }
    }
    Json(json!({"localUrl":format!("http://localhost:{port}/v1"),"lanUrls":lan,"tailscaleIpUrl":tailscale})).into_response()
}

async fn client_keys(State(app): State<App>, headers: HeaderMap) -> Response {
    // Preserve the native key reveal opt-in. A client API key is never an operator session.
    let secrets = app.shared.clone().unwrap();
    let reveal = auth::valid(&app, &headers)
        && env::var("ALLOW_API_KEY_REVEAL").as_deref() == Ok("true")
        && !["authorization", "x-api-key", "x-goog-api-key"]
            .iter()
            .any(|h| headers.contains_key(*h));
    app.store
        .run(move |db| {
            let keys = db
                .prepare("SELECT * FROM api_keys WHERE source IS NOT 'system' ORDER BY created_at")?
                .query_map([], |row| {
                    let mut key = keys::row(row)?;
                    if reveal && let Ok(token) = secrets.decode(row.get("key")?) {
                        key["rawKey"] = Value::String(token);
                    }
                    Ok(key)
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(Json(json!({"keys":keys,"total":keys.len()})).into_response())
        })
        .await
        .unwrap_or_else(internal)
}

fn distinct(rows: &[Value], field: &str) -> Vec<String> {
    let mut strings: Vec<_> = rows
        .iter()
        .filter_map(|v| v[field].as_str())
        .filter(|s| !s.is_empty() && *s != "-")
        .map(str::to_owned)
        .collect();
    strings.sort_unstable_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
    strings.dedup();
    strings
}

fn log_options(db: &Connection) -> Result<Value> {
    let tx = db.unchecked_transaction()?;
    let providers = rows(&tx, "SELECT DISTINCT provider AS value FROM call_logs", [])?;
    let models = rows(
        &tx,
        "SELECT model AS value FROM call_logs UNION SELECT requested_model FROM call_logs",
        [],
    )?;
    let logged = rows(
        &tx,
        "SELECT DISTINCT NULLIF(cl.connection_id,'') AS id,cl.provider AS provider,
        COALESCE(NULLIF(pc.name,''),NULLIF(pc.email,''),cl.account) AS name FROM call_logs cl
        LEFT JOIN provider_connections pc ON pc.id=cl.connection_id ORDER BY id,cl.provider,name",
        [],
    )?;
    let accounts = distinct(&logged, "name");
    let mut connections = rows(
        &tx,
        "SELECT id,provider,COALESCE(NULLIF(name,''),NULLIF(email,''),id) AS name FROM provider_connections WHERE is_active=1 ORDER BY id",
        [],
    )?;
    let key = |a: &Value| (a["id"].clone(), a["provider"].clone());
    let configured: HashSet<_> = connections.iter().map(key).collect();
    connections.extend(logged.into_iter().filter(|row| {
        if row["id"].is_null() {
            row["name"]
                .as_str()
                .is_some_and(|s| !s.is_empty() && s != "-")
        } else {
            !configured.contains(&key(row))
        }
    }));
    let keys=rows(&tx,"SELECT DISTINCT NULLIF(api_key_id,'') AS id, NULLIF(api_key_name,'') AS name FROM call_logs
        WHERE NULLIF(api_key_id,'') IS NOT NULL OR NULLIF(api_key_name,'') IS NOT NULL ORDER BY id,name",[])?;
    let current = rows(
        &tx,
        "SELECT id,NULLIF(name,'') AS name FROM api_keys WHERE id<>'' ORDER BY created_at",
        [],
    )?;
    tx.commit()?;
    Ok(
        json!({"providers":distinct(&providers,"value"),"models":distinct(&models,"value"),"accounts":accounts,
        "accountConnections":connections,"apiKeys":keys,"configuredKeys":current}),
    )
}

async fn filters(State(app): State<App>) -> Response {
    app.store
        .run(log_options)
        .await
        .map(|v| Json(v).into_response())
        .unwrap_or_else(internal)
}
