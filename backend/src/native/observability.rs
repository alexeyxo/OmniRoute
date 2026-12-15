use super::*;
use rusqlite::Connection;

pub(super) fn provider_metrics(db: &Connection) -> Result<Value> {
    let mut result = json!({"metrics":{},"familyMetrics":{},"topology":{"providers":[],"lastProvider":"","errorProvider":""}});
    let catalog = &*billing::PUBLIC;
    for (key, fold) in [("metrics", false), ("familyMetrics", true)] {
        let values=rows(db,"WITH calls AS (
            SELECT coalesce(f.value,c.provider) provider_id,c.id,c.timestamp,c.duration,c.status,
              (c.status NOT BETWEEN 200 AND 399 OR c.error_summary IS NOT NULL) failed
            FROM call_logs c LEFT JOIN json_each(?1) f ON f.key=c.provider
            WHERE c.request_type IS NOT 'upstream_http_attempt' AND c.provider!='-'
              AND (c.provider IN (SELECT provider FROM provider_connections) OR c.provider IN (SELECT value FROM json_each(?2)))
        ), ranked AS (
            SELECT *,row_number() OVER(PARTITION BY provider_id ORDER BY timestamp DESC,id DESC) recent,
              row_number() OVER(PARTITION BY provider_id,failed ORDER BY timestamp DESC,id DESC) recent_error FROM calls
        ) SELECT provider_id,count(*) total_requests,count(*) FILTER(WHERE status BETWEEN 200 AND 399) total_successes,
          round(100.0*count(*) FILTER(WHERE status BETWEEN 200 AND 399)/count(*)) success_rate,
          round(avg(duration)) avg_latency_ms,max(timestamp) last_request_at,max(timestamp) FILTER(WHERE failed) last_error_at,
          max(status) FILTER(WHERE recent=1) last_status,max(status) FILTER(WHERE failed AND recent_error=1) last_error_status
          FROM ranked GROUP BY provider_id ORDER BY last_request_at DESC",
          [if fold{catalog["families"].to_string()}else{"{}".into()},catalog["noAuth"].to_string()])?;
        for mut row in values {
            let provider = row.as_object_mut().unwrap().remove("providerId").unwrap();
            let id = provider.as_str().unwrap();
            if !fold {
                let topology = &mut result["topology"];
                topology["providers"]
                    .as_array_mut()
                    .unwrap()
                    .push(json!(id));
                if topology["lastProvider"] == "" {
                    topology["lastProvider"] = json!(id)
                }
                if topology["errorProvider"] == ""
                    && row["lastStatus"]
                        .as_i64()
                        .is_some_and(|s| !(200..400).contains(&s))
                {
                    topology["errorProvider"] = json!(id)
                }
            }
            result[key][id] = row;
        }
    }
    Ok(result)
}

fn quota(db: &Connection) -> Result<Value> {
    let monitors=rows(db,"WITH latest AS (
        SELECT provider,connection_id,window_key,is_exhausted,remaining_percentage,next_reset_at,max(created_at)
        FROM quota_snapshots GROUP BY provider,connection_id,window_key)
        SELECT provider,connection_id,CASE WHEN max(is_exhausted)=1 THEN 'exhausted'
         WHEN min(remaining_percentage)<=10 THEN 'warning' ELSE 'healthy' END status
        FROM latest WHERE next_reset_at IS NULL OR julianday(next_reset_at)>julianday('now') GROUP BY provider,connection_id",[])?;
    let mut counts = json!({"starting":0,"idle":0,"healthy":0,"warning":0,"exhausted":0,"error":0});
    let mut providers = json!({});
    for m in &monitors {
        for (table, k) in [(&mut counts, "status"), (&mut providers, "provider")] {
            let id = m[k].as_str().unwrap();
            table[id] = json!(table[id].as_u64().unwrap_or(0) + 1);
        }
    }
    Ok(
        json!({"active":monitors.len(),"alerting":counts["warning"].as_u64().unwrap()+counts["exhausted"].as_u64().unwrap(),"exhausted":counts["exhausted"],"errors":counts["error"],"statusCounts":counts,"monitors":monitors,"byProvider":providers}),
    )
}
pub(crate) fn enrich(db: &Connection, v: &mut Value, uptime: u64) -> Result<()> {
    let sessions = rows(
        db,
        "SELECT key_id api_key_id,session session_id,count(*) request_count,max(at) last_active_at FROM native_requests WHERE session IS NOT NULL AND at>unixepoch()-86400 GROUP BY key_id,session ORDER BY last_active_at DESC",
        [],
    )?;
    let mut by_key = json!({});
    for s in &sessions {
        let k = s["apiKeyId"].as_str().unwrap_or("unknown");
        by_key[k] = json!(by_key[k].as_u64().unwrap_or_default() + 1);
    }
    let mut monitors = quota(db)?;
    v["memoryUsage"] = panel::metrics::memory_usage();
    v["uptime"] = json!(uptime);
    v["activeConnections"] = json!(sessions.len());
    v["sessions"] = json!({"activeCount":sessions.len(),"stickyBoundCount":0});
    if v.get("system").is_some() {
        v["sessions"]["byApiKey"] = by_key;
        v["sessions"]["top"] = json!(sessions.iter().take(10).collect::<Vec<_>>());
    } else {
        monitors.as_object_mut().unwrap().remove("monitors");
        monitors.as_object_mut().unwrap().remove("byProvider");
    }
    v["quotaMonitor"] = monitors;
    Ok(())
}

pub(super) fn health(db: &Connection, v: &mut Value, admission: Value, uptime: u64) -> Result<()> {
    enrich(db, v, uptime)?;
    v["version"] = v["system"]["version"].clone();
    v["system"]["memoryUsage"] = v["memoryUsage"].clone();
    let breakers: Vec<_> = v["providerHealth"]
        .as_object()
        .unwrap()
        .values()
        .cloned()
        .collect();
    let mut counts = json!({"open":0,"closed":0,"halfOpen":0,"degraded":0,"total":breakers.len()});
    for item in &breakers {
        let key = match item["state"]
            .as_str()
            .unwrap_or_default()
            .to_ascii_lowercase()
            .as_str()
        {
            "open" => "open",
            "half_open" | "half-open" | "halfopen" => "halfOpen",
            "closed" => "closed",
            _ => "degraded",
        };
        counts[key] = json!(counts[key].as_u64().unwrap() + 1);
    }
    v["circuitBreakers"] = counts;
    v["providerBreakers"] = json!(breakers);
    let mut connections = json!({});
    for row in rows(
        db,
        "SELECT coalesce(test_status,'unknown') state,count(*) n FROM provider_connections WHERE is_active=1 GROUP BY 1",
        [],
    )? {
        connections[row["state"].as_str().unwrap()] = row["n"].clone();
    }
    v["connectionHealth"] = connections;
    v["codexAccountPools"]=rows(db,"WITH pools AS (
          SELECT c.id,max(q.is_exhausted) limited,min(q.is_exhausted) exhausted,min(unixepoch(q.next_reset_at)) reset_time
          FROM provider_connections c LEFT JOIN quota_snapshots q ON q.connection_id=c.id AND (q.next_reset_at IS NULL OR unixepoch(q.next_reset_at)>unixepoch())
          WHERE c.provider='codex' AND c.is_active=1 GROUP BY c.id)
          SELECT count(*) total,count(*) FILTER(WHERE coalesce(limited,0)=0) available,count(*) FILTER(WHERE limited=1 AND exhausted=0) partially_limited,
          count(*) FILTER(WHERE exhausted=1) fully_limited,count(limited) quota_observed,(min(reset_time) FILTER(WHERE limited=1)-unixepoch())*1000 soonest_retry_after_ms FROM pools",[])?.pop().unwrap();
    v["chatAdmission"] = admission;
    v["resourcePressure"] = json!({"rss":v["memoryUsage"]["rss"]});
    v["walMaintenance"] =
        json!({"journalMode":db.query_row("PRAGMA journal_mode",[],|r|r.get::<_,String>(0))?});
    for k in [
        "eventLoopStall",
        "adaptiveAdmission",
        "credentialHealth",
        "learnedLimits",
        "emptyTurnsByModel",
    ] {
        v[k] = json!({"available":false});
    }
    Ok(())
}

#[test]
fn topology_only_marks_current_errors() -> Result<()> {
    let db = Connection::open_in_memory()?;
    db.execute_batch(
        "CREATE TABLE provider_connections(provider);
        CREATE TABLE call_logs(id,timestamp,provider,status,duration,error_summary,request_type);
        INSERT INTO provider_connections VALUES('kimi-coding'),('kimi-coding-apikey');
        INSERT INTO call_logs VALUES(1,'2026-01-01','kimi-coding',500,100,'failed',NULL),
        (2,'2026-01-02','kimi-coding',204,200,NULL,NULL),
        (3,'2026-01-03','kimi-coding',429,0,NULL,'upstream_http_attempt'),
        (4,'2026-01-01','kimi-coding-apikey',429,300,NULL,NULL),
        (5,'2026-01-03','deleted',503,100,NULL,NULL);",
    )?;
    let result = provider_metrics(&db)?;
    assert_eq!(result["topology"]["lastProvider"], "kimi-coding");
    assert_eq!(result["topology"]["errorProvider"], "kimi-coding-apikey");
    assert_eq!(result["metrics"]["kimi-coding"]["lastErrorStatus"], 500);
    assert_eq!(
        result["metrics"]["kimi-coding"]["successRate"].as_f64(),
        Some(50.)
    );
    assert_eq!(result["familyMetrics"]["kimi-coding"]["totalRequests"], 3);
    assert_eq!(
        result["familyMetrics"]["kimi-coding"]["avgLatencyMs"].as_f64(),
        Some(200.)
    );
    Ok(())
}
