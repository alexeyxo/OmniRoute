use super::*;
use chrono::TimeDelta;

const DAY: i64 = 86_400_000;
fn duration(s: &str) -> Option<i64> {
    match s {
        "1h" => Some(DAY / 24),
        "24h" => Some(DAY),
        "7d" => Some(DAY * 7),
        "30d" => Some(DAY * 30),
        _ => None,
    }
}
fn round(n: f64, d: usize) -> f64 {
    if !n.is_finite() {
        return 0.;
    }
    // Match Number(toFixed(d)), including exact positive half-way values.
    let factor = 10f64.powi(d as i32);
    let scaled = n * factor;
    if scaled.fract() == 0.5 && n.mul_add(factor, -scaled) == 0. {
        return scaled.ceil() / factor;
    }
    format!("{n:.d$}").parse().unwrap_or_default()
}
#[derive(Default)]
struct Usage {
    requests: i64,
    input: i64,
    output: i64,
    read: i64,
    created: i64,
    reasoning: i64,
    priced: i64,
    cost: f64,
}
impl Usage {
    fn add(&mut self, row: &Self) {
        self.requests += row.requests;
        self.input += row.input;
        self.output += row.output;
        self.read += row.read;
        self.created += row.created;
        self.reasoning += row.reasoning;
        self.priced += row.priced;
        self.cost += row.cost;
    }
    fn price(&mut self, row: &Value) {
        self.priced = self.requests;
        let tier = &row["long_context"];
        let long = tier["threshold"].as_f64().is_some_and(|n| {
            n > 0. && (self.input as f64 > n || tier["inclusive"] == true && self.input as f64 == n)
        });
        let rate = |k: &str, default: f64| {
            let value = if long && tier.get(k).is_some() {
                &tier[k]
            } else {
                &row[k]
            };
            value
                .as_f64()
                .or_else(|| value.as_str()?.parse().ok())
                .unwrap_or(default)
        };
        let input = rate("input", 0.);
        let output = rate("output", 0.);
        let reasoning = rate("reasoning", output);
        let regular = (self.input - self.read - self.created).max(0);
        self.cost = regular as f64 * (input / 1e6)
            + self.read as f64 * (rate("cached", input) / 1e6)
            + self.output as f64 * (output / 1e6);
        // Reasoning greater than the completion count is billed separately.
        let delta = if self.reasoning > self.output {
            reasoning
        } else {
            reasoning - output
        };
        self.cost += self.reasoning as f64 * (delta / 1e6);
        self.cost = self.cost.max(0.) + self.created as f64 * (rate("cache_creation", input) / 1e6);
    }
    fn history(&self) -> Value {
        json!({"requests":self.requests,"costUsd":round(self.cost,6),"totalTokens":self.input+self.output})
    }
    fn forecast(&self, factor: f64) -> Value {
        json!({"projectedRequests":(self.requests as f64*factor).round() as i64,
            "projectedTokens":((self.input+self.output) as f64*factor).round() as i64,
            "projectedCostUsd":round(self.cost*factor,6)})
    }
}
#[derive(Default)]
struct Traffic {
    total: Usage,
    by_step: BTreeMap<String, Usage>,
}
fn history(
    db: &Connection,
    since: &str,
    filter: Option<&str>,
) -> Result<BTreeMap<String, Traffic>> {
    let mut query=db.prepare("SELECT combo_name,coalesce(nullif(combo_execution_key,''),nullif(combo_step_id,'')) AS execution_key,
        coalesce(nullif(trim(provider),''),'unknown'),coalesce(nullif(trim(model),''),'unknown'),
        count(*),coalesce(sum(tokens_in),0),coalesce(sum(tokens_out),0),coalesce(sum(tokens_cache_read),0),
        coalesce(sum(tokens_cache_creation),0),coalesce(sum(tokens_reasoning),0)
        FROM call_logs WHERE timestamp>=?1 AND combo_name<>'' AND (?2 IS NULL OR combo_name=?2)
        AND (request_type IS NULL OR request_type<>'upstream_http_attempt')
        GROUP BY combo_name,execution_key,combo_step_id,provider,model,requested_model,connection_id
        ORDER BY combo_name,count(*) DESC")?;
    let mut result = BTreeMap::<String, Traffic>::new();
    let mut rows = query.query(params![since, filter])?;
    let mut prices = None;
    while let Some(r) = rows.next()? {
        let name: String = r.get(0)?;
        let provider: String = r.get(2)?;
        let model: String = r.get(3)?;
        let key = r
            .get::<_, Option<String>>(1)?
            .unwrap_or_else(|| format!("{provider}/{model}"));
        let mut usage = Usage {
            requests: r.get(4)?,
            input: r.get(5)?,
            output: r.get(6)?,
            read: r.get(7)?,
            created: r.get(8)?,
            reasoning: r.get(9)?,
            ..Usage::default()
        };
        if prices.is_none() {
            prices = Some(pricing::Catalog::load(db)?);
        }
        if !matches!(provider.to_ascii_lowercase().as_str(), "kiro" | "kr")
            && let Some(p) = prices.as_ref().and_then(|p| p.provider(&provider))
            && let Some(row) =
                pricing::model(p, &model).or_else(|| pricing::model(p, model.rsplit_once('/')?.1))
        {
            usage.price(row);
        }
        let traffic = result.entry(name).or_default();
        traffic.total.add(&usage);
        traffic.by_step.entry(key).or_default().add(&usage);
    }
    Ok(result)
}
#[derive(Default)]
struct Window {
    first: Option<f64>,
    last: Option<f64>,
    exhausted: bool,
}
impl Window {
    fn update(&mut self, remaining: Option<f64>, exhausted: bool) {
        if let Some(n) = remaining {
            self.first.get_or_insert(n);
            self.last = Some(n);
        }
        self.exhausted = exhausted;
    }
    fn forecast(&self, scope: &str, days: f64, horizon: f64) -> Value {
        let Some(last) = self.last else {
            return json!({"scope":scope,"remainingPct":null,"depletionPctPerDay":null,"projectedRemainingPct":null,"timeToExhaustDays":null,"risk":if self.exhausted{"critical"}else{"unknown"}});
        };
        let depletion = ((self.first.unwrap_or(last) - last) / days).max(0.);
        let projected = (last - depletion * horizon).max(0.);
        let until = (depletion > 0.).then(|| last / depletion);
        let risk = if self.exhausted || projected <= 0. {
            "critical"
        } else if projected < 10. || until.is_some_and(|t| t <= horizon) {
            "high"
        } else if projected < 25. || depletion >= 5. {
            "medium"
        } else {
            "low"
        };
        json!({"scope":scope,"remainingPct":round(last,1),"depletionPctPerDay":round(depletion,2),
            "projectedRemainingPct":round(projected,1),"timeToExhaustDays":until.map(|t|round(t,1)),"risk":risk})
    }
}
#[derive(Default)]
struct Quotas {
    providers: BTreeMap<String, Window>,
    connections: BTreeMap<(String, String), Window>,
}
impl Quotas {
    fn load(db: &Connection, since: &str) -> Result<Self> {
        let mut data = Self::default();
        let mut stmt = db.prepare(
            "SELECT provider,connection_id,remaining_percentage,is_exhausted,raw_data
            FROM quota_snapshots WHERE created_at>=? ORDER BY created_at ASC",
        )?;
        let mut rows = stmt.query([since])?;
        while let Some(row) = rows.next()? {
            let p: String = row.get(0)?;
            let id: String = row.get(1)?;
            let provider = data.providers.entry(p.clone()).or_default();
            let connection = data.connections.entry((p, id)).or_default();
            let meta: Value = row
                .get_ref(4)?
                .as_str()
                .ok()
                .and_then(|s| serde_json::from_str(s).ok())
                .unwrap_or_default();
            if meta["retired"] == true || meta["fractionReported"] == false {
                continue;
            }
            let remaining = row.get(2)?;
            let exhausted = row.get::<_, Option<i64>>(3)? == Some(1);
            provider.update(remaining, exhausted);
            connection.update(remaining, exhausted);
        }
        Ok(data)
    }
    fn get(&self, provider: &str, connection: &Value, days: f64, horizon: f64) -> Value {
        if let Some(id) = connection.as_str()
            && let Some(window) = self.connections.get(&(provider.into(), id.into()))
        {
            return window.forecast("connection", days, horizon);
        }
        if let Some(window) = self.providers.get(provider) {
            return window.forecast("provider", days, horizon);
        }
        Window::default().forecast("none", days, horizon)
    }
}
fn risk(q: &Value) -> u8 {
    match q["risk"].as_str() {
        Some("critical") => 4,
        Some("high") => 3,
        Some("medium") => 2,
        Some("low") => 1,
        _ => 0,
    }
}
fn summarize(targets: &[Value]) -> (Value, &'static str) {
    let mut worst = None::<&Value>;
    let mut providers = 0;
    let mut connections = 0;
    for target in targets {
        let q = &target["quota"];
        match q["scope"].as_str() {
            Some("connection") => connections += 1,
            Some("provider") => providers += 1,
            _ => (),
        }
        let pct = |v: &Value| v["projectedRemainingPct"].as_f64().unwrap_or(101.);
        if risk(q) > 0
            && worst.is_none_or(|t| {
                let old = &t["quota"];
                risk(q) > risk(old) || risk(q) == risk(old) && pct(q) < pct(old)
            })
        {
            worst = Some(target);
        }
    }
    let coverage = if providers + connections == 0 {
        "none"
    } else if providers == targets.len() {
        "provider"
    } else if connections == targets.len() {
        "connection"
    } else {
        "partial"
    };
    let w = worst.unwrap_or(&Value::Null);
    let q = &w["quota"];
    (
        json!({"level":q["risk"].as_str().unwrap_or("unknown"),"projectedWorstRemainingPct":q["projectedRemainingPct"],
        "timeToExhaustDays":q["timeToExhaustDays"],"worstTargetExecutionKey":w["executionKey"]}),
        coverage,
    )
}
fn ordered(combo: &Value) -> Vec<&Value> {
    let mut steps = items(&combo["models"]).iter().collect::<Vec<_>>();
    let config = &combo["config"]["compositeTiers"];
    let (Some(tiers), Some(mut name)) =
        (config["tiers"].as_object(), config["defaultTier"].as_str())
    else {
        return steps;
    };
    let mut order = BTreeMap::new();
    let mut visited = HashSet::new();
    while let Some(tier) = tiers.get(name) {
        if !visited.insert(name) {
            break;
        }
        if let Some(id) = tier["stepId"].as_str() {
            let pos = order.len();
            order.entry(id).or_insert(pos);
        }
        let Some(next) = tier["fallbackTier"].as_str() else {
            break;
        };
        name = next;
    }
    for t in tiers.values() {
        if let Some(id) = t["stepId"].as_str() {
            let pos = order.len();
            order.entry(id).or_insert(pos);
        }
    }
    steps.sort_by_key(|s| {
        order
            .get(s["id"].as_str().unwrap_or_default())
            .copied()
            .unwrap_or(usize::MAX)
    });
    steps
}
fn flatten<'a>(
    combo: &'a Value,
    all: &BTreeMap<&str, &'a Value>,
    path: &str,
    parents: &mut Vec<&'a str>,
    out: &mut Vec<(String, &'a Value)>,
) -> Result<()> {
    let name = combo["name"].as_str().unwrap_or_default();
    if parents.len() > 4 || parents.contains(&name) {
        return Ok(());
    }
    parents.push(name);
    for step in ordered(combo) {
        let Some(id) = step["id"].as_str() else {
            continue;
        };
        let key = if path.is_empty() {
            id.to_string()
        } else {
            format!("{path}>{id}")
        };
        if let Some(child) = step["comboName"].as_str().and_then(|s| all.get(s)) {
            flatten(child, all, &key, parents, out)?;
        } else if step["model"].is_string() {
            out.push((key, step))
        }
    }
    parents.pop();
    Ok(())
}
struct Period {
    days: f64,
    horizon: f64,
    factor: f64,
}
impl Period {
    fn project(
        &self,
        combo: &Value,
        all: &BTreeMap<&str, &Value>,
        traffic: &Traffic,
        quotas: &Quotas,
    ) -> Result<Value> {
        let total = &traffic.total;
        let ratio = |n: i64| {
            if total.requests > 0 {
                n as f64 / total.requests as f64
            } else {
                0.
            }
        };
        let pct = ratio(total.priced) * 100.;
        let confidence = if total.requests == 0 {
            "no_data"
        } else if total.requests >= 100 && pct >= 80. {
            "high"
        } else if total.requests >= 20 && pct >= 50. {
            "medium"
        } else {
            "low"
        };
        let mut steps = vec![];
        flatten(combo, all, "", &mut vec![], &mut steps)?;
        let empty = Usage::default();
        let mut targets = Vec::with_capacity(steps.len());
        for (key, step) in steps {
            let id = step["id"].as_str().unwrap();
            let provider = step["providerId"].as_str().unwrap_or("unknown");
            let usage = traffic
                .by_step
                .get(&key)
                .or_else(|| traffic.by_step.get(id))
                .unwrap_or(&empty);
            let quota = quotas.get(provider, &step["connectionId"], self.days, self.horizon);
            targets.push(json!({
                "executionKey":key,"stepId":id,"provider":provider,"model":step["model"],
                "connectionId":step["connectionId"],"label":step["label"],"trafficShare":round(ratio(usage.requests),4),
                "history":usage.history(),"forecast":usage.forecast(self.factor),"quota":quota
            }));
        }
        let (risk, coverage) = summarize(&targets);
        let mut notes = vec![];
        if total.requests == 0 {
            notes.push(
                "No historical combo traffic in the selected range; forecast is unavailable.",
            );
        } else if pct < 100. {
            notes.push(
                "Some target models have no pricing data; cost forecast may be underreported.",
            );
        }
        notes.push("Call logs do not include service tier; standard pricing is assumed.");
        let mut history = total.history();
        history["inputTokens"] = json!(total.input);
        history["outputTokens"] = json!(total.output);
        history["cacheReadTokens"] = json!(total.read);
        history["cacheCreationTokens"] = json!(total.created);
        history["reasoningTokens"] = json!(total.reasoning);
        history["avgDailyCostUsd"] = json!(round(total.cost / self.days, 6));
        Ok(json!({
            "comboId":combo["id"],"comboName":combo["name"],
            "strategy":combo["strategy"].as_str().filter(|v|!v.trim().is_empty()).unwrap_or("priority"),
            "confidence":confidence,"history":history,"forecast":total.forecast(self.factor),
            "quotaRisk":risk,"targets":targets,
            "dataQuality":{"pricingCoveragePct":round(pct,1),"quotaCoverage":coverage,"notes":notes}
        }))
    }
}
fn build(db: &Connection, q: &Params) -> Result<Response> {
    let query = |k: &str| q.get(k).map(String::as_str).filter(|s| !s.is_empty());
    let range = query("range").unwrap_or("7d");
    let horizon = query("horizon").unwrap_or("30d");
    let id = query("comboId");
    let Some(start) = duration(range) else {
        return Ok(reply(
            400,
            json!({"error":r#"Invalid option: expected one of "1h"|"24h"|"7d"|"30d""#}),
        ));
    };
    let Some(future) = duration(horizon).filter(|n| *n >= DAY) else {
        return Ok(reply(
            400,
            json!({"error":r#"Invalid option: expected one of "24h"|"7d"|"30d""#}),
        ));
    };
    const UUID: &str = "^[0-9a-f]{8}-[0-9a-f]{4}-[1-5][0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$";
    static VALID: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::RegexBuilder::new(UUID)
            .case_insensitive(true)
            .build()
            .unwrap()
    });
    if id.is_some_and(|s| !VALID.is_match(s)) {
        return Ok(reply(
            400,
            json!({"error":format!("Invalid string: must match pattern /{UUID}/i")}),
        ));
    }
    let now = Utc::now();
    let since = (now - TimeDelta::milliseconds(start)).to_rfc3339_opts(SecondsFormat::Millis, true);
    let period = Period {
        days: start as f64 / DAY as f64,
        horizon: future as f64 / DAY as f64,
        factor: future as f64 / start as f64,
    };
    let tx = db.unchecked_transaction()?;
    let source = rows(&tx)?;
    let all: BTreeMap<_, _> = source
        .iter()
        .filter_map(|c| Some((c["name"].as_str()?, c)))
        .collect();
    let selected = source
        .iter()
        .filter(|c| id.is_none_or(|id| c["id"] == id))
        .collect::<Vec<_>>();
    if id.is_some() && selected.is_empty() {
        return Ok(reply(404, json!({"error":"Combo not found"})));
    }
    let mut combos = Vec::new();
    if !selected.is_empty() {
        let only = if selected.len() == 1 {
            selected[0]["name"].as_str()
        } else {
            None
        };
        let usage = history(&tx, &since, only)?;
        let quota = Quotas::load(&tx, &since)?;
        let blank = Traffic::default();
        for combo in selected {
            let Some(name) = combo["name"].as_str().filter(|n| !n.is_empty()) else {
                continue;
            };
            combos.push(period.project(combo, &all, usage.get(name).unwrap_or(&blank), &quota)?)
        }
    }
    tx.commit()?;
    Ok(reply(
        200,
        json!({"timeRange":range,"horizon":horizon,"asOf":now.to_rfc3339_opts(SecondsFormat::Millis,true),"method":"linear_history","combos":combos}),
    ))
}
pub(super) async fn handle(State(app): State<App>, Query(q): Query<Params>) -> Response {
    if app.server.is_none() {
        return unsupported();
    }
    app.store
        .run(move |db| build(db, &q))
        .await
        .unwrap_or_else(|_| reply(500, json!({"error":"Failed to build combo forecast"})))
}
