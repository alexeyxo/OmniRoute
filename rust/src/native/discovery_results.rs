// Management access to previously saved provider findings. No network I/O.
use super::*;
use axum::extract::{Path, Query};
use rusqlite::Row;

pub(super) fn routes() -> Router<App> {
    Router::new()
        .route("/api/discovery/results", get(list))
        .route("/api/discovery/results/{id}", get(item).delete(item))
        .route_layer(axum::middleware::from_fn(direct_local))
}

fn problem(status: StatusCode, message: &str) -> Response {
    let kind = match status {
        StatusCode::BAD_REQUEST => "invalid_request",
        StatusCode::NOT_FOUND => "not_found",
        _ => "server_error",
    };
    (
        status,
        Json(json!({"error":{"type":kind,"message":message},
        "requestId":uuid::Uuid::new_v4().to_string()})),
    )
        .into_response()
}

// The TS repository applies String() to each member, even in legacy arrays.
fn model(v: &Value) -> String {
    match v {
        Value::Object(_) => "[object Object]".into(),
        Value::Array(items) => items
            .iter()
            .map(|v| if v.is_null() { String::new() } else { model(v) })
            .collect::<Vec<_>>()
            .join(","),
        Value::String(s) => s.clone(),
        Value::Number(n) if n.is_f64() => n.as_f64().unwrap().to_string(),
        _ => v.to_string(),
    }
}

fn finding(row: &Row<'_>) -> rusqlite::Result<Value> {
    let text = |name: &str| row.get::<_, Option<String>>(name);
    let mut value = json!({
        "id":row.get::<_,i64>("id")?, "providerId":text("provider_id")?, "method":text("method")?,
        "endpoint":text("endpoint")?, "authType":text("auth_type")?.as_deref().unwrap_or("none"),
        "rateLimit":text("rate_limit")?, "feasibility":row.get::<_,Option<i64>>("feasibility")?.unwrap_or_default(),
        "riskLevel":text("risk_level")?.as_deref().unwrap_or("none"), "status":text("status")?,
        "notes":text("notes")?, "discoveredAt":text("discovered_at")?, "verifiedAt":text("verified_at")?
    });
    if let Some(models) = text("models")?.and_then(|s| serde_json::from_str::<Vec<Value>>(&s).ok())
    {
        value["models"] = json!(models.iter().map(model).collect::<Vec<_>>());
    }
    Ok(value)
}

async fn list(State(app): State<App>, Query(pairs): Query<Vec<(String, String)>>) -> Response {
    let provider = pairs
        .into_iter()
        .find(|(k, _)| k == "providerId")
        .map(|(_, v)| v)
        .filter(|v| !v.is_empty());
    match app.store.run(move |db| {
        let mut stmt=db.prepare("SELECT * FROM discovery_results WHERE ?1 IS NULL OR provider_id=?1 ORDER BY discovered_at DESC,id DESC")?;
        Ok(stmt.query_map([provider],finding)?.collect::<rusqlite::Result<Vec<_>>>()?)
    }).await {
        Ok(results)=>Json(json!({"results":results})).into_response(),
        Err(_)=>problem(StatusCode::INTERNAL_SERVER_ERROR,"Failed to list discovery results"),
    }
}

// Match Number.isInteger(Number(raw)) for decimal, exponent and radix forms.
fn parse_id(raw: &str) -> Option<f64> {
    let raw = raw.trim();
    let n = match raw.get(..2) {
        Some("0x" | "0X") => u64::from_str_radix(&raw[2..], 16).ok()? as f64,
        Some("0b" | "0B") => u64::from_str_radix(&raw[2..], 2).ok()? as f64,
        Some("0o" | "0O") => u64::from_str_radix(&raw[2..], 8).ok()? as f64,
        _ => raw.parse::<f64>().ok()?,
    };
    (n > 0.0 && n.fract() == 0.0).then_some(n)
}

async fn item(State(app): State<App>, Path(raw): Path<String>, method: Method) -> Response {
    let Some(id) = parse_id(&raw) else {
        return problem(StatusCode::BAD_REQUEST, "Invalid discovery result id");
    };
    let remove = method == Method::DELETE;
    match app
        .store
        .run(move |db| {
            if remove {
                let deleted = db.execute("DELETE FROM discovery_results WHERE id=?", [id])?;
                Ok((deleted > 0).then(|| json!({"deleted":true,"id":id as i64})))
            } else {
                Ok(db
                    .query_row("SELECT * FROM discovery_results WHERE id=?", [id], finding)
                    .optional()?
                    .map(|result| json!({"result":result})))
            }
        })
        .await
    {
        Ok(Some(body)) => Json(body).into_response(),
        Ok(None) => problem(StatusCode::NOT_FOUND, "Discovery result not found"),
        Err(_) => problem(
            StatusCode::INTERNAL_SERVER_ERROR,
            if remove {
                "Failed to delete discovery result"
            } else {
                "Failed to read discovery result"
            },
        ),
    }
}
