mod cache_health;
pub(crate) mod calls;
mod providers;
mod receipts;
pub(crate) use providers::ProviderReports;
mod history;
use super::*;
use crate::native::rows;
use axum::extract::Query;
pub(crate) use history::combo_latency;
use rusqlite::{Connection, params};
use std::collections::BTreeMap;
type QueryMap = BTreeMap<String, String>;

pub(crate) fn pipeline_enabled(value: Option<&Value>) -> bool {
    let flag = |s: &str| s.trim() == "1" || s.trim().eq_ignore_ascii_case("true");
    if let Ok(setting) = env::var("ENABLE_REQUEST_LOGS") {
        return flag(&setting);
    }
    value.is_some_and(|v| {
        v == true || v.as_f64().is_some_and(|n| n != 0.0) || v.as_str().is_some_and(flag)
    })
}

pub fn routes() -> Router<App> {
    let mut app = Router::new()
        .route("/api/provider-stats", get(providers::stats))
        .route("/api/usage/local-summary", get(receipts::local))
        .route("/api/usage/by-run", get(receipts::by_run))
        .route("/api/usage/cache-health", get(cache_health::report))
        .route(
            "/api/settings/checkin",
            get(providers::checkin).patch(providers::checkin),
        )
        .route("/api/usage/model-latency-stats", get(history::latency))
        .route("/api/usage/requests-by-provider-date", get(history::daily))
        .route("/api/logs/console", get(console))
        .route("/api/logs/detail", get(report).post(action))
        .route("/api/cache/stats", get(report).delete(action))
        .route("/api/combos/metrics", get(report).delete(action))
        .route("/api/settings/cache-metrics", get(report).delete(action))
        .route("/api/models/availability", get(report).post(action))
        .route("/api/usage/provider-limits", get(report).post(refresh))
        .route("/api/rate-limits", get(pace::read).post(pace::toggle));
    for path in [
        "/api/usage/analytics",
        "/api/analytics/diversity",
        "/api/usage/logs",
        "/api/usage/request-logs",
        "/api/usage/call-logs",
        "/api/usage/call-logs/{id}",
        "/api/usage/proxy-logs",
        "/api/telemetry/summary",
        "/api/sessions",
        "/api/providers/client",
        "/api/providers/expiration",
        "/api/token-health",
        "/api/health/degradation",
        "/api/cache",
        "/api/cache/entries",
        "/api/search/providers",
        "/api/search/stats",
    ] {
        app = app.route(path, get(report));
    }
    app
}
const SOURCE: &str = "FROM native_usage_totals u LEFT JOIN provider_connections c ON c.id=u.connection_id WHERE unixepoch(timestamp)>=?1";
const TOTALS: &str = "coalesce(sum(u.requests),0) requests, coalesce(sum(tokens_input),0) prompt_tokens, coalesce(sum(tokens_output),0) completion_tokens,coalesce(sum(tokens_input+tokens_output),0) total_tokens,total(cost) cost,total(cost) total_cost";
pub(crate) fn stats(db: &Connection, range: &str, history: bool) -> Result<Value> {
    let days = match range {
        "1d" => 1,
        "7d" => 7,
        "30d" => 30,
        "90d" => 90,
        "ytd" => {
            use chrono::Datelike;
            chrono::Utc::now().ordinal() as i64
        }
        _ => 0,
    };
    let since = if days > 0 {
        chrono::Utc::now().timestamp() - days * 86400
    } else {
        0
    };
    let mut result = if history {
        json!({})
    } else {
        json!({"range":range})
    };
    let mut sum=rows(db,&format!("SELECT {TOTALS},count(distinct model) unique_models,count(distinct connection_id) unique_accounts,count(distinct api_key_id) unique_api_keys {SOURCE}"),[since])?.pop().unwrap();
    sum["totalRequests"] = sum["requests"].clone();
    for (name, col, key) in [
        ("byProvider", "u.provider", "provider"),
        ("byModel", "model", "model"),
        ("byAccount", "coalesce(c.name,connection_id)", "account"),
        ("byApiKey", "coalesce(api_key_name,api_key_id)", "apiKey"),
    ] {
        let mut group = rows(
            db,
            &format!(
                "SELECT {col} AS \"{key}\", {TOTALS} {SOURCE} and {col} is not null GROUP BY {col} ORDER BY total_tokens DESC"
            ),
            [since],
        )?;
        if history {
            result[name] = json!({});
            for r in group {
                let id = r[key].as_str().unwrap().to_string();
                result[name][id] = r;
            }
        } else {
            for r in &mut group {
                r["pct"] = json!(format!(
                    "{:.1}",
                    100. * r["totalTokens"].as_f64().unwrap()
                        / sum["totalTokens"].as_f64().unwrap().max(1.)
                ));
            }
            result[name] = json!(group);
        }
    }
    if history {
        let cache=rows(db,&format!("SELECT sum(tokens_cache_read) cached,coalesce(sum(cache_missing),0)=0 complete {SOURCE}"),[since])?.pop().unwrap();
        result["totalCachedInputTokens"] = cache["cached"].clone();
        result["totalCachedInputTokensComplete"] = json!(cache["complete"] == 1);
        result["estimated"] = json!(false);
        result["unknownEvidence"] = json!(false);
        result["totalPromptTokens"] = sum["promptTokens"].clone();
        result["totalCompletionTokens"] = sum["completionTokens"].clone();
        result["totalRequests"] = sum["requests"].clone();
        result["totalCost"] = sum["cost"].clone();
        result["pending"] = json!({"byAccount":{},"byModel":{}});
        result["activeRequests"] = json!([]);
        result["last10Minutes"] = json!(rows(
            db,
            &format!(
                "SELECT strftime('%Y-%m-%dT%H:%M:00Z',timestamp) time,{TOTALS} {SOURCE} GROUP BY time ORDER BY time"
            ),
            [chrono::Utc::now().timestamp() - 600]
        )?);
        return Ok(result);
    }
    let daily = rows(
        db,
        &format!(
            "SELECT date(timestamp) date,{TOTALS} {SOURCE} GROUP BY date(timestamp) ORDER BY date"
        ),
        [since],
    )?;
    let mut activity = json!({});
    let mut by_day = BTreeMap::new();
    for r in rows(
        db,
        &format!(
            "SELECT date(timestamp) date, model,sum(tokens_input+tokens_output) tokens {SOURCE} AND model IS NOT NULL GROUP BY date(timestamp),model"
        ),
        [since],
    )? {
        let date = r["date"].as_str().unwrap().to_owned();
        let row = by_day.entry(date.clone()).or_insert(json!({"date":date}));
        row[r["model"].as_str().unwrap()] = r["tokens"].clone();
    }
    for day in &daily {
        activity[day["date"].as_str().unwrap()] = day["totalTokens"].clone();
    }
    let mut streak = 0;
    for i in 0..365 {
        let d = (chrono::Utc::now().date_naive() - chrono::Duration::days(i)).to_string();
        if activity[&d].as_u64().unwrap_or_default() > 0 {
            streak += 1
        } else if i > 0 {
            break;
        }
    }
    sum["streak"] = streak.into();
    let mut weekly = vec![];
    let mut counts = Vec::new();
    for (i, day) in ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"]
        .iter()
        .enumerate()
    {
        let mut r=rows(db,&format!("SELECT coalesce(sum(u.requests),0) requests,coalesce(sum(tokens_input+tokens_output),0) total_tokens,coalesce(round(total(tokens_input+tokens_output)/sum(u.requests)),0) avg_tokens {SOURCE} AND strftime('%w',timestamp)=?2"),params![since,i.to_string()])?.pop().unwrap();
        r["day"] = json!(day);
        counts.push(r.as_object_mut().unwrap().remove("requests").unwrap());
        weekly.push(r);
    }
    result["modelNames"] = json!(
        result["byModel"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| &r["model"])
            .collect::<Vec<_>>()
    );
    result["dailyTrend"] = json!(daily);
    result["dailyByModel"] = json!(by_day.into_values().collect::<Vec<_>>());
    result["activityMap"] = activity;
    result["byServiceTier"] = json!(rows(
        db,
        &format!(
            "SELECT coalesce(nullif(u.service_tier,''),'standard') service_tier,{TOTALS} {SOURCE} GROUP BY 1 ORDER BY total_tokens DESC"
        ),
        [since]
    )?);
    result["errorBreakdown"] = json!(rows(
        db,
        &format!(
            "SELECT coalesce(u.error_code,'unknown') type,sum(u.requests) count {SOURCE} AND u.success=0 GROUP BY 1 ORDER BY 2 DESC"
        ),
        [since]
    )?);
    result["hasUtcRollups"] = json!(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM native_usage_rollup WHERE unixepoch(timestamp)>=?)",
        [since],
        |r| r.get::<_, bool>(0)
    )?);
    result["includesFlatRateEstimates"] = json!(false);
    result["weeklyCounts"] = json!(counts);
    result["weeklyTokens"] = json!(weekly.iter().map(|r| &r["totalTokens"]).collect::<Vec<_>>());
    result["weeklyPattern"] = json!(weekly);
    result["summary"] = sum;
    Ok(result)
}
pub async fn history(app: App) -> Response {
    app.store
        .run(|db| Ok(Json(stats(db, "all", true)?).into_response()))
        .await
        .unwrap_or_else(internal)
}
fn combo_metrics(db: &Connection) -> Result<Value> {
    let mut m = json!({});
    for r in rows(
        db,
        "SELECT combo_name,count(*) total_requests,round(avg(duration)) avg_latency_ms,avg(status BETWEEN 200 AND 299) success_rate FROM call_logs WHERE combo_name IS NOT NULL AND rowid>coalesce((SELECT max(CAST(value AS INTEGER)) FROM key_value WHERE namespace='comboReset' AND key IN ('',combo_name)),0) GROUP BY combo_name",
        [],
    )? {
        let name = r["comboName"].as_str().unwrap().to_string();
        m[name] = r;
    }
    Ok(m)
}
pub(crate) fn telemetry(db: &Connection, window_ms: u32) -> Result<Value> {
    let mut summary = telemetry_with_average(db, window_ms)?;
    summary.as_object_mut().unwrap().remove("avg");
    Ok(summary)
}
fn telemetry_with_average(db: &Connection, window_ms: u32) -> Result<Value> {
    let samples = rows(
        db,
        "SELECT latency_ms,ttft_ms FROM usage_history WHERE julianday(timestamp)>=julianday('now')-?/86400000.0 ORDER BY id DESC LIMIT 1000",
        [window_ms],
    )?;
    let dist = |mut values: Vec<u64>| {
        values.sort_unstable();
        let n = values.len();
        let p = |k: usize| {
            values
                .get((n * k).div_ceil(100).saturating_sub(1))
                .copied()
                .unwrap_or(0)
        };
        json!({"count":n,"p50":p(50),"p95":p(95),"p99":p(99),"avg":(values.iter().map(|v|*v as f64).sum::<f64>()/n.max(1) as f64).round() as u64})
    };
    let mut total = dist(
        samples
            .iter()
            .filter_map(|r| r["latencyMs"].as_u64())
            .collect(),
    );

    let mut phases = json!({});
    for key in ["connect", "stream"] {
        let times = samples
            .iter()
            .filter_map(|r| {
                let first = r["ttftMs"].as_u64()?;
                Some(if key == "connect" {
                    first
                } else {
                    r["latencyMs"].as_u64()?.saturating_sub(first)
                })
            })
            .collect::<Vec<_>>();
        if !times.is_empty() {
            let mut metrics = dist(times);
            metrics.as_object_mut().unwrap().remove("p99");
            phases[key] = metrics;
        }
    }
    total["phaseBreakdown"] = phases;
    Ok(total)
}
async fn report(
    State(app): State<App>,
    uri: axum::http::Uri,
    Query(q): Query<QueryMap>,
) -> Response {
    let uptime = app
        .server
        .as_ref()
        .map_or(0, |s| s.started.elapsed().as_secs());
    let pace = if uri.path() == "/api/sessions" {
        app.server.as_ref().unwrap().pace.overview().await
    } else {
        Value::Null
    };
    let search_cache = if uri.path() == "/api/search/stats" {
        app.server.as_ref().unwrap().search.stats().await
    } else {
        Value::Null
    };
    let active = if uri.path() == "/api/cache" {
        app.server.as_ref().unwrap().cache.active().await
    } else {
        0
    };
    let handle = move |db: &rusqlite::Connection| -> Result<Response> {
        let path = uri.path();
        if path.starts_with("/api/cache") {
            db.execute(
                "DELETE FROM semantic_cache WHERE julianday(expires_at)<=julianday('now')",
                [],
            )?;
        }
        let number =
            |name: &str, d: u32| q.get(name).and_then(|s| s.parse::<u32>().ok()).unwrap_or(d);
        let limit = number("limit", 200).clamp(1, 1000);
        let v = match path {
            "/api/usage/analytics" => {
                stats(db, q.get("range").map_or("30d", String::as_str), false)?
            }
            "/api/analytics/diversity" => {
                let mut providers = json!({});
                let mut score = 1.;
                let mut total = 0;
                for row in rows(
                    db,
                    "SELECT provider,count(*) count,count(*)*1.0/sum(count(*)) OVER() share FROM (SELECT provider FROM usage_history WHERE provider IS NOT NULL AND unixepoch(timestamp)>unixepoch()-3600 ORDER BY id DESC LIMIT 200) GROUP BY provider",
                    [],
                )? {
                    let id = row["provider"].as_str().unwrap().to_owned();
                    total += row["count"].as_i64().unwrap();
                    score -= row["share"].as_f64().unwrap().powi(2);
                    providers[id] = row;
                }
                json!({"score":score,"totalRequests":total,"providers":providers,"windowSize":200,"ttlMs":3600000})
            }
            "/api/telemetry/summary" => {
                let mut summary = telemetry_with_average(db, number("windowMs", 300000))?;
                native::observability::enrich(db, &mut summary, uptime)?;
                summary["totalRequests"] = summary["count"].clone();
                summary["avgLatencyMs"] = summary["avg"].clone();
                summary["errorRate"] = json!(
                    100.0
                        * summary["quotaMonitor"]["errors"]
                            .as_f64()
                            .unwrap_or_default()
                        / summary["count"].as_f64().unwrap_or_default().max(1.)
                );
                summary
            }
            "/api/usage/call-logs" => calls::list(db, &q, limit)?,
            "/api/usage/request-logs" | "/api/usage/logs" => json!(rows(
                db,
                "SELECT * FROM usage_history ORDER BY id DESC LIMIT ?",
                [limit]
            )?),
            "/api/usage/proxy-logs" => json!(rows(
                db,
                "SELECT * FROM proxy_logs ORDER BY timestamp DESC LIMIT ?",
                [limit]
            )?),
            "/api/logs/detail" => {
                let logs = rows(
                    db,
                    "SELECT * FROM request_detail_logs ORDER BY timestamp DESC LIMIT ? OFFSET ?",
                    [limit, number("offset", 0)],
                )?;
                let total: i64 =
                    db.query_row("SELECT count(*) FROM request_detail_logs", [], |r| r.get(0))?;
                json!({"logs":logs,"total":total,"enabled":pipeline_enabled(dashboard::values(db,"settings")?.get("call_log_pipeline_enabled"))})
            }
            "/api/sessions" => {
                let sessions = rows(
                    db,
                    "SELECT session id,key_id api_key_id,max(at)*1000 last_active_at,count(*) requests FROM native_requests WHERE session IS NOT NULL AND at>unixepoch()-86400 GROUP BY key_id,session",
                    [],
                )?;
                let mut keys = json!({});
                for s in &sessions {
                    let id = s["apiKeyId"].as_str().unwrap();
                    keys[id] = json!(keys[id].as_u64().unwrap_or(0) + 1);
                }
                let exclusive=rows(db,"SELECT 'lease:'||l.connection_id session_id,NULL age_ms,l.connection_id,coalesce(nullif(c.display_name,''),c.name) connection_name,
                    (SELECT count(*) FROM usage_history u WHERE u.connection_id=l.connection_id AND julianday(u.timestamp)>=julianday(l.acquired_at)) request_count
                    FROM exclusive_connection_leases l LEFT JOIN provider_connections c ON c.id=l.connection_id WHERE l.state='ACTIVE' AND julianday(l.expires_at)>julianday('now')",[])?;
                let exclusive: Vec<_> = exclusive
                    .into_iter()
                    .map(|mut row| {
                        row["leaseBacked"] = json!(true);
                        row["active"] = json!(
                            pace[row["connectionId"].as_str().unwrap()]["running"]
                                .as_u64()
                                .unwrap_or_default()
                                > 0
                        );
                        row
                    })
                    .collect();
                json!({"sessions":sessions,"count":sessions.len(),"byApiKey":keys,"exclusiveSessions":exclusive})
            }
            "/api/combos/metrics" => {
                let mut m = combo_metrics(db)?;
                if let Some(name) = q.get("combo") {
                    m = m[name].clone()
                }
                json!({"metrics":m})
            }
            "/api/providers/client" => {
                json!({"connections":rows(db,"SELECT id,name,provider,auth_type,is_active,priority,test_status,expires_at FROM provider_connections ORDER BY priority",[])?})
            }
            "/api/providers/expiration" => {
                let list = rows(
                    db,
                    "SELECT id,name,provider,expires_at,unixepoch(expires_at)-unixepoch() remaining_seconds FROM provider_connections WHERE expires_at IS NOT NULL ORDER BY expires_at",
                    [],
                )?;
                let expired = list
                    .iter()
                    .filter(|r| r["remainingSeconds"].as_i64().is_some_and(|n| n < 0))
                    .count();
                json!({"list":list,"summary":{"total":list.len(),"expired":expired}})
            }
            "/api/token-health" => {
                let (total,healthy,errored,last):(i64,i64,i64,Option<String>)=db.query_row("SELECT count(*),count(*) FILTER(WHERE last_error IS NULL OR test_status='active'),count(*) FILTER(WHERE test_status='error' OR last_error_type='token_refresh_failed'),max(last_health_check_at) FROM provider_connections WHERE auth_type='oauth' AND is_active=1 AND length(refresh_token)>0",[],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?)))?;
                json!({"total":total,"healthy":healthy,"errored":errored,"warning":(total-healthy-errored).max(0),"lastCheckAt":last,"status":if errored>0{"error"}else if healthy<total{"warning"}else{"healthy"}})
            }
            "/api/health/degradation" => {
                let features = rows(
                    db,
                    "SELECT provider name,last_error reason, last_error_at since FROM provider_connections WHERE is_active=1 AND last_error IS NOT NULL AND last_error<>''",
                    [],
                )?;
                let summary = json!({"full":0,"reduced":features.len(),"minimal":0,"default":0});
                if q.get("summary").is_some_and(|s| s == "true") {
                    json!({"summary":summary,"isDegraded":!features.is_empty()})
                } else {
                    json!({"features":features,"summary":summary,"active":!features.is_empty()})
                }
            }
            "/api/models/availability" => {
                let models = rows(
                    db,
                    "SELECT provider,model,max(timestamp) last_failure FROM usage_history WHERE unixepoch(timestamp)>unixepoch()-600 AND id>coalesce((SELECT CAST(value AS INTEGER) FROM key_value WHERE namespace='availabilityReset' AND key=json_array(provider,model)),0) GROUP BY provider,model HAVING sum(success)=0",
                    [],
                )?;
                json!({"models":models,"unavailableCount":models.len()})
            }
            "/api/usage/provider-limits" => {
                let mut caches = json!({});
                for row in rows(
                    db,
                    "SELECT connection_id,window_key,remaining_percentage,next_reset_at,max(created_at) last_sync FROM quota_snapshots GROUP BY connection_id,window_key",
                    [],
                )? {
                    if let (Some(id), Some(window)) =
                        (row["connectionId"].as_str(), row["windowKey"].as_str())
                    {
                        caches[id][window] = row.clone();
                    }
                }
                json!({"caches":caches,"intervalMinutes":maintenance::interval_minutes(),"lastAutoSyncAt":maintenance::last_limits(db)?})
            }
            "/api/search/providers" => search::directory(db, true)?,
            "/api/search/stats" => {
                let mut providers = json!({});
                for row in rows(
                    db,
                    "SELECT provider,count(*) requests,cast(avg(duration) AS INTEGER) avg_latency_ms,count(*) FILTER(WHERE status<400 AND coalesce(response_body,'')<>'{\"cached\":true}') billable FROM call_logs WHERE request_type='search' AND provider IS NOT NULL GROUP BY provider",
                    [],
                )? {
                    let name = row["provider"].as_str().unwrap();
                    let price = search::PROVIDERS
                        .get(name)
                        .and_then(|v| v["costPerQuery"].as_f64())
                        .unwrap_or_default();
                    providers[name] = json!({"requests":row["requests"],"avg_latency_ms":row["avgLatencyMs"],"total_cost":(price*row["billable"].as_f64().unwrap_or_default()*10000.).round()/10000.});
                }
                let recent=rows(db,"SELECT timestamp,provider,request_body FROM call_logs WHERE request_type='search' ORDER BY timestamp DESC,rowid DESC LIMIT 10",[])?.into_iter().map(|r|{
                    let mut filters=r["requestBody"].as_str().and_then(|s|serde_json::from_str::<serde_json::Map<String,Value>>(s).ok()).unwrap_or_default();
                    let query=filters.remove("query").unwrap_or(json!(""));
                    filters.remove("provider");
                    json!({"query":query,"filters":filters,"provider":r["provider"],"timestamp":r["timestamp"]})
                }).collect::<Vec<_>>();
                json!({"cache":search_cache,"providers":providers,"recent_searches":recent})
            }
            "/api/cache/entries" => {
                let page = number("page", 1).max(1);
                let query = format!("%{}%", q.get("search").map_or("", String::as_str));
                let total: u64 = db.query_row(
                    "SELECT count(*) FROM semantic_cache WHERE model LIKE ?",
                    [&query],
                    |r| r.get(0),
                )?;
                let entries = rows(
                    db,
                    "SELECT id,signature,model,tokens_saved,hit_count,created_at,expires_at FROM semantic_cache WHERE model LIKE ? ORDER BY created_at DESC LIMIT ? OFFSET ?",
                    params![query, limit, u64::from(page - 1) * u64::from(limit)],
                )?;
                json!({"entries":entries,"pagination":{"page":page,"limit":limit,"total":total,"totalPages":total.div_ceil(limit.into())}})
            }
            "/api/cache" | "/api/cache/stats" | "/api/settings/cache-metrics" => {
                let stats = cache::stats(db)?;
                let prompt = prompt_metrics(db)?;
                if path == "/api/cache" {
                    let settings = dashboard::values(db, "settings")?;
                    let hours = number("trendHours", 24).clamp(1, 720);
                    json!({"config":{"semanticCacheEnabled":settings.get("semanticCacheEnabled")!=Some(&Value::Bool(false))},"semanticCache":stats,"promptCache":prompt,"idempotency":{"activeKeys":active,"windowMs":cache::window(&settings).as_millis()},"trend":rows(db,"SELECT strftime('%Y-%m-%dT%H:00:00Z',timestamp) hour,count(*) requests,count(*) FILTER(WHERE tokens_cache_read>0 OR tokens_cache_creation>0) cached_requests,sum(tokens_input) input_tokens,sum(tokens_cache_read) cached_tokens,sum(tokens_cache_creation) cache_creation_tokens FROM usage_history WHERE unixepoch(timestamp)>=unixepoch()-?*3600 GROUP BY hour ORDER BY hour DESC",[hours])?})
                } else if path.ends_with("stats") {
                    cache::capacity_stats(db, &stats)?
                } else {
                    prompt
                }
            }
            _ => return calls::detail(db, path.rsplit('/').next().unwrap()),
        };
        Ok(Json(v).into_response())
    };
    app.store.run(handle).await.unwrap_or_else(internal)
}

// Build a console view from native request logs. Never include bodies, query strings or keys.
async fn console(State(app): State<App>, Query(q): Query<QueryMap>) -> Response {
    let limit = q
        .get("limit")
        .and_then(|v| v.parse::<u32>().ok())
        .filter(|n| *n > 0)
        .unwrap_or(500)
        .min(2000);
    let range = match q.get("range").map(String::as_str) {
        Some("1h") => 3600_i64,
        Some("24h") => 86400,
        Some("7d") => 604800,
        None | Some("all") => i64::MAX,
        _ => return bad("Invalid log history query."),
    };
    let minimum = match q.get("level").map(String::as_str) {
        Some("fatal") => 600,
        Some("error") => 500,
        Some("warn") => 400,
        None | Some("all" | "trace" | "debug" | "info") => 0,
        _ => return bad("Invalid log history query."),
    };
    let component = q
        .get("component")
        .map(|s| s.to_lowercase())
        .unwrap_or_default();
    app.store.run(move|db|{
        let mut entries=rows(db,"SELECT timestamp,component,CASE WHEN status>=500 THEN 'error' WHEN status>=400 THEN 'warn' ELSE 'info' END AS level,printf('%s %s %d (%dms)',method,path,status,elapsed) AS msg FROM (
          SELECT created AS timestamp, 'dashboard' AS component,method,path,status,elapsed FROM native_audit
          UNION ALL SELECT timestamp,'gateway',method,path,status,duration FROM call_logs
        ) WHERE unixepoch(timestamp)>=unixepoch('now')-? AND status>=? AND instr(component,?)>0 ORDER BY timestamp DESC LIMIT ?",params![range,minimum,component,limit])?;
        entries.reverse();
        for entry in &mut entries{entry["message"]=entry["msg"].clone();}
        Ok(([("cache-control","no-store, no-cache, must-revalidate")],Json(entries)).into_response())
    }).await.unwrap_or_else(internal)
}

// Reset derived views by recording their high-water marks. The original log
// rows are also used for billing and must remain intact.
async fn action(
    State(app): State<App>,
    uri: axum::http::Uri,
    Query(q): Query<QueryMap>,
    bytes: axum::body::Bytes,
) -> Response {
    let path = uri.path().to_owned();
    let data: Value = match serde_json::from_slice(&bytes) {
        Ok(v) => v,
        Err(_) if path == "/api/logs/detail" => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error":"Invalid JSON body"})),
            )
                .into_response();
        }
        Err(_) => Value::Null,
    };
    let out=app.store.run(move|db|{
        let tx=db.unchecked_transaction()?;
        let result=match path.as_str(){
            "/api/logs/detail"=>{
                if !data.is_object(){return Ok((StatusCode::BAD_REQUEST,Json(json!({"error":"Request body must be a JSON object"}))).into_response())}
                let enabled=data["enabled"]==true || data["enabled"]=="1";
                for (ns,key) in [("settings","call_log_pipeline_enabled"),("settings","detailed_logs_enabled"),("databaseSettings","logs.detailedLogsEnabled"),("databaseSettings","logs.callLogPipelineEnabled")]{
                    native::put(&tx,ns,key,&json!(enabled))?;
                }
                json!({"success":true,"enabled":enabled,"message":if enabled{"Pipeline capture enabled. New request artifacts will include per-stage payloads."}else{"Pipeline capture disabled."}})
            }
            "/api/cache/stats"=>{
                tx.execute("DELETE FROM semantic_cache",[])?;
                tx.execute("UPDATE native_cache_stats SET hits=0,misses=0,saved=0,evictions=0",[])?;
                json!({"success":true,"message":"Cache cleared"})
            }
            "/api/combos/metrics"=>{
                let key=q.get("combo").map_or("",String::as_str);
                let n:i64=tx.query_row("SELECT coalesce(max(rowid),0) FROM call_logs",[],|r|r.get(0))?;
                native::put(&tx,"comboReset",key,&json!(n))?;
                json!({"success":true,"message":if key.is_empty(){"All combo metrics reset".to_string()}else{format!("Metrics reset for {key}")}})
            }
            "/api/models/availability"=>{
                let (Some(provider),Some(model))=(data["provider"].as_str().filter(|s|!s.is_empty()),data["model"].as_str().filter(|s|!s.is_empty()))else{return Ok(bad("Expected provider and model"))};
                let key:String=tx.query_row("SELECT json_array(?,?)",[provider,model],|r|r.get(0))?;
                let (n,removed):(i64,bool)=tx.query_row("SELECT coalesce(max(id),0),count(*)>0 AND coalesce(sum(success),0)=0 FROM usage_history WHERE provider=? AND model=? AND unixepoch(timestamp)>unixepoch()-600 AND id>coalesce((SELECT CAST(value AS INTEGER) FROM key_value WHERE namespace='availabilityReset' AND key=?),0)",[provider,model,&key],|r|Ok((r.get(0)?,r.get(1)?)))?;
                if removed{native::put(&tx,"availabilityReset",&key,&json!(n))?;}
                json!({"success":true,"removed":removed})
            }
            _=>{
                let n:i64=tx.query_row("SELECT coalesce(max(id),0) FROM usage_history",[],|r|r.get(0))?;
                native::put(&tx,"metricReset","prompt",&json!(n))?;
                Value::Null
            }
        };
        tx.commit()?;
        Ok(Json(result).into_response())
    }).await;
    match out {
        Ok(_) if uri.path() == "/api/settings/cache-metrics" => {
            report(State(app), uri, Query(QueryMap::new())).await
        }
        _ => out.unwrap_or_else(internal),
    }
}

async fn refresh(State(app): State<App>, uri: axum::http::Uri) -> Response {
    let (total, errors) = match maintenance::limits(&app, false).await {
        Ok(v) => v,
        Err(e) => return internal(e),
    };
    let response = report(State(app), uri, Query(QueryMap::new())).await;
    if !response.status().is_success() {
        return response;
    }
    let Ok(bytes) = axum::body::to_bytes(response.into_body(), 8 * 1024 * 1024).await else {
        return error(StatusCode::INTERNAL_SERVER_ERROR, "Cache too large");
    };
    let mut data: Value = serde_json::from_slice(&bytes).unwrap_or_default();
    data["total"] = total.into();
    data["succeeded"] = (total - errors.len()).into();
    data["failed"] = errors.len().into();
    data["errors"] = Value::Object(
        errors
            .into_iter()
            .filter_map(|e| Some((e["connectionId"].as_str()?.to_owned(), e["error"].clone())))
            .collect(),
    );
    Json(data).into_response()
}

pub fn prompt_metrics(db: &Connection) -> Result<Value> {
    let mut prompt=rows(db,"SELECT count(*) total_requests,count(*) FILTER(WHERE tokens_cache_read>0 OR tokens_cache_creation>0) requests_with_cache_control,coalesce(sum(tokens_input) FILTER(WHERE tokens_cache_read>0 OR tokens_cache_creation>0),0) total_input_tokens,sum(tokens_cache_read) total_cached_tokens,sum(tokens_cache_creation) total_cache_creation_tokens,count(tokens_cache_read) reads,count(tokens_cache_creation) writes FROM usage_history WHERE id>coalesce((SELECT CAST(value AS INTEGER) FROM key_value WHERE namespace='metricReset' AND key='prompt'),0)",[])?.pop().unwrap();
    // SQL SUM on an empty window is unknown. Keep null on the wire.
    for key in ["totalCachedTokens", "totalCacheCreationTokens"] {
        prompt
            .as_object_mut()
            .unwrap()
            .entry(key)
            .or_insert(Value::Null);
    }
    prompt["byProvider"] = cache::by_provider(db)?;
    prompt["byStrategy"] = if prompt["requestsWithCacheControl"].as_i64().unwrap_or(0) > 0 {
        json!({"direct":{"requests":prompt["requestsWithCacheControl"],"inputTokens":prompt["totalInputTokens"],"cachedTokens":prompt["totalCachedTokens"],"cacheCreationTokens":prompt["totalCacheCreationTokens"]}})
    } else {
        json!({})
    };
    prompt["tokensSaved"] = prompt["totalCachedTokens"].clone();
    let saved = prompt["tokensSaved"].as_f64().unwrap_or_default();
    prompt["estimatedCostSaved"] = json!((saved / 1_000_000.0 * 3.0 * 0.9 * 100.0).round() / 100.0);
    let reads = prompt["reads"] == prompt["totalRequests"];
    let writes = prompt["writes"] == prompt["totalRequests"];
    prompt.as_object_mut().unwrap().remove("reads");
    prompt.as_object_mut().unwrap().remove("writes");
    prompt["estimated"] = json!(false);
    prompt["totalCachedTokensComplete"] = json!(reads);
    prompt["totalCacheCreationTokensComplete"] = json!(writes);
    prompt["savingsComplete"] = json!(reads && writes);
    if prompt["tokensSaved"].is_null() {
        prompt["estimatedCostSaved"] = Value::Null;
    }
    prompt["lastUpdated"] = json!(chrono::Utc::now());
    Ok(prompt)
}
