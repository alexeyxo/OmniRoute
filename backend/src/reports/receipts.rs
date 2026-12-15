use super::*;
use chrono::{Duration, SecondsFormat, Utc};

fn evidence(raw: &Value) -> Option<Value> {
    let value: Value = serde_json::from_str(raw.as_str()?).ok()?;
    let data = value
        .get("usage_evidence")
        .filter(|v| !v.is_null())
        .or_else(|| value.get("usageEvidence"))
        .unwrap_or(&value);
    let mut out = json!({});
    for k in ["input", "output", "cacheRead", "cacheCreation"] {
        let source = data[k]["source"].as_str()?;
        if !matches!(source, "unknown" | "estimated" | "reported") {
            return None;
        }
        out[k] = json!({"source":source});
        if let Some(method) = data[k]["method"].as_str() {
            out[k]["method"] = json!(method);
        }
    }
    Some(out)
}

fn run_costs(db: &Connection, tag: String) -> Result<Value> {
    let digest = keys::secret::fingerprint(&tag);
    let sql="SELECT r.provider,r.model,r.tokens_input,r.tokens_output,r.tokens_cache_read,
        r.tokens_cache_creation,r.tokens_reasoning,r.amount_usd,r.request_id,r.timestamp,r.usage_evidence
        FROM call_logs c JOIN request_cost_ledger r ON r.request_id=c.correlation_id
        WHERE c.request_type IS NOT 'upstream_http_attempt' AND (c.session_tag=? OR c.native_run_hash=?)
        ORDER BY r.timestamp DESC";
    let mut list = rows(db, sql, params![tag, digest])?;
    for row in &mut list {
        let receipt = evidence(&row["usageEvidence"]);
        let estimated = receipt
            .as_ref()
            .and_then(Value::as_object)
            .is_some_and(|obj| obj.values().any(|v| v["source"] == "estimated"));
        row["usageEvidence"] = json!(receipt);
        row["usageProvenance"] = Value::Null;
        row["estimated"] = json!(estimated);
        row["costEstimated"] = json!(estimated);
    }
    Ok(json!({"runId":tag,"rows":list}))
}
pub(super) async fn by_run(State(app): State<App>, Query(q): Query<QueryMap>) -> Response {
    let tag = q
        .get("run_id")
        .map(|s| s.trim().to_owned())
        .unwrap_or_default();
    if tag.is_empty() {
        return history::query_error("run_id query param is required");
    }
    if tag.encode_utf16().count() > 256 {
        return history::query_error("run_id must be at most 256 characters");
    }
    match app.store.run(move |db| run_costs(db, tag)).await {
        Ok(body) => Json(body).into_response(),
        Err(e) => {
            eprintln!("Run cost report: {e}");
            (StatusCode::INTERNAL_SERVER_ERROR,Json(json!({"error":{"message":"Failed to fetch per-run costs","type":"server_error","code":"internal_server_error"}}))).into_response()
        }
    }
}
fn local_history(db: &Connection, id: String) -> Result<Response> {
    let tx = db.unchecked_transaction()?;
    if !tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM provider_connections WHERE id=? AND provider='chatgpt')",
        [&id],
        |r| r.get::<_, bool>(0),
    )? {
        return Ok((StatusCode::NOT_FOUND,Json(json!({"error":{"message":"ChatGPT connection not found","type":"invalid_request_error","code":"model_not_found"}}))).into_response());
    }
    let now = Utc::now();
    let from = (now.date_naive() - Duration::days(29))
        .format("%Y-%m-%dT00:00:00.000Z")
        .to_string();
    let to = now.to_rfc3339_opts(SecondsFormat::Millis, true);
    let mut result=rows(&tx,"SELECT coalesce(sum(requests),0) AS requests,coalesce(sum(coalesce(tokens_input,0)+coalesce(tokens_output,0)),0) AS tokens,
        count(DISTINCT date(timestamp)) AS active_days FROM native_usage_totals
        WHERE provider='chatgpt' AND connection_id=? AND timestamp>=? AND timestamp<=?",params![id,from,to])?.remove(0);
    tx.commit()?;
    result["from"] = json!(from);
    result["to"] = json!(to);
    result["source"] = json!("retained_local_history");
    Ok(([("cache-control", "no-store")], Json(result)).into_response())
}
pub(super) async fn local(State(app): State<App>, Query(mut q): Query<QueryMap>) -> Response {
    let id = q.remove("connectionId").unwrap_or_default();
    if id.is_empty()
        || id.len() > 128
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return history::query_error("Invalid connection ID");
    }
    match app.store.run(move |db| local_history(db, id)).await {
        Ok(r) => r,
        Err(e) => {
            eprintln!("Local history: {e}");
            (StatusCode::INTERNAL_SERVER_ERROR,Json(json!({"error":{"message":"Local usage history is temporarily unavailable","type":"server_error","code":"internal_server_error"}}))).into_response()
        }
    }
}
