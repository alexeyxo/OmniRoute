// Date filters apply to instants for raw events and UTC dates for archived totals.
use super::*;
use axum::http::HeaderMap;
use chrono::{DateTime, Datelike, Days, NaiveDate, SecondsFormat, TimeZone, Utc};
use chrono_tz::Tz;

fn iso(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Millis, true)
}
pub(super) fn query_error(message: &str) -> Response {
    (StatusCode::BAD_REQUEST,Json(json!({"error":{"message":message,"type":"invalid_request_error","code":"bad_request"}}))).into_response()
}
fn opt<'a>(q: &'a QueryMap, key: &str) -> Option<&'a str> {
    q.get(key).map(String::as_str).filter(|s| !s.is_empty())
}

struct Window {
    zone: Tz,
    range: String,
    date: Option<String>,
    since: Option<String>,
    until: Option<String>,
}
impl Window {
    fn parse(q: &QueryMap) -> Result<Self, &'static str> {
        let zone = match q.get("timeZone") {
            None => chrono_tz::UTC,
            Some(s) => chrono_tz::TZ_VARIANTS
                .iter()
                .copied()
                .find(|tz| tz.name().eq_ignore_ascii_case(s))
                .ok_or("Unknown IANA time zone")?,
        };
        let range = opt(q, "range").unwrap_or("30d").to_owned();
        let date = opt(q, "date").map(String::from);
        let (since, until) = if let Some(s) = &date {
            let message = "Expected date in YYYY-MM-DD format";
            let d = NaiveDate::parse_from_str(s, "%Y-%m-%d")
                .ok()
                .filter(|d| d.to_string() == *s && s.len() == 10)
                .ok_or(message)?;
            let margin = Days::new(u64::from(zone != chrono_tz::UTC));
            (
                Some(format!("{}T00:00:00.000Z", d - margin)),
                Some(format!("{}T23:59:59.999Z", d + margin)),
            )
        } else {
            let start = opt(q, "startDate").map(String::from).or_else(|| {
                let now = Utc::now().with_timezone(&zone);
                let local = match range.as_str() {
                    "ytd" => NaiveDate::from_ymd_opt(now.year(), 1, 1)?.and_hms_opt(0, 0, 0)?,
                    "1d" | "7d" | "30d" | "90d" | "180d" | "365d" => {
                        now.naive_local() - Days::new(range.trim_end_matches('d').parse().ok()?)
                    }
                    _ => return None,
                };
                let t = zone.from_local_datetime(&local).earliest().or_else(|| {
                    zone.from_local_datetime(&(local + chrono::Duration::hours(1)))
                        .earliest()
                })?;
                Some(iso(t.to_utc()))
            });
            (start, opt(q, "endDate").map(String::from))
        };
        Ok(Self {
            zone,
            range,
            date,
            since,
            until,
        })
    }
    fn report(&self, db: &Connection) -> Result<Value> {
        let retention = database::usage_days(db)?;
        let cutoff = (chrono::Local::now() - Days::new(retention))
            .to_utc()
            .date_naive()
            .to_string();
        let first = self.since.as_deref().and_then(|s| s.split('T').next());
        let last = self.until.as_deref().and_then(|s| s.split('T').next());
        let summaries = first.is_none_or(|d| d < cutoff.as_str());
        let lower = if summaries {
            &cutoff
        } else {
            self.since.as_ref().unwrap()
        };
        let mut stmt=db.prepare("SELECT unixepoch(timestamp),NULL,lower(provider),requests,tokens_input,tokens_output
            FROM native_usage_totals WHERE timestamp >= ?1 AND (?2 IS NULL OR timestamp <= ?2)
            UNION ALL SELECT NULL,date,lower(provider),total_requests,total_input_tokens,total_output_tokens
            FROM daily_usage_summary WHERE ?3 AND date < ?4 AND (?5 IS NULL OR date>=?5) AND (?6 IS NULL OR date<=?6)")?;
        let mut rows = stmt.query(params![lower, self.until, summaries, cutoff, first, last])?;
        let mut totals = BTreeMap::new();
        while let Some(row) = rows.next()? {
            let date = match row.get::<_, Option<String>>(1)? {
                Some(day) => Some(day),
                None => row
                    .get::<_, Option<i64>>(0)?
                    .and_then(|n| DateTime::from_timestamp(n, 0))
                    .map(|t| t.with_timezone(&self.zone).date_naive().to_string()),
            };
            if self.date.is_some() && self.date != date {
                continue;
            }
            let key = (date, row.get::<_, Option<String>>(2)?);
            let total = totals.entry(key).or_insert([0_i64; 4]);
            total[0] += row.get::<_, i64>(3)?;
            let input = row.get::<_, Option<i64>>(4)?;
            let output = row.get::<_, Option<i64>>(5)?;
            total[1] += input.unwrap_or_default();
            total[2] += output.unwrap_or_default();
            if let (Some(a), Some(b)) = (input, output) {
                total[3] += a + b;
            }
        }
        let mut entries: Vec<_> = totals.into_iter().collect();
        entries.sort_by(|((a, _), x), ((b, _), y)| b.cmp(a).then(y[0].cmp(&x[0])));
        let rows=entries.into_iter().map(|((date,provider),[count,input,output,tokens])|json!({
          "date":date,"provider":provider,"requests":count,"promptTokens":input,"completionTokens":output,"totalTokens":tokens
        })).collect::<Vec<_>>();
        Ok(json!({"rows":rows,"date":self.date,"range":self.range}))
    }
}
pub(super) async fn daily(
    State(app): State<App>,
    headers: HeaderMap,
    Query(q): Query<QueryMap>,
) -> Response {
    if !auth::valid(&app, &headers) {
        return error(StatusCode::UNAUTHORIZED, "Administrator session required");
    }
    let window = match Window::parse(&q) {
        Ok(w) => w,
        Err(message) => return query_error(message),
    };
    app.store
        .run(move |db| Ok(Json(window.report(db)?).into_response()))
        .await
        .unwrap_or_else(internal)
}

#[derive(Default)]
struct Samples {
    latencies: Vec<f64>,
    ttft: f64,
    ttft_count: u32,
    tokens: f64,
    generation: f64,
}
impl Samples {
    fn record(&mut self, ms: f64, first: f64, tokens: f64) {
        if ms <= 0.0 {
            return;
        }
        self.latencies.push(ms);
        if first > 0.0 {
            self.ttft += first;
            self.ttft_count += 1;
        }
        let duration = if first > 0.0 && first < ms {
            ms - first
        } else {
            ms
        };
        if duration >= 250.0 && tokens > 0.0 && tokens / (duration / 1000.0) <= 5000.0 {
            self.tokens += tokens;
            self.generation += duration;
        }
    }
}
#[derive(Default)]
struct Bucket {
    total: u32,
    ok: u32,
    all: Samples,
    successful: Samples,
}
impl Bucket {
    fn summary(self, provider: String, model: String, query: &Latency) -> Option<Value> {
        let mut base = if self.successful.latencies.len() >= query.min {
            self.successful
        } else {
            self.all
        };
        let times = &mut base.latencies;
        if times.len() < query.min {
            return None;
        }
        times.sort_by(f64::total_cmp);
        let count = times.len() as f64;
        let avg = times.iter().sum::<f64>() / count;
        let deviation = (times.iter().map(|n| (n - avg).powi(2)).sum::<f64>() / count).sqrt();
        let pct = |p: f64| times[((count - 1.0) * p).round() as usize].round() as i64;
        let tps = if base.generation > 0.0 {
            (base.tokens / (base.generation / 1000.0) * 100.0).round() / 100.0
        } else {
            0.0
        };
        Some(
            json!({"key":format!("{provider}/{model}"),"provider":provider,"model":model,
            "totalRequests":self.total,"successfulRequests":self.ok,"successRate":self.ok as f64/self.total as f64,
            "avgLatencyMs":avg.round() as i64,"avgE2ELatencyMs":avg.round() as i64,
            "p50LatencyMs":pct(0.5),"p95LatencyMs":pct(0.95),"p99LatencyMs":pct(0.99),
            "latencyStdDev":deviation.round() as i64,"windowHours":query.hours,
            "avgTtftMs":(base.ttft/f64::from(base.ttft_count.max(1))).round() as i64,
            "avgTokensPerSecond":tps}),
        )
    }
}
struct Latency {
    hours: f64,
    min: usize,
    limit: i64,
    provider: Option<String>,
    model: Option<String>,
}
impl Latency {
    fn parse(q: &QueryMap) -> Result<Self, String> {
        let number = |key, default, integer, max: Option<u32>| -> Result<f64, String> {
            let Some(raw) = opt(q, key) else {
                return Ok(default);
            };
            let n = if raw.trim().is_empty() {
                0.0
            } else {
                raw.trim().parse::<f64>().unwrap_or(f64::NAN)
            };
            if n.is_nan() {
                return Err("Invalid input: expected number, received NaN".into());
            }
            if !n.is_finite() {
                return Err("Invalid input: expected number, received number".into());
            }
            if integer && n.fract() != 0.0 {
                return Err("Invalid input: expected int, received number".into());
            }
            if n <= 0.0 {
                return Err("Too small: expected number to be >0".into());
            }
            if let Some(max) = max
                && n > f64::from(max)
            {
                return Err(format!("Too big: expected number to be <={max}"));
            }
            Ok(n)
        };
        let text = |key, limit| -> Result<Option<String>, String> {
            let Some(value) = opt(q, key).map(str::trim) else {
                return Ok(None);
            };
            if value.is_empty() {
                return Err("Too small: expected string to have >=1 characters".into());
            }
            if value.encode_utf16().count() > limit {
                return Err(format!(
                    "Too big: expected string to have <={limit} characters"
                ));
            }
            Ok(Some(value.into()))
        };
        Ok(Self {
            hours: number("windowHours", 24.0, false, Some(720))?,
            min: number("minSamples", 1.0, true, None)? as usize,
            limit: number("maxRows", 10000.0, true, Some(50000))? as i64,
            provider: text("provider", 64)?,
            model: text("model", 256)?,
        })
    }
    fn report(&self, db: &Connection) -> Result<Value> {
        let since =
            iso(Utc::now() - chrono::Duration::milliseconds((self.hours * 3600000.0) as i64));
        let mut stmt = db.prepare(
            "SELECT provider,model,coalesce(success,0),coalesce(latency_ms,0),coalesce(ttft_ms,0),
            max(coalesce(tokens_output,0),coalesce(tokens_reasoning,0)) FROM usage_history
            WHERE timestamp>=?1 AND provider IS NOT NULL AND model IS NOT NULL
            AND (?2 IS NULL OR provider=?2) AND (?3 IS NULL OR model=?3)
            ORDER BY timestamp DESC LIMIT ?4",
        )?;
        let mut rows = stmt.query(params![since, self.provider, self.model, self.limit])?;
        let mut groups = std::collections::HashMap::new();
        let mut ordered: Vec<((String, String), Bucket)> = vec![];
        while let Some(row) = rows.next()? {
            let key = (row.get::<_, String>(0)?, row.get::<_, String>(1)?);
            if key.0.trim().is_empty() || key.1.trim().is_empty() {
                continue;
            }
            let index = *groups.entry(key.clone()).or_insert_with(|| {
                ordered.push((key, Bucket::default()));
                ordered.len() - 1
            });
            let bucket = &mut ordered[index].1;
            let (ms, first, tokens) = (row.get(3)?, row.get(4)?, row.get(5)?);
            bucket.total += 1;
            bucket.all.record(ms, first, tokens);
            if row.get::<_, i64>(2)? != 0 {
                bucket.ok += 1;
                bucket.successful.record(ms, first, tokens);
            }
        }
        let entries: Vec<_> = ordered
            .into_iter()
            .filter_map(|((p, m), bucket)| bucket.summary(p, m, self))
            .collect();
        Ok(json!({"entries":entries,"windowHours":self.hours,"generatedAt":iso(Utc::now())}))
    }
}
pub(crate) fn combo_latency(db: &Connection) -> Result<Value> {
    Latency {
        hours: 24.,
        min: 3,
        limit: 10000,
        provider: None,
        model: None,
    }
    .report(db)
}
pub(super) async fn latency(
    State(app): State<App>,
    headers: HeaderMap,
    Query(q): Query<QueryMap>,
) -> Response {
    if !auth::valid(&app, &headers) {
        return error(StatusCode::UNAUTHORIZED, "Administrator session required");
    }
    let query = match Latency::parse(&q) {
        Ok(q) => q,
        Err(message) => return query_error(&message),
    };
    app.store
        .run(move |db| Ok(Json(query.report(db)?).into_response()))
        .await
        .unwrap_or_else(internal)
}
