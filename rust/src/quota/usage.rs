use super::*;
pub(super) fn window_ms(window: &str) -> i64 {
    3_600_000
        * match window {
            "hourly" => 1,
            "5h" => 5,
            "daily" => 24,
            "weekly" => 168,
            "monthly" => 720,
            _ => 0,
        }
}
pub(super) fn consumed(
    db: &Connection,
    pool: &str,
    unit: &str,
    window: &str,
    ts: i64,
) -> Result<BTreeMap<String, f64>> {
    let ms = window_ms(window);
    if ms == 0 {
        return Ok(BTreeMap::new());
    }
    let bucket = ts / ms;
    let weight = 1. - (ts % ms) as f64 / ms as f64;
    let key = format!("{pool}:{unit}:{window}");
    Ok(db.prepare("SELECT api_key_id,sum(consumed * CASE WHEN bucket_index=?1 THEN 1 ELSE ?2 END)
        FROM quota_consumption WHERE dimension_key=?3 AND bucket_index IN (?1-1,?1) GROUP BY api_key_id")?
        .query_map(params![bucket,weight,key],|r|Ok((r.get(0)?,r.get(1)?)))?.collect::<rusqlite::Result<_>>()?)
}

pub(super) fn weights(pool: &Value) -> Vec<f64> {
    let mut values = pool["allocations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["weight"].as_f64().unwrap_or(0.))
        .collect::<Vec<_>>();
    if !values.is_empty() && values.iter().all(|n| *n == 0.) {
        let weight = 100. / values.len() as f64;
        values.fill(weight);
    }
    values
}
fn share(key: &Value, used: f64, fair: f64) -> Value {
    json!({"apiKeyId":key,"consumed":used,"fairShare":fair,"deficit":used-fair,"borrowing":used>fair})
}
pub(super) fn signal(
    db: &Connection,
    conn: &str,
    window: &str,
    ts: i64,
) -> Result<(f64, Option<i64>)> {
    let alias = match window {
        "5h" => "session (5h)",
        "weekly" => "weekly (7d)",
        _ => window,
    };
    let current=db.query_row("SELECT remaining_percentage,unixepoch(next_reset_at)*1000 FROM quota_snapshots
        WHERE connection_id=? AND window_key IN (?,?) AND remaining_percentage IS NOT NULL
        AND coalesce(unixepoch(next_reset_at)*1000,unixepoch(created_at)*1000+900000)>? ORDER BY id DESC LIMIT 1",
        params![conn,window,alias,ts],|r|Ok(((1.-r.get::<_,f64>(0)?/100.).clamp(0.,1.),r.get::<_,Option<i64>>(1)?))).optional()?;
    Ok(current.unwrap_or_default())
}
pub(super) struct Account {
    pub summary: Value,
    pub own: BTreeMap<String, f64>,
}
pub(super) fn account(
    db: &Connection,
    pool: &Value,
    conn: &str,
    window: &str,
    limit: f64,
    ts: i64,
) -> Result<Account> {
    let id = pool["id"].as_str().unwrap();
    let (global, reset) = signal(db, conn, window, ts)?;
    let state=rows(db,"SELECT last_used,baseline,keys_json,reset_at,read_at FROM quota_percent_ledger
        WHERE pool_id=? AND connection_id=? AND quota_window=? AND coalesce(reset_at,read_at+900000)>?",params![id,conn,window,ts])?.pop();
    let baseline = state
        .as_ref()
        .and_then(|s| s["baseline"].as_f64())
        .unwrap_or(global);
    let last = state
        .as_ref()
        .and_then(|s| s["lastUsed"].as_f64())
        .unwrap_or(global);
    let last = if reset.is_some() { global } else { last };
    let starts: Value = state
        .as_ref()
        .and_then(|s| serde_json::from_str(s["keysJson"].as_str()?).ok())
        .unwrap_or_default();
    let mut routed = BTreeMap::new();
    for row in rows(
        db,
        "SELECT api_key_id,tokens FROM quota_percent_ledger_tokens WHERE pool_id=? AND connection_id=?",
        [id, conn],
    )? {
        let key = row["apiKeyId"].as_str().unwrap();
        let tokens = row["tokens"].as_f64().unwrap_or_default().max(0.);
        let start = starts[key]["startTokens"].as_f64().unwrap_or_default();
        routed.insert(
            key.to_owned(),
            if tokens >= start {
                tokens - start
            } else {
                tokens
            },
        );
    }
    let total: f64 = routed.values().sum();
    let floor = env::var("QUOTA_PERCENT_MIN_TOKENS_PER_POINT")
        .ok()
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|n| n.is_finite() && *n >= 1.)
        .unwrap_or(1000.);
    let internal = if total > 0. {
        (last - baseline).max(0.).min(total / floor / 100.)
    } else {
        0.
    };
    let external = (last - internal).max(0.) * limit;
    let weights = weights(pool);
    let sum: f64 = weights.iter().sum();
    let charged = (external - (100. - sum).max(0.) / 100. * limit).max(0.);
    let mut own = BTreeMap::new();
    let mut per_key = vec![];
    for (a, w) in pool["allocations"].as_array().unwrap().iter().zip(weights) {
        let key = a["apiKeyId"].as_str().unwrap();
        let used = if total > 0. {
            internal * routed.get(key).copied().unwrap_or_default() / total * limit
        } else {
            0.
        };
        own.insert(key.to_owned(), used);
        per_key.push(share(
            &a["apiKeyId"],
            used + charged * w / sum,
            w / 100. * limit,
        ));
    }
    Ok(Account {
        own,
        summary: json!({"connectionId":conn,"globalUsedPercent":global,"consumedTotal":global*limit,"internal":internal*limit,
        "external":external,"externalCharged":charged,"perKey":per_key}),
    })
}
pub(super) fn handle(db: &Connection, id: &str) -> Result<Response> {
    let Some(pool) = pools::find(db, id)? else {
        return Ok(reject(404, "Pool not found"));
    };
    let conn = pool["connectionId"].as_str().unwrap();
    let plan = resolve(db, conn, &provider(db, conn)?)?;
    let members = pool["connectionIds"].as_array().unwrap();
    let ts = Utc::now().timestamp_millis();
    let mut result = json!({"poolId":id,"generatedAt":now()});
    let mut dims = vec![];
    let mut first_tokens = true;
    for d in plan["dimensions"].as_array().into_iter().flatten() {
        let unit = d["unit"].as_str().unwrap_or_default();
        let window = d["window"].as_str().unwrap_or_default();
        let ms = window_ms(window);
        if ms == 0 {
            continue;
        }
        let limit = d["limit"].as_f64().unwrap_or_default() * members.len().max(1) as f64;
        let mut item = json!({"unit":unit,"window":window,"limit":limit});
        if unit == "percent" && !members.is_empty() {
            let accounts = members
                .iter()
                .map(|m| {
                    account(db, &pool, m.as_str().unwrap(), window, limit, ts).map(|a| a.summary)
                })
                .collect::<Result<Vec<_>>>()?;
            item["consumedTotal"] = accounts[0]["consumedTotal"].clone();
            item["perKey"] = accounts[0]["perKey"].clone();
            item["accounts"] = Value::Array(accounts);
        } else {
            let values = consumed(db, id, unit, window, ts)?;
            let mut total = 0.;
            let per_key = pool["allocations"]
                .as_array()
                .unwrap()
                .iter()
                .zip(weights(&pool))
                .map(|(a, w)| {
                    let used = values
                        .get(a["apiKeyId"].as_str().unwrap())
                        .copied()
                        .unwrap_or_default();
                    total += used;
                    share(&a["apiKeyId"], used, w / 100. * limit)
                })
                .collect::<Vec<_>>();
            item["perKey"] = Value::Array(per_key);
            item["consumedTotal"] = json!(total);
            if unit == "tokens" && first_tokens {
                first_tokens = false;
                if total > 0. {
                    let rate = total / ((ts % ms).max(1) as f64 / 1000.);
                    result["burnRate"] = json!({"tokensPerSecond":rate,"timeToExhaustionMs":(limit>=total).then_some((limit-total)/rate*1000.)});
                }
            }
        }
        dims.push(item);
    }
    result["dimensions"] = Value::Array(dims);
    Ok(ok(json!({"usage":result})))
}
