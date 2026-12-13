use super::*;
use axum::http::HeaderMap;
const STATES: [(&str, &str); 8] = [
    ("HEALTHY", "healthy"),
    ("DEGRADED", "degraded"),
    ("RATE_LIMITED", "rateLimited"),
    ("AUTH_FAILED", "authFailed"),
    ("PROVIDER_DOWN", "providerDown"),
    ("CONNECTION_BLOCKED", "connectionBlocked"),
    ("MODEL_LOCKED", "modelLocked"),
    ("UNKNOWN", "unknown"),
];
fn classify(row: &Value, now: i64) -> &'static str {
    let deadline = millis(&row["rateLimitedUntil"]);
    if deadline.is_some_and(|t| t > now) {
        return "RATE_LIMITED";
    }
    match row["testStatus"].as_str() {
        Some("unavailable") if deadline.is_none() => "CONNECTION_BLOCKED",
        Some("banned" | "expired") => "AUTH_FAILED",
        Some("credits_exhausted") => "RATE_LIMITED",
        Some("deactivated") => "CONNECTION_BLOCKED",
        _ if !active(row) => "CONNECTION_BLOCKED",
        _ => "HEALTHY",
    }
}
fn model_state<'a>(connection: &'a str, breaker: &str, locked: bool) -> &'a str {
    if connection != "HEALTHY" {
        return connection;
    }
    match breaker {
        "OPEN" => "PROVIDER_DOWN",
        "DEGRADED" => "DEGRADED",
        _ if locked => "MODEL_LOCKED",
        _ => "HEALTHY",
    }
}
fn report(db: &Connection, query: BTreeMap<String, String>, locks: Value) -> Result<Value> {
    let tx = db.unchecked_transaction()?;
    let now = Utc::now().timestamp_millis();
    let provider_filter = query
        .get("provider")
        .map(String::as_str)
        .filter(|p| !p.is_empty());
    let state_filter = query
        .get("state")
        .map(String::as_str)
        .filter(|s| STATES.iter().any(|(state, _)| s == state));
    let unhealthy = query.get("unhealthy").is_some_and(|s| s == "1");
    let inputs = sources(&tx, &locks, provider_filter, now, false)?;
    let mut count = BTreeMap::from(STATES.map(|(s, _)| (s, 0usize)));
    let mut providers = vec![];
    let mut ordered = inputs
        .iter()
        .filter(|(_, p)| !p.connections.is_empty())
        .collect::<Vec<_>>();
    ordered.sort_by_key(|(_, p)| p.order);
    for (name, p) in ordered {
        let breaker = text(&p.breaker["state"]).unwrap_or("CLOSED");
        let mut provider =
            json!({"provider":name,"circuitBreakerState":breaker,"canExecute":breaker!="OPEN"});
        if let Some(delay) = p.breaker["retryAfterMs"].as_i64().filter(|d| *d > 0) {
            provider["retryAfterMs"] = json!(delay);
        }
        let mut catalog = matrix::synced(&tx, name)?;
        let mut connections = vec![];
        for row in &p.connections {
            let Some(id) = text(&row["id"]) else {
                continue;
            };
            let state = classify(row, now);
            let mut models = vec![];
            for model in catalog.remove(id).into_iter().flatten() {
                let locked = p.locks.iter().any(|l| {
                    l["connectionId"] == id
                        && text(&l["model"]).is_some_and(|s| s.eq_ignore_ascii_case(&model))
                });
                let status = model_state(state, breaker, locked);
                if state_filter.is_some_and(|filter| filter != status)
                    || (unhealthy && status == "HEALTHY")
                {
                    continue;
                }
                *count.get_mut(status).unwrap() += 1;
                models.push(json!({"model":model,"state":status}));
            }
            if models.is_empty() && state_filter.is_some() {
                continue;
            }
            let title = row["name"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| format!("{name} {}", id.chars().take(8).collect::<String>()));
            let mut conn =
                json!({"connectionId":id,"connectionName":title,"state":state,"models":models});
            for k in ["testStatus", "rateLimitedUntil"] {
                if let Some(s) = row[k].as_str().filter(|s| !s.is_empty()) {
                    conn[k] = json!(s);
                }
            }
            connections.push(conn);
        }
        if !connections.is_empty() || provider_filter.is_none() {
            provider["connections"] = Value::Array(connections);
            providers.push(provider);
        }
    }
    tx.commit()?;
    let summary: BTreeMap<_, _> = STATES.map(|(s, k)| (k, count[s])).into();
    Ok(json!({"timestamp":iso(now),"summary":summary,"providers":providers}))
}
pub(crate) async fn handle(
    State(app): State<App>,
    headers: HeaderMap,
    Query(query): Query<BTreeMap<String, String>>,
) -> Response {
    if !auth::valid(&app, &headers) {
        return error(StatusCode::UNAUTHORIZED, "Administrator session required");
    }
    let locks = app.server.as_ref().unwrap().model_locks.lock().await.list();
    match app.store.run(move |db| report(db, query, locks)).await {
        Ok(data) => Json(data).into_response(),
        Err(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error":"Failed to fetch model health","message":"Database unavailable"})),
        )
            .into_response(),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn connection_state_has_precedence_over_breaker_and_lock() {
        for (status, expected) in [
            ("banned", "AUTH_FAILED"),
            ("credits_exhausted", "RATE_LIMITED"),
            ("unavailable", "CONNECTION_BLOCKED"),
        ] {
            let state = classify(&json!({"testStatus":status}), 10);
            assert_eq!(model_state(state, "OPEN", true), expected);
        }
        assert_eq!(model_state("HEALTHY", "OPEN", true), "PROVIDER_DOWN");
        assert_eq!(model_state("HEALTHY", "HALF_OPEN", true), "MODEL_LOCKED");
        assert_eq!(model_state("HEALTHY", "HALF_OPEN", false), "HEALTHY");
        assert_eq!(
            classify(
                &json!({"testStatus":"unavailable","rateLimitedUntil":"123"}),
                124
            ),
            "HEALTHY"
        );
    }
}
