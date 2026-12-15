use super::*;
fn state(db: &Connection) -> Result<Value> {
    Ok(rows(db,"SELECT last_timestamp,last_id,scanned_total,repriced_total,refused_total,unpriced_total FROM cost_reprice_cursor WHERE id=1",[])?.pop().unwrap_or_default())
}
fn evidence(row: &Value) -> bool {
    let mut e = row["usageEvidence"].clone();
    if let Some(s) = e.as_str() {
        e = serde_json::from_str(s).unwrap_or_default()
    }
    let e = e
        .get("usage_evidence")
        .or_else(|| e.get("usageEvidence"))
        .unwrap_or(&e);
    ["input", "output", "cacheRead", "cacheCreation"]
        .iter()
        .all(|k| {
            matches!(e[k]["source"].as_str(), Some("reported" | "estimated"))
                || (*k == "cacheCreation" && e[k]["source"] == "unknown")
        })
}
fn price(row: &Value, rate: &Value) -> Option<(f64, f64, f64)> {
    let num = |k: &str| row[k].as_u64().unwrap_or_default() as f64;
    let input = num("tokensInput");
    let output = num("tokensOutput");
    let cached = num("tokensCacheRead");
    let created = num("tokensCacheCreation");
    let reasoning = num("tokensReasoning");
    let a = rate["input"].as_f64().unwrap_or_default();
    let b = rate["output"].as_f64().unwrap_or_default();
    let mut cost = (input - cached - created).max(0.) * a
        + cached * rate["cached"].as_f64().unwrap_or(a)
        + created * rate["cache_creation"].as_f64().unwrap_or(a)
        + output * b;
    cost += reasoning
        * (rate["reasoning"].as_f64().unwrap_or(b) - if reasoning > output { 0. } else { b });
    if matches!(row["provider"].as_str(), Some("codex" | "cx")) {
        match row["serviceTier"].as_str() {
            Some("flex") => cost *= 0.5,
            Some("priority" | "fast") => return None,
            _ => {}
        }
    }
    (cost.is_finite() && cost > 0.).then_some((cost / 1e6, a, b))
}
pub(super) fn handle(db: &Connection, i: &Input) -> Result<Response> {
    if !std::env::var("OMNIROUTE_USAGE_REPRICE_JOB_ENABLED")
        .is_ok_and(|s| matches!(s.trim().to_ascii_lowercase().as_str(), "true" | "1" | "on"))
    {
        return status(404, relay::error_body(404, "Not found"));
    }
    if i.m == Method::GET {
        return ok(state(db)?);
    }
    let n = |k: &str, d: u64| {
        i.v.get(k).map_or(d, |v| {
            v.as_u64().or_else(|| v.as_str()?.parse().ok()).unwrap_or(0)
        })
    };
    let size = n("batchSize", 200);
    let max = n("maxBatches", 20);
    if !(1..=1000).contains(&size)
        || !(1..=100).contains(&max)
        || i.v.get("restart").is_some_and(|r| !r.is_boolean())
        || i.v.as_object().is_none_or(|v| {
            v.keys()
                .any(|k| !matches!(k.as_str(), "batchSize" | "maxBatches" | "restart"))
        })
    {
        return status(400, json!({"error":{"message":"Invalid request"}}));
    }
    if i.v["restart"] == true {
        db.execute("UPDATE cost_reprice_cursor SET last_timestamp='',last_id=0,scanned_total=0,repriced_total=0,refused_total=0,unpriced_total=0 WHERE id=1",[])?;
    }
    let prices = billing::prices(db)?;
    let mut total = [0usize; 4];
    let mut done = false;
    for _ in 0..max {
        let cursor = state(db)?;
        let page = rows(
            db,
            "SELECT * FROM request_cost_ledger WHERE (timestamp,id)>(?1,?2) AND amount_usd=0 AND unit_price_input=0 AND unit_price_output=0 ORDER BY timestamp,id LIMIT ?3",
            params![
                cursor["lastTimestamp"].as_str(),
                cursor["lastId"].as_i64(),
                size
            ],
        )?;
        let mut batch = [page.len(), 0, 0, 0];
        for r in &page {
            if !evidence(r) {
                batch[2] += 1;
                continue;
            }
            let rate = &prices[r["provider"].as_str().unwrap_or_default()]
                [r["model"].as_str().unwrap_or_default()];
            let Some((cost, a, b)) = price(r, rate) else {
                batch[3] += 1;
                continue;
            };
            batch[1]+=db.execute("UPDATE request_cost_ledger SET amount_usd=?,unit_price_input=?,unit_price_output=? WHERE id=? AND amount_usd=0 AND unit_price_input=0 AND unit_price_output=0",params![cost,a,b,r["id"].as_i64()])?;
        }
        if let Some(r) = page.last() {
            db.execute("UPDATE cost_reprice_cursor SET last_timestamp=?,last_id=?,scanned_total=scanned_total+?,repriced_total=repriced_total+?,refused_total=refused_total+?,unpriced_total=unpriced_total+?,updated_at=? WHERE id=1",params![r["timestamp"].as_str(),r["id"].as_i64(),batch[0],batch[1],batch[2],batch[3],now()])?;
        }
        for (sum, count) in total.iter_mut().zip(batch) {
            *sum += count
        }
        done = page.len() < size as usize;
        if done {
            break;
        }
    }
    let [scanned, repriced, refused, unpriced] = total;
    ok(
        json!({"scanned":scanned,"repriced":repriced,"refused":refused,"unpriced":unpriced,"done":done,"state":state(db)?}),
    )
}
