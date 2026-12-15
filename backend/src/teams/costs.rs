use super::*;
use chrono::Datelike;
use std::collections::BTreeSet;

#[derive(Default)]
struct Spend {
    list: f64,
    accounted: f64,
    actual: Option<f64>,
    unpriced: BTreeSet<String>,
    unpriced_list: bool,
    failed: bool,
    requests: u64,
    successful: u64,
    input: u64,
    output: u64,
}
fn rounded(n: f64) -> f64 {
    (n * 1e6).round() / 1e6
}
impl Spend {
    fn json(&self) -> Value {
        json!({"estimatedListCostUsd":rounded(self.list),"accountedCostUsd":rounded(self.accounted),
        "actualProviderCostUsd":self.actual.map(rounded),"hasUnpricedUsage":!self.unpriced.is_empty(),
        "hasUnpricedListUsage":self.unpriced_list,"hasPricingFailure":self.failed,"unpricedModels":self.unpriced})
    }
    fn add(&mut self, other: &Self) {
        self.list += other.list;
        self.accounted += other.accounted;
        if let Some(cost) = other.actual {
            *self.actual.get_or_insert(0.0) += cost;
        }
        self.unpriced.extend(other.unpriced.iter().cloned());
        self.unpriced_list |= other.unpriced_list;
        self.failed |= other.failed;
        self.requests += other.requests;
        self.successful += other.successful;
        self.input += other.input;
        self.output += other.output;
    }
    fn apply(
        &mut self,
        model: &str,
        rate: Option<f64>,
        reported: Option<f64>,
        snapshot: Option<f64>,
        count: u64,
    ) {
        self.list += rate.unwrap_or_default() * count as f64;
        self.unpriced_list |= rate.is_none();
        if let Some(v) = reported {
            *self.actual.get_or_insert(0.0) += v * count as f64;
        }
        if let Some(v) = reported.or(snapshot).or(rate) {
            self.accounted += v * count as f64;
        } else {
            self.unpriced.insert(model.into());
        }
    }
}
#[derive(Default)]
struct Report {
    total: Spend,
    keys: BTreeMap<String, (String, Spend)>,
}

fn parse_date(value: Option<&String>, end: bool) -> Result<Option<String>, String> {
    let Some(s) = value.filter(|v| !v.is_empty()) else {
        return Ok(None);
    };
    if s.len() == 10 && chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d").is_ok() {
        return Ok(Some(format!(
            "{s}T{}",
            if end {
                "23:59:59.999Z"
            } else {
                "00:00:00.000Z"
            }
        )));
    }
    let field = if end { "endDate" } else { "startDate" };
    DateTime::parse_from_rfc3339(s)
        .map(|t| Some(iso(t.to_utc())))
        .map_err(|_| format!("{field} must be a valid ISO timestamp"))
}
fn boundary(t: &str, end: bool) -> Result<String> {
    let day = chrono::NaiveDate::parse_from_str(&t[..10], "%Y-%m-%d")?;
    let next = if end {
        t.ends_with("T23:59:59.999Z") && day.year() != 9999
    } else {
        !t.ends_with("T00:00:00.000Z")
    };
    Ok((day + chrono::Days::new(u64::from(next))).to_string())
}
fn query(
    db: &Connection,
    id: &str,
    start: Option<&str>,
    end: Option<&str>,
    admission: bool,
) -> Result<Report> {
    let start = start.unwrap_or("0000-01-01T00:00:00.000Z");
    let end = end.unwrap_or("9999-12-31T23:59:59.999Z");
    let first = boundary(start, false)?;
    let last = boundary(end, true)?;
    let mut stmt=db.prepare("SELECT coalesce(nullif(api_key_id,''),'unknown'),api_key_name,
        coalesce(nullif(lower(provider),''),'__unknown_provider__'),coalesce(nullif(lower(model),''),'__unknown_model__'),
        1,success=1,coalesce(tokens_input,0),coalesce(tokens_output,0),provider_cost_usd,calculated_cost_usd,NULL,0
        FROM usage_history WHERE billing_team_id=?1 AND team_rollup_processed_at IS NULL
        AND timestamp>=?2 AND ((?4 AND timestamp<?3 AND success=1) OR (NOT ?4 AND timestamp<=?3))
        UNION ALL SELECT api_key_id,api_key_name,provider,model,
        CASE WHEN ?4 THEN successful_requests ELSE total_requests END,successful_requests,
        CASE WHEN ?4 THEN successful_input_tokens ELSE total_input_tokens END,
        CASE WHEN ?4 THEN successful_output_tokens ELSE total_output_tokens END,
        NULL,NULL,CASE WHEN ?4 THEN successful_token_shapes_json ELSE token_shapes_json END,1
        FROM daily_team_usage_summary WHERE team_id=?1 AND date>=?5 AND date<?6 AND (NOT ?4 OR successful_requests>0)")?;
    let mut rows = stmt.query(params![id, start, end, admission, first, last])?;
    let mut report = Report::default();
    let mut rates = BTreeMap::new();
    while let Some(row) = rows.next()? {
        let key: String = row.get(0)?;
        let provider: String = row.get(2)?;
        let model: String = row.get(3)?;
        let name = format!("{provider}/{model}");
        let mut cost = Spend {
            requests: row.get(4)?,
            successful: row.get::<_, Option<u64>>(5)?.unwrap_or_default(),
            input: row.get(6)?,
            output: row.get(7)?,
            ..Spend::default()
        };
        let mut estimate = |input: u64, output: u64| -> Result<Option<f64>> {
            let pair = (name.clone(), input, output);
            if let Some(rate) = rates.get(&pair) {
                return Ok(*rate);
            }
            let rate = billing::estimate(db, &provider, &model, input, output)?;
            rates.insert(pair, rate);
            Ok(rate)
        };
        if !row.get::<_, bool>(11)? {
            cost.apply(
                &name,
                estimate(cost.input, cost.output)?,
                row.get::<_, Option<f64>>(8)?.filter(|n| *n >= 0.0),
                row.get::<_, Option<f64>>(9)?.filter(|n| *n >= 0.0),
                1,
            );
        } else {
            let raw = row.get::<_, Option<String>>(10)?.unwrap_or_default();
            let entries = serde_json::from_str::<Value>(&raw).ok();
            let mut seen = 0_u64;
            if let Some(entries) = entries.as_ref().and_then(Value::as_object) {
                for (text, count) in entries {
                    let Some(count) = count.as_u64() else {
                        cost.failed = true;
                        break;
                    };
                    seen = seen.saturating_add(count);
                    if count == 0 {
                        continue;
                    }
                    let shape = serde_json::from_str::<Value>(text).unwrap_or_default();
                    if !shape.as_array().is_some_and(|v| {
                        matches!(v.len(), 5 | 9) && v[..5].iter().all(Value::is_u64)
                    }) {
                        cost.failed |= text != "legacy_unpriced";
                        cost.unpriced.insert(name.clone());
                        cost.unpriced_list = true;
                        continue;
                    }
                    let price = estimate(shape[0].as_u64().unwrap(), shape[1].as_u64().unwrap())?;
                    cost.apply(
                        &name,
                        price,
                        shape[5].as_f64().filter(|n| *n >= 0.0),
                        shape[6].as_f64().filter(|n| *n >= 0.0),
                        count,
                    );
                }
            }
            if seen != cost.requests {
                cost.failed = !raw.is_empty();
                cost.unpriced.insert(name.clone());
                cost.unpriced_list = true;
                cost.list = estimate(cost.input, cost.output)?.unwrap_or_default();
                cost.accounted = 0.0;
                cost.actual = None;
            }
        }
        report.total.add(&cost);
        if !admission {
            let desc = row
                .get::<_, Option<String>>(1)?
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| key.clone());
            report
                .keys
                .entry(key)
                .or_insert_with(|| (desc, Spend::default()))
                .1
                .add(&cost);
        }
    }
    let (spend, unknown): (f64, bool) = db.query_row(
        "SELECT coalesce(sum(cost_usd),0),count(*)>count(cost_usd) FROM native_private_team_spend
        WHERE team_id=? AND timestamp>=? AND timestamp<?",
        params![id, start, end],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    report.total.accounted += spend;
    if unknown {
        report.total.unpriced.insert("private".to_owned());
    }
    Ok(report)
}

pub(super) fn usage(db: &Connection, id: &str, q: &QueryMap) -> Result<Response> {
    let start = match parse_date(q.get("startDate"), false) {
        Ok(v) => v,
        Err(msg) => return Ok(reject(400, &msg)),
    };
    let end = match parse_date(q.get("endDate"), true) {
        Ok(v) => v,
        Err(msg) => return Ok(reject(400, &msg)),
    };
    if end.is_some() && start > end {
        return Ok(reject(400, "startDate must not be after endDate"));
    }
    let report = query(db, id, start.as_deref(), end.as_deref(), false)?;
    let t = report.total;
    let mut summary = t.json();
    summary.as_object_mut().unwrap().extend(json!({"requests":t.requests,"successfulRequests":t.successful,
        "inputTokens":t.input,"outputTokens":t.output,"subscriptionQuotaUsed":null,"compressionSavingsUsd":null}).as_object().unwrap().clone());
    let mut keys: Vec<_> = report.keys.into_iter().collect();
    keys.sort_by(|a, b| b.1.1.list.total_cmp(&a.1.1.list));
    let keys = keys
        .into_iter()
        .map(|(key, (name, s))| {
            let mut item = s.json();
            item["apiKeyId"] = json!(key);
            item["apiKeyName"] = json!(name);
            item["requests"] = json!(s.requests);
            item["inputTokens"] = json!(s.input);
            item["outputTokens"] = json!(s.output);
            item
        })
        .collect::<Vec<_>>();
    Ok(ok(
        json!({"report":{"teamId":id,"range":{"startIso":start,"endIso":end},"enforcementMode":"soft_committed_usage","summary":summary,"byApiKey":keys}}),
    ))
}

pub(super) fn budget(db: &Connection, team: &mut Value) -> Result<Value> {
    if team["status"] != "active" || team["maxBudgetUsd"].is_null() {
        return Ok(Value::Null);
    }
    let id = team["id"].as_str().unwrap().to_owned();
    let period = period(team["budgetDuration"].as_str().unwrap());
    let mut reset =
        DateTime::parse_from_rfc3339(team["budgetResetAt"].as_str().unwrap_or_default())?.to_utc();
    let now = Utc::now();
    let aligned = align(reset, now, period);
    if aligned != reset {
        reset = aligned;
        db.execute(
            "UPDATE teams SET budget_reset_at=?,updated_at=? WHERE id=?",
            params![iso(reset), iso(now), id],
        )?;
        team["budgetResetAt"] = json!(iso(reset));
        team["updatedAt"] = json!(iso(now));
    }
    let start = iso(reset - period);
    let end = iso(reset);
    let spend = query(db, &id, Some(&start), Some(&end), true)?.total;
    let policy = flags::unpriced(db)?;
    let reason = if spend.accounted >= team["maxBudgetUsd"].as_f64().unwrap_or_default() {
        Some("cap_exceeded")
    } else if spend.failed {
        Some("pricing_unavailable")
    } else if !spend.unpriced.is_empty() && policy == "fail_closed" {
        Some("unpriced_usage")
    } else {
        None
    };
    let partial=!start.ends_with("T00:00:00.000Z") && db.query_row("SELECT EXISTS(SELECT 1 FROM daily_team_usage_summary WHERE team_id=? AND date IN (?,?) AND successful_requests>0)",params![id,&start[..10],&end[..10]],|r|r.get::<_,bool>(0))?;
    let mut result = spend.json();
    result.as_object_mut().unwrap().extend(json!({"teamId":id,"teamName":team["name"],"enforcementMode":"soft_committed_usage",
        "maxBudgetUsd":team["maxBudgetUsd"],"budgetDuration":team["budgetDuration"],"windowStartIso":start,
        "resetAtIso":end,"subscriptionQuotaUsed":null,"compressionSavingsUsd":null,"unpricedUsagePolicy":policy,
        "blockReason":reason,"exceeded":reason.is_some(),"hasPartialRetainedUsage":partial}).as_object().unwrap().clone());
    Ok(result)
}
