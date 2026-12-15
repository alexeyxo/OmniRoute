use super::*;
use crate::dashboard::Secrets;
use axum::http::Method;
use rusqlite::{Connection, OptionalExtension, params};
use uuid::Uuid;

// The dashboard validates provider-specific options before handing off. Only these
// public fields can be updated. OAuth credentials are owned by the refresh flow.
const FIELDS: &[(&str, &str)] = &[
    ("name", "name"),
    ("maxConcurrent", "max_concurrent"),
    ("rateLimitOverrides", "rate_limit_overrides_json"),
    ("priority", "priority"),
    ("globalPriority", "global_priority"),
    ("defaultModel", "default_model"),
    ("isActive", "is_active"),
    ("proxyEnabled", "proxy_enabled"),
    ("perKeyProxyEnabled", "per_key_proxy_enabled"),
    ("apiKey", "api_key"),
    ("testStatus", "test_status"),
    ("lastError", "last_error"),
    ("lastErrorAt", "last_error_at"),
    ("lastErrorType", "last_error_type"),
    ("lastErrorSource", "last_error_source"),
    ("errorCode", "error_code"),
    ("rateLimitedUntil", "rate_limited_until"),
    ("lastTested", "last_tested"),
    ("healthCheckInterval", "health_check_interval"),
    ("providerSpecificData", "provider_specific_data"),
];

pub async fn write(
    State(app): State<App>,
    method: Method,
    uri: axum::http::Uri,
    body: axum::body::Bytes,
) -> Response {
    let Some(secrets) = app.shared.clone() else {
        return unsupported();
    };
    let id = uri.path().strip_prefix("/api/providers/").map(String::from);
    let mut patch = if method == Method::DELETE {
        json!({})
    } else {
        match serde_json::from_slice::<Value>(&body) {
            Ok(value) if value.is_object() => value,
            _ => return bad("Invalid provider data"),
        }
    };
    if let Err(message) = pace::admission::validate(&mut patch) {
        return bad(message);
    }
    let native = app.server.is_some();
    app.store
        .run(move |db| change(db, &secrets, id, method, patch, native))
        .await
        .unwrap_or_else(internal)
}

fn change(
    db: &Connection,
    secrets: &Secrets,
    id: Option<String>,
    method: Method,
    patch: Value,
    native: bool,
) -> Result<Response> {
    let tx = db.unchecked_transaction()?;
    let now: String = tx.query_row("SELECT strftime('%Y-%m-%dT%H:%M:%fZ','now')", [], |r| {
        r.get(0)
    })?;
    let (id, provider) = if let Some(id) = id {
        let Some((provider, auth)) = tx
            .query_row(
                "SELECT provider,auth_type FROM provider_connections WHERE id=?",
                [&id],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()?
        else {
            return Ok(admin::missing());
        };
        // Let Next.js perform its account-specific cleanup when running the bridge.
        if (!native && method == Method::DELETE && provider == "gemini")
            || (auth != "apikey" && (!native || auth != "oauth" || patch.get("apiKey").is_some()))
        {
            return Ok(unsupported());
        }
        (id, provider)
    } else {
        let Some(provider) = patch["provider"].as_str().filter(|s| !s.is_empty()) else {
            return Ok(bad("Missing provider"));
        };
        let Some(name) = patch["name"].as_str().filter(|s| !s.is_empty()) else {
            return Ok(bad("Missing connection name"));
        };
        if !patch["apiKey"].as_str().is_some_and(|s| !s.is_empty()) {
            return Ok(bad("Missing API key"));
        }
        let existing=tx.query_row("SELECT id FROM provider_connections WHERE provider=? AND name=? AND auth_type='apikey'",[provider,name],|r|r.get::<_,String>(0)).optional()?;
        let id = if let Some(id) = existing {
            id
        } else {
            let id = Uuid::new_v4().to_string();
            tx.execute("INSERT INTO provider_connections(id,provider,auth_type,name,created_at,updated_at,priority) VALUES(?1,?2,'apikey',?3,?4,?5,(SELECT coalesce(max(priority),0)+1 FROM provider_connections WHERE provider=?2))",params![id,provider,name,now,now])?;
            id
        };
        (id, provider.to_owned())
    };
    if method == Method::DELETE {
        tx.execute("DELETE FROM provider_connections WHERE id=?", [&id])?;
    } else {
        if native && let Some(thresholds) = patch.get("quotaWindowThresholds") {
            let existing: Option<String> = tx.query_row(
                "SELECT quota_window_thresholds_json FROM provider_connections WHERE id=?",
                [&id],
                |r| r.get(0),
            )?;
            let mut merged = existing
                .and_then(|v| serde_json::from_str::<serde_json::Map<String, Value>>(&v).ok())
                .unwrap_or_default();
            match thresholds {
                Value::Null => merged.clear(),
                Value::Object(fields) => {
                    for (name, value) in fields {
                        if !(1..=64).contains(&name.encode_utf16().count()) {
                            return Ok(bad("Invalid quota window name"));
                        }
                        if value.is_null() {
                            merged.remove(name);
                            continue;
                        }
                        let Some(n) = value
                            .as_f64()
                            .or_else(|| value.as_str()?.trim().parse().ok())
                            .filter(|n| (0.0..=100.).contains(n) && n.fract() == 0.)
                        else {
                            return Ok(bad("Invalid quota window threshold"));
                        };
                        merged.insert(name.clone(), json!(n as u8));
                    }
                }
                _ => return Ok(bad("Invalid quota window thresholds")),
            }
            let saved = (!merged.is_empty()).then(|| Value::Object(merged).to_string());
            tx.execute("UPDATE provider_connections SET quota_window_thresholds_json=?,updated_at=? WHERE id=?",params![saved,now,id])?;
        }
        for &(name, column) in FIELDS {
            let Some(value) = patch.get(name) else {
                continue;
            };
            if matches!(name, "proxyEnabled" | "perKeyProxyEnabled") && !value.is_boolean() {
                return Ok(bad("Expected a boolean proxy setting"));
            }
            let sql_value = match (name, value) {
                ("apiKey", Value::String(key)) => {
                    rusqlite::types::Value::Text(secrets.encode(key)?)
                }
                (_, Value::Null) => rusqlite::types::Value::Null,
                (_, Value::Bool(flag)) => rusqlite::types::Value::Integer(i64::from(*flag)),
                (_, Value::Number(n)) if n.is_i64() => {
                    rusqlite::types::Value::Integer(n.as_i64().unwrap())
                }
                (_, Value::String(s)) => rusqlite::types::Value::Text(s.clone()),
                ("providerSpecificData" | "rateLimitOverrides", Value::Object(_)) => {
                    rusqlite::types::Value::Text(value.to_string())
                }
                _ => return Ok(bad("Invalid provider field")),
            };
            tx.execute(
                &format!("UPDATE provider_connections SET {column}=?,updated_at=? WHERE id=?"),
                params![sql_value, now, id],
            )?;
        }
    }
    if patch.get("priority").is_some() || method == Method::DELETE {
        tx.execute("WITH ordered AS MATERIALIZED (SELECT id, ROW_NUMBER() OVER(ORDER BY priority,updated_at DESC) n FROM provider_connections WHERE provider=?1)
        UPDATE provider_connections SET priority=(SELECT n FROM ordered WHERE ordered.id=provider_connections.id) WHERE provider=?1",[provider])?;
    }
    let response = if method == Method::DELETE {
        Json(json!({"message":"Connection deleted successfully"})).into_response()
    } else {
        let info = tx.query_row("SELECT * FROM provider_connections WHERE id=?", [id], |r| {
            admin::row_value(r, false)
        })?;
        let status = if method == Method::POST {
            StatusCode::CREATED
        } else {
            StatusCode::OK
        };
        (status, Json(json!({"connection":info}))).into_response()
    };
    tx.commit()?;
    Ok(response)
}

pub async fn node(
    State(app): State<App>,
    method: Method,
    uri: axum::http::Uri,
    body: axum::body::Bytes,
) -> Response {
    if app.shared.is_none() {
        return unsupported();
    }
    let mut data = if method == Method::DELETE {
        Value::Null
    } else {
        match serde_json::from_slice::<Value>(&body) {
            Ok(value) if value.is_object() => value,
            _ => return bad("Invalid provider node"),
        }
    };
    if app.server.is_some() && method == Method::POST {
        let kind = data["type"]
            .as_str()
            .unwrap_or("openai-compatible")
            .to_owned();
        let api = data["apiType"].as_str().unwrap_or("chat").to_owned();
        let stem = match kind.as_str() {
            "openai-compatible" if matches!(api.as_str(), "chat" | "responses") => {
                format!("{kind}-{api}")
            }
            "anthropic-compatible" => kind.clone(),
            _ => return bad("Invalid provider type"),
        };
        data["id"] = format!("{stem}-{}", Uuid::new_v4()).into();
        data["type"] = kind.into();
        data["apiType"] = api.into();
    }
    let id = uri
        .path()
        .strip_prefix("/api/provider-nodes/")
        .or_else(|| data["id"].as_str())
        .unwrap_or_default()
        .to_string();
    if !config::valid_name(&id) {
        return bad("Invalid provider node ID");
    }
    let handle = move |db: &rusqlite::Connection| -> Result<Response> {
        let tx = db.unchecked_transaction()?;
        if method == Method::DELETE {
            if tx.execute("DELETE FROM provider_nodes WHERE id=?", [&id])? == 0 {
                return Ok(admin::missing());
            }
            tx.execute("DELETE FROM provider_connections WHERE provider=?", [&id])?;
            tx.commit()?;
            return Ok(Json(json!({"success":true})).into_response());
        }
        let now: String = tx.query_row("SELECT strftime('%Y-%m-%dT%H:%M:%fZ','now')", [], |r| {
            r.get(0)
        })?;
        let name = data["name"].as_str();
        let prefix = data["prefix"].as_str();
        let base = data["baseUrl"].as_str();
        if !name.is_some_and(|s| !s.trim().is_empty())
            || !prefix.is_some_and(config::valid_name)
            || !base.is_some_and(|url| {
                reqwest::Url::parse(url).is_ok_and(|url| {
                    matches!(url.scheme(), "http" | "https")
                        && url.username().is_empty()
                        && url.password().is_none()
                })
            })
        {
            return Ok(bad("Missing name, prefix or HTTP(S) base URL"));
        }
        let api = data["apiType"].as_str();
        let chat = data["chatPath"].as_str();
        let models = data["modelsPath"].as_str();
        if [models, chat]
            .into_iter()
            .flatten()
            .any(|path| !path.is_empty() && !config::valid_path(path))
        {
            return Ok(bad("Use path segments without query parameters"));
        }
        if tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM provider_nodes WHERE prefix=? AND id<>?)",
            params![prefix, id],
            |r| r.get::<_, bool>(0),
        )? {
            return Ok(bad("Duplicate provider prefix"));
        }
        let status = if method == Method::POST {
            tx.execute("INSERT INTO provider_nodes(id,type,name,prefix,api_type,base_url,chat_path,models_path,created_at,updated_at) VALUES(?,?,?,?,?,?,?,?,?,?)",
              params![id,data["type"].as_str(),name,prefix,api,base,chat,models,now,now])?;
            StatusCode::CREATED
        } else {
            if tx.execute("UPDATE provider_nodes SET name=?,prefix=?,api_type=?,base_url=?,chat_path=?,models_path=?,updated_at=? WHERE id=?",params![name,prefix,api,base,chat,models,now,id])?==0{return Ok(admin::missing())}
            let details = json!({"prefix":prefix,"baseUrl":base,"nodeName":name,"chatPath":chat,"modelsPath":models,"apiType":api});
            tx.execute("UPDATE provider_connections SET provider_specific_data=json_patch(COALESCE(provider_specific_data,'{}'),?),updated_at=? WHERE provider=?",params![details.to_string(),now,id])?;
            StatusCode::OK
        };
        let node = tx.query_row("SELECT * FROM provider_nodes WHERE id=?", [id], |r| {
            admin::row_value(r, false)
        })?;
        tx.commit()?;
        Ok((status, Json(json!({"node":node}))).into_response())
    };
    app.store.run(handle).await.unwrap_or_else(internal)
}
