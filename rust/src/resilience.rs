use super::*;
use axum::{extract::Query, http::Method};
use native::rows;
use rusqlite::{Connection, params};
use std::collections::{BTreeMap, BTreeSet};
// Both MCP and HTTP updates must reach the same queue settings used by proxy.rs.
pub(super) fn apply_profile(db: &Connection, patch: &Value) -> Result<()> {
    let settings = dashboard::values(db, "settings")?;
    for (field, key) in [
        ("profiles", "providerProfiles"),
        ("defaults", "rateLimitDefaults"),
        ("requestQueue", "rateLimitDefaults"),
        ("connectionCooldown", "connectionCooldown"),
        ("providerBreaker", "providerBreaker"),
    ] {
        let Some(fields) = patch.get(field).and_then(Value::as_object) else {
            continue;
        };
        let mut next = settings
            .get(key)
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        for (name, value) in fields {
            let name = if field == "requestQueue" && name == "minTimeBetweenRequestsMs" {
                "minTimeBetweenRequests"
            } else {
                name.as_str()
            };
            if let (Some(old), Some(changes)) = (
                next.get_mut(name).and_then(Value::as_object_mut),
                value.as_object(),
            ) {
                old.extend(changes.clone());
            } else {
                next.insert(name.to_owned(), value.clone());
            }
        }
        native::put(db, "settings", key, &Value::Object(next))?;
    }
    Ok(())
}

pub fn routes() -> Router<App> {
    Router::new()
        .route("/api/resilience", get(state).patch(state))
        .route("/api/resilience/reset", post(state))
        .route("/api/monitoring/health", axum::routing::delete(state))
        .route("/api/policies", get(state).post(state))
        .route("/api/compliance/audit-log", get(state))
        .route("/api/usage/quota", get(state))
        .route("/api/usage/utilization", get(state))
        .route("/api/usage/combo-health", get(state))
}
pub fn health(db: &Connection) -> Result<Value> {
    let mut health = json!({});
    for r in rows(
        db,
        "SELECT name,state,failure_count failures,last_failure_time last_failure FROM domain_circuit_breakers",
        [],
    )? {
        let id = r["name"].as_str().unwrap().to_string();
        health[id] = r;
    }
    Ok(health)
}
static CONFIG: std::sync::LazyLock<Value> = std::sync::LazyLock::new(|| {
    serde_json::from_str(include_str!("../resilience-defaults.json"))
        .expect("embedded provider profiles")
});
pub fn profile<'a>(settings: &'a BTreeMap<String, Value>, kind: &str) -> &'a Value {
    settings
        .get("providerProfiles")
        .and_then(|p| p.get(kind))
        .unwrap_or(&CONFIG["profiles"][kind])
}
pub fn reset_ms(profile: &Value) -> u64 {
    profile["circuitBreakerReset"]
        .as_u64()
        .unwrap_or(60000)
        .min(86400000)
}
pub async fn observe(app: &App, connection: String, status: StatusCode, retry_after: Option<u64>) {
    let action = move |db: &Connection| -> Result<()> {
        let tx = db.unchecked_transaction()?;
        if status.is_success() {
            tx.execute(
                "DELETE FROM domain_circuit_breakers WHERE name=?",
                [&connection],
            )?;
        } else if status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS {
            let kind=tx.query_row("SELECT CASE WHEN auth_type='oauth' THEN 'oauth' ELSE 'apikey' END FROM provider_connections WHERE id=?",[&connection],|row|row.get::<_,String>(0))?;
            let settings = dashboard::values(&tx, "settings")?;
            let profile = profile(&settings, &kind);
            if status.is_server_error() {
                let threshold = profile["circuitBreakerThreshold"]
                    .as_u64()
                    .unwrap_or(3)
                    .clamp(1, 10000);
                tx.execute("INSERT INTO domain_circuit_breakers(name,state,failure_count,last_failure_time) VALUES(?1,CASE WHEN ?2=1 THEN 'OPEN' ELSE 'CLOSED' END,1,unixepoch()*1000)
                ON CONFLICT(name) DO UPDATE SET failure_count=CASE WHEN last_failure_time<=unixepoch()*1000-?3 THEN 1 ELSE failure_count+1 END,
                state=CASE WHEN ?2=1 OR (failure_count+1>=?2 AND last_failure_time>unixepoch()*1000-?3) THEN 'OPEN' ELSE 'CLOSED' END,last_failure_time=unixepoch()*1000",params![connection,threshold, reset_ms(profile)])?;
            } else {
                let delay = retry_after
                    .unwrap_or_else(|| {
                        profile["rateLimitCooldown"]
                            .as_u64()
                            .unwrap_or(60000)
                            .div_ceil(1000)
                    })
                    .min(86400);
                tx.execute("UPDATE provider_connections SET rate_limited_until=strftime('%Y-%m-%dT%H:%M:%fZ',unixepoch()+?,'unixepoch') WHERE id=? AND coalesce(rate_limit_protection,1)=1",params![delay,connection])?;
            }
        }
        tx.commit()?;
        Ok(())
    };
    if let Err(e) = app.store.run(action).await {
        eprintln!("Unable to update provider health: {e}")
    }
}
fn combo_health(
    db: &Connection,
    range: &str,
    since: i64,
    filter: Option<&String>,
) -> Result<Value> {
    let mut combos = vec![];
    for c in dashboard::combo_rows(db)? {
        if filter.is_some_and(|id| c["id"] != *id) {
            continue;
        }
        let name = c["name"].as_str().unwrap_or_default();
        let models = c["models"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str().or_else(|| v["model"].as_str()))
            .collect::<Vec<_>>();
        let performance=rows(db,"SELECT count(*) total_requests,coalesce(avg(status BETWEEN 200 AND 399),0) success_rate,coalesce(avg(duration),0) avg_latency_ms FROM call_logs WHERE combo_name=? AND unixepoch(timestamp)>=?",params![name,since])?.pop();
        let mut dist = rows(
            db,
            "WITH usage AS (SELECT model,count(*) n, sum(tokens_in+tokens_out) tokens FROM call_logs WHERE combo_name=? AND unixepoch(timestamp)>=? GROUP BY model) SELECT model,n*1.0/sum(n) OVER() request_share,coalesce(tokens*1.0/sum(tokens) OVER(),0) token_share FROM usage",
            params![name, since],
        )?;
        for model in &models {
            if !dist
                .iter()
                .any(|r| r["model"] == model.rsplit('/').next().unwrap())
            {
                dist.push(json!({"model":model,"requestShare":0,"tokenShare":0}))
            }
        }
        let mut shares = dist
            .iter()
            .filter_map(|r| r["requestShare"].as_f64())
            .collect::<Vec<_>>();
        shares.sort_by(f64::total_cmp);
        let n = shares.len() as f64;
        let gini = shares
            .iter()
            .enumerate()
            .map(|(i, v)| ((2 * i + 1) as f64 - n) * v)
            .sum::<f64>()
            / n.max(1.);
        let mut providers = vec![];
        for provider in models
            .iter()
            .filter_map(|m| m.split_once('/').map(|(p, _)| p))
            .collect::<BTreeSet<_>>()
        {
            if let Some(mut r)=rows(db,"SELECT provider,remaining_percentage remaining_pct,is_exhausted FROM quota_snapshots WHERE provider=? AND unixepoch(created_at)>=? ORDER BY created_at DESC LIMIT 1",params![provider,since])?.pop(){
                r["isExhausted"]=json!(r["isExhausted"]==1);r["trend"]=json!("stable");providers.push(r)
            }
        }
        let worst = providers
            .iter()
            .filter_map(|p| p["remainingPct"].as_f64())
            .reduce(f64::min)
            .unwrap_or_default();
        combos.push(json!({"comboId":c["id"],"comboName":name,"strategy":c["strategy"],"models":models,"performance":performance,"usageSkew":{"modelDistribution":dist,"giniCoefficient":gini},"quotaHealth":{"providers":providers,"worstRemainingPct":worst}}));
    }
    Ok(json!({"timeRange":range,"combos":combos}))
}
async fn state(
    State(app): State<App>,
    method: Method,
    uri: axum::http::Uri,
    Query(q): Query<BTreeMap<String, String>>,
    bytes: axum::body::Bytes,
) -> Response {
    let data: Value = if bytes.is_empty() {
        json!({})
    } else {
        match serde_json::from_slice(&bytes) {
            Ok(v) => v,
            Err(_) => return bad("Invalid JSON"),
        }
    };
    if matches!(
        uri.path(),
        "/api/usage/combo-health" | "/api/usage/utilization"
    ) && !matches!(
        q.get("range").map(String::as_str),
        Some("1h" | "24h" | "7d" | "30d")
    ) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error":"Invalid range. Must be one of: 1h, 24h, 7d, 30d"})),
        )
            .into_response();
    }
    let overview = if uri.path() == "/api/resilience" {
        app.server.as_ref().unwrap().pace.overview().await
    } else {
        Value::Null
    };
    let action = move |db: &Connection| -> Result<Response> {
        let tx = db.unchecked_transaction()?;
        let range = q.get("range").map_or("24h", String::as_str);
        let (hours, bucket) = match range {
            "1h" => (1, 1),
            "7d" => (168, 60),
            "30d" => (720, 360),
            _ => (24, 10),
        };
        let since = chrono::Utc::now().timestamp() - hours * 3600;
        let result = match uri.path() {
            "/api/usage/combo-health" => combo_health(&tx, range, since, q.get("comboId"))?,
            "/api/usage/utilization" => {
                let group = if q.get("aggregateBy").is_some_and(|s| s == "connection") {
                    "connection_id"
                } else {
                    "provider"
                };
                let mut data = rows(
                    &tx,
                    &format!(
                        "SELECT strftime('%Y-%m-%dT%H:%M:%SZ',unixepoch(created_at)/?1*?1,'unixepoch') timestamp,{group} provider,window_key,avg(remaining_percentage) remaining_pct,max(is_exhausted) is_exhausted FROM quota_snapshots WHERE unixepoch(created_at)>=?2 AND (?3 IS NULL OR provider=?3) GROUP BY timestamp,{group},window_key ORDER BY timestamp"
                    ),
                    params![bucket * 60, since, q.get("provider")],
                )?;
                for item in &mut data {
                    item["isExhausted"] = json!(item["isExhausted"] == 1)
                }
                let providers = data
                    .iter()
                    .filter_map(|v| v["provider"].as_str())
                    .collect::<BTreeSet<_>>();
                json!({"timeRange":range,"bucketSizeMinutes":bucket,"providers":providers,"data":data})
            }
            "/api/usage/quota" => quota(&tx, &q)?,
            "/api/compliance/audit-log" => {
                let num =
                    |key: &str, n: u32| q.get(key).and_then(|s| s.parse::<u32>().ok()).unwrap_or(n);
                json!(rows(
                    &tx,
                    "SELECT id,method action,path resource,status,'dashboard' actor,created timestamp FROM native_audit WHERE (?1 IS NULL OR method=?1) AND (?2 IS NULL OR ?2='dashboard') ORDER BY id DESC LIMIT ?3 OFFSET ?4",
                    params![
                        q.get("action"),
                        q.get("actor"),
                        num("limit", 50).min(500),
                        num("offset", 0)
                    ]
                )?)
            }
            "/api/resilience/reset" | "/api/monitoring/health" => {
                let count = tx.execute("DELETE FROM domain_circuit_breakers", [])?;
                if uri.path().ends_with("/reset") {
                    json!({"ok":true,"resetCount":count,"message":format!("Reset {count} circuit breaker(s)")})
                } else {
                    json!({"success":true,"resetCount":count,"message":format!("Reset {count} circuit breaker(s) to healthy state")})
                }
            }
            "/api/policies" if method == Method::POST => {
                let Some(id) = data["identifier"]
                    .as_str()
                    .filter(|_| data["action"] == "unlock")
                else {
                    return Ok(bad("Expected unlock and identifier"));
                };
                tx.execute("DELETE FROM domain_lockout_state WHERE identifier=?", [id])?;
                json!({"success":true,"action":"unlocked","identifier":id})
            }
            _ => {
                if method == Method::PATCH {
                    let mut data = match validation::normalize("resilience", data) {
                        Ok(v) => v,
                        Err(e) => return Ok(bad(e)),
                    };
                    apply_profile(&tx, &data)?;
                    data["ok"] = true.into();
                    tx.commit()?;
                    return Ok(Json(data).into_response());
                }
                let settings = dashboard::values(&tx, "settings")?;
                let profiles = settings
                    .get("providerProfiles")
                    .cloned()
                    .unwrap_or_else(|| CONFIG["profiles"].clone());
                let mut defaults = CONFIG["defaults"].clone();
                if let Some(changes) = settings.get("rateLimitDefaults").and_then(Value::as_object)
                {
                    defaults.as_object_mut().unwrap().extend(changes.clone());
                }
                let cb = rows(&tx, "SELECT * FROM domain_circuit_breakers", [])?;
                let locks = rows(
                    &tx,
                    "SELECT identifier,locked_until FROM domain_lockout_state WHERE locked_until>unixepoch()*1000",
                    [],
                )?;
                if uri.path() == "/api/policies" {
                    json!({"circuitBreakers":cb,"lockedIdentifiers":locks})
                } else {
                    let mut queue = defaults.clone();
                    if let Some(value) = queue
                        .as_object_mut()
                        .unwrap()
                        .remove("minTimeBetweenRequests")
                    {
                        queue["minTimeBetweenRequestsMs"] = value;
                    }
                    let mut result = json!({"requestQueue":queue,"profiles":profiles,"defaults":defaults,"circuitBreakers":cb,"rateLimitStatus":overview});
                    for key in ["providerBreaker", "connectionCooldown"] {
                        if let Some(v) = settings.get(key) {
                            result[key] = v.clone();
                        }
                    }
                    result
                }
            }
        };
        tx.commit()?;
        Ok(Json(result).into_response())
    };
    app.store.run(action).await.unwrap_or_else(internal)
}

pub fn quota(db: &Connection, q: &BTreeMap<String, String>) -> Result<Value> {
    let providers = rows(
        db,
        "SELECT c.provider,c.id connection_id,c.name,coalesce(q.next_reset_at,c.rate_limited_until) reset_at,q.remaining_percentage percent_remaining,CASE WHEN q.remaining_percentage IS NOT NULL THEN 100 END quota_total,100-q.remaining_percentage quota_used,c.test_status token_status FROM provider_connections c LEFT JOIN quota_snapshots q ON q.id=(SELECT id FROM quota_snapshots WHERE connection_id=c.id ORDER BY created_at DESC LIMIT 1) WHERE c.is_active=1 AND (?1 IS NULL OR c.provider=?1) AND (?2 IS NULL OR c.id=?2)",
        params![q.get("provider"), q.get("connectionId")],
    )?;
    Ok(json!({"providers":providers,"meta":{"generatedAt":chrono::Utc::now(),"filters":q}}))
}
