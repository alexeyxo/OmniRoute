mod connections;
mod cooldowns;
pub(crate) mod model_locks;
mod monitoring;
use super::*;
use axum::{extract::Query, http::Method};
pub(crate) use monitoring::matrix::History;
use native::rows;
use rusqlite::{Connection, params};
use std::collections::{BTreeMap, BTreeSet};
// Public defaults from the 3.8.56 GET handler. The paired test checks this snapshot.
static DEFAULTS: std::sync::LazyLock<Value> = std::sync::LazyLock::new(|| {
    serde_json::from_str(include_str!("../schema/resilience.json"))
        .expect("embedded resilience settings")
});

fn overlay(target: &mut Value, patch: &Value) {
    if let (Some(dst), Some(src)) = (target.as_object_mut(), patch.as_object()) {
        for (key, value) in src {
            overlay(dst.entry(key).or_insert(Value::Null), value);
        }
    } else {
        *target = patch.clone();
    }
}

fn legacy_patch(settings: &mut Value, patch: &Value) {
    if let Some(fields) = patch.get("defaults").and_then(Value::as_object) {
        for (key, value) in fields {
            let field = if key == "minTimeBetweenRequests" {
                "minTimeBetweenRequestsMs"
            } else {
                key.as_str()
            };
            if settings["requestQueue"].get(field).is_some() {
                settings["requestQueue"][field] = value.clone();
            }
        }
    }
    for kind in ["oauth", "apikey"] {
        let source = &patch["profiles"][kind];
        let cooldown = &mut settings["connectionCooldown"][kind];
        let rate = source["rateLimitCooldown"].as_u64();
        if let Some(base) = source["transientCooldown"]
            .as_u64()
            .into_iter()
            .chain(rate.filter(|v| *v > 0))
            .max()
        {
            cooldown["baseCooldownMs"] = base.into();
        }
        if let Some(rate) = rate {
            cooldown["useUpstreamRetryHints"] = (rate == 0).into();
        }
        if let Some(level) = source.get("maxBackoffLevel") {
            cooldown["maxBackoffSteps"] = level.clone();
        }
        for (old, new) in [
            ("circuitBreakerThreshold", "failureThreshold"),
            ("circuitBreakerReset", "resetTimeoutMs"),
        ] {
            if let Some(v) = source.get(old) {
                settings["providerBreaker"][kind][new] = v.clone();
            }
        }
    }
}

pub(crate) fn resolved(db: &Connection, patch: Option<&Value>) -> Result<Value> {
    let stored = dashboard::values(db, "settings")?;
    let mut view = DEFAULTS.clone();
    if let Some(previous) = stored.get("resilienceSettings").filter(|v| v.is_object()) {
        overlay(&mut view, previous);
    } else {
        legacy_patch(
            &mut view,
            &json!({"profiles":stored.get("providerProfiles"),"defaults":stored.get("rateLimitDefaults")}),
        );
        for key in ["connectionCooldown", "providerBreaker"] {
            if let Some(v) = stored.get(key).filter(|v| v.is_object()) {
                overlay(&mut view[key], v);
            }
        }
    }
    if let Some(patch) = patch {
        for (key, value) in patch.as_object().into_iter().flatten() {
            if key != "legacy" && DEFAULTS.get(key).is_some() {
                if key == "providerQuotaOverrides" {
                    view[key] = value.clone();
                } else {
                    overlay(&mut view[key], value);
                }
            }
        }
        legacy_patch(&mut view, patch);
    }
    let q = &view["requestQueue"];
    let defaults = json!({"requestsPerMinute":q["requestsPerMinute"],"minTimeBetweenRequests":q["minTimeBetweenRequestsMs"],"concurrentRequests":q["concurrentRequests"]});
    view["legacy"]["defaults"] = defaults;
    for kind in ["oauth", "apikey"] {
        let cooldown = &view["connectionCooldown"][kind];
        let breaker = &view["providerBreaker"][kind];
        view["legacy"]["profiles"][kind] = json!({
            "transientCooldown":cooldown["baseCooldownMs"],
            "rateLimitCooldown":if cooldown["useUpstreamRetryHints"]==true {json!(0)} else {cooldown["baseCooldownMs"].clone()},
            "maxBackoffLevel":cooldown["maxBackoffSteps"],
            "circuitBreakerThreshold":breaker["failureThreshold"],
            "degradationThreshold":breaker["degradationThreshold"],
            "circuitBreakerReset":breaker["resetTimeoutMs"]
        });
    }
    Ok(view)
}

fn sparse(value: &Value, default: &Value) -> Option<Value> {
    if value == default {
        return None;
    }
    let Some(fields) = value.as_object() else {
        return Some(value.clone());
    };
    let changed: serde_json::Map<_, _> = fields
        .iter()
        .filter_map(|(k, v)| sparse(v, &default[k]).map(|item| (k.clone(), item)))
        .collect();
    (!changed.is_empty()).then_some(Value::Object(changed))
}

// MCP and HTTP updates share one transaction with the runtime queue and breaker settings.
pub(super) fn apply_profile(db: &Connection, patch: &Value) -> Result<Value> {
    let view = resolved(db, Some(patch))?;
    let mut changed = sparse(&view, &DEFAULTS).unwrap_or_else(|| json!({}));
    changed.as_object_mut().unwrap().remove("legacy");
    for (key, value) in [
        ("resilienceSettings", &changed),
        ("rateLimitDefaults", &view["legacy"]["defaults"]),
        ("providerProfiles", &view["legacy"]["profiles"]),
        ("requestRetry", &view["waitForCooldown"]["maxRetries"]),
        (
            "maxRetryIntervalSec",
            &view["waitForCooldown"]["maxRetryWaitSec"],
        ),
    ] {
        native::put(db, "settings", key, value)?;
    }
    Ok(view)
}

pub fn routes() -> Router<App> {
    Router::new()
        .route(
            "/api/resilience/model-cooldowns",
            get(model_locks::handle).delete(model_locks::handle),
        )
        .route(
            "/api/providers/health-autopilot",
            get(monitoring::autopilot::handle),
        )
        .route(
            "/api/providers/health-autopilot/actions",
            axum::routing::post(monitoring::autopilot::apply),
        )
        .route(
            "/api/monitoring/model-health",
            get(monitoring::models::handle),
        )
        .route("/api/providers/health-matrix", get(monitoring::handle))
        .route("/api/resilience/connections", get(connections::handle))
        .route("/api/resilience", get(state).patch(state))
        .route(
            "/api/resilience/cooldowns",
            get(cooldowns::handler).post(cooldowns::handler),
        )
        .route("/api/resilience/reset", post(state))
        .route("/api/monitoring/health", axum::routing::delete(state))
        .route("/api/policies", get(state).post(state))
        .route("/api/compliance/audit-log", get(state))
        .route("/api/usage/combo-trace/{id}", get(crate::combo_trace::read))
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
            "/api/compliance/audit-log" => return audit(&tx, &q),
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
            "/api/policies" => {
                let cb = rows(&tx, "SELECT * FROM domain_circuit_breakers", [])?;
                let locks = rows(
                    &tx,
                    "SELECT identifier,locked_until FROM domain_lockout_state WHERE locked_until>unixepoch()*1000",
                    [],
                )?;
                json!({"circuitBreakers":cb,"lockedIdentifiers":locks})
            }
            _ if method == Method::PATCH => {
                let patch = match validation::normalize("resilience", data) {
                    Ok(v) => v,
                    Err(e) => return Ok(bad(e)),
                };
                let mut view = apply_profile(&tx, &patch)?;
                view["ok"] = true.into();
                view
            }
            _ => resolved(&tx, None)?,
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

fn audit(db: &Connection, query: &BTreeMap<String, String>) -> Result<Response> {
    let page = |name: &str, fallback: i64, min: i64, max: i64| {
        query
            .get(name)
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(fallback)
            .clamp(min, max)
    };
    let limit = page("limit", 50, 1, 500);
    let offset = page("offset", 0, 0, 10000);
    let param = |name: &str, alias: &str| {
        query
            .get(name)
            .filter(|s| !s.is_empty())
            .or_else(|| query.get(alias))
            .filter(|s| !s.is_empty())
    };
    // Keep the HTTP code in details. The dashboard filters on semantic status strings.
    let source =
        "FROM (SELECT id, created timestamp, method action, 'dashboard' actor, path target,
        'api' resource_type, NULL request_id, NULL ip_address, status code, elapsed, NULL metadata,
        CASE WHEN status >= 400 THEN 'error' ELSE 'success' END AS status FROM native_audit
        UNION ALL SELECT -id,created,action,'dashboard',target,'quota',request_id,NULL,200,0,metadata,'success' FROM native_quota_audit)
        WHERE (?1 IS NULL OR action LIKE '%'||?1||'%')
        AND (?2 IS NULL OR actor LIKE '%'||?2||'%')
        AND (?3 IS NULL OR target LIKE '%'||?3||'%')
        AND (?4 IS NULL OR resource_type LIKE '%'||?4||'%')
        AND (?5 IS NULL OR status LIKE '%'||?5||'%')
        AND (?6 IS NULL OR request_id LIKE '%'||?6||'%')
        AND (?7 IS NULL OR datetime(timestamp)>=datetime(?7))
        AND (?8 IS NULL OR datetime(timestamp)<=datetime(?8))
        AND (?9=0 OR action IN ('DELETE','PUT','PATCH') OR code>=400)";
    let args = params![
        query.get("action"),
        query.get("actor"),
        query.get("target"),
        param("resourceType", "resource_type"),
        query.get("status"),
        param("requestId", "request_id"),
        param("from", "since"),
        param("to", "until"),
        query.get("level").is_some_and(|v| v == "high")
    ];
    let total: i64 = db.query_row(&format!("SELECT count(*) {source}"), args, |row| row.get(0))?;
    let mut entries = rows(
        db,
        &format!("SELECT * {source} ORDER BY timestamp DESC,id DESC LIMIT {limit} OFFSET {offset}"),
        args,
    )?;
    for row in &mut entries {
        let details = row
            .get("metadata")
            .cloned()
            .unwrap_or_else(|| json!({"statusCode":row["code"],"durationMs":row["elapsed"]}));
        row["createdAt"] = row["timestamp"].clone();
        row["details"] = details.clone();
        row["metadata"] = details;
        row["resource_type"] = row["resourceType"].clone();
        row.as_object_mut().unwrap().remove("elapsed");
        row.as_object_mut().unwrap().remove("code");
        for field in ["requestId", "request_id", "ip", "ip_address"] {
            if row.get(field).is_none() {
                row[field] = Value::Null;
            }
        }
    }
    Ok((
        [
            ("x-total-count", total.to_string()),
            ("x-page-limit", limit.to_string()),
            ("x-page-offset", offset.to_string()),
        ],
        Json(entries),
    )
        .into_response())
}
