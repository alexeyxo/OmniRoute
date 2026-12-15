use super::usage::{consumed, window_ms};
use super::*;
fn matching(db: &Connection, key: &str, conn: &str) -> Result<Option<Value>> {
    let id=db.query_row("SELECT a.pool_id FROM quota_allocations a JOIN quota_pools p ON p.id=a.pool_id
        LEFT JOIN quota_pool_connections m ON m.pool_id=p.id WHERE a.api_key_id=? AND coalesce(m.connection_id,p.connection_id)=? ORDER BY a.rowid LIMIT 1",
        [key,conn],|row|row.get::<_,String>(0)).optional()?;
    match id {
        Some(id) => pools::find(db, &id),
        None => Ok(None),
    }
}
fn block(reason: String, retry: Option<i64>) -> Value {
    let mut v = json!({"kind":"block","reason":reason,"httpStatus":429});
    if let Some(seconds) = retry {
        v["retryAfterSeconds"] = json!(seconds)
    }
    v
}
fn check_schedule(
    db: &Connection,
    pool: &str,
    conn: &str,
    provider: &str,
    plan: &Value,
    ts: i64,
) -> Result<Option<Value>> {
    use schedules::Window;
    let s = match schedules::active(db, pool, ts)? {
        Window::Blackout(_) => {
            return Ok(Some(block(
                format!("Provider {provider} is in a scheduled blackout window [schedule]"),
                None,
            )));
        }
        Window::Closed(retry) => {
            return Ok(Some(block(
                format!("Provider {provider} is outside its permitted quota window [schedule]"),
                retry,
            )));
        }
        Window::Open(s) => s,
        Window::None => return Ok(None),
    };
    for rule in s["reserves"].as_array().into_iter().flatten() {
        let window = rule["window"].as_str().unwrap_or_default();
        let percent = rule["percent"].as_f64().unwrap_or_default();
        for dim in plan["dimensions"].as_array().into_iter().flatten() {
            let Some(w) = dim["window"].as_str() else {
                continue;
            };
            if window != "any" && w != window {
                continue;
            }
            if (1. - usage::signal(db, conn, w, ts)?.0) * 100. < percent {
                let scope = if window == "any" {
                    "quota".to_owned()
                } else {
                    format!("{window} quota")
                };
                return Ok(Some(block(
                    format!(
                        "Provider {provider} is below the {percent}% {scope} reserve this window protects [schedule-reserve]"
                    ),
                    None,
                )));
            }
        }
    }
    if let (Some(unit), Some(limit)) = (s["budgetUnit"].as_str(), s["budgetValue"].as_f64()) {
        let id = format!("{pool}:sched:{}", s["id"].as_str().unwrap());
        let used = consumed(db, &id, unit, s["budgetWindow"].as_str().unwrap(), ts)?
            .values()
            .sum::<f64>();
        if used >= limit {
            return Ok(Some(block(
                format!(
                    "Scheduled {unit} budget for {provider} is spent for this window [schedule-budget]"
                ),
                None,
            )));
        }
    }
    Ok(None)
}
fn model_cap(db: &Connection, id: &str, key: &str, model: &str) -> Result<Option<(String, f64)>> {
    Ok(db.query_row("SELECT cap_unit,cap_value FROM quota_allocation_model_caps WHERE pool_id=? AND api_key_id=? AND model=?",[id,key,model],|r|Ok((r.get(0)?,r.get(1)?))).optional()?)
}
pub(super) fn borrow(
    pool: &Value,
    key: &str,
    used: &BTreeMap<String, f64>,
    limit: f64,
    ts: i64,
) -> f64 {
    let mut balance = 0.;
    for (a, weight) in pool["allocations"]
        .as_array()
        .unwrap()
        .iter()
        .zip(usage::weights(pool))
    {
        let lender = a["apiKeyId"].as_str().unwrap();
        if lender == key {
            continue;
        }
        let remaining = weight / 100. * limit - used.get(lender).copied().unwrap_or_default();
        let pct = if a["lendingUntil"].as_i64().is_some_and(|t| t <= ts) {
            0.
        } else {
            a["lendingPercent"]
                .as_f64()
                .unwrap_or_default()
                .clamp(0., 100.)
        };
        balance += remaining.min(0.) + remaining.max(0.) * pct / 100.;
    }
    balance.max(0.)
}
pub(crate) fn decide(
    db: &Connection,
    key: &str,
    conn: &str,
    provider: &str,
    model: Option<&str>,
) -> Result<Value> {
    let Some(pool) = matching(db, key, conn)? else {
        return Ok(json!({"kind":"allow"}));
    };
    let id = pool["id"].as_str().unwrap();
    let plan = resolve(db, pool["connectionId"].as_str().unwrap(), provider)?;
    let ts = Utc::now().timestamp_millis();
    if let Some(block) = check_schedule(db, id, conn, provider, &plan, ts)? {
        return Ok(block);
    }
    if let Some(model) = model
        && let Some((unit, cap)) = model_cap(db, id, key, model)?
        && consumed(db, &format!("{id}:model:{model}"), &unit, "hourly", ts)?
            .get(key)
            .is_some_and(|v| *v >= cap)
    {
        return Ok(block(
            format!("Model cap reached for your API key on {provider}/{model} [model-cap]"),
            None,
        ));
    }
    let dims = plan["dimensions"].as_array().unwrap();
    if dims.is_empty() {
        return Ok(json!({"kind":"allow"}));
    }
    let count = pool["connectionIds"].as_array().unwrap().len().max(1) as f64;
    let (alloc, weight) = pool["allocations"]
        .as_array()
        .unwrap()
        .iter()
        .zip(usage::weights(&pool))
        .find(|(a, _)| a["apiKeyId"] == key)
        .unwrap();
    let threshold = env::var("QUOTA_SATURATION_THRESHOLD")
        .ok()
        .and_then(|v| v.parse::<f64>().ok())
        .unwrap_or(0.5);
    let mut penalty = false;
    for dim in dims {
        let raw = dim["limit"].as_f64().unwrap_or_default();
        if raw <= f64::EPSILON {
            continue;
        }
        let limit = raw * count;
        let unit = dim["unit"].as_str().unwrap_or_default();
        let window = dim["window"].as_str().unwrap_or_default();
        let ms = window_ms(window);
        if ms == 0 {
            continue;
        }
        let (saturation, reset) = usage::signal(db, conn, window, ts)?;
        let (used, total, own) = if unit == "percent" {
            let a = usage::account(db, &pool, conn, window, limit, ts)?;
            let used = a.summary["perKey"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| {
                    (
                        v["apiKeyId"].as_str().unwrap().to_owned(),
                        v["consumed"].as_f64().unwrap(),
                    )
                })
                .collect::<BTreeMap<_, _>>();
            (used, saturation * limit, a.own.get(key).copied())
        } else {
            let used = consumed(db, id, unit, window, ts)?;
            let total = used.values().sum::<f64>();
            (used, total, None)
        };
        let mine = used.get(key).copied().unwrap_or_default();
        if alloc["capUnit"] == unit
            && alloc["capValue"]
                .as_f64()
                .is_some_and(|cap| own.unwrap_or(mine) >= cap)
        {
            return Ok(block(
                format!("Absolute quota cap reached for your API key on {provider}"),
                None,
            ));
        }
        let fair = weight / 100. * limit;
        let consent = pool["borrowMode"] == "consent";
        let ceiling = if consent {
            fair + borrow(&pool, key, &used, limit, ts)
        } else {
            fair
        };
        let (mut reason, spent, max) = if total >= limit {
            (
                format!(
                    "Provider {provider} quota window is saturated; no shared capacity available"
                ),
                total,
                limit,
            )
        } else if alloc["policy"] == "hard"
            && (consent || saturation >= threshold)
            && mine >= ceiling
        {
            (
                format!("Quota share limit reached for your API key on {provider}"),
                mine,
                ceiling,
            )
        } else {
            penalty |= alloc["policy"] == "soft" && mine >= fair;
            continue;
        };
        let retry = if unit == "percent" {
            reset
        } else {
            let over = if spent > 0. {
                (1. - max / spent).clamp(0., 1.)
            } else {
                0.
            };
            Some(((ts / ms + 1) * ms) + (over * ms as f64).ceil() as i64)
        };
        if let Some(at) = retry.and_then(chrono::DateTime::from_timestamp_millis) {
            let iso = at.to_rfc3339_opts(SecondsFormat::Millis, true);
            reason += &if unit == "percent" {
                format!(". The {window} window resets at {iso}.")
            } else {
                format!(". Enough {window} usage is expected to clear by {iso}.")
            };
        }
        return Ok(block(
            reason,
            retry.map(|time| ((time - ts) / 1000 + 1).max(1)),
        ));
    }
    Ok(json!({"kind":"allow","deprioritize":penalty}))
}
pub(super) fn preview(db: &Connection, r: &RequestData) -> Result<Response> {
    let mut query = json!(r.query);
    for field in ["estimatedTokens", "estimatedUsd", "estimatedRequests"] {
        if let Some(text) = query[field].as_str() {
            let input = text.trim();
            let n = if input.is_empty() {
                Some(0.)
            } else {
                input.parse::<f64>().ok().filter(|n| n.is_finite())
            };
            let Some(n) = n else {
                return Ok(reject(400, "Invalid input: expected number, received NaN"));
            };
            query[field] = json!(n);
        }
    }
    let body = match validate::body("QuotaPreviewQuery", &query) {
        Ok(v) => v,
        Err(e) => return Ok(reject(400, &e)),
    };
    let Some(pool) = pools::find(db, body["poolId"].as_str().unwrap())? else {
        return Ok(reject(404, "Pool not found"));
    };
    let decision = decide(
        db,
        body["apiKeyId"].as_str().unwrap(),
        pool["connectionId"].as_str().unwrap(),
        "",
        None,
    )?;
    Ok(ok(json!({"decision":decision})))
}
pub(crate) fn record(
    db: &Connection,
    key: &str,
    conn: &str,
    provider: &str,
    model: &str,
    tokens: u64,
    price: f64,
) -> Result<()> {
    let Some(pool) = matching(db, key, conn)? else {
        return Ok(());
    };
    let id = pool["id"].as_str().unwrap();
    let plan = resolve(db, pool["connectionId"].as_str().unwrap(), provider)?;
    let ts = Utc::now().timestamp_millis();
    let write = |pool: &str, unit: &str, window: &str| -> Result<()> {
        let quantity = match unit {
            "requests" => 1.,
            "tokens" => tokens as f64,
            "usd" => price,
            _ => 0.,
        };
        let ms = window_ms(window);
        if quantity > 0. && ms > 0 {
            db.execute("INSERT INTO quota_consumption(api_key_id,dimension_key,bucket_index,consumed,updated_at) VALUES(?,?,?,?,?)
               ON CONFLICT(api_key_id,dimension_key,bucket_index) DO UPDATE SET consumed=consumed+excluded.consumed,updated_at=excluded.updated_at",
               params![key,format!("{pool}:{unit}:{window}"),ts/ms,quantity,ts])?;
        }
        Ok(())
    };
    let mut percent = false;
    for dim in plan["dimensions"].as_array().into_iter().flatten() {
        percent |= dim["unit"] == "percent";
        write(
            id,
            dim["unit"].as_str().unwrap_or_default(),
            dim["window"].as_str().unwrap_or_default(),
        )?;
    }
    if percent && tokens > 0 {
        db.execute("INSERT INTO quota_percent_ledger_tokens(pool_id,connection_id,api_key_id,tokens,updated_at) VALUES(?,?,?,?,?)
            ON CONFLICT(pool_id,connection_id,api_key_id) DO UPDATE SET tokens=tokens+excluded.tokens,updated_at=excluded.updated_at",params![id,conn,key,tokens,ts])?;
    }
    if let Some((unit, _)) = model_cap(db, id, key, model)? {
        write(&format!("{id}:model:{model}"), &unit, "hourly")?
    }
    if let schedules::Window::Open(s) = schedules::active(db, id, ts)?
        && let Some(unit) = s["budgetUnit"].as_str()
    {
        write(
            &format!("{id}:sched:{}", s["id"].as_str().unwrap()),
            unit,
            s["budgetWindow"].as_str().unwrap(),
        )?;
    }
    Ok(())
}
