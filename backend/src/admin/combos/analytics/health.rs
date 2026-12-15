use super::*;
use forecast::Window;

fn quota<'a>(provider: &str, windows: impl Iterator<Item = &'a Window>) -> Value {
    let (mut first, mut last, mut count, mut exhausted, mut known) = (0., 0., 0., false, false);
    for w in windows {
        if !w.reported {
            continue;
        }
        known = true;
        exhausted |= w.exhausted;
        if let (Some(a), Some(b)) = (w.first, w.last) {
            first += a;
            last += b;
            count += 1.;
        }
    }
    let delta = if count > 0. {
        last / count - first / count
    } else {
        0.
    };
    json!({
        "provider": provider,
        "remainingPct": (count>0.).then(||round(last/count,2)),
        "isExhausted": exhausted,
        "trend": if delta>=5.{"improving"}else if delta<= -5.{"declining"}else{"stable"},
        "dropReason": (!known).then_some("no-snapshot")
    })
}

fn distribution(db: &Connection, name: &str, since: &str, models: &[&str]) -> Result<Value> {
    let mut data = Vec::new();
    let mut index = BTreeMap::new();
    for &m in models {
        if !index.contains_key(m) {
            index.insert(m.to_owned(), data.len());
            data.push((m.to_owned(), 0., 0.));
        }
    }
    let mut stmt=db.prepare("SELECT model,count(*),sum(coalesce(tokens_in,0)+coalesce(tokens_out,0))
FROM call_logs WHERE combo_name=? AND timestamp>=? AND (request_type IS NULL OR request_type<>'upstream_http_attempt') GROUP BY model")?;
    let mut rows = stmt.query([name, since])?;
    while let Some(r) = rows.next()? {
        let m = r
            .get::<_, Option<String>>(0)?
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "unknown".into());
        let pos = *index.entry(m.clone()).or_insert_with(|| {
            data.push((m, 0., 0.));
            data.len() - 1
        });
        data[pos].1 = r.get::<_, f64>(1)?;
        data[pos].2 = r.get::<_, f64>(2)?;
    }
    let mut counts: Vec<_> = data.iter().map(|x| x.1).collect();
    counts.sort_by(f64::total_cmp);
    let n = counts.len() as f64;
    let requests = counts.iter().sum::<f64>();
    let tokens = data.iter().map(|x| x.2).sum::<f64>();
    let weighted = counts
        .iter()
        .enumerate()
        .map(|(i, x)| (i + 1) as f64 * x)
        .sum::<f64>();
    let gini = if requests > 0. {
        2. * weighted / (n * requests) - (n + 1.) / n
    } else {
        0.
    };
    let share = |x: f64, sum: f64| if sum > 0. { round(x / sum, 4) } else { 0. };
    let dist=data.iter().map(|(m,r,t)|json!({"model":m,"requestShare":share(*r,requests),"tokenShare":share(*t,tokens)})).collect::<Vec<_>>();
    Ok(json!({"modelDistribution":dist,"giniCoefficient":round(gini,4)}))
}

#[derive(Default)]
struct Metrics {
    performance: Value,
    steps: BTreeMap<String, Value>,
    executions: BTreeMap<String, Value>,
}

fn history(db: &Connection, name: &str, since: &str) -> Result<Metrics> {
    let mut out = Metrics::default();
    let mut stmt=db.prepare("WITH logs AS (
SELECT id,status,duration,timestamp,combo_execution_key,combo_step_id FROM call_logs
WHERE combo_name=? AND timestamp>=? AND (request_type IS NULL OR request_type<>'upstream_http_attempt')),
scopes AS (
SELECT 0 scope,'' k,* FROM logs UNION ALL
SELECT 1,combo_step_id,* FROM logs WHERE combo_step_id<>'' UNION ALL
SELECT 2,combo_execution_key,* FROM logs WHERE combo_execution_key<>''),
ranked AS (SELECT *,row_number() OVER(PARTITION BY scope,k ORDER BY timestamp DESC,id DESC) rn FROM scopes)
SELECT scope,k,count(*),sum(CASE WHEN status>=200 AND status<400 THEN 1 ELSE 0 END),
coalesce(avg(duration),0),max(CASE WHEN rn=1 THEN status END),max(timestamp) FROM ranked GROUP BY scope,k")?;
    let mut rows = stmt.query([name, since])?;
    out.performance = json!({"avgLatencyMs":0,"successRate":0,"totalRequests":0});
    while let Some(r) = rows.next()? {
        let scope: i32 = r.get(0)?;
        let n: i64 = r.get(2)?;
        let rate = r.get::<_, f64>(3)? / n as f64;
        let latency: f64 = r.get(4)?;
        if scope == 0 {
            out.performance = json!({"avgLatencyMs":round(latency,2),"successRate":round(rate,4),"totalRequests":n});
            continue;
        }
        let code = r.get::<_, Option<i64>>(5)?.unwrap_or_default();
        let target = json!({
            "requests": n,
            "successRate": (rate*100.).round(),
            "avgLatencyMs": latency.round(),
            "lastStatus": (code>0).then_some(if code<400{"ok"}else{"error"
        }),"lastUsedAt":r.get::<_,Option<String>>(6)?});
        let map = if scope == 1 {
            &mut out.steps
        } else {
            &mut out.executions
        };
        map.insert(r.get::<_, String>(1)?.trim().to_owned(), target);
    }
    Ok(out)
}

pub(super) fn report(s: &Snapshot, inv: &availability::Inventory) -> Result<Value> {
    let mut combos = vec![];
    let mut grouped: BTreeMap<&str, Vec<&Window>> = BTreeMap::new();
    for ((provider, _), w) in &s.quotas.connections {
        grouped.entry(provider).or_default().push(w);
    }
    let mut cached = BTreeMap::new();
    for combo in &s.selected {
        let name = strval(&combo["name"]);
        if name.is_empty() || strval(&combo["id"]).is_empty() {
            continue;
        }
        let metrics = history(s.db, name, &s.since)?;
        let mut targets = vec![];
        let mut providers = vec![];
        let mut models = vec![];
        let mut steps = vec![];
        forecast::flatten(combo, &s.all, "", &mut vec![], &mut steps)?;
        for (key, step) in steps {
            let p = step["providerId"].as_str().unwrap_or("unknown");
            let id = strval(&step["id"]);
            let conn = step["connectionId"].as_str();
            let model = strval(&step["model"]);
            models.push(model);
            let summary = cached
                .entry(p)
                .or_insert_with(|| quota(p, grouped.get(p).into_iter().flatten().copied()));
            if !providers.contains(summary) {
                providers.push(summary.clone());
            }
            let window = conn
                .and_then(|c| s.quotas.connections.get(&(p.to_owned(), c.to_owned())))
                .filter(|w| w.reported);
            let (scope, q) = if let Some(w) = window {
                ("connection", quota(p, std::iter::once(w)))
            } else if s.quotas.providers.contains_key(p) {
                ("provider", summary.clone())
            } else {
                ("none", Value::Null)
            };
            let m = if let Some(c) = conn {
                metrics.executions.get(&format!("{id}@{c}"))
            } else {
                metrics.steps.get(id)
            }
            .or_else(|| metrics.executions.get(&key))
            .unwrap_or(&Value::Null);
            let eligible = inv.eligible(s, step, p);
            targets.push(json!({
                "executionKey": key,
                "stepId": id,
                "model": model,
                "provider": p,
                "connectionId": conn,
                "label": step["label"],
                "requests": num(&m["requests"]),
                "successRate": num(&m["successRate"]),
                "avgLatencyMs": num(&m["avgLatencyMs"]),
                "lastStatus": m["lastStatus"],
                "lastUsedAt": m["lastUsedAt"],
                "quotaRemainingPct": q["remainingPct"],
                "quotaIsExhausted": q["isExhausted"],
                "quotaTrend": q["trend"],
                "quotaScope": scope,
                "eligibleConnectionIds": eligible
            }));
        }
        let worst = providers
            .iter()
            .filter_map(|q| q["remainingPct"].as_f64())
            .reduce(f64::min);
        combos.push(json!({
            "comboId": combo["id"],
            "comboName": name,
            "strategy": combo["strategy"].as_str().filter(|s|!s.trim().is_empty()).unwrap_or("priority"),
            "models": models,
            "targetHealth": targets,
            "quotaHealth": {"providers":providers,"worstRemainingPct":worst},
            "usageSkew": distribution(s.db,name,&s.since,&models)?,
            "performance": metrics.performance
        }));
    }
    Ok(json!({"timeRange":s.range,"combos":combos}))
}
