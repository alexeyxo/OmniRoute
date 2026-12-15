// Provider measurements are loaded once per distinct provider before scoring.
use super::*;
use std::collections::{BTreeMap, HashSet};
#[derive(Clone)]
struct Sample {
    state: String,
    failure: f64,
    times: [Option<f64>; 5],
}
fn sample(db: &Connection, id: &str) -> Result<Sample> {
    let metrics = data::provider_metrics(db, id)?;
    let (ttft,tps,variance)=db.query_row("SELECT avg(NULLIF(ttft_ms,0)), avg(1000.0*tokens_output/nullif(latency_ms,0)),avg(latency_ms*1.0*latency_ms)-avg(latency_ms)*avg(latency_ms) FROM (SELECT ttft_ms,tokens_output,latency_ms FROM usage_history WHERE provider=? ORDER BY id DESC LIMIT 1000)",[id],|r|Ok((r.get::<_,Option<f64>>(0)?,r.get::<_,Option<f64>>(1)?,r.get::<_,Option<f64>>(2)?)))?;
    Ok(Sample {
        state: metrics["circuitBreakerState"]
            .as_str()
            .unwrap_or("CLOSED")
            .to_uppercase(),
        failure: metrics["errorRate"]
            .as_f64()
            .unwrap_or_default()
            .clamp(0., 1.),
        times: [
            ttft,
            tps,
            metrics["avgLatencyMs"].as_f64(),
            metrics["p95LatencyMs"].as_f64(),
            variance.map(f64::sqrt),
        ]
        .map(|x| x.filter(|n| *n > 0. && n.is_finite())),
    })
}
impl Sample {
    fn relative(&self) -> [Option<f64>; 5] {
        let [ttft, tps, e2e, p95, std_dev] = self.times;
        [ttft.or(p95), tps, e2e.or(p95), p95, std_dev]
    }
    fn rank(&self, provider: &str, model: &str, maxima: [f64; 5], weights: &Value) -> Value {
        let [ttft, tps, e2e, p95, stability] = std::array::from_fn(|i| {
            self.relative()[i].map_or(0.5, |n| {
                if i == 1 {
                    n / maxima[i]
                } else {
                    1. - n / maxima[i]
                }
            })
        });
        let health: f64 = match self.state.as_str() {
            "CLOSED" => 1.,
            "HALF_OPEN" => 0.5,
            _ => 0.,
        };
        let reliability = 1. - self.failure;
        let factors = json!({ "ttft":ttft,"tps":tps,"e2e":e2e,"p95":p95,"health":health,"reliability":reliability,"stability":stability });
        let raw = [
            "ttft",
            "tps",
            "e2e",
            "p95",
            "health",
            "reliability",
            "stability",
        ]
        .iter()
        .map(|k| factors[*k].as_f64().unwrap() * weights[*k].as_f64().unwrap())
        .sum::<f64>();
        let penalty = |x: f64| (0.25 + 0.75 * x).powi(2).max(0.05);
        let score =
            (raw * penalty(reliability) * penalty(stability) * health.max(0.25)).clamp(0., 1.);
        let t = self.times;
        let metrics = json!({"avgTtftMs":t[0],"avgTokensPerSecond":t[1],"avgE2ELatencyMs":t[2],"p95LatencyMs":t[3],"latencyStdDev":t[4],"failureRate":self.failure,"circuitBreakerState":self.state});
        let ms = |n: Option<f64>| n.map_or("n/a".to_owned(), |v| format!("{}ms", v.round()));
        let reason = format!(
            "SpeedRanking[ttft={ttft:.2}, tps={tps:.2}, e2e={e2e:.2}, p95={p95:.2}, reliability={reliability:.2}, health={health:.2}, stability={stability:.2}] → ttft={}, tps={}, e2e={}, p95={}, failRate={:.2}%, cb={}",
            ms(t[0]),
            t[1].map_or("n/a".into(), |v| format!("{v:.1}")),
            ms(t[2]),
            ms(t[3]),
            self.failure * 100.,
            self.state
        );
        json!({"provider":provider,"model":model,"score":score,"factors":factors,"metrics":metrics,"reason":reason})
    }
}
pub(super) async fn pick(app: &App, s: &Snapshot, args: Value) -> Result<Value> {
    let target = args["comboId"]
        .as_str()
        .and_then(|id| s.combos.iter().find(|c| c.id == id || c.name == id));
    let mut seen = HashSet::new();
    let mut pairs = Vec::new();
    for c in s
        .combos
        .iter()
        .filter(|c| target.map_or(c.is_active, |t| t.id == c.id))
    {
        for entry in &c.models {
            let name = entry.pair().0;
            if !seen.insert(name) {
                continue;
            }
            let provider = name.split_once('/').map_or("combo", |p| p.0);
            let source = s
                .routes
                .providers
                .iter()
                .find(|p| p.alias == provider)
                .map_or(provider, |p| p.id.as_str());
            pairs.push((provider, name, source.to_owned()));
        }
    }
    ensure!(!pairs.is_empty(), "No candidates available");
    let sources = pairs.iter().map(|p| p.2.clone()).collect::<HashSet<_>>();
    let data = app
        .store
        .run(move |db| {
            sources
                .into_iter()
                .map(|id| Ok((id.clone(), sample(db, &id)?)))
                .collect::<Result<BTreeMap<_, _>>>()
        })
        .await?;
    pairs.retain(|p| args["includeUnhealthy"] == true || data[&p.2].state != "OPEN");
    let mut maxima = [1., 0.000001, 1., 1., 1.];
    for p in &pairs {
        for (i, n) in data[&p.2].relative().iter().enumerate() {
            maxima[i] = f64::max(maxima[i], n.unwrap_or_default())
        }
    }
    let mut weights = json!({"ttft":0.25,"tps":0.2,"e2e":0.18,"p95":0.12,"health":0.05,"reliability":0.15,"stability":0.05});
    for (k, v) in weights.as_object_mut().unwrap() {
        if args["weights"][k].is_number() {
            *v = args["weights"][k].clone()
        }
    }
    let mut ranked = pairs
        .into_iter()
        .map(|(provider, name, id)| data[&id].rank(provider, name, maxima, &weights))
        .collect::<Vec<_>>();
    ranked.sort_by(|a, b| {
        b["score"]
            .as_f64()
            .unwrap()
            .total_cmp(&a["score"].as_f64().unwrap())
    });
    ranked.truncate(args["limit"].as_u64().unwrap_or(10).clamp(1, 50) as usize);
    let fastest=ranked.first().map(|v|json!({"provider":v["provider"],"model":v["model"],"score":v["score"],"reason":v["reason"]}));
    let scope = target.map(|c| json!({"id":c.id,"name":c.name}));
    let mut applied = Value::Null;
    if args["applyToCombo"] == true
        && let Some(c) = target
        && fastest.is_some()
    {
        ensure!(
            scopes()
                .iter()
                .any(|s| matches!(s.as_str(), "*" | "write:combos")),
            "Missing write:combos"
        );
        applied = run::patch_combo(
            app,
            s,
            "set_routing_strategy",
            &json!({"comboId":c.id,"strategy":"auto","autoRoutingStrategy":"latency"}),
        )
        .await?["combo"]
            .take();
    }
    Ok(
        json!({"fastest":fastest,"ranked":ranked,"weights":weights,"comboScope":scope,"appliedToCombo":applied}),
    )
}
