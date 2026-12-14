use super::*;
use axum::extract::Query;
use chrono::{Duration, SecondsFormat, Utc};

type Params = Vec<(String, String)>;
fn field<'a>(params: &'a Params, key: &str) -> Option<&'a str> {
    params
        .iter()
        .find(|(name, _)| name == key)
        .map(|(_, value)| value.as_str())
}
fn failed(_: anyhow::Error) -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({"error":"Internal server error"})),
    )
        .into_response()
}
fn instant(t: chrono::DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Millis, true)
}
fn rounded(n: f64) -> i64 {
    (n + 0.5).floor() as i64
}

pub(super) async fn engine(State(app): State<App>, Query(params): Query<Params>) -> Response {
    let Some(name) = field(&params, "engineId")
        .filter(|v| !v.is_empty())
        .map(String::from)
    else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error":"engineId query parameter is required"})),
        )
            .into_response();
    };
    let days = field(&params, "days")
        .filter(|s| !s.is_empty())
        .and_then(|s| {
            if s.trim().is_empty() {
                Some(1.)
            } else {
                s.trim().parse::<f64>().ok()
            }
        })
        .filter(|n| !n.is_nan())
        .unwrap_or(7.)
        .floor()
        .max(1.) as i64;
    let Some(from) = Duration::try_days(days).and_then(|d| Utc::now().checked_sub_signed(d)) else {
        return failed(anyhow::anyhow!("Invalid date range"));
    };
    app.store.run(move|db|{
        // An aggregate and its per-engine rows describe the same stacked request.
        let (runs,original,compressed,saved):(i64,f64,f64,i64)=db.query_row(
            "SELECT count(*), total(original_tokens),total(compressed_tokens),coalesce(sum(tokens_saved),0)
            FROM (
                SELECT original_tokens,compressed_tokens,tokens_saved FROM compression_engine_breakdown
                WHERE engine=?1 AND timestamp>=?2
                UNION ALL
                SELECT original_tokens,compressed_tokens,tokens_saved FROM compression_analytics a
                WHERE coalesce(engine,mode)=?1 AND timestamp>=?2 AND NOT EXISTS (
                   SELECT 1 FROM compression_engine_breakdown b WHERE b.request_id=a.request_id
                )
            )",params![name,instant(from)],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?)))?;
        let avg=if original>0. {rounded((original-compressed)/original*1000.) as f64/10.}else{0.};
        Ok(Json(json!({"engineId":name,"runs":runs,"tokensSaved":saved.max(0),"avgSavingsPercent":avg,"days":days})).into_response())
    }).await.unwrap_or_else(failed)
}

pub(super) async fn summary(State(app): State<App>, Query(params): Query<Params>) -> Response {
    let token_window = field(&params, "tokenWindow").map(String::from);
    if token_window
        .as_deref()
        .is_some_and(|w| !matches!(w, "session" | "day" | "week"))
    {
        return (StatusCode::BAD_REQUEST,Json(json!({"error":{"message":"Invalid tokenWindow","type":"invalid_request"},"requestId":Uuid::new_v4().to_string()}))).into_response();
    }
    let days = match field(&params, "since") {
        Some("7d") => 7,
        Some("30d") => 30,
        Some("all") => 0,
        _ => 1,
    };
    app.store
        .run(move |db| {
            let tx = db.unchecked_transaction()?;
            let v = match token_window {
                Some(window) => json!({"tokenBreakdown":breakdown(&tx,&window)?}),
                None => totals(&tx, days)?,
            };
            tx.commit()?;
            Ok(Json(v).into_response())
        })
        .await
        .unwrap_or_else(failed)
}

fn breakdown(db: &Connection, window: &str) -> Result<Value> {
    const CATEGORIES: [&str; 7] = [
        "messages", "context", "tools", "mcp", "skills", "memory", "deferred",
    ];
    const MEASURED: &str = "(request_type IS NULL OR request_type<>'upstream_http_attempt')
            AND status>=200 AND status<300 AND context_token_counts IS NOT NULL";
    let cutoff = instant(Utc::now() - Duration::days(if window == "day" { 1 } else { 7 }));
    let scope = if window == "session" {
        format!(
            "coalesce(native_context_tag,session_tag)=(SELECT coalesce(native_context_tag,session_tag)
            FROM call_logs WHERE {MEASURED}
            AND session_tag IS NOT NULL ORDER BY timestamp DESC,id DESC LIMIT 1)"
        )
    } else {
        "timestamp>=?1".to_string()
    };
    let sums = CATEGORIES
        .map(|k| format!("total(json_extract(context_token_counts,'$.{k}'))"))
        .join(",");
    let sql = format!(
        "SELECT count(*),total(tokens_out),{sums} FROM call_logs WHERE {MEASURED} AND {scope}"
    );
    let mut stmt = db.prepare(&sql)?;
    let args: &[String] = if window == "session" {
        &[]
    } else {
        std::slice::from_ref(&cutoff)
    };
    Ok(stmt.query_row(rusqlite::params_from_iter(args), |row| {
        let requests: i64 = row.get(0)?;
        let mut totals = json!({});
        let mut averages = json!({});
        let mut input = 0.;
        let mut put = |k: &str, value: f64| {
            totals[k] = json!(value);
            averages[k] = json!(value / (requests.max(1) as f64));
        };
        for (i, k) in CATEGORIES.iter().enumerate() {
            let n: f64 = row.get(i + 2)?;
            if *k != "deferred" {
                input += n;
            }
            put(k, n);
        }
        put("input", input);
        put("output", row.get(1)?);
        Ok(json!({"requests":requests,"totals":totals,"averages":averages}))
    })?)
}

const PERCENT: &str = "coalesce(avg(CASE WHEN original_tokens>0 THEN cast(tokens_saved AS REAL)/original_tokens*100 ELSE 0 END),0)";
fn grouped(db: &Connection, cutoff: &str, key: &str, percent: bool) -> Result<Value> {
    let extra = if key == "compression_combo_id" {
        "AND compression_combo_id IS NOT NULL"
    } else {
        ""
    };
    let average = if percent { PERCENT } else { "0" };
    let sql = format!(
        "SELECT {key},count(*),coalesce(sum(tokens_saved),0),{average}
        FROM compression_analytics WHERE timestamp>=? AND skip_reason IS NULL {extra}
        GROUP BY {key} ORDER BY count(*) DESC"
    );
    let mut stmt = db.prepare(&sql)?;
    let mut rows = stmt.query([cutoff])?;
    let mut out = json!({});
    while let Some(row) = rows.next()? {
        let name = row
            .get::<_, Option<String>>(0)?
            .unwrap_or_else(|| "unknown".into());
        let mut v = json!({"count":row.get::<_,i64>(1)?,"tokensSaved":row.get::<_,i64>(2)?});
        if percent {
            v["avgSavingsPct"] = json!(rounded(row.get(3)?));
        }
        if key == "mode" {
            v["skipped"] = json!(0);
        }
        out[name] = v;
    }
    Ok(out)
}

fn receipts(db: &Connection, cutoff: &str) -> Result<Value> {
    let mut stmt=db.prepare("SELECT receipt_source,count(*),total(actual_prompt_tokens),
        total(actual_completion_tokens),total(actual_total_tokens),total(actual_cache_read_tokens),
        total(actual_cache_write_tokens),total(estimated_usd_saved) FROM compression_analytics
        WHERE timestamp>=? AND skip_reason IS NULL AND receipt_source IS NOT NULL GROUP BY receipt_source")?;
    let fields = [
        "requestsWithReceipts",
        "promptTokens",
        "completionTokens",
        "totalTokens",
        "cacheReadTokens",
        "cacheWriteTokens",
        "estimatedUsdSaved",
    ];
    let mut sums = [0.; 7];
    let mut out = json!({"bySource":{}});
    let mut rows = stmt.query([cutoff])?;
    while let Some(row) = rows.next()? {
        out["bySource"][row.get::<_, String>(0)?] = json!(row.get::<_, i64>(1)?);
        for (i, sum) in sums.iter_mut().enumerate() {
            *sum += row.get::<_, f64>(i + 1)?;
        }
    }
    for (key, n) in fields.into_iter().zip(sums) {
        out[key] = json!(n);
    }
    Ok(out)
}

pub(crate) fn totals(db: &Connection, days: i64) -> Result<Value> {
    let now = Utc::now();
    let cutoff = if days == 0 {
        String::new()
    } else {
        instant(now - Duration::days(days))
    };
    let query=format!("SELECT count(*),coalesce(sum(tokens_saved),0),{PERCENT},coalesce(avg(duration_ms),0),
        count(*) FILTER(WHERE validation_fallback=1),count(*) FILTER(WHERE mcp_description_tokens_saved>0),
        coalesce(sum(mcp_description_tokens_saved) FILTER(WHERE mcp_description_tokens_saved>0),0)
        FROM compression_analytics WHERE timestamp>=? AND skip_reason IS NULL");
    let mut result=db.query_row(&query,[&cutoff],|row|{
        let n=|i|row.get::<_,i64>(i);
        Ok(json!({"totalRequests":n(0)?,"totalTokensSaved":n(1)?,"avgSavingsPct":rounded(row.get(2)?),
            "avgDurationMs":rounded(row.get(3)?),"validationFallbacks":n(4)?,
            "mcpDescriptionCompression":{"snapshots":n(5)?,"estimatedTokensSaved":n(6)?}}))
    })?;
    let mut modes = grouped(db, &cutoff, "mode", true)?;
    let mut skips = std::collections::BTreeMap::<String, i64>::new();
    let mut stmt = db.prepare(
        "SELECT mode,skip_reason,count(*) FROM compression_analytics
        WHERE timestamp>=? AND skip_reason IS NOT NULL GROUP BY mode,skip_reason",
    )?;
    let mut rows = stmt.query([&cutoff])?;
    while let Some(row) = rows.next()? {
        let name: String = row.get(0)?;
        let count: i64 = row.get(2)?;
        *skips.entry(row.get(1)?).or_default() += count;
        let mode = &mut modes[name];
        if mode.is_null() {
            *mode = json!({"count":0,"tokensSaved":0,"avgSavingsPct":0});
        }
        mode["skipped"] = json!(mode["skipped"].as_i64().unwrap_or_default() + count);
    }
    result["totalSkipped"] = json!(skips.values().sum::<i64>());
    result["bySkipReason"] = json!(skips);
    result["byMode"] = modes;
    result["byEngine"] = grouped(db, &cutoff, "coalesce(engine,mode)", true)?;
    result["byCompressionCombo"] = grouped(db, &cutoff, "compression_combo_id", false)?;
    result["byProvider"] = grouped(db, &cutoff, "provider", false)?;
    result["realUsage"] = receipts(db, &cutoff)?;
    let hourly = grouped(
        db,
        &instant(now - Duration::days(1)),
        "strftime('%Y-%m-%dT%H:00:00Z',timestamp)",
        false,
    )?;
    result["last24h"] = Value::Array(
        (0..24)
            .rev()
            .map(|i| {
                let hour = (now - Duration::hours(i))
                    .format("%Y-%m-%dT%H:00:00Z")
                    .to_string();
                let mut entry = hourly
                    .get(&hour)
                    .cloned()
                    .unwrap_or_else(|| json!({"count":0,"tokensSaved":0}));
                entry["hour"] = json!(hour);
                entry
            })
            .collect(),
    );
    Ok(result)
}
