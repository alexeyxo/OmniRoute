use super::*;
use builder::CATALOG;
const KEYS: [&str; 16] = [
    "quota",
    "health",
    "costInv",
    "latencyInv",
    "taskFit",
    "stability",
    "tierPriority",
    "tierAffinity",
    "specificityMatch",
    "contextAffinity",
    "cacheAffinity",
    "sessionAvailability",
    "resetWindowAffinity",
    "connectionDensity",
    "quality",
    "reliability",
];
fn weights(c: &Value, warnings: &mut Vec<&str>) -> (Value, &'static str, Value) {
    let config = [&c["autoConfig"], &c["config"]["auto"], &c["config"]]
        .into_iter()
        .find(|x| x.is_object())
        .unwrap_or(&Value::Null);
    let packs = &CATALOG["auto"]["weights"];
    let pack = strval(&config["modePack"]);
    if pack != "default" && packs[pack].is_object() {
        return (packs[pack].clone(), "mode_pack", json!(pack));
    }
    let defaults = packs["default"].clone();
    if let Some(obj) = config["weights"].as_object() {
        let sum = obj.values().map(num).sum::<f64>();
        if (sum - 1.).abs() < 0.01 {
            return (config["weights"].clone(), "explicit", Value::Null);
        }
        let values = KEYS.map(|k| num(&config["weights"][k]).max(0.));
        let sum = values.iter().sum::<f64>();
        let mut out = defaults;
        if sum > 0. {
            for (key, v) in KEYS.iter().zip(values) {
                out[*key] = json!(v / sum)
            }
        }
        return (out, "explicit", Value::Null);
    }
    if !pack.is_empty() {
        warnings
            .push("Configured auto weights are invalid or unavailable; default weights were used.")
    }
    (defaults, "default", Value::Null)
}

fn matches(model: &str, pattern: &str) -> bool {
    let boundary = |c: char| matches!(c, '-' | '.' | '/');
    model.match_indices(pattern).any(|(i, _)| {
        model[..i].chars().next_back().is_none_or(boundary)
            && model[i + pattern.len()..]
                .chars()
                .next()
                .is_none_or(boundary)
    })
}

fn fitness(db: &Connection, model: &str, task: &str) -> Result<f64> {
    let model = model.to_lowercase();
    let task = task.to_lowercase();
    if let Some(score) = crate::intelligence::task_score(db, &model, &task)? {
        return Ok(score);
    }
    let tables = &CATALOG["fitness"];
    let table = tables.get(&task).unwrap_or(&tables["default"]);
    if let Some((_, score)) = table
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(pat, _)| matches(&model, pat))
        .max_by_key(|(pat, _)| pat.len())
    {
        return Ok(num(score));
    }
    Ok(0.5
        + items(&CATALOG["boosts"])
            .iter()
            .filter(|v| v["taskType"] == task && matches(&model, strval(&v["pattern"])))
            .map(|v| num(&v["boost"]))
            .sum::<f64>())
}

fn bootstrap(model: &str, median: f64) -> f64 {
    match model.to_lowercase().as_str() {
        "grok-4-fast-non-reasoning" => 1143.,
        "grok-4-1-fast-non-reasoning" => 1244.,
        "gemini-2.5-flash" => 1238.,
        "kimi-k2.5" => 1646.,
        "gpt-4o-mini" => 2764.,
        "claude-sonnet-4.6" => 4000.,
        "claude-opus-4.6" => 6000.,
        "deepseek-chat" => 2000.,
        _ => median,
    }
}

struct Candidate<'a> {
    t: &'a Value,
    f: &'a Value,
    resilience: Value,
    live: bool,
    quota: Option<f64>,
    cost: Option<f64>,
    latency: f64,
    deviation: f64,
    reliability: f64,
    tier: f64,
    density: f64,
    reset: f64,
    fit: f64,
    penalty: f64,
}

impl Candidate<'_> {
    fn note(&self, k: &str) -> (&'static str, &'static str) {
        if self.live {
            let note = match k {
                "quota" => "Current credential-level quota from live candidate evaluation.",
                "costInv" => "Current model pricing from live candidate evaluation.",
                "latencyInv" => "Current credential-level latency from live candidate evaluation.",
                "stability" => "Current credential-level stability from live candidate evaluation.",
                "contextAffinity" => "Live candidate affinity evaluated without a preview session.",
                "cacheAffinity" => "Prompt-cache affinity from live candidate evaluation.",
                _ => self.description(k).1,
            };
            return ("runtime", note);
        }
        self.description(k)
    }
    fn description(&self, k: &str) -> (&'static str, &'static str) {
        match k {
            "quota" if self.t["quotaRemainingPct"].is_number() => (
                "combo_health",
                "Current target quota from combo health snapshots.",
            ),
            "quota" if self.quota.is_some() => (
                "combo_forecast",
                "Projected quota fallback from combo forecast.",
            ),
            "quota" => (
                "default",
                "No target quota signal; optimistic default used.",
            ),
            "costInv" if self.cost.is_some() => (
                "combo_forecast",
                "Cost per 1M tokens derived from combo forecast.",
            ),
            "costInv" => (
                "default",
                "No forecast token/cost signal; neutral cost default used.",
            ),
            "latencyInv" if num(&self.t["avgLatencyMs"]) > 0. => (
                "combo_health",
                "Latency from target health history/runtime metrics.",
            ),
            "latencyInv" => ("default", "No latency signal; 1500ms default used."),
            "stability" if num(&self.t["requests"]) > 0. => (
                "combo_health",
                "Stability proxy derived from success rate and latency.",
            ),
            "stability" => (
                "default",
                "No target request history; neutral stability default used.",
            ),
            "health" => (
                "runtime",
                "Provider circuit breaker state at inspection time.",
            ),
            "taskFit" => ("default", "Static model/task fitness heuristic."),
            "tierPriority" => (
                "default",
                "Account tier not available in combo health; standard tier assumed.",
            ),
            "contextAffinity" => (
                "default",
                "Read-only inspector is not session-bound; neutral affinity used.",
            ),
            "resetWindowAffinity" if !self.f.is_null() => (
                "combo_forecast",
                "Reset-window affinity proxied from forecast quota risk.",
            ),
            "resetWindowAffinity" => (
                "default",
                "No forecast risk for this target; neutral reset affinity used.",
            ),
            _ => ("default", ""),
        }
    }
    fn render(&self, w: &Value, max: [f64; 3], fallback: f64, issues: &[Value]) -> (f64, Value) {
        let health = match strval(&self.resilience["provider"]["circuitBreakerState"]) {
            "OPEN" => 0.,
            "HALF_OPEN" => 0.5,
            _ => 1.,
        };
        let values = [
            self.quota.unwrap_or(100.) / 100.,
            health,
            1. - self.cost.unwrap_or(fallback) / max[0],
            1. - self.latency / max[1],
            self.fit,
            1. - self.deviation / max[2],
            self.tier,
            0.5,
            0.5,
            0.5,
            0.,
            1.,
            self.reset,
            self.density,
            0.5,
            self.reliability,
        ];
        let mut score = 0.;
        let mut factors = vec![];
        for (k, value) in KEYS.into_iter().zip(values) {
            let value = value.clamp(0., 1.);
            let weight = num(&w[k]);
            let contribution = weight * value;
            score += contribution;
            let (source, note) = self.note(k);
            let mut factor = json!({
                "key": k,
                "value": round(value,4),
                "weight": round(weight,4),
                "contribution": round(contribution,4),
                "source": source
            });
            if !note.is_empty() {
                factor["note"] = json!(note)
            }
            factors.push(factor);
        }
        if KEYS[..7].iter().any(|k| w[*k].is_null()) {
            score = 0.
        }
        score = score.clamp(0., 1.) * self.penalty;
        factors.sort_by(|a, b| {
            num(&b["contribution"])
                .abs()
                .total_cmp(&num(&a["contribution"]).abs())
        });
        let t = self.t;
        let count = issues
            .iter()
            .filter(|i| i["target"]["executionKey"] == t["executionKey"])
            .count();
        let v = json!({
            "executionKey": t["executionKey"],
            "stepId": t["stepId"],
            "provider": t["provider"],
            "model": t["model"],
            "connectionId": t["connectionId"],
            "label": t["label"],
            "score": round(score,4),
            "factors": factors,
            "signals": {
                "quotaRemainingPct": if self.live{json!(self.quota)}else{t["quotaRemainingPct"].clone()},
                "projectedQuotaRemainingPct": self.f["quota"]["projectedRemainingPct"],
                "successRate": (num(&t["requests"])>0.).then_some(&t["successRate"]),
                "avgLatencyMs": (num(&t["avgLatencyMs"])>0.).then_some(&t["avgLatencyMs"]),
                "forecastRisk": self.f["quota"]["risk"],
                "autopilotIssueCount": count,
                "resilience": self.resilience
            }
        });
        (score, v)
    }
}

fn median(mut prices: Vec<f64>) -> f64 {
    if prices.is_empty() {
        return 1.;
    }
    prices.sort_by(f64::total_cmp);
    (prices[prices.len() / 2] + prices[(prices.len() - 1) / 2]) / 2.
}
// Auto routing scores each permitted account independently. Keep the original
// key if there is no matching account, as the runtime does for a cold pool.
fn expand(
    s: &Snapshot,
    config: &Value,
    targets: &[Value],
    inv: &availability::Inventory,
) -> Result<Vec<Value>> {
    let mut steps = vec![];
    forecast::flatten(config, &s.all, "", &mut vec![], &mut steps)?;
    let mut out = vec![];
    for (t, (_, step)) in targets.iter().zip(steps) {
        let before = out.len();
        let allowed = &step["allowedConnectionIds"];
        if t["connectionId"].is_null() {
            for account in inv.accounts.iter().filter(|a| {
                a["provider"] == t["provider"]
                    && (!allowed.is_array() || items(allowed).contains(&a["id"]))
            }) {
                let mut resolved = t.clone();
                resolved["connectionId"] = account["id"].clone();
                resolved["executionKey"] = json!(format!(
                    "{}@{}",
                    strval(&t["executionKey"]),
                    strval(&account["id"])
                ));
                out.push(resolved);
            }
        }
        if out.len() == before {
            out.push(t.clone())
        }
    }
    Ok(out)
}

pub(super) fn report(
    s: &Snapshot,
    inv: &availability::Inventory,
    health: &Value,
    forecast: &Value,
    autopilot: &Value,
    task: &str,
) -> Result<Value> {
    let stats = if items(&health["combos"])
        .iter()
        .any(|c| c["strategy"] == "auto")
    {
        crate::reports::combo_latency(s.db)?
    } else {
        Value::Null
    };
    let mut latencies = items(&stats["entries"])
        .iter()
        .map(|x| num(&x["p95LatencyMs"]))
        .filter(|v| *v > 0.)
        .collect::<Vec<_>>();
    latencies.sort_by(f64::total_cmp);
    let cold = latencies
        .get(latencies.len().saturating_sub(1) / 2)
        .copied()
        .unwrap_or(1500.);
    let history = items(&stats["entries"])
        .iter()
        .filter(|x| num(&x["totalRequests"]) >= 10.)
        .map(|x| (strval(&x["key"]), x))
        .collect::<BTreeMap<_, _>>();
    let prices = pricing::Catalog::load(s.db)?;
    let models = builder::Models::with_inventory(s.db, BTreeMap::new())?;
    let mut combos = vec![];
    for c in items(&health["combos"]) {
        let config = s.all[strval(&c["comboName"])];
        let mut warnings = vec![];
        let (weights, source, pack) = weights(config, &mut warnings);
        let live = c["strategy"] == "auto";
        if !live {
            warnings.push("Combo strategy is not auto; this is an explanatory recompute, not the runtime strategy.")
        }
        if items(&c["targetHealth"]).is_empty() {
            warnings.push("Combo has no inspectable execution targets.")
        }
        let mut projections = BTreeMap::new();
        for f in items(&found(forecast, c)["targets"]) {
            for k in ["executionKey", "stepId"] {
                projections.insert(strval(&f[k]), f);
            }
        }
        let issues = items(&found(autopilot, c)["issues"]);
        let mut pool = vec![];
        let mut costs = BTreeMap::new();
        let expanded;
        let targets = items(&c["targetHealth"]);
        let targets = if live {
            expanded = expand(s, config, targets, inv)?;
            &expanded[..]
        } else {
            targets
        };
        for t in targets {
            let p = strval(&t["provider"]);
            let model = strval(&t["model"]);
            let raw = model.split_once('/').map_or(model, |(_, id)| id);
            if live
                && (models.hidden(p, raw, "chat")
                    || crate::intelligence::retired(&raw.to_lowercase()))
            {
                continue;
            }
            let f = projections
                .get(strval(&t["executionKey"]))
                .or_else(|| projections.get(strval(&t["stepId"])))
                .copied()
                .unwrap_or(&Value::Null);
            let resilience = inv.inspect(s, t);
            let tokens = num(&f["forecast"]["projectedTokens"]);
            let mut latency = num(&t["avgLatencyMs"]);
            if latency <= 0. {
                latency = 1500.
            }
            let reliability = if num(&t["requests"]) > 0. {
                num(&t["successRate"]) / 100.
            } else {
                0.9
            };
            let mut candidate = Candidate {
                t,
                f,
                resilience,
                live,
                quota: t["quotaRemainingPct"]
                    .as_f64()
                    .or_else(|| f["quota"]["projectedRemainingPct"].as_f64()),
                cost: (tokens > 0.).then(|| num(&f["forecast"]["projectedCostUsd"]) / tokens * 1e6),
                latency,
                deviation: latency * (1. - reliability) + 10.,
                reliability,
                tier: 0.33 * 0.8,
                density: 0.,
                reset: match strval(&f["quota"]["risk"]) {
                    "low" => 0.8,
                    "high" => 0.2,
                    "critical" => 0.,
                    _ => 0.5,
                },
                fit: fitness(s.db, if live { raw } else { model }, task)?,
                penalty: 1.,
            };
            if live {
                let account = inv
                    .accounts
                    .iter()
                    .find(|a| a["id"] == t["connectionId"])
                    .unwrap_or(&Value::Null);
                let data = &account["providerSpecificData"];
                let tier = match strval(&data["accountTier"]).to_lowercase().as_str() {
                    "ultra" => 1.,
                    "pro" => 0.67,
                    "free" => 0.,
                    _ => 0.33,
                };
                let interval = data["quotaResetIntervalSecs"]
                    .as_f64()
                    .filter(|v| *v > 0.)
                    .unwrap_or(86400.);
                candidate.tier = tier * 0.8 + (1. - interval / 2592000.).max(0.) * 0.2;
                candidate.density =
                    (inv.accounts.iter().filter(|a| a["provider"] == p).count() as f64 - 1.) / 10.;
                candidate.cost = prices
                    .provider(p)
                    .and_then(|map| pricing::model(map, raw))
                    .and_then(|row| {
                        let input = row["input"].as_f64().filter(|v| *v >= 0.)?;
                        Some(
                            input * 0.6
                                + row["output"].as_f64().filter(|v| *v >= 0.).unwrap_or(input)
                                    * 0.4,
                        )
                    });
                if let Some(price) = candidate.cost {
                    costs.insert((p, raw), price);
                }
                candidate.quota = Some(100.);
                candidate.reset = 0.5;
                let metric = history
                    .get(format!("{p}/{raw}").as_str())
                    .copied()
                    .unwrap_or(&Value::Null);
                candidate.latency = metric["p95LatencyMs"]
                    .as_f64()
                    .filter(|v| *v > 0.)
                    .unwrap_or_else(|| bootstrap(raw, cold));
                candidate.deviation = metric["latencyStdDev"]
                    .as_f64()
                    .filter(|v| *v > 0.)
                    .unwrap_or(candidate.latency * 0.1)
                    .max(10.);
                candidate.reliability = metric["successRate"].as_f64().unwrap_or(0.95);
                let status = strval(&account["testStatus"]).trim().to_lowercase();
                let cooldown = DateTime::parse_from_rfc3339(strval(&account["rateLimitedUntil"]))
                    .is_ok_and(|until| until > s.now);
                if matches!(
                    status.as_str(),
                    "banned" | "expired" | "credits_exhausted" | "rate_limited" | "deactivated"
                ) || (status == "unavailable" && cooldown)
                {
                    candidate.penalty = std::env::var("STATUS_SOFT_DEPRIORITIZE_FACTOR")
                        .ok()
                        .and_then(|v| v.parse::<f64>().ok())
                        .filter(|n| (0.0..=1.0).contains(n))
                        .unwrap_or(0.5)
                }
            }
            pool.push(candidate)
        }
        let fallback = median(costs.into_values().collect());
        let mut max = [0.001_f64, 1., 0.001];
        for x in &pool {
            max[0] = max[0].max(x.cost.unwrap_or(fallback));
            max[1] = max[1].max(x.latency);
            max[2] = max[2].max(x.deviation)
        }
        let mut ranked = pool
            .iter()
            .map(|x| x.render(&weights, max, fallback, issues))
            .collect::<Vec<_>>();
        ranked.sort_by(|a, b| b.0.total_cmp(&a.0));
        let targets = ranked
            .into_iter()
            .enumerate()
            .map(|(i, (_, mut t))| {
                t["rank"] = json!(i + 1);
                t
            })
            .collect::<Vec<_>>();
        combos.push(json!({
            "comboId": c["comboId"],
            "comboName": c["comboName"],
            "strategy": c["strategy"],
            "taskType": task,
            "weights": weights,
            "weightSource": source,
            "modePack": pack,
            "selectedExecutionKey": targets.first().map(|t|&t["executionKey"]),
            "targets": targets,
            "warnings": warnings
        }));
    }
    Ok(json!({
        "timeRange": s.range,
        "horizon": s.horizon,
        "asOf": s.stamp(),
        "method": "read_only_recompute",
        "combos": combos
    }))
}
