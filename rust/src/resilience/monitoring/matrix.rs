use super::*;
type QueryMap = BTreeMap<String, String>;
fn rate(n: u64, ok: u64) -> Option<u64> {
    (n > 0).then(|| (ok as f64 / n as f64 * 100.0).round() as u64)
}
fn num(v: &Value) -> u64 {
    v.as_u64().unwrap_or(0)
}
fn flag(q: &QueryMap, k: &str, default: bool) -> Option<bool> {
    match q.get(k).map(String::as_str) {
        None => Some(default),
        Some("1" | "true") => Some(true),
        Some("0" | "false") => Some(false),
        _ => None,
    }
}
struct Options {
    range: String,
    hours: i64,
    filter: Option<String>,
    healthy: bool,
    idle: bool,
}
impl Options {
    fn parse(q: QueryMap) -> Option<Self> {
        let range = q.get("range").map_or("24h", String::as_str);
        let hours = match range {
            "1h" => 1,
            "24h" => 24,
            "7d" => 168,
            "30d" => 720,
            _ => return None,
        };
        let filter = q.get("provider").map(|s| canonical(s.trim()).to_owned());
        if filter.as_deref() == Some("") {
            return None;
        }
        Some(Self {
            range: range.into(),
            hours,
            filter,
            healthy: flag(&q, "includeHealthy", true)?,
            idle: flag(&q, "includeIdleModels", false)?,
        })
    }
}
pub(super) fn synced(db: &Connection, p: &str) -> Result<BTreeMap<String, Vec<String>>> {
    let mut out = BTreeMap::new();
    let prefix = format!("{p}:");
    let mut stmt=db.prepare_cached("SELECT key,value FROM key_value WHERE namespace='syncedAvailableModels' AND key>=? AND key<?")?;
    for row in stmt.query_map(params![prefix, format!("{p};")], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
    })? {
        let (key, raw) = row?;
        if let Ok(Value::Array(models)) = serde_json::from_str(&raw) {
            let mut seen = BTreeSet::new();
            out.insert(
                key[prefix.len()..].into(),
                models
                    .iter()
                    .filter(|m| m.is_object() && m["virtualModel"] != "antigravity-client-effort")
                    .filter_map(|m| {
                        ["id", "name", "model"]
                            .into_iter()
                            .find_map(|k| text(&m[k]))
                    })
                    .filter(|id| seen.insert(*id))
                    .map(str::to_owned)
                    .collect(),
            );
        }
    }
    Ok(out)
}
#[derive(Default)]
struct Model<'a> {
    log: Option<&'a Value>,
    lock: Option<&'a Value>,
}
impl Model<'_> {
    fn value(&self, name: &str) -> Value {
        let stat = self.log.unwrap_or(&Value::Null);
        let lock = self.lock.unwrap_or(&Value::Null);
        let n = num(&stat["requests"]);
        let ok = num(&stat["successes"]);
        let success = rate(n, ok);
        let state = if self.lock.is_some() {
            "locked"
        } else if n == 0 {
            "idle"
        } else if stat["lastStatus"]
            .as_i64()
            .is_some_and(|v| !(200..400).contains(&v))
        {
            "error"
        } else if success.is_some_and(|s| s < 95) {
            "degraded"
        } else {
            "healthy"
        };
        json!({"model":name,"status":state,"isLockedOut":self.lock.is_some(),"lockoutReason":text(&lock["reason"]),
            "lockoutRemainingMs":num(&lock["remainingMs"]),"requests":n,"successes":ok,"successRate":success,
            "avgLatencyMs":stat["avgLatencyMs"],"lastStatus":stat["lastStatus"],"lastErrorStatus":stat["lastErrorStatus"],
            "lastRequestAt":stat["lastRequestAt"],"lastErrorAt":stat["lastErrorAt"]})
    }
}
#[derive(Default)]
struct Account<'a> {
    row: Option<&'a Value>,
    models: BTreeMap<String, Model<'a>>,
}
impl Account<'_> {
    fn value(self, id: &str, now: i64, idle: bool) -> Value {
        let r = self.row.unwrap_or(&Value::Null);
        let size = self.models.len();
        let models: Vec<_> = self
            .models
            .into_iter()
            .filter(|(_, m)| idle || m.lock.is_some() || m.log.is_some())
            .map(|(name, m)| m.value(&name))
            .collect();
        let issues = models
            .iter()
            .filter(|m| matches!(m["status"].as_str(), Some("locked" | "error")))
            .count();
        let cooldown = remaining(r, now);
        let state = if !active(r) || terminal(r) {
            "down"
        } else if cooldown > 0 || issues > 0 {
            "degraded"
        } else {
            "healthy"
        };
        let name = if self.row.is_some() {
            label(r)
        } else if id.is_empty() {
            "Unattributed traffic".into()
        } else {
            id.into()
        };
        json!({"connectionId":(!id.is_empty()).then_some(id),"label":name,"isSynthetic":self.row.is_none(),"isActive":active(r),
            "state":state,"testStatus":text(&r["testStatus"]),"rateLimitedUntil":text(&r["rateLimitedUntil"]),"cooldownRemainingMs":cooldown,
            "lastErrorType":text(&r["lastErrorType"]),"errorCode":text(&r["errorCode"]),"backoffLevel":num(&r["backoffLevel"]),
            "modelCount":size,"omittedIdleModelCount":size-models.len(),"issueCount":issues+usize::from(state!="healthy"),"models":models})
    }
}
fn provider(
    db: &Connection,
    name: &str,
    p: &Provider,
    logs: &[&Value],
    now: i64,
    idle: bool,
) -> Result<Value> {
    let mut groups = BTreeMap::<String, Account>::new();
    let mut catalog = synced(db, name)?;
    for row in &p.connections {
        let Some(id) = text(&row["id"]) else {
            continue;
        };
        let account = groups.entry(id.into()).or_default();
        account.row = Some(row);
        for m in catalog
            .remove(id)
            .into_iter()
            .flatten()
            .chain(text(&row["defaultModel"]).map(str::to_owned))
        {
            account.models.entry(m).or_default();
        }
    }
    for log in logs {
        let id = text(&log["accountId"]).unwrap_or_default();
        let model = text(&log["model"]).unwrap_or("unknown");
        groups
            .entry(id.into())
            .or_default()
            .models
            .entry(model.into())
            .or_default()
            .log = Some(log);
    }
    for lock in &p.locks {
        let id = text(&lock["connectionId"]).unwrap_or_default();
        if let Some(m) = text(&lock["model"]) {
            groups
                .entry(id.into())
                .or_default()
                .models
                .entry(m.into())
                .or_default()
                .lock = Some(lock);
        }
    }
    let accounts: Vec<_> = groups
        .into_iter()
        .map(|(id, a)| a.value(&id, now, idle))
        .collect();
    let down = accounts.iter().filter(|v| v["state"] == "down").count();
    let b = &p.breaker;
    let breaker=(!b.is_null()).then(||json!({"state":b["state"],"failureCount":b["failureCount"],"retryAfterMs":b["retryAfterMs"],"lastFailureTime":b["lastFailureTime"]}));
    let state = if b["state"] == "OPEN" {
        "down"
    } else if b["state"] == "HALF_OPEN" {
        "degraded"
    } else if down > 0 && down == accounts.len() {
        "down"
    } else if accounts.iter().any(|v| v["state"] != "healthy") {
        "degraded"
    } else {
        "healthy"
    };
    let n = p.connections.len();
    let enabled = p.connections.iter().filter(|r| active(r)).count();
    let cooling = p
        .connections
        .iter()
        .filter(|r| remaining(r, now) > 0)
        .count();
    let failed = p.connections.iter().filter(|r| terminal(r)).count();
    let ratio = |count: usize| count as f64 / n.max(1) as f64;
    let penalty = match b["state"].as_str() {
        Some("OPEN") => 0.4,
        Some("HALF_OPEN") => 0.2,
        _ => 0.0,
    } + ratio(cooling) * 0.2
        + ratio(failed) * 0.25
        + (p.locks.len() as f64 * 0.05).min(0.2)
        + (down as f64 * 0.05).min(0.15);
    let score = format!("{:.2}", (1.0 - penalty).clamp(0., 1.)).parse::<f64>()?;
    let sum = |key: &str| logs.iter().map(|s| num(&s[key])).sum::<u64>();
    let requests = sum("requests");
    let weighted = logs
        .iter()
        .map(|s| num(&s["avgLatencyMs"]) * num(&s["requests"]))
        .sum::<u64>();
    let latency = (requests > 0).then(|| (weighted as f64 / requests as f64).round() as u64);
    let latest = |key: &str| {
        logs.iter()
            .filter_map(|s| text(&s[key]))
            .max_by_key(|s| DateTime::parse_from_rfc3339(s).ok())
    };
    let issues =
        accounts.iter().map(|a| num(&a["issueCount"])).sum::<u64>() + u64::from(state != "healthy");
    Ok(
        json!({"provider":name,"state":state,"score":score,"circuitBreaker":breaker,
        "connections":{"total":n,"active":enabled,"cooldown":cooling,"inactive":n-enabled,"terminal":failed},
        "modelLockoutCount":p.locks.len(),"requests":requests,"successRate":rate(requests,sum("successes")),"avgLatencyMs":latency,
        "lastRequestAt":latest("lastRequestAt"),"lastErrorAt":latest("lastErrorAt"),"issueCount":issues,"accounts":accounts}),
    )
}
// A provider-specific query includes a pool probe even when there are no
// web-session workers. Do not count ordinary OAuth connections as workers.
fn web_pools(filter: Option<&str>, sources: &Providers) -> Value {
    let mut pools = Vec::new();
    if let Some(p) = filter {
        let b = &sources[p].breaker;
        let breaker = (!b.is_null()).then(|| {
            json!({"state":b["state"],"inCooldown":false,"cooldownRemainingMs":null,
            "failureCount":b["failureCount"],"lastFailureAt":b["lastFailureTime"]})
        });
        pools.push(json!({"provider":p,"pool":null,"health":"healthy","breaker":breaker,"sessions":[],"issues":[]}));
    }
    json!({"totalPools":pools.len(),"healthyPools":pools.len(),"degradedPools":0,"downPools":0,"pools":pools})
}
mod history;
pub(crate) use history::History;

fn build(db: &Connection, opts: Options, locks: Value, history: &History) -> Result<(Value, bool)> {
    let tx = db.unchecked_transaction()?;
    let now = Utc::now().timestamp_millis();
    let filter = opts.filter.as_deref();
    let mut inputs = sources(&tx, &locks, filter, now, false)?;
    let (snapshot, stale) = history.get(&tx, opts.hours, now)?;
    let mut by_provider = BTreeMap::<&str, Vec<&Value>>::new();
    for row in &snapshot.logs {
        let p = canonical(text(&row["provider"]).unwrap_or("unknown"));
        if filter.is_none_or(|id| id == p) {
            inputs.entry(p.to_owned()).or_default();
            by_provider.entry(p).or_default().push(row);
        }
    }
    let mut providers = vec![];
    for (id, p) in &inputs {
        let stats = by_provider.get(id.as_str()).map_or(&[][..], Vec::as_slice);
        let entry = provider(&tx, id, p, stats, now, opts.idle)?;
        if opts.healthy || entry["state"] != "healthy" || num(&entry["issueCount"]) > 0 {
            providers.push(entry);
        }
    }
    tx.commit()?;
    let count = |state: &str| providers.iter().filter(|p| p["state"] == state).count();
    let models = providers
        .iter()
        .flat_map(|p| p["accounts"].as_array().into_iter().flatten())
        .map(|a| num(&a["modelCount"]))
        .sum::<u64>();
    let summary = json!({"providerCount":providers.len(),"connectionCount":providers.iter().map(|p|num(&p["connections"]["total"])).sum::<u64>(),
        "modelCount":models,"issueCount":providers.iter().map(|p|num(&p["issueCount"])).sum::<u64>(),
        "healthyCount":count("healthy"),"degradedCount":count("degraded"),"downCount":count("down")});
    Ok((
        json!({"checkedAt":iso(now),"range":opts.range,"cutoff":snapshot.cutoff,
        "summary":summary,"providers":providers,"webSessionPools":web_pools(filter,&inputs)}),
        stale,
    ))
}
pub(crate) async fn handle(State(app): State<App>, Query(q): Query<QueryMap>) -> Response {
    let Some(opts) = Options::parse(q) else {
        return cooldowns::bad("Invalid provider health matrix query");
    };
    let locks = app.server.as_ref().unwrap().model_locks.lock().await.list();
    let history = app.server.as_ref().unwrap().health_history.clone();
    let hours = opts.hours;
    match app
        .store
        .run(move |db| build(db, opts, locks, &history))
        .await
    {
        Ok((report, stale)) => {
            if stale {
                tokio::spawn(async move {
                    let history = app.server.as_ref().unwrap().health_history.clone();
                    if let Err(e) = app.store.run(move |db| history.refresh(db, hours)).await {
                        eprintln!("Provider health history refresh failed: {e}");
                    }
                });
            }
            Json(report).into_response()
        }
        Err(e) => {
            eprintln!("Provider health matrix failed: {e}");
            (StatusCode::INTERNAL_SERVER_ERROR,Json(json!({"error":{"message":"Failed to build provider health matrix","type":"server_error","code":"internal_server_error"}}))).into_response()
        }
    }
}
