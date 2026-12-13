//! Account views are always scoped by an authenticated policy or a dashboard session.
use super::*;
use chrono::{DateTime, Utc};
fn iso(t: i64) -> String {
    DateTime::from_timestamp_millis(t)
        .unwrap_or_default()
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}
fn round(n: f64) -> f64 {
    (n * 1e6).round() / 1e6
}
fn preferences(db: &Connection, id: &str) -> Result<Value> {
    let r=rows(db,"SELECT shared_quota_providers,anthropic_ratelimit_headers mode FROM api_key_self_service_settings WHERE api_key_id=?",[id])?.pop().unwrap_or_default();
    let shared = r["sharedQuotaProviders"]
        .as_str()
        .map(|s| serde_json::from_str::<Value>(s).unwrap_or(json!([])));
    Ok(
        json!({"sharedQuotaProviders":shared,"anthropicRateLimitHeaders":r["mode"].as_str().unwrap_or("forward")}),
    )
}
fn update(db: &Connection, i: &Input) -> Result<Response> {
    let mut prefs = preferences(db, i.id())?;
    let Some(obj) = i.v.as_object().filter(|o| !o.is_empty()) else {
        return fail(400, "Invalid request");
    };
    for (key, v) in obj {
        match key.as_str() {
            "sharedQuotaProviders" if v.is_null() => prefs[key] = Value::Null,
            "sharedQuotaProviders" => {
                let Some(ids) = v.as_array().filter(|a| a.len() <= 100) else {
                    return fail(400, "Invalid request");
                };
                let mut set = BTreeSet::new();
                for item in ids {
                    let Some(p) = item
                        .as_str()
                        .map(str::trim)
                        .filter(|s| (1..=64).contains(&s.len()))
                    else {
                        return fail(400, "Invalid request");
                    };
                    set.insert(p);
                }
                prefs[key] = json!(set);
            }
            "anthropicRateLimitHeaders"
                if matches!(v.as_str(), Some("auto" | "strip" | "forward")) =>
            {
                prefs[key] = v.clone()
            }
            _ => return fail(400, "Invalid request"),
        }
    }
    db.execute("INSERT OR REPLACE INTO api_key_self_service_settings(api_key_id,shared_quota_providers,anthropic_ratelimit_headers,updated_at) VALUES(?,?,?,?)",params![i.id(),prefs["sharedQuotaProviders"].as_array().map(|v|json!(v).to_string()),prefs["anthropicRateLimitHeaders"].as_str(),now()])?;
    ok(json!({"settings":prefs}))
}
#[derive(Default)]
struct Usage {
    requests: i64,
    inputs: i64,
    outputs: i64,
    read: i64,
    created: i64,
    reasoning: i64,
    cost: f64,
    list: f64,
    unpriced: i64,
    missing: BTreeSet<String>,
}
impl Usage {
    fn total(&self) -> i64 {
        self.inputs + self.outputs + self.read + self.created + self.reasoning
    }
    fn add(&mut self, r: &Value) {
        let n = |k: &str| r[k].as_i64().unwrap_or_default();
        self.requests += n("requests");
        self.inputs += n("input");
        self.outputs += n("output");
        self.read += n("cacheRead");
        self.created += n("cacheCreation");
        self.reasoning += n("reasoning");
        self.cost += r["cost"].as_f64().unwrap_or_default();
        self.list += r["listPrice"].as_f64().unwrap_or_default();
        if n("unpriced") > 0 {
            self.unpriced += n("unpriced");
            self.missing.insert(format!(
                "{}/{}",
                r["provider"].as_str().unwrap_or_default(),
                r["model"].as_str().unwrap_or_default()
            ));
        }
    }
    fn view(&self, a: i64, b: i64) -> Value {
        json!({"periodStartAt":iso(a),"resetAt":iso(b),"costUsd":round(self.cost),"requests":self.requests,"tokens":{"input":self.inputs,"output":self.outputs,"cacheRead":self.read,"cacheCreation":self.created,"reasoning":self.reasoning,"total":self.total()},"listPriceUsd":round(self.list),"unpricedRequests":self.unpriced})
    }
}
fn groups(
    db: &Connection,
    id: Option<&str>,
    provider: Option<&str>,
    connection: Option<&str>,
    start: i64,
    end: i64,
) -> Result<Vec<Value>> {
    let mut list=rows(db,"SELECT u.api_key_id,coalesce(k.name,u.api_key_name) api_key_name,u.provider,u.model,coalesce(nullif(u.service_tier,''),'standard') tier,
 count(*) requests,sum(u.tokens_input) input,sum(u.tokens_output) output,sum(u.tokens_cache_read) cache_read,sum(u.tokens_cache_creation) cache_creation,sum(u.tokens_reasoning) reasoning,
 sum(coalesce(u.provider_cost_usd,u.calculated_cost_usd,c.cost,0)) cost,
 sum(CASE WHEN coalesce(u.provider_cost_usd,u.calculated_cost_usd,c.cost) IS NULL THEN 1 ELSE 0 END) missing,
 sum(CASE WHEN coalesce(u.provider_cost_usd,u.calculated_cost_usd,c.cost) IS NULL THEN u.tokens_input ELSE 0 END) missing_input,
 sum(CASE WHEN coalesce(u.provider_cost_usd,u.calculated_cost_usd,c.cost) IS NULL THEN u.tokens_output ELSE 0 END) missing_output,
 max(u.timestamp) last_used FROM usage_history u LEFT JOIN api_keys k ON k.id=u.api_key_id LEFT JOIN native_cost c ON c.usage_id=u.id
 WHERE u.timestamp>=?1 AND u.timestamp<?2 AND coalesce(u.success,1)=1 AND (?3 IS NULL OR u.api_key_id=?3) AND (?4 IS NULL OR lower(u.provider)=?4) AND (?5 IS NULL OR u.connection_id=?5)
 GROUP BY u.api_key_id,coalesce(k.name,u.api_key_name),u.provider,u.model,tier",params![iso(start),iso(end),id,provider,connection])?;
    for r in &mut list {
        let provider = r["provider"].as_str().unwrap_or_default();
        let model = r["model"].as_str().unwrap_or_default();
        let price = |a: &str, b: &str| {
            billing::estimate(
                db,
                provider,
                model,
                r[a].as_u64().unwrap_or(0),
                r[b].as_u64().unwrap_or(0),
            )
        };
        let listed = price("input", "output")?;
        let missing = price("missingInput", "missingOutput")?;
        r["listPrice"] = json!(listed.unwrap_or_default());
        r["unpriced"] = if missing.is_none() {
            r["missing"].clone()
        } else {
            0.into()
        };
        r["cost"] = json!(r["cost"].as_f64().unwrap_or_default() + missing.unwrap_or_default());
    }
    Ok(list)
}
fn usage(db: &Connection, id: &str, start: i64, end: i64) -> Result<Usage> {
    let mut data = Usage::default();
    for row in groups(db, Some(id), None, None, start, end)? {
        data.add(&row)
    }
    Ok(data)
}
pub(super) fn limits(db: &Connection, id: &str, key: &Value) -> Result<Value> {
    let t = Utc::now();
    let (day, reset) = billing::token_window(t, "daily", "03:00");
    let enabled = key["usageLimitEnabled"] == 1;
    let mut v = json!({"enabled":enabled,"unpricedUsagePolicy":flags::unpriced(db)?});
    for (name, from, until) in [
        ("daily", day, Some(reset)),
        ("weekly", t.timestamp_millis() - 604800000, None),
        ("fiveHour", t.timestamp_millis() - 18000000, None),
    ] {
        let limit = key[format!("{name}UsageLimitUsd")]
            .as_f64()
            .filter(|n| *n > 0.);
        let u = if enabled && limit.is_some() {
            usage(db, id, from, t.timestamp_millis() + 1)?
        } else {
            Usage::default()
        };
        for (k, val) in [
            ("LimitUsd", json!(limit)),
            ("SpentUsd", json!(round(u.cost))),
            ("WindowStartIso", json!(iso(from))),
            ("ResetAtIso", json!(until.map(iso))),
            (
                "Exceeded",
                json!(
                    enabled
                        && limit.is_some_and(|n| u.cost >= n
                            || (u.unpriced > 0 && v["unpricedUsagePolicy"] == "fail_closed"))
                ),
            ),
            ("HasUnpricedUsage", json!(u.unpriced > 0)),
            ("UnpricedModels", json!(u.missing)),
            ("PricingFailure", json!(false)),
        ] {
            v[format!("{name}{k}")] = val
        }
    }
    Ok(v)
}
pub(super) fn key_record(db: &Connection, id: &str) -> Result<Option<Value>> {
    Ok(db.query_row("SELECT id,name,scopes,allowed_connections,usage_limit_enabled,daily_usage_limit_usd,weekly_usage_limit_usd,five_hour_usage_limit_usd FROM api_keys WHERE id=?",[id],keys::row).optional()?)
}
fn show(db: &Connection, id: &str, key: &Value, admin: bool) -> Result<Response> {
    let has = |scope: &str| {
        key["scopes"]
            .as_array()
            .is_some_and(|a| a.iter().any(|v| v == scope))
    };
    let self_usage = has("self:usage");
    let accounts = self_usage && has("self:account-quota");
    if !admin && !self_usage {
        return fail(403, "Forbidden");
    }
    let prefs = preferences(db, id)?;
    let budget = billing::summary(db, id)?;
    let limit = budget["activeLimitUsd"].as_f64().filter(|v| *v > 0.);
    let t = Utc::now();
    let (mut start, mut end) = billing::token_window(t, "monthly", "00:00");
    if limit.is_some() {
        start = budget["periodStartAt"].as_i64().unwrap_or(start);
        end = budget["nextResetAt"].as_i64().unwrap_or(end)
    }
    let u = usage(db, id, start, end)?;
    let used = budget[if limit.is_some() {
        "totalCostPeriod"
    } else {
        "totalCostMonth"
    }]
    .as_f64()
    .unwrap_or_default();
    let cost = json!({"period":budget["resetInterval"].as_str().unwrap_or("monthly"),"currency":"USD","usedUsd":round(used),"limitUsd":limit,"remainingUsd":limit.map(|n|round((n-used).max(0.))),"usedPercent":limit.map(|n|(used/n*10000.).round()/100.),"warningThreshold":budget["warningThreshold"],"resetAt":iso(end),"periodStartAt":iso(start),"listPriceUsd":round(u.list),"unpricedRequests":u.unpriced});
    let tokens = json!({"periodStartAt":iso(start),"inputTokens":u.inputs,"outputTokens":u.outputs,"cacheReadTokens":u.read,"cacheCreationTokens":u.created,"reasoningTokens":u.reasoning,"totalTokens":u.total()});
    let mut data = json!({"cost":cost,"tokens":tokens});
    let mut items = vec![];
    let spending = limits(db, id, key)?;
    for window in ["daily", "weekly"] {
        let (a, b) = billing::token_window(t, window, "00:00");
        data[window] = usage(db, id, a, b)?.view(a, b);
        if spending["enabled"] == true
            && let Some(max) = spending[format!("{window}LimitUsd")].as_f64()
        {
            let n = spending[format!("{window}SpentUsd")]
                .as_f64()
                .unwrap_or_default();
            items.push(json!({"id":format!("usage_limit:{window}"),"source":"usage_limit","metric":"usd","window":window,"scope":{"type":"global","value":null},"limit":max,"used":n,"remaining":round((max-n).max(0.)),"utilization":(n/max).min(1.),"exceeded":spending[format!("{window}Exceeded")],"periodStartAt":spending[format!("{window}WindowStartIso")],"resetAt":spending[format!("{window}ResetAtIso")]}))
        }
    }
    let mut result = json!({"apiKey":{"id":id,"name":key["name"]},"generatedAt":now(),"usage":data,"limits":items});
    let mut providers = BTreeMap::<String, usize>::new();
    let mut quotas = vec![];
    if admin || accounts {
        let allowed = key["allowedConnections"].as_array();
        for r in rows(
            db,
            "SELECT id,provider FROM provider_connections WHERE is_active=1 ORDER BY provider",
            [],
        )? {
            if allowed.is_some_and(|a| !a.is_empty() && !a.contains(&r["id"])) {
                continue;
            }
            let provider = r["provider"].as_str().unwrap_or_default();
            *providers.entry(provider.to_owned()).or_default() += 1;
            if prefs["sharedQuotaProviders"]
                .as_array()
                .is_some_and(|a| !a.contains(&r["provider"]))
            {
                continue;
            }
            let windows = rows(
                db,
                "SELECT model,token_limit,tokens_used,window_reset FROM provider_quota_state WHERE connection_id=?1 AND (window_reset<=0 OR window_reset>?2)",
                params![r["id"].as_str(), t.timestamp_millis()],
            )?;
            if !windows.is_empty() {
                quotas.push(json!({"provider":provider,"connectionId":r["id"],"quotas":windows}))
            }
        }
        if quotas.len() == 1 {
            result["accountQuota"] = quotas[0].clone()
        }
        result["accountQuotas"] = json!(quotas);
    }
    if !admin {
        return ok(result);
    }
    let available=providers.into_iter().map(|(provider,count)|json!({"provider":provider,"connectionCount":count,"quotaSupported":matches!(provider.as_str(),"codex"|"claude"|"gemini"|"antigravity"|"github"|"kiro")})).collect::<Vec<_>>();
    ok(
        json!({"settings":prefs,"visibility":{"selfUsage":self_usage,"accountQuota":accounts},"availableProviders":available,"status":result}),
    )
}
pub(super) async fn mine(
    State(app): State<App>,
    policy: Option<axum::Extension<keys::Policy>>,
) -> Response {
    let Some(axum::Extension(p)) = policy else {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error":"Unauthorized"})),
        )
            .into_response();
    };
    app.store
        .run(move |db| {
            let Some(key) = key_record(db, &p.id)? else {
                return fail(401, "Unauthorized");
            };
            show(db, &p.id, &key, false)
        })
        .await
        .unwrap_or_else(internal)
}
pub(super) fn handle(db: &Connection, i: &Input) -> Result<Response> {
    if i.path() == "usage/provider-window-costs" {
        return provider_cost(db, i);
    }
    let id = i.id();
    let usage = i.path().ends_with("usage-limits");
    let Some(key) = key_record(db, id)? else {
        return if usage {
            fail(404, "Key not found")
        } else {
            status(
                404,
                json!({"error":{"message":"Key not found","type":"invalid_request_error","code":"model_not_found"}}),
            )
        };
    };
    if usage {
        return ok(
            json!({"key":{"id":id,"name":key["name"],"usageLimitEnabled":key["usageLimitEnabled"]==1,"dailyUsageLimitUsd":key["dailyUsageLimitUsd"],"weeklyUsageLimitUsd":key["weeklyUsageLimitUsd"],"fiveHourUsageLimitUsd":key["fiveHourUsageLimitUsd"]},"status":limits(db,id,&key)?}),
        );
    }
    if i.m == Method::PUT {
        update(db, i)
    } else {
        show(db, id, &key, true)
    }
}
fn provider_cost(db: &Connection, i: &Input) -> Result<Response> {
    let provider = i.query("provider").trim().to_ascii_lowercase();
    if provider.is_empty()
        || !provider
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
    {
        return fail(400, "provider query param is required");
    }
    let conn =
        i.q.get("connectionId")
            .map(String::as_str)
            .filter(|s| !s.is_empty());
    let end = Utc::now().timestamp_millis();
    let start = end - 604800000;
    let mut buckets = BTreeMap::<String, Vec<Value>>::new();
    for r in groups(db, None, Some(&provider), conn, start, end + 1)? {
        let key = if let Some(id) = r["apiKeyId"].as_str() {
            format!("id:{id}")
        } else if let Some(n) = r["apiKeyName"].as_str() {
            format!("name:{n}")
        } else {
            "unattributed".into()
        };
        buckets.entry(key).or_default().push(r);
    }
    let mut data = vec![];
    let mut total = 0.;
    let mut unpriced = 0;
    let by_cost = |a: &Value, b: &Value| {
        b["costUsd"]
            .as_f64()
            .unwrap_or_default()
            .total_cmp(&a["costUsd"].as_f64().unwrap_or_default())
    };
    for (key, group) in buckets {
        let mut usage = Usage::default();
        let mut models = vec![];
        let first = &group[0];
        let id = first["apiKeyId"].as_str();
        let name = first["apiKeyName"]
            .as_str()
            .or(id)
            .unwrap_or("Unattributed");
        let budget = if let Some(id) = id {
            billing::summary(db, id)?
        } else {
            Value::Null
        };
        let limit = budget["activeLimitUsd"].as_f64().filter(|x| *x > 0.);
        for row in &group {
            usage.add(row);
            models.push(json!({"provider":provider,"model":row["model"],"serviceTier":row["tier"],"requests":row["requests"],"totalTokens":row["input"].as_i64().unwrap_or_default()+row["output"].as_i64().unwrap_or_default(),"costUsd":round(row["cost"].as_f64().unwrap_or_default()),"unpricedRequests":row["unpriced"]}))
        }
        models.sort_by(by_cost);
        total += usage.cost;
        unpriced += usage.unpriced;
        data.push(json!({"apiKeyKey":key,"apiKeyId":id,"apiKeyName":name,"requests":usage.requests,"promptTokens":usage.inputs,"completionTokens":usage.outputs,"totalTokens":usage.inputs+usage.outputs,"costUsd":round(usage.cost),"limitUsd":limit,"unpricedRequests":usage.unpriced,"limitPeriod":budget["resetInterval"],"limitUsedPercent":limit.map(|n|(usage.cost/n*10000.).round()/100.),"budgetResetAt":budget["nextResetAt"].as_i64().map(iso),"lastUsed":group.iter().filter_map(|row|row["lastUsed"].as_str()).max(),"models":models}))
    }
    data.sort_by(by_cost);
    ok(
        json!({"provider":provider,"connectionId":conn,"windowStartAt":iso(start),"windowResetAt":null,"windowSource":"fallback_rolling_7d","windowStartSource":"fallback_rolling_7d","quotaName":null,"quotaUsedPercent":null,"quotaRemainingPercent":null,"totalCostUsd":round(total),"unpricedRequests":unpriced,"estimatedFullQuotaUsd":null,"rows":data}),
    )
}
