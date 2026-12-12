mod catalog;
mod feeds;
// Local Radar state and the built-in model catalog. No remote feed is fetched here.
use super::*;
use axum::{body::Bytes, extract::Query, http::Method};
use rusqlite::{Connection, params};
use std::collections::BTreeMap;
const CORS: [(&str, &str); 2] = [
    (
        "access-control-allow-methods",
        "GET, POST, PUT, DELETE, PATCH, OPTIONS",
    ),
    (
        "access-control-allow-headers",
        "Content-Type, Authorization, x-api-key, anthropic-version, x-omniroute-connection, x-omniroute-allow-cross-version-fallback, X-OmniRoute-Lease-Owner, X-OmniRoute-Lease-Generation, x-internal-test, accept",
    ),
];
pub fn routes() -> Router<App> {
    Router::new()
        .route(
            "/api/radar/local-model-state",
            get(local)
                .put(local)
                .patch(local)
                .delete(local)
                .options(options),
        )
        .route(
            "/api/radar/settings",
            get(settings).post(settings).options(options),
        )
        .route("/api/radar/status", get(feeds::get_feed).options(options))
        .route("/api/radar/offers", get(feeds::get_feed).options(options))
        .route("/api/radar/intel", get(feeds::get_feed).options(options))
        .route(
            "/api/radar/promotions",
            get(feeds::get_feed).options(options),
        )
        .route(
            "/api/radar/referrals",
            get(feeds::get_feed).options(options),
        )
        .route("/api/radar/catalog", get(catalog::catalog).options(options))
}
async fn options() -> Response {
    (StatusCode::NO_CONTENT, CORS).into_response()
}

pub(super) fn disabled() -> bool {
    env::var("RADAR_ENABLED").is_ok_and(|v| {
        matches!(
            v.to_ascii_lowercase().as_str(),
            "false" | "off" | "0" | "no"
        )
    })
}
pub(super) fn failure(status: StatusCode, message: &str) -> Response {
    let code = match status {
        StatusCode::NOT_FOUND => "model_not_found",
        StatusCode::BAD_REQUEST => "bad_request",
        _ => "",
    };
    (
        status,
        CORS,
        [("cache-control", "no-store")],
        Json(json!({"error":{"type":"invalid_request_error","code":code,"message":message}})),
    )
        .into_response()
}
fn ok(value: Value) -> Response {
    (CORS, [("cache-control", "no-store")], Json(value)).into_response()
}

async fn settings(State(app): State<App>, method: Method, body: Bytes) -> Response {
    app.store
        .run(move |db| {
            if method == Method::GET {
                return Ok(ok(json!({"optIn":feeds::opted_in(db)?})));
            }
            let Ok(value) = serde_json::from_slice::<Value>(&body) else {
                return Ok(failure(StatusCode::BAD_REQUEST, "Invalid JSON body"));
            };
            let Some(opt_in) = value["optIn"].as_bool() else {
                let details = if value.is_object() {
                    let received = match value.get("optIn") {
                        None => "undefined",
                        Some(Value::Number(_)) => "number",
                        Some(Value::String(_)) => "string",
                        Some(Value::Array(_)) => "array",
                        Some(Value::Object(_)) => "object",
                        Some(Value::Null) => "null",
                        Some(Value::Bool(_)) => unreachable!(),
                    };
                    json!({"optIn":[format!("Invalid input: expected boolean, received {received}")]})
                }else{json!({})};
                return Ok((StatusCode::BAD_REQUEST,CORS,Json(json!({
                    "error":{"type":"invalid_request_error","code":"bad_request","message":"Invalid request body"},
                    "upstream_details":details
                }))).into_response());
            };
            feeds::consent(db, opt_in)?;
            Ok((CORS, Json(json!({"ok":true,"optIn":opt_in}))).into_response())
        })
        .await
        .unwrap_or_else(internal)
}

fn states(db: &Connection) -> Result<Value> {
    let mut stmt=db.prepare("SELECT provider, model_id, display_name, enabled, tombstoned, updated_at FROM radar_local_model_state ORDER BY provider, model_id")?;
    let states=stmt.query_map([],|row|Ok(json!({
        "provider":row.get::<_,String>(0)?,"modelId":row.get::<_,String>(1)?,
        "displayName":row.get::<_,Option<String>>(2)?,"enabled":row.get::<_,Option<bool>>(3)?,
        "tombstoned":row.get::<_,bool>(4)?,"updatedAt":row.get::<_,String>(5)?
    })))?.collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(json!({"states":states}))
}

fn text(v: &Value, limit: usize) -> Option<&str> {
    let s = v.as_str()?.trim();
    (!s.is_empty() && s.encode_utf16().count() <= limit && !s.bytes().any(|b| b.is_ascii_control()))
        .then_some(s)
}
fn valid_identity(body: &Value) -> Option<(&str, &str)> {
    let provider = text(&body["provider"], 100)?;
    if !provider.as_bytes()[0].is_ascii_alphanumeric()
        || !provider
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    {
        return None;
    }
    Some((provider, text(&body["modelId"], 200)?))
}
fn edit(db: &Connection, method: Method, body: &Value) -> Result<Response> {
    let invalid = || {
        failure(
            StatusCode::BAD_REQUEST,
            match method {
                Method::PATCH => "Invalid Radar local override",
                Method::PUT => "Invalid Radar tombstone",
                _ => "provider and modelId are required",
            },
        )
    };
    let Some((provider, model)) = valid_identity(body) else {
        return Ok(invalid());
    };
    let tx = db.unchecked_transaction()?;
    let keys = body.as_object().unwrap();
    if method == Method::PUT {
        let Some(hidden) = body["tombstoned"].as_bool().filter(|_| keys.len() == 3) else {
            return Ok(invalid());
        };
        tx.execute("INSERT INTO radar_local_model_state(provider,model_id,tombstoned) VALUES(?,?,?)
            ON CONFLICT(provider,model_id) DO UPDATE SET tombstoned=excluded.tombstoned,updated_at=datetime('now')",params![provider,model,hidden])?;
    } else if method == Method::DELETE {
        tx.execute("UPDATE radar_local_model_state SET display_name=NULL,enabled=NULL,updated_at=datetime('now') WHERE provider=? AND model_id=?",[provider,model])?;
    } else {
        if keys.len() < 3
            || keys.keys().any(|k| {
                !matches!(
                    k.as_str(),
                    "provider" | "modelId" | "displayName" | "enabled"
                )
            })
            || (!body["enabled"].is_null() && !body["enabled"].is_boolean())
            || (!body["displayName"].is_null() && text(&body["displayName"], 160).is_none())
        {
            return Ok(invalid());
        }
        tx.execute("INSERT INTO radar_local_model_state(provider,model_id,display_name,enabled) VALUES(?1,?2,?3,?4)
            ON CONFLICT(provider,model_id) DO UPDATE SET
            display_name=CASE WHEN ?5 THEN excluded.display_name ELSE display_name END,
            enabled=CASE WHEN ?6 THEN excluded.enabled ELSE enabled END,updated_at=datetime('now')",
            params![provider,model,text(&body["displayName"],160),body["enabled"].as_bool(),keys.contains_key("displayName"),keys.contains_key("enabled")])?;
    }
    tx.execute("DELETE FROM radar_local_model_state WHERE provider=? AND model_id=? AND display_name IS NULL AND enabled IS NULL AND tombstoned=0",[provider,model])?;
    let updated = states(&tx)?;
    tx.commit()?;
    Ok(ok(updated))
}
async fn local(
    State(app): State<App>,
    method: Method,
    Query(query): Query<BTreeMap<String, String>>,
    body: Bytes,
) -> Response {
    if method == Method::GET {
        return app.store.run(states).await.map(ok).unwrap_or_else(internal);
    }
    let data = if method == Method::DELETE {
        json!(query)
    } else {
        if body.len() > 4096 {
            return failure(StatusCode::PAYLOAD_TOO_LARGE, "Request body too large");
        }
        let Ok(v) = serde_json::from_slice(&body) else {
            return failure(StatusCode::BAD_REQUEST, "Invalid request body");
        };
        v
    };
    app.store
        .run(move |db| edit(db, method, &data))
        .await
        .unwrap_or_else(internal)
}
