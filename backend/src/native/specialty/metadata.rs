use super::*;
use axum::{body::Bytes, extract::Path};

pub(super) fn routes() -> Router<App> {
    Router::new()
        .route("/api/v1/ws", get(handshake))
        .route("/v1/ws", get(handshake))
        .route("/api/vnc-session", get(catalogue))
        .route(
            "/api/providers/{id}/interception-rules",
            get(rules).put(rules).delete(rules),
        )
}

async fn catalogue() -> Response {
    let providers: Value =
        serde_json::from_str(include_str!("../../../schema/vnc-providers.json")).unwrap();
    // Browser sessions are process-local. The native service has no browser worker.
    Json(json!({"providers":providers,"sessions":[]})).into_response()
}

fn kind(v: &Value) -> &'static str {
    match v {
        Value::String(_) => "string",
        Value::Number(_) => "number",
        Value::Bool(_) => "boolean",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
        Value::Null => "null",
    }
}

fn rule(v: &Value, prefix: &str, errors: &mut Vec<Value>) -> Value {
    let mut out = json!({});
    let mut issue = |field: &str, message: String| {
        errors.push(
            json!({"field":format!("{prefix}{field}").trim_end_matches('.'),"message":message}),
        )
    };
    if !v.is_object() {
        issue(
            "",
            format!("Invalid input: expected object, received {}", kind(v)),
        );
        return out;
    }
    for key in ["interceptSearch", "interceptFetch"] {
        if let Some(flag) = v.get(key) {
            if flag.is_boolean() {
                out[key] = flag.clone()
            } else {
                issue(
                    key,
                    format!("Invalid input: expected boolean, received {}", kind(flag)),
                )
            }
        }
    }
    if let Some(backend) = v.get("fetchBackend") {
        if matches!(backend.as_str(), Some("firecrawl" | "jina" | "tavily")) {
            out["fetchBackend"] = backend.clone()
        } else {
            issue(
                "fetchBackend",
                r#"Invalid option: expected one of "firecrawl"|"jina"|"tavily""#.into(),
            )
        }
    }
    if let Some(proxy) = v.get("fetchProxyUrl") {
        let value = string(proxy);
        if !proxy.is_string() {
            issue(
                "fetchProxyUrl",
                format!("Invalid input: expected string, received {}", kind(proxy)),
            )
        } else if url::Url::parse(value).is_err() {
            issue("fetchProxyUrl", "Invalid URL".into())
        } else if value.encode_utf16().count() > 2000 {
            issue(
                "fetchProxyUrl",
                "Too big: expected string to have <=2000 characters".into(),
            )
        } else {
            out["fetchProxyUrl"] = json!(value)
        }
    }
    if prefix.is_empty()
        && let Some(models) = v.get("models")
    {
        if let Some(map) = models.as_object() {
            for (key, row) in map {
                let name = key.trim();
                if !(1..=200).contains(&name.encode_utf16().count()) {
                    errors.push(
                        json!({"field":format!("models.{key}"),"message":"Invalid key in record"}),
                    );
                    continue;
                }
                let model = rule(row, &format!("models.{key}."), errors);
                if model != json!({}) {
                    out["models"][name] = model
                }
            }
        } else {
            issue(
                "models",
                format!("Invalid input: expected record, received {}", kind(models)),
            )
        }
    }
    out
}

async fn rules(State(app): State<App>, Path(id): Path<String>, m: Method, b: Bytes) -> Response {
    let mut value = Value::Null;
    if m == Method::PUT {
        let Ok(input) = serde_json::from_slice(&b) else {
            return (
                StatusCode::BAD_REQUEST,
                Json(relay::error_body(400, "Invalid JSON body")),
            )
                .into_response();
        };
        let mut errors = vec![];
        value = rule(&input, "", &mut errors);
        if !errors.is_empty() {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error":{"message":"Invalid request","details":errors}})),
            )
                .into_response();
        }
    }
    app.store
        .run(move |db| {
            let ns = "interception_rules";
            if m == Method::GET || m == Method::HEAD {
                let stored = panel::getv(db, ns, &id)?;
                return Ok(Json(rule(&stored, "", &mut vec![])).into_response());
            }
            if !id.trim().is_empty() {
                panel::put(db, ns, id.trim(), &value)?;
            }
            Ok(Json(json!({"success":true})).into_response())
        })
        .await
        .unwrap_or_else(internal)
}

fn protocol() -> Value {
    let public = ["LIVE_WS_PUBLIC_URL", "NEXT_PUBLIC_LIVE_WS_PUBLIC_URL"]
        .into_iter()
        .filter_map(|name| env::var(name).ok())
        .map(|s| s.trim().to_owned())
        .find(|s| s.starts_with("ws://") || s.starts_with("wss://"));
    let path = public
        .as_deref()
        .and_then(|s| url::Url::parse(s).ok())
        .map(|u| u.path().to_owned())
        .filter(|p| p.len() > 1)
        .unwrap_or("/live-ws".into());
    let port = env::var("LIVE_WS_PORT")
        .ok()
        .and_then(|p| p.parse::<u16>().ok())
        .unwrap_or(20132);
    json!({"request":{"type":"request","id":"req-1","payload":{"model":"openai/gpt-4.1-mini","messages":[]}},"cancel":{"type":"cancel","id":"req-1"},"live":{"port":port,"path":path,"publicUrl":public,"protocol":"json","channels":["requests","combo","credentials"],"auth":"dashboard-session | api-key:manage","heartbeatMs":15000}})
}

fn reply(status: u16, v: Value) -> Response {
    (
        StatusCode::from_u16(status).unwrap(),
        CORS,
        [(header::CACHE_CONTROL, "no-store")],
        Json(v),
    )
        .into_response()
}

fn allowed(h: &HeaderMap) -> bool {
    let Some(origin) = h.get(header::ORIGIN) else {
        return true;
    };
    if env::var("CORS_ORIGIN").is_ok_and(|s| s.as_bytes() == origin.as_bytes()) {
        return true;
    }
    let raw = h
        .get("x-omniroute-ws-handshake")
        .and_then(|v| serde_json::from_slice::<Value>(v.as_bytes()).ok())
        .unwrap_or_default();
    let Some(host) = raw["host"].as_str() else {
        return false;
    };
    let scheme = if env::var("OMNIROUTE_INTERNAL_SCHEME").as_deref() == Ok("https") {
        "https"
    } else {
        "http"
    };
    origin.as_bytes() == format!("{scheme}://{host}").as_bytes()
}

async fn handshake(State(app): State<App>, Query(q): Query<QueryMap>, h: HeaderMap) -> Response {
    let token = h
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split_once(' '))
        .filter(|(k, _)| k.eq_ignore_ascii_case("bearer"))
        .map(|(_, v)| v.trim())
        .filter(|v| !v.is_empty())
        .or_else(|| {
            ["api_key", "token", "access_token"]
                .iter()
                .filter_map(|k| q.get(*k))
                .map(|v| v.trim())
                .find(|v| !v.is_empty())
        })
        .map(str::to_owned);
    let supplied = token.is_some();
    let bridge = h.contains_key("x-omniroute-ws-handshake");
    let result = app
        .store
        .run(move |db| {
            let ws = panel::getv(db, "settings", "wsAuth")? == true;
            let required = ws || bridge && flags::require_key(db)?;
            let api = if let Some(key) = token {
                keys::authorize(db, key, None, false)?.is_ok()
            } else {
                false
            };
            Ok((ws, required, api))
        })
        .await;
    let (ws, required, api) = match result {
        Ok(v) => v,
        Err(e) => return internal(e),
    };
    let path = "/v1/ws";
    let protocol = protocol();
    if !q.get("handshake").is_some_and(|s| s == "1") {
        let mut res = reply(
            426,
            json!({"error":{"message":"Upgrade Required","type":"invalid_request","code":"upgrade_required"},"path":path,"wsAuth":ws,"protocol":protocol}),
        );
        res.headers_mut()
            .insert(header::UPGRADE, HeaderValue::from_static("websocket"));
        return res;
    }
    let auth_type = if api {
        "api_key"
    } else if !required {
        "none"
    } else if auth::valid(&app, &h) {
        "session"
    } else {
        let (status, message, code) = if supplied {
            (403, "Invalid WebSocket credential", "ws_auth_invalid")
        } else {
            (401, "WebSocket auth required", "ws_auth_required")
        };
        return reply(
            status,
            json!({"error":{"message":message,"code":code,"type":"invalid_request"},"wsAuth":ws,"path":path}),
        );
    };
    if bridge && !api && !allowed(&h) {
        return reply(
            403,
            json!({"error":{"message":"WebSocket origin not allowed","type":"invalid_request","code":"ws_origin_forbidden"},"path":path}),
        );
    }
    let mut live = protocol["live"].clone();
    live.as_object_mut().unwrap().remove("heartbeatMs");
    live["enabled"] = json!(live::enabled());
    live["sameOrigin"] = json!(live::enabled() && live["publicUrl"].is_null());
    live["description"] = json!("Real-time dashboard events via WebSocket");
    reply(
        200,
        json!({"ok":true,"originChecked":bridge,"path":path,"wsAuth":ws,"authenticated":auth_type!="none","authType":auth_type,"protocol":protocol,"live":live}),
    )
}
