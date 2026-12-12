// Dashboard-only A2A reports, read through the same SQLite snapshot as the API.
use super::*;

fn format_cost(v: f64) -> String {
    if v == 0.0 {
        "$0.00".into()
    } else if v < 0.01 {
        format!("${v:.6}")
    } else if v < 1.0 {
        format!("${v:.4}")
    } else {
        format!("${v:.2}")
    }
}
fn count(v: &Value) -> String {
    let digits = v.as_u64().unwrap_or_default().to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',')
        }
        out.push(c);
    }
    out
}

pub(super) fn cost(db: &Connection, query: &str, meta: &Value) -> Result<(String, Value)> {
    let range = meta["range"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| {
            if query.contains("today") || query.contains("24h") {
                "1d"
            } else if query.contains("week") || query.contains("7d") {
                "7d"
            } else if query.contains("quarter") || query.contains("90d") {
                "90d"
            } else if query.contains("year") || query.contains("ytd") {
                "ytd"
            } else {
                "30d"
            }
        });
    let analytics = reports::stats(db, range, false)?;
    let summary = &analytics["summary"];
    let total = summary["totalCost"].as_f64().unwrap_or_default();
    let requests = &summary["totalRequests"];
    let rate = summary["fallbackRatePct"].as_f64().unwrap_or_default();
    // Upstream toCostEntries accepts only keyed maps. The analytics endpoint
    // currently returns arrays, so the skill reports totals without rankings.
    let suggestion = if rate > 10.0 {
        format!(
            "Fallback rate is {rate:.1}%; tune combo priority or quota strategy to avoid expensive fallback paths."
        )
    } else {
        "No obvious cost-saving opportunity was detected in this range.".to_string()
    };
    let text = format!(
        "Cost analysis for range: {range}\nTotal cost: {}\nTotal requests: {}\nFallback rate: {rate:.2}%\n\nTop providers:\nNo provider cost data available.\n\nSavings opportunities:\n- {suggestion}",
        format_cost(total),
        count(requests)
    );
    Ok((
        text,
        json!({"range":range,"totalCost":total,"totalRequests":requests,"providerCosts":[],"modelCosts":[],"savings":[suggestion]}),
    ))
}

pub(super) async fn health(app: &App) -> Result<(String, Value)> {
    let pace = app.server.as_ref().unwrap().pace.overview().await;
    app.store.run(move |db|{
        let health=resilience::health(db)?;
        let providers=health.as_object().unwrap();
        let total=providers.len();
        let healthy=providers.values().filter(|v|v["state"]=="CLOSED").count();
        let mut degraded=vec![];
        for (id,v) in providers{
            if v["state"]=="CLOSED"||v["state"].is_null(){continue}
            let mut row=v.clone();
            row["provider"]=json!(id);
            degraded.push(row);
        }
        let mut queues=vec![];
        for(key,info) in pace.as_object().unwrap(){
            let n=info["queued"].as_u64().unwrap_or_default()+info["running"].as_u64().unwrap_or_default();
            if n>0{queues.push((n,json!({"key":key,"queued":info["queued"],"running":info["running"],"maxConcurrent":info["maxConcurrent"].as_u64().unwrap_or_default()})));}
        }
        queues.sort_by_key(|(n,_)|std::cmp::Reverse(*n));
        let active=queues.into_iter().take(10).map(|p|p.1).collect::<Vec<_>>();
        let locks=db.query_row("SELECT count(*) FROM domain_lockout_state",[],|row|row.get::<_,u64>(0))?;
        let telemetry=reports::telemetry(db,300000)?;
        let status=if degraded.is_empty()&&active.is_empty()&&locks==0{"healthy"}else{"degraded"};
        let mut text=format!("Health report: {status}\nProviders healthy: {healthy}/{total}\nActive rate limit queues: {}\nActive lockouts: {locks}\nRecent requests: {}\np95 latency: {}ms\n\nDegraded providers:",active.len(),count(&telemetry["count"]),telemetry["p95"]);
        if degraded.is_empty(){text.push_str("\n- No degraded providers.");}
        for row in degraded.iter().take(8){
            let retry=row["retryAfterMs"].as_u64().filter(|&v|v>0).map(|v|format!(", retry in {}s",(v+500)/1000)).unwrap_or_default();
            text.push_str(&format!("\n- {}: {} ({} failures{retry})",row["provider"].as_str().unwrap(),row["state"].as_str().unwrap_or("unknown"),row["failures"].as_u64().unwrap_or_default()));
        }
        Ok((text,json!({"status":status,"providerSummary":{"total":total,"healthy":healthy,"degradedCount":degraded.len()},"degradedProviders":degraded,"activeRateLimits":active,"lockoutCount":locks,"telemetry":telemetry})))
    }).await
}
