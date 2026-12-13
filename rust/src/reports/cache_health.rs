use super::*;
use crate::usage::cache_write::Receipt;
use chrono::{Duration, SecondsFormat, Utc};

#[derive(Default)]
struct Model<'a> {
    name: &'a str,
    calls: u64,
    reads: u64,
    writes: u64,
    heavy: u64,
}
impl Model<'_> {
    fn ratio(&self) -> f64 {
        self.writes as f64 / self.reads.max(1) as f64
    }
    fn json(&self) -> Value {
        json!({"model":self.name,"calls":self.calls,"cacheReadTotal":self.reads,"cacheWriteTotal":self.writes,
            "heavyWriteCalls":self.heavy,"writeReadRatio":self.ratio()})
    }
}

#[derive(Default)]
struct Tiers {
    short: u64,
    long: u64,
    unknown: u64,
    invalid: usize,
    unreported: usize,
    unpriced: u64,
    cost: Option<f64>,
}
impl Tiers {
    fn add(&mut self, row: &Value) {
        let r = Receipt::from_row(row);
        let total = r.total.unwrap_or_default();
        self.unreported += usize::from(r.total.is_none());
        if matches!(r.status(), "invalid" | "inconsistent") {
            self.invalid += 1;
            self.unknown += total;
            self.unpriced += total;
            return;
        }
        let short = r.short.unwrap_or_default();
        let long = r.long.unwrap_or_default();
        self.short += short;
        self.long += long;
        self.unknown += total.saturating_sub(short).saturating_sub(long);
        let mut unpriced = total;
        if let Some(cost) = row["cost"].as_f64().filter(|c| *c >= 0.) {
            *self.cost.get_or_insert(0.) += cost;
            unpriced = total.saturating_sub(num(&row["priced"]));
        }
        self.unpriced += unpriced;
    }
}
fn num(v: &Value) -> u64 {
    v.as_u64().unwrap_or_default()
}

fn aggregate(rows: &[Value]) -> Value {
    let n = rows.len();
    let mut distribution: Vec<_> = rows.iter().map(|r| num(&r["written"])).collect();
    distribution.sort_unstable();
    let percentile = |p: f64| {
        distribution
            .get((n as f64 * p).floor() as usize)
            .copied()
            .unwrap_or_default()
    };
    let median = percentile(0.5);
    let threshold = if n == 0 {
        0
    } else {
        median.saturating_mul(10).max(1024)
    };
    let mut models = Vec::<Model>::new();
    let mut indexes = BTreeMap::new();
    let mut tiers = Tiers::default();
    let (mut warm, mut cold, mut rewrite, mut uncached) = (0, 0, 0, 0);
    let mut heavy_tokens = 0;
    for row in rows {
        tiers.add(row);
        let read = num(&row["hits"]);
        let write = num(&row["written"]);
        match (read, write) {
            (0, 0) => uncached += 1,
            (0, _) => cold += 1,
            (r, w) if r >= w => warm += 1,
            _ => rewrite += 1,
        }
        let name = row["name"].as_str().unwrap_or("unknown");
        let index = *indexes.entry(name).or_insert_with(|| {
            models.push(Model {
                name,
                ..Model::default()
            });
            models.len() - 1
        });
        let m = &mut models[index];
        m.calls += 1;
        m.reads += read;
        m.writes += write;
        if write > threshold {
            m.heavy += 1;
            heavy_tokens += write;
        }
    }
    let reads = models.iter().map(|m| m.reads).sum::<u64>();
    let writes = models.iter().map(|m| m.writes).sum::<u64>();
    let heavy = models.iter().map(|m| m.heavy).sum::<u64>();
    let touching = warm + cold + rewrite;
    let verdict = if n == 0 {
        "no-data"
    } else if warm * 10 >= touching * 6 {
        "healthy"
    } else if warm * 10 >= touching * 3 {
        "degraded"
    } else {
        "thrash"
    };
    models.sort_by(|a, b| {
        b.ratio()
            .total_cmp(&a.ratio())
            .then(b.writes.cmp(&a.writes))
    });
    json!({
        "cacheWrite5mTotal":tiers.short,"cacheWrite1hTotal":tiers.long,"cacheWriteUnknownTotal":tiers.unknown,
        "cacheWriteUnreportedCalls":tiers.unreported,"cacheWriteInvalidCalls":tiers.invalid,
        "cacheWriteUnpricedTotal":tiers.unpriced,"cacheWriteKnownTierCostUsd":tiers.cost,
        "totalCalls":n,"cacheReadTotal":reads,"cacheWriteTotal":writes,"writeReadRatio":writes as f64/reads.max(1) as f64,
        "warmCalls":warm,"coldCalls":cold,"rewriteCalls":rewrite,"uncachedCalls":uncached,
        "writeP50":median,"writeP90":percentile(0.9),"writeP99":percentile(0.99),"writeMax":distribution.last().copied().unwrap_or(0),
        "heavyWriteCalls":heavy,"heavyWriteCallShare":heavy as f64/n.max(1) as f64,
        "heavyWriteTokenShare":heavy_tokens as f64/writes.max(1) as f64,"heavyWriteThreshold":threshold,
        "verdict":verdict,"byModel":models.iter().map(Model::json).collect::<Vec<_>>()
    })
}

pub(super) async fn report(State(app): State<App>, Query(mut q): Query<QueryMap>) -> Response {
    let range = q.remove("range").unwrap_or_else(|| "24h".into());
    let model = q.remove("model").filter(|m| !m.is_empty());
    let hours = match range.as_str() {
        "1h" => 1,
        "24h" => 24,
        "7d" => 168,
        "30d" => 720,
        _ => return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error":"Invalid option: expected one of \"1h\"|\"24h\"|\"7d\"|\"30d\""})),
        )
            .into_response(),
    };
    if model
        .as_ref()
        .is_some_and(|m| m.encode_utf16().count() > 200)
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error":"Too big: expected string to have <=200 characters"})),
        )
            .into_response();
    }
    let since = (Utc::now() - Duration::hours(hours)).to_rfc3339_opts(SecondsFormat::Millis, true);
    let cutoff = since.clone();
    let result=app.store.run(move|db|rows(db,"SELECT coalesce(nullif(requested_model,''),nullif(model,''),'unknown') AS name,
        tokens_cache_read AS hits,tokens_cache_creation AS written,tokens_cache_creation_5m AS short,
        tokens_cache_creation_1h AS long,cache_creation_tier_status AS tier,
        cache_write_cost_usd AS cost,cache_write_priced_tokens AS priced
        FROM call_logs WHERE timestamp>=?1 AND status=200 AND
        (tokens_cache_read IS NOT NULL OR tokens_cache_creation IS NOT NULL OR tokens_cache_creation_5m IS NOT NULL
         OR tokens_cache_creation_1h IS NOT NULL OR cache_creation_tier_status IN ('invalid','inconsistent'))
        AND (?2 IS NULL OR model=?2 OR requested_model=?2) ORDER BY timestamp DESC LIMIT 5001",params![cutoff,model])).await;
    match result {
        Ok(mut rows) => {
            let truncated = rows.len() > 5000;
            rows.truncate(5000);
            let mut out = aggregate(&rows);
            out["truncated"] = json!(truncated);
            out["since"] = json!(since);
            out["timeRange"] = json!(range);
            Json(out).into_response()
        }
        Err(e) => {
            eprintln!("Cache health report: {e}");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error":"Failed to build cache health summary"})),
            )
                .into_response()
        }
    }
}
