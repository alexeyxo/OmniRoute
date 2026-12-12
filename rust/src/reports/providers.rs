use super::*;
use crate::agents::discovery::DATA;
use axum::{
    body::Bytes,
    http::{HeaderMap, Method},
};
use chrono::{SecondsFormat, Utc};
use std::{collections::VecDeque, sync::LazyLock, time::Instant};

pub(super) async fn checkin(
    State(app): State<App>,
    headers: HeaderMap,
    method: Method,
    raw: Bytes,
) -> Response {
    if !auth::valid(&app, &headers) {
        return error(StatusCode::UNAUTHORIZED, "Authentication required");
    }
    let change = if method == Method::PATCH {
        let parsed = serde_json::from_slice::<Value>(&raw).ok().and_then(|v| {
            if v.as_object()?.len() != 2 {
                return None;
            }
            let id = v["provider"].as_str()?;
            matches!(id, "codebuddy-cn" | "qoder")
                .then_some((id.to_owned(), v["enabled"].as_bool()?))
        });
        if parsed.is_none() {
            return history::query_error("Invalid daily credit check-in settings.");
        }
        parsed
    } else {
        None
    };
    app.store.run(move|db|{
        let tx=db.unchecked_transaction()?;
        if let Some((provider,enabled))=change{
            if enabled{
                tx.execute("INSERT INTO daily_check_in_enabled_providers(provider) VALUES (?) ON CONFLICT DO NOTHING",[provider])?;
            }else{
                tx.execute("DELETE FROM daily_check_in_enabled_providers WHERE provider=?",[provider])?;
            }
        }
        let mut result=json!({});
        for id in ["codebuddy-cn","qoder"]{
            let enabled=tx.query_row("SELECT EXISTS(SELECT 1 FROM daily_check_in_enabled_providers WHERE provider=?)",[id],|r|r.get::<_,bool>(0))?;
            result[id]=json!({"enabled":enabled,"outcomes":{}});
        }
        for row in rows(&tx,"SELECT provider,outcome,count(*) n FROM daily_check_in_attempts
            WHERE claim_day=date('now','+8 hours') AND provider IN ('qoder','codebuddy-cn')
            GROUP BY provider,outcome",[])?{
            result[row["provider"].as_str().unwrap()]["outcomes"][row["outcome"].as_str().unwrap()]=row["n"].clone();
        }
        tx.commit()?;
        Ok(Json(result).into_response())
    }).await.unwrap_or_else(internal)
}

static NAMES: LazyLock<BTreeMap<&str, &str>> = LazyLock::new(|| {
    DATA["providers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| (p["id"].as_str().unwrap(), p["name"].as_str().unwrap()))
        .collect()
});
const FILTER: &str = "FROM call_logs c LEFT JOIN provider_nodes pn ON pn.id=c.provider
 WHERE (c.request_type IS NULL OR c.request_type <> 'upstream_http_attempt')
 AND c.provider IS NOT NULL AND c.timestamp>=?1
 AND (c.provider IN (SELECT value FROM json_each(?2))
      OR EXISTS (SELECT 1 FROM provider_connections pc WHERE pc.provider=c.provider))";
fn aggregate(db: &Connection, days: u32) -> Result<Bytes> {
    let at = (Utc::now() - chrono::Duration::days(days.into()))
        .to_rfc3339_opts(SecondsFormat::Millis, true);
    let keyless = DATA["keyless"].to_string();
    let tx = db.unchecked_transaction()?;
    let query = |columns: &str, group: &str| -> Result<Vec<Value>> {
        let sql=format!("SELECT c.provider,pn.name AS node_name,ROUND(AVG(c.duration)) avg_latency_ms,
                    SUM(CASE WHEN c.status>=200 AND c.status<400 THEN 1 ELSE 0 END) successful_requests,
                    {columns} {FILTER} {group}");
        let mut entries = rows(&tx, &sql, params![at, keyless])?;
        for row in &mut entries {
            for key in [
                "nodeName",
                "avgLatencyMs",
                "totalTokensIn",
                "totalTokensOut",
            ] {
                if !row["model"].is_null() && key.starts_with("totalTokens") {
                    continue;
                }
                if row.get(key).is_none() {
                    row[key] = Value::Null;
                }
            }
            let id = row["provider"].as_str().unwrap_or_default();
            let name = row["nodeName"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| NAMES.get(id).copied().unwrap_or(id));
            row["provider"] = json!(name);
        }
        Ok(entries)
    };
    let providers = query(
        "COUNT(*) total_requests,SUM(c.tokens_in) total_tokens_in,SUM(c.tokens_out) total_tokens_out",
        "AND c.provider!='-' GROUP BY c.provider ORDER BY total_requests DESC",
    )?;
    let models = query(
        "c.model,COUNT(*) requests",
        "AND c.model IS NOT NULL GROUP BY c.provider,c.model ORDER BY c.provider,requests DESC",
    )?;
    let tool_latency = usage::tool_latency::summary(&tx)?;
    let combos = combo_metrics(&tx)?;
    let telemetry = telemetry_with_average(&tx, 300000)?;
    tx.commit()?;
    let result = json!({"providers":providers,"models":models,"comboMetrics":combos,"telemetry":telemetry,"toolLatency":tool_latency,"windowSince":at});
    Ok(Bytes::from(serde_json::to_vec(&result)?))
}

#[derive(Default)]
pub(crate) struct ProviderReports(tokio::sync::Mutex<VecDeque<(u32, Instant, Bytes)>>);
fn millis(name: &str, fallback: u64) -> Duration {
    Duration::from_millis(
        env::var(name)
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(fallback),
    )
}
fn response(body: Bytes, state: &'static str) -> Response {
    (
        [
            ("content-type", "application/json"),
            ("cache-control", "private, no-store"),
            ("x-analytics-cache", state),
        ],
        body,
    )
        .into_response()
}
pub(super) async fn stats(
    State(app): State<App>,
    Query(q): Query<Vec<(String, String)>>,
) -> Response {
    let days = q
        .iter()
        .find(|(k, _)| k == "days")
        .and_then(|(_, s)| s.trim().parse::<f64>().ok())
        .filter(|n| n.is_finite() && *n >= 1.)
        .map_or(7, |n| n.min(365.) as u32);
    let ttl = millis("OMNIROUTE_ANALYTICS_CACHE_TTL_MS", 60000);
    let threshold = millis("OMNIROUTE_ANALYTICS_CACHE_MIN_COMPUTE_MS", 100);
    let arrived = Instant::now();
    let mut cache = app.server.as_ref().unwrap().provider_reports.0.lock().await;
    if !ttl.is_zero()
        && let Some((_, _, body)) = cache
            .iter()
            .find(|(key, at, _)| *key == days && (at.elapsed() < ttl || *at >= arrived))
    {
        return response(body.clone(), "hit");
    }
    let start = Instant::now();
    let bytes = match app.store.run(move |db| aggregate(db, days)).await {
        Ok(body) => body,
        Err(e) => return internal(e),
    };
    if ttl.is_zero() {
        return ([("content-type", "application/json")], bytes).into_response();
    }
    if start.elapsed() >= threshold {
        cache.retain(|(key, at, _)| *key != days && at.elapsed() < ttl);
        if cache.len() >= 32 {
            cache.pop_front();
        }
        cache.push_back((days, Instant::now(), bytes.clone()));
    }
    response(bytes, "miss")
}
