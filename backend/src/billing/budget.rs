use super::*;
use chrono::{Datelike, Duration, Local, Months, NaiveTime, TimeZone, Utc};
use rusqlite::OptionalExtension;
const PERIODS: [&str; 3] = ["daily", "weekly", "monthly"];
const LIMITS: [&str; 3] = ["dailyLimitUsd", "weeklyLimitUsd", "monthlyLimitUsd"];

fn clock(value: &str) -> NaiveTime {
    let (h, m) = value.split_once(':').unwrap_or(("00", "00"));
    NaiveTime::from_hms_opt(
        h.parse::<u32>().unwrap_or(0).min(23),
        m.parse::<u32>().unwrap_or(0).min(59),
        0,
    )
    .unwrap()
}
fn window(now: chrono::DateTime<Utc>, period: usize, time: NaiveTime) -> (i64, i64) {
    let date = now.date_naive();
    let start = match period {
        1 => date - Duration::days(date.weekday().num_days_from_monday().into()),
        2 => date.with_day(1).unwrap(),
        _ => date,
    }
    .and_time(time);
    let days = Duration::days(if period == 1 { 7 } else { 1 });
    let (a, b) = if now.naive_utc() < start {
        (
            if period == 2 {
                start - Months::new(1)
            } else {
                start - days
            },
            start,
        )
    } else {
        (
            start,
            if period == 2 {
                start + Months::new(1)
            } else {
                start + days
            },
        )
    };
    (
        a.and_utc().timestamp_millis(),
        b.and_utc().timestamp_millis(),
    )
}

pub(crate) fn token_window(now: chrono::DateTime<Utc>, period: &str, time: &str) -> (i64, i64) {
    window(
        now,
        PERIODS.iter().position(|p| *p == period).unwrap_or(2),
        clock(time),
    )
}

struct Budget {
    data: Value,
    active: usize,
    limits: [f64; 3],
    windows: [(i64, i64); 3],
}
impl Budget {
    fn load(db: &Connection, id: &str, now: chrono::DateTime<Utc>) -> Result<Option<Self>> {
        let Some(mut data) =
            native::rows(db, "SELECT * FROM domain_budgets WHERE api_key_id=?", [id])?.pop()
        else {
            return Ok(None);
        };
        data.as_object_mut().unwrap().remove("apiKeyId");
        let active = PERIODS
            .iter()
            .position(|&p| data["resetInterval"] == p)
            .unwrap_or(0);
        let time = clock(data["resetTime"].as_str().unwrap_or("00:00"));
        data["resetInterval"] = json!(PERIODS[active]);
        data["resetTime"] = json!(time.format("%H:%M").to_string());
        data["warningThreshold"] = json!(
            data["warningThreshold"]
                .as_f64()
                .unwrap_or(0.8)
                .clamp(0., 1.)
        );
        let mut limits = LIMITS.map(|k| data[k].as_f64().unwrap_or_default().max(0.));
        for (k, n) in LIMITS.iter().zip(limits) {
            data[*k] = json!(n);
        }
        if limits[active] == 0. {
            limits[active] = limits[0];
        }
        let windows = std::array::from_fn(|i| window(now, i, time));
        let (a, b) = windows[active];
        let previous = data["lastBudgetResetAt"].as_i64();
        let rolled = previous.is_some_and(|old| old > 0 && old < a);
        if rolled {
            db.execute("INSERT INTO domain_budget_reset_logs(api_key_id,reset_interval,previous_spend,reset_at,next_reset_at,period_start,period_end)
                SELECT ?1,?2,total(cost),?4,?5,?4,?5 FROM domain_cost_history WHERE api_key_id=?1 AND timestamp>=?3 AND timestamp<?4",params![id,PERIODS[active],previous,a,b])?;
        }
        for key in ["warningEmittedAt", "warningPeriodStart"] {
            if rolled || data.get(key).is_none() {
                data[key] = Value::Null;
            }
        }
        if previous != Some(a) || data["budgetResetAt"] != b {
            db.execute("UPDATE domain_budgets SET budget_reset_at=?, last_budget_reset_at=?, warning_emitted_at=?,warning_period_start=? WHERE api_key_id=?",params![b,a,data["warningEmittedAt"].as_i64(),data["warningPeriodStart"].as_i64(),id])?;
        }
        data["budgetResetAt"] = json!(b);
        data["lastBudgetResetAt"] = json!(a);
        Ok(Some(Self {
            data,
            active,
            limits,
            windows,
        }))
    }
    fn periods(&self) -> impl Iterator<Item = usize> + '_ {
        std::iter::once(self.active)
            .chain((0..3).filter(|i| *i != self.active))
            .filter(|&i| self.limits[i] > 0.)
    }
}

pub(crate) fn reset_all(db: &Connection) -> Result<i64> {
    let tx = db.unchecked_transaction()?;
    let now = Utc::now();
    let ids = tx
        .prepare("SELECT api_key_id FROM domain_budgets")?
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let count = || {
        tx.query_row("SELECT count(*) FROM domain_budget_reset_logs", [], |r| {
            r.get::<_, i64>(0)
        })
    };
    let before = count()?;
    for id in ids {
        Budget::load(&tx, &id, now)?;
    }
    let resets = count()? - before;
    tx.commit()?;
    Ok(resets)
}

pub(super) fn unpriced(db: &Connection, id: &str) -> Result<()> {
    if let Some(b) = Budget::load(db, id, Utc::now())?
        && let Some(start) = b.periods().map(|i| b.windows[i].0).max()
    {
        native::put(db, "budgetUnpricedUsage", id, &json!(start))?;
    }
    Ok(())
}

fn verdict(db: &Connection, id: &str, b: &Budget, costs: [f64; 3], now: i64) -> Result<Value> {
    let active = b.active;
    let limit = b.limits[active];
    let used = costs[active];
    let (start, next) = b.windows[active];
    let warning = limit > 0. && used >= limit * b.data["warningThreshold"].as_f64().unwrap_or(0.8);
    if warning && b.data["warningPeriodStart"] != start {
        db.execute("UPDATE domain_budgets SET warning_emitted_at=?,warning_period_start=? WHERE api_key_id=?",params![now,start,id])?;
    }
    let missing:Option<i64>=db.query_row("SELECT CAST(value AS INTEGER) FROM key_value WHERE namespace='budgetUnpricedUsage' AND key=?",[id],|r|r.get(0)).optional()?;
    let missing = if missing.is_some() && flags::unpriced(db)? == "count_as_zero" {
        None
    } else {
        missing
    };
    let mut limits = vec![];
    let mut blocked = None;
    let mut primary_refused = false;
    for i in b.periods() {
        let (from, to) = b.windows[i];
        let cap = b.limits[i];
        let spent = costs[i];
        let label = ["Daily", "Weekly", "Monthly"][i];
        let reason = if spent > cap {
            Some(format!("{label} budget exceeded: ${spent:.4} / ${cap:.2}"))
        } else if missing.is_some_and(|t| t >= from && t < to) {
            Some(format!(
                "{label} budget cannot be enforced: a model without a price was used this period"
            ))
        } else {
            None
        };
        limits.push(json!({"period":PERIODS[i],"limitUsd":cap,"usedUsd":spent,"exceeded":reason.is_some(),"periodStartAt":from,"resetAt":to}));
        if let Some(reason) = reason {
            primary_refused |= i == active;
            if blocked.as_ref().is_none_or(|(until, _)| *until < to) {
                blocked = Some((to, reason));
            }
        }
    }
    let mut v = json!({"allowed":blocked.is_none(),"dailyUsed":used,"dailyLimit":limit,"warningReached":warning||primary_refused,"remaining":(limit-used).max(0.),"periodUsed":used,"activeLimitUsd":limit,"resetInterval":PERIODS[active],"resetTime":b.data["resetTime"],"budgetResetAt":next,"lastBudgetResetAt":start,"periodStartAt":start,"limits":limits});
    if let Some((until, reason)) = blocked {
        v["reason"] = json!(reason);
        v["blockedUntil"] = json!(until);
    }
    Ok(v)
}

// Keep in sync with flatRateProviders.ts and WEB_COOKIE_PROVIDERS.
// Unknown providers always consume the metered allowance.
pub(crate) fn flat_rate(id: &str) -> bool {
    matches!(
        id.trim().to_ascii_lowercase().as_str(),
        "minimax"
            | "kimi-coding"
            | "kimi-coding-apikey"
            | "muse-code"
            | "xiaomi-mimo"
            | "bailian-coding-plan"
            | "qwen-cloud-token-plan"
            | "glm"
            | "glm-cn"
            | "claude"
            | "cc"
            | "opencode-go"
            | "chatgpt-web"
            | "chatgpt-web-codex"
            | "grok-web"
            | "gemini-web"
            | "perplexity-web"
            | "blackbox-web"
            | "muse-spark-web"
            | "claude-web"
            | "deepseek-web"
            | "copilot-web"
            | "copilot-m365-web"
            | "t3-web"
            | "inner-ai"
            | "adapta-web"
            | "lmarena"
            | "yuanbao-web"
            | "tencent-aistudio-web"
            | "huggingchat"
            | "poe-web"
            | "venice-web"
            | "v0-vercel-web"
            | "kimi-web"
            | "doubao-web"
            | "zenmux-free"
            | "tinycms-web"
            | "zai-web"
            | "promptql"
            | "notion-web"
            | "adobe-firefly"
            | "hyperagent"
            | "notrack-web"
            | "conol-web"
            | "twinmind"
            | "syntx"
            | "maxai"
            | "uc"
            | "chatplayground"
    )
}

#[derive(Clone)]
pub(crate) struct Denial {
    reason: String,
    until: i64,
}
impl Denial {
    pub(crate) fn response(&self, candidate: bool) -> Response {
        let remaining = self.until - Utc::now().timestamp_millis();
        let mut message = self.reason.clone();
        if !candidate && remaining > 0 {
            let minutes = (remaining + 59999) / 60000;
            if minutes >= 60 {
                message.push_str(&format!(" Resets in {}h {}m.", minutes / 60, minutes % 60));
            } else {
                message.push_str(&format!(" Resets in {minutes}m."));
            }
        }
        let code = if candidate {
            "BUDGET_EXCEEDED"
        } else {
            "budget_exceeded"
        };
        let mut body = json!({"error":{"message":message,"type":"rate_limit_error","code":code}});
        let mut headers = axum::http::HeaderMap::new();
        if remaining > 0
            && let Some(at) = chrono::DateTime::from_timestamp_millis(self.until)
        {
            let seconds = (remaining + 999) / 1000;
            body["error"]["retry_after"] = json!(seconds);
            body["error"]["reset_at"] =
                json!(at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true));
            headers.insert("retry-after", seconds.into());
        }
        (StatusCode::TOO_MANY_REQUESTS, headers, Json(body)).into_response()
    }
}

pub(crate) fn blocked(db: &Connection, id: &str) -> Result<Option<Denial>> {
    let now = Utc::now();
    let Some(b) = Budget::load(db, id, now)? else {
        return Ok(None);
    };
    if b.periods().next().is_none() {
        return Ok(None);
    }
    let starts = b.windows.map(|w| w.0);
    let costs = db.query_row(
        "SELECT total(cost) FILTER(WHERE timestamp>=?2),total(cost) FILTER(WHERE timestamp>=?3),
          total(cost) FILTER(WHERE timestamp>=?4)
         FROM domain_cost_history WHERE api_key_id=?1 AND timestamp>=MIN(?2,?3,?4)",
        params![id, starts[0], starts[1], starts[2]],
        |r| Ok([r.get(0)?, r.get(1)?, r.get(2)?]),
    )?;
    let v = verdict(db, id, &b, costs, now.timestamp_millis())?;
    Ok(v["blockedUntil"].as_i64().map(|until| Denial {
        until,
        reason: v["reason"]
            .as_str()
            .unwrap_or("Budget limit exceeded")
            .to_owned(),
    }))
}

fn local_start(date: chrono::NaiveDate) -> i64 {
    let midnight = date.and_time(NaiveTime::MIN);
    // JS Date advances across a missing local midnight at a DST transition.
    (0..=180)
        .find_map(|m| {
            Local
                .from_local_datetime(&(midnight + Duration::minutes(m)))
                .earliest()
        })
        .map_or_else(
            || midnight.and_utc().timestamp_millis(),
            |v| v.timestamp_millis(),
        )
}

pub(crate) fn summary(db: &Connection, id: &str) -> Result<Value> {
    let now = Utc::now();
    let date = now.with_timezone(&Local).date_naive();
    let day = local_start(date);
    let month = local_start(date.with_day(1).unwrap());
    let budget = Budget::load(db, id, now)?;
    let starts = budget
        .as_ref()
        .map_or([i64::MAX; 3], |b| b.windows.map(|w| w.0));
    let (today,monthly,entries,costs):(f64,f64,u64,[f64;3])=db.query_row(
      "SELECT total(cost) FILTER(WHERE timestamp>=?2),total(cost) FILTER(WHERE timestamp>=?3),count(*) FILTER(WHERE timestamp>=?3),
        total(cost) FILTER(WHERE timestamp>=?4),total(cost) FILTER(WHERE timestamp>=?5),total(cost) FILTER(WHERE timestamp>=?6)
        FROM domain_cost_history WHERE api_key_id=?1 AND timestamp>=MIN(?3,?4,?5,?6)",
      params![id,day,month,starts[0],starts[1],starts[2]],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,[r.get(3)?,r.get(4)?,r.get(5)?])))?;
    let (data, check) = if let Some(b) = budget {
        let v = verdict(db, id, &b, costs, now.timestamp_millis())?;
        (b.data, v)
    } else {
        (
            Value::Null,
            json!({"allowed":true,"dailyUsed":0,"dailyLimit":0,"warningReached":false,"remaining":0,"periodUsed":0,"activeLimitUsd":0,"resetInterval":null,"resetTime":null,"budgetResetAt":null,"lastBudgetResetAt":null,"periodStartAt":null}),
        )
    };
    let mut result = json!({"dailyTotal":today,"monthlyTotal":monthly,"totalEntries":entries,"budget":data,
        "totalCostToday":today,"totalCostMonth":monthly,"totalCostPeriod":check["periodUsed"],"activeLimitUsd":check["activeLimitUsd"],"periodStartAt":check["periodStartAt"],"nextResetAt":check["budgetResetAt"],"budgetCheck":check});
    for key in LIMITS {
        result[key] = json!(data[key].as_f64().unwrap_or_default())
    }
    for key in [
        "warningThreshold",
        "resetInterval",
        "resetTime",
        "budgetResetAt",
        "lastBudgetResetAt",
    ] {
        result[key] = data[key].clone()
    }
    Ok(result)
}
pub(super) async fn bulk(State(app): State<App>) -> Response {
    app.store
        .run(|db| {
            let tx = db.unchecked_transaction()?;
            let mut values = json!({});
            {
                let mut stmt = tx.prepare("SELECT id FROM api_keys WHERE id<>''")?;
                for key in stmt.query_map([], |r| r.get::<_, String>(0))? {
                    let id = key?;
                    values[&id] = summary(&tx, &id)?;
                }
            }
            tx.commit()?;
            Ok(Json(json!({"budgets":values})).into_response())
        })
        .await
        .unwrap_or_else(internal)
}

fn kind(v: Option<&Value>) -> &'static str {
    match v {
        None => "undefined",
        Some(Value::Null) => "null",
        Some(Value::String(_)) => "string",
        Some(Value::Bool(_)) => "boolean",
        Some(Value::Array(_)) => "array",
        Some(Value::Number(_)) => "number",
        _ => "object",
    }
}
fn number(v: &Value) -> Option<f64> {
    match v {
        Value::Null => Some(0.),
        Value::Bool(b) => Some(if *b { 1. } else { 0. }),
        Value::Number(n) => n.as_f64(),
        Value::String(s) if s.trim().is_empty() => Some(0.),
        Value::String(s) => s.trim().parse().ok(),
        Value::Array(a) if a.is_empty() => Some(0.),
        Value::Array(a) if a.len() == 1 && !a[0].is_boolean() => number(&a[0]),
        _ => None,
    }
}
struct Input {
    id: String,
    limits: [f64; 4],
    period: String,
    time: String,
}
fn parse(raw: &[u8]) -> std::result::Result<Input, Vec<Value>> {
    let Ok(v) = serde_json::from_slice::<Value>(raw) else {
        return Err(vec![json!({"field":"body","message":"Invalid JSON body"})]);
    };
    if !v.is_object() {
        return Err(vec![
            json!({"field":"","message":format!("Invalid input: expected object, received {}",kind(Some(&v)))}),
        ]);
    }
    let mut details = vec![];
    let id = v["apiKeyId"].as_str().unwrap_or_default().trim().to_owned();
    if !v["apiKeyId"].is_string() {
        details.push(json!({"field":"apiKeyId","message":format!("Invalid input: expected string, received {}",kind(v.get("apiKeyId")))}))
    } else if id.is_empty() {
        details.push(json!({"field":"apiKeyId","message":"apiKeyId is required"}))
    }
    let mut limits = [0., 0., 0., 0.8];
    for (i, key) in LIMITS
        .iter()
        .copied()
        .chain(["warningThreshold"])
        .enumerate()
    {
        let Some(value) = v.get(key) else { continue };
        let msg = match number(value) {
            Some(n) if !n.is_finite() => "Invalid input: expected number, received number".into(),
            Some(n) if n < 0. && i < 3 => format!("{key} must be zero or greater"),
            Some(n) if n < 0. => "Too small: expected number to be >=0".into(),
            Some(n) if n > 1. && i == 3 => "Too big: expected number to be <=1".into(),
            Some(n) => {
                limits[i] = n;
                continue;
            }
            _ => "Invalid input: expected number, received NaN".into(),
        };
        details.push(json!({"field":key,"message":msg}));
    }
    let period = v["resetInterval"].as_str().unwrap_or("daily");
    if v.get("resetInterval").is_some()
        && (!v["resetInterval"].is_string() || !PERIODS.contains(&period))
    {
        details.push(validation::choice("resetInterval", &PERIODS))
    }
    let time = v["resetTime"].as_str().unwrap_or("00:00").trim();
    if let Some(value) = v.get("resetTime").filter(|v| !v.is_string()) {
        details.push(json!({"field":"resetTime","message":format!("Invalid input: expected string, received {}",kind(Some(value)))}))
    } else if time.len() != 5
        || !time.bytes().enumerate().all(|(i, b)| {
            if i == 2 {
                b == b':'
            } else {
                b.is_ascii_digit()
            }
        })
    {
        details.push(json!({"field":"resetTime","message":"resetTime must be in HH:MM format"}))
    }
    if !details.is_empty() {
        return Err(details);
    }
    Ok(Input {
        id,
        limits,
        period: period.into(),
        time: clock(time).format("%H:%M").to_string(),
    })
}
pub(super) async fn handle(
    State(app): State<App>,
    method: Method,
    Query(q): Query<Vec<(String, String)>>,
    bytes: axum::body::Bytes,
) -> Response {
    if method == Method::GET {
        let Some((_, id)) = q
            .into_iter()
            .find(|(k, _)| k == "apiKeyId")
            .filter(|(_, v)| !v.is_empty())
        else {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error":"apiKeyId query param is required"})),
            )
                .into_response();
        };
        return app
            .store
            .run(move |db| {
                let tx = db.unchecked_transaction()?;
                let result = summary(&tx, &id)?;
                tx.commit()?;
                Ok(Json(result).into_response())
            })
            .await
            .unwrap_or_else(internal);
    }
    let Input {
        id,
        limits,
        period,
        time,
    } = match parse(&bytes) {
        Ok(input) => input,
        Err(issues) => return validation::invalid(issues),
    };
    app.store.run(move|db|{
        let tx=db.unchecked_transaction()?;
        tx.execute("DELETE FROM key_value WHERE namespace='budgetUnpricedUsage' AND key=?",[&id])?;
        tx.execute("INSERT OR REPLACE INTO domain_budgets(api_key_id,daily_limit_usd,weekly_limit_usd,monthly_limit_usd,warning_threshold,reset_interval,reset_time) VALUES(?,?,?,?,?,?,?)",
            params![id,limits[0],limits[1],limits[2],limits[3],period,time])?;
        let budget=Budget::load(&tx,&id,Utc::now())?.unwrap().data;
        tx.commit()?;
        Ok(Json(json!({"success":true,"apiKeyId":id,"budget":budget})).into_response())
    }).await.unwrap_or_else(internal)
}

#[test]
fn utc_calendar_boundaries() {
    let t = Utc.with_ymd_and_hms(2024, 4, 1, 5, 30, 0).unwrap();
    for (i, days) in [1, 7, 30].into_iter().enumerate() {
        let (a, b) = window(t, i, clock("05:30"));
        assert_eq!(t.timestamp_millis(), a);
        assert_eq!(b - a, days * 86400000_i64);
        assert_eq!(
            window(t - Duration::milliseconds(1), i, clock("05:30")).1,
            a
        );
    }
    let march = Utc.with_ymd_and_hms(2024, 3, 1, 0, 0, 0).unwrap();
    assert_eq!(
        window(march - Duration::seconds(1), 2, NaiveTime::MIN).0,
        (march - Duration::days(29)).timestamp_millis()
    );
}

#[test]
fn only_known_subscription_providers_skip_metered_budgets() {
    for id in ["claude", " CC ", "kimi-coding", "opencode-go", "gemini-web"] {
        assert!(flat_rate(id));
    }
    for id in [
        "",
        "anthropic",
        "cx",
        "minimax-cn",
        "custom-web",
        "openai-compatible-claude",
    ] {
        assert!(!flat_rate(id));
    }
}
